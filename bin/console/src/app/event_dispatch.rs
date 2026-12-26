use super::{
    App, AppEvent, AppRunControl, ApprovalRequest, COMMIT_ANIMATION_TICK, ChatWidget, ConfigEdit,
    ConfigEditsBuilder, CwdPromptAction, DiffSummary, Event, EventMsg, ExitMode, ExitReason,
    ExternalEditorState, HistoryCell, Line, Op, Ordering, Overlay, PaneId, Paragraph,
    ProcessEventStore, Renderable, Result, SessionSelection, Stylize, TuiEvent, Wrap,
    ansi_escape_line, highlight_code_to_lines, session_summary, strip_bash_lc_and_escape, thread,
    tui,
};
use crate::onboarding::auth::AccountsWidget;
use crate::tile_manager::Scroll;
use crossterm::event::MouseEventKind;
use std::sync::Arc;

impl App {
    pub(crate) async fn handle_tui_event(
        &mut self,
        tui: &mut tui::Tui,
        event: TuiEvent,
    ) -> Result<AppRunControl> {
        if self.overlay.is_some() || !self.chat_widget.no_modal_or_popup_active() {
            self.tile_manager.cancel_layout_drag();
            self.tile_manager.runtime.close_palette();
        }
        if matches!(event, TuiEvent::Draw) {
            self.tile_manager.chat_scrollback.prepare_graphics(
                &self.transcript_cells,
                tui.frame_requester(),
                tui.image_picker(),
            );
            let size = tui.terminal.size()?;
            self.refresh_inspector(tui, size.width).await;
            self.handle_draw_pre_render(tui, size)?;
        }

        if self.overlay.is_some() {
            let _ = self.handle_backtrack_overlay_event(tui, event).await?;
        } else {
            match event {
                TuiEvent::Key(key_event) => {
                    self.handle_key_event(tui, key_event).await;
                }
                TuiEvent::Mouse(mouse_event) => {
                    if !self.chat_widget.allows_transcript_scroll()
                        || self.tile_manager.runtime.is_palette_open()
                    {
                        return Ok(AppRunControl::Continue);
                    }
                    let position =
                        ratatui::layout::Position::new(mouse_event.column, mouse_event.row);
                    if self.chat_widget.no_modal_or_popup_active() {
                        if self.agent_navigation.tabs_contain(position)
                            && matches!(
                                mouse_event.kind,
                                MouseEventKind::Down(_)
                                    | MouseEventKind::ScrollUp
                                    | MouseEventKind::ScrollDown
                            )
                        {
                            if mouse_event.kind
                                == MouseEventKind::Down(crossterm::event::MouseButton::Left)
                                && mouse_event.modifiers.is_empty()
                                && let Some(process_id) = self.agent_navigation.tab_at(position)
                            {
                                self.tile_manager.cancel_layout_drag();
                                self.select_agent_process(tui, process_id).await?;
                                tui.frame_requester().schedule_frame();
                            }
                            return Ok(AppRunControl::Continue);
                        }
                        if self.tile_manager.handle_pane_mouse(mouse_event) {
                            tui.frame_requester().schedule_frame();
                            return Ok(AppRunControl::Continue);
                        }
                    } else if !self.chat_scroll_area(tui).contains(position) {
                        // A scroll-permitting modal still blocks pane/tab clicks
                        // and layout gestures. Only wheel input over chat passes.
                        return Ok(AppRunControl::Continue);
                    }
                    if self.tile_manager.chat_focused() {
                        match mouse_event.kind {
                            MouseEventKind::ScrollUp => self.scroll_chat(tui, Scroll::Up(3)),
                            MouseEventKind::ScrollDown => self.scroll_chat(tui, Scroll::Down(3)),
                            _ => {}
                        }
                    }
                }

                TuiEvent::Paste(pasted) => {
                    self.tile_manager.cancel_layout_drag();
                    if self.tile_manager.runtime.is_palette_open() {
                        return Ok(AppRunControl::Continue);
                    }
                    // Only paste into chat when chat is focused — do not leak
                    // clipboard content into the composer from auxiliary panes.
                    if self.tile_manager.chat_focused() {
                        // Many terminals convert newlines to \r when pasting (e.g., iTerm2),
                        // but tui-textarea expects \n. Normalize CR to LF.
                        let pasted = pasted.replace("\r", "\n");
                        self.chat_widget.handle_paste(pasted);
                    }
                }
                TuiEvent::Draw => {
                    tui.set_machine_config(self.chat_widget.config_ref());
                    tui.set_sandbox_policy(
                        self.chat_widget
                            .config_ref()
                            .permissions
                            .sandbox_policy
                            .get(),
                    );
                    if self.backtrack_render_pending {
                        self.backtrack_render_pending = false;
                        self.render_transcript_once(tui);
                    }
                    self.chat_widget.maybe_post_pending_notification(tui);
                    if self
                        .chat_widget
                        .handle_paste_burst_tick(tui.frame_requester())
                    {
                        return Ok(AppRunControl::Continue);
                    }
                    // Allow widgets to process any pending timers before rendering.
                    self.chat_widget.pre_draw_tick();
                    if self.tile_manager.chat_scrollback.uses_retained_view() {
                        // These cells are retained and rendered in the pane. Do not
                        // also write them into native scrollback under the reader.
                        tui.clear_pending_history_lines();
                    }
                    let terminal_size = tui.terminal.size()?;
                    // When tiled, the viewport must be tall enough for the
                    // auxiliary panes, not just the chat content.
                    let chat_area: ratatui::layout::Rect = terminal_size.into();
                    let desired = self
                        .chat_widget
                        .desired_height(chat_area.width)
                        .saturating_add(u16::from(self.agent_navigation.has_tabs()));
                    let draw_height = if self.tile_manager.uses_full_viewport() {
                        desired.max(terminal_size.height)
                    } else {
                        desired
                    };
                    libui::theme::set_collaboration_mode(
                        self.chat_widget.collaboration_mode_kind(),
                    );
                    tui.draw(draw_height, |frame| {
                        let [tabs_area, main_area] = ratatui::layout::Layout::vertical([
                            ratatui::layout::Constraint::Length(u16::from(
                                self.agent_navigation.has_tabs(),
                            )),
                            ratatui::layout::Constraint::Fill(1),
                        ])
                        .areas(frame.area());
                        let active = self.current_displayed_process_id();
                        self.agent_navigation.render_tabs(
                            tabs_area,
                            frame.buffer,
                            active,
                            self.primary_process_id,
                        );

                        if !self.tile_manager.uses_full_viewport() {
                            // Fast path: no tiling overhead, identical to pre-hypertile.
                            self.chat_widget.render(main_area, frame.buffer);
                            if let Some((x, y)) = self.chat_widget.cursor_pos(main_area) {
                                frame.set_cursor_position((x, y));
                            }
                        } else {
                            self.tile_manager.render(main_area, frame.buffer);

                            if let Some(chat_rect) = self.tile_manager.pane_rect(PaneId::ROOT) {
                                if self.tile_manager.chat_scrollback.uses_retained_view() {
                                    let cursor = self.render_scrolled_chat(chat_rect, frame.buffer);
                                    if self.tile_manager.chat_focused()
                                        && !self.tile_manager.runtime.is_palette_open()
                                        && let Some(position) = cursor
                                    {
                                        frame.set_cursor_position(position);
                                    }
                                } else {
                                    // Inline history normally lives in terminal scrollback. In a
                                    // full-height split, retain its visible tail above the live cell.
                                    let live_height = self
                                        .chat_widget
                                        .desired_height(chat_rect.width)
                                        .min(chat_rect.height);
                                    let history_height =
                                        chat_rect.height.saturating_sub(live_height);
                                    let last_cell = self
                                        .transcript_cells
                                        .last()
                                        .map_or(0, |cell| Arc::as_ptr(cell) as *const () as usize);
                                    // Keep a screenful cached as the live cell grows.
                                    let key = (
                                        chat_rect.width,
                                        chat_rect.height,
                                        self.transcript_cells.len(),
                                        last_cell,
                                    );
                                    if self.tile_manager.chat_history_key != Some(key) {
                                        self.tile_manager.chat_history =
                                            libui::transcript_reflow::reflow_transcript_lines(
                                                &self.transcript_cells,
                                                chat_rect.width,
                                                Some(usize::from(chat_rect.height)),
                                            );
                                        self.tile_manager.chat_history_key = Some(key);
                                    }
                                    let history_rect = ratatui::layout::Rect {
                                        height: history_height,
                                        ..chat_rect
                                    };
                                    ratatui::widgets::Widget::render(
                                        Paragraph::new(
                                            self.tile_manager.chat_history[self
                                                .tile_manager
                                                .chat_history
                                                .len()
                                                .saturating_sub(usize::from(history_height))..]
                                                .to_vec(),
                                        ),
                                        history_rect,
                                        frame.buffer,
                                    );
                                    let live_rect = ratatui::layout::Rect {
                                        y: chat_rect.y + history_height,
                                        height: live_height,
                                        ..chat_rect
                                    };
                                    self.chat_widget.render(live_rect, frame.buffer);
                                    if self.tile_manager.focused() == Some(PaneId::ROOT)
                                        && !self.tile_manager.runtime.is_palette_open()
                                        && let Some((x, y)) = self.chat_widget.cursor_pos(live_rect)
                                    {
                                        frame.set_cursor_position((x, y));
                                    }
                                }
                            }
                        }
                        self.tile_manager
                            .runtime
                            .render_palette(main_area, frame.buffer);
                    })?;
                    if self.chat_widget.activate_external_editor() {
                        self.app_event_tx.send(AppEvent::LaunchExternalEditor);
                    }
                }
            }
        }
        Ok(AppRunControl::Continue)
    }

    pub(super) async fn handle_event(
        &mut self,
        tui: &mut tui::Tui,
        event: AppEvent,
    ) -> Result<AppRunControl> {
        let Some(event) = event.into_current_view() else {
            return Ok(AppRunControl::Continue);
        };
        match event {
            AppEvent::ForView { .. } => unreachable!("view envelopes were unwrapped"),
            AppEvent::NewSession => {
                self.start_fresh_session_with_summary_hint(tui).await;
            }
            AppEvent::ClearUi => {
                self.clear_terminal_ui(tui, /*redraw_header*/ false)?;
                self.reset_app_ui_state_after_clear(tui);

                self.start_fresh_session_with_summary_hint(tui).await;
            }
            AppEvent::SetTerminalTitle(title) => {
                if let Err(err) = tui.set_terminal_title(title.as_deref()) {
                    tracing::warn!(%err, "failed to update terminal title");
                }
            }
            AppEvent::OpenResumePicker => {
                match crate::resume_picker::run_resume_picker(
                    tui,
                    &self.config,
                    /*show_all*/ false,
                )
                .await?
                {
                    SessionSelection::Resume(target_session) => {
                        let current_cwd = self.config.cwd.clone();
                        let resume_cwd = match crate::resolve_cwd_for_resume_or_fork(
                            tui,
                            &self.config,
                            &current_cwd,
                            target_session.process_id,
                            CwdPromptAction::Resume,
                            /*allow_prompt*/ true,
                        )
                        .await?
                        {
                            crate::ResolveCwdOutcome::Continue(Some(cwd)) => cwd,
                            crate::ResolveCwdOutcome::Continue(None) => current_cwd.clone(),
                            crate::ResolveCwdOutcome::Exit => {
                                return Ok(AppRunControl::Exit(ExitReason::UserRequested));
                            }
                        };
                        let mut resume_config = match self
                            .rebuild_config_for_resume_or_fallback(&current_cwd, resume_cwd)
                            .await
                        {
                            Ok(cfg) => cfg,
                            Err(err) => {
                                self.chat_widget.add_error_message(format!(
                                    "Failed to rebuild configuration for resume: {err}"
                                ));
                                return Ok(AppRunControl::Continue);
                            }
                        };
                        self.apply_runtime_policy_overrides(&mut resume_config);
                        // Reload the selected cwd's policies, not its model defaults.
                        // Tab means keep the model that is active in the composer.
                        resume_config.model_provider_id = self.config.model_provider_id.clone();
                        resume_config.model_provider = self.config.model_provider.clone();
                        resume_config.model = Some(self.chat_widget.current_model().to_string());
                        resume_config.model_reasoning_effort =
                            self.chat_widget.config_ref().model_reasoning_effort;
                        match target_session
                            .apply_saved_selection(&mut resume_config, &self.cli_kv_overrides)
                            .await
                        {
                            Ok(Some(warning)) => resume_config.startup_warnings.push(warning),
                            Ok(None) => {}
                            Err(err) => {
                                self.chat_widget.add_error_message(format!(
                                    "Failed to restore saved selection: {err}"
                                ));
                                return Ok(AppRunControl::Continue);
                            }
                        }
                        let resume_server = self.server_for_session_config(&resume_config);
                        let summary = session_summary(
                            self.chat_widget.token_usage(),
                            self.chat_widget.process_id(),
                            self.chat_widget.process_name(),
                        );
                        match resume_server
                            .resume_process(
                                resume_config.clone(),
                                target_session.process_id,
                                self.auth_manager.clone(),
                                /*parent_trace*/ None,
                            )
                            .await
                        {
                            Ok(resumed) => {
                                self.shutdown_current_process().await;
                                self.server = resume_server;
                                self.config = resume_config;
                                tui.set_notification_method(self.config.tui_notification_method);
                                self.file_search.update_search_dir(self.config.cwd.clone());
                                let mut init = self.chatwidget_init_for_forked_or_resumed_process(
                                    tui,
                                    self.config.clone(),
                                );
                                init.model = self.config.model.clone();
                                let (_, process, session_configured) = resumed.into_parts();
                                init.halluacinate = process.halluacinate_handle();
                                self.chat_widget = ChatWidget::new_from_existing(
                                    init,
                                    process,
                                    session_configured,
                                );
                                self.reset_process_event_state();
                                if let Some(summary) = summary {
                                    self.chat_widget
                                        .add_plain_history_lines(summary.into_lines());
                                }
                            }
                            Err(err) => {
                                let message = match err {
                                    chaos_kern::error::ChaosErr::SessionInUse(_) => err.to_string(),
                                    _ => format!(
                                        "Failed to resume session {}: {err}",
                                        target_session.process_id
                                    ),
                                };
                                self.chat_widget.add_error_message(message);
                            }
                        }
                    }
                    SessionSelection::Exit
                    | SessionSelection::StartFresh
                    | SessionSelection::Fork(_) => {}
                }

                // Leaving alt-screen may blank the inline viewport; force a redraw either way.
                tui.frame_requester().schedule_frame();
            }
            AppEvent::ForkCurrentSession => {
                self.session_telemetry.counter(
                    "chaos.thread.fork",
                    /*inc*/ 1,
                    &[("source", "slash_command")],
                );
                let summary = session_summary(
                    self.chat_widget.token_usage(),
                    self.chat_widget.process_id(),
                    self.chat_widget.process_name(),
                );
                self.chat_widget
                    .add_plain_history_lines(vec!["/fork".magenta().into()]);
                if let Some(process_id) = self.chat_widget.process_id() {
                    self.refresh_in_memory_config_from_disk_best_effort("forking the process")
                        .await;
                    let mut fork_config = self.config.clone();
                    let target = crate::resume_picker::SessionTarget {
                        process_id,
                        keep_current: false,
                    };
                    match target
                        .apply_saved_selection(&mut fork_config, &self.cli_kv_overrides)
                        .await
                    {
                        Ok(Some(warning)) => fork_config.startup_warnings.push(warning),
                        Ok(None) => {}
                        Err(err) => {
                            self.chat_widget.add_error_message(format!(
                                "Failed to restore saved selection: {err}"
                            ));
                            return Ok(AppRunControl::Continue);
                        }
                    }
                    let fork_server = self.server_for_session_config(&fork_config);
                    match fork_server
                        .fork_process_by_id(
                            usize::MAX,
                            fork_config.clone(),
                            process_id,
                            /*persist_extended_history*/ false,
                            /*parent_trace*/ None,
                        )
                        .await
                    {
                        Ok(forked) => {
                            self.shutdown_current_process().await;
                            self.config = fork_config;
                            self.server = fork_server;
                            let mut init = self.chatwidget_init_for_forked_or_resumed_process(
                                tui,
                                self.config.clone(),
                            );
                            init.model = self.config.model.clone();
                            let (_, process, session_configured) = forked.into_parts();
                            init.halluacinate = process.halluacinate_handle();
                            self.chat_widget =
                                ChatWidget::new_from_existing(init, process, session_configured);
                            self.reset_process_event_state();
                            if let Some(summary) = summary {
                                self.chat_widget
                                    .add_plain_history_lines(summary.into_lines());
                            }
                        }
                        Err(err) => {
                            self.chat_widget.add_error_message(format!(
                                "Failed to fork current session {process_id}: {err}"
                            ));
                        }
                    }
                } else {
                    self.chat_widget.add_error_message(
                        "A process must contain at least one turn before it can be forked."
                            .to_string(),
                    );
                }

                tui.frame_requester().schedule_frame();
            }
            AppEvent::InsertHistoryCell(cell) => {
                let cell: Arc<dyn HistoryCell> = cell.into();
                if let Some(Overlay::Transcript(t)) = &mut self.overlay {
                    t.insert_cell(cell.clone());
                    tui.frame_requester().schedule_frame();
                }
                self.transcript_cells.push(cell.clone());
                self.tile_manager.chat_scrollback.prepare_graphics(
                    &self.transcript_cells,
                    tui.frame_requester(),
                    tui.image_picker(),
                );
                let mut display = cell.display_lines(tui.terminal.last_known_screen_size.width);
                if !display.is_empty() {
                    // Only insert a separating blank line for new cells that are not
                    // part of an ongoing stream. Streaming continuations should not
                    // accrue extra blank lines between chunks.
                    if !cell.is_stream_continuation() {
                        if self.has_emitted_history_lines {
                            display.insert(0, Line::from(""));
                        } else {
                            self.has_emitted_history_lines = true;
                        }
                    }
                    if self.overlay.is_some() {
                        self.deferred_history_lines.extend(display);
                    } else if !self.tile_manager.chat_scrollback.uses_retained_view() {
                        tui.insert_history_lines(display);
                    }
                }
            }
            AppEvent::ApplyProcessRollback { num_turns } => {
                if self.apply_non_pending_process_rollback(num_turns) {
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::StartCommitAnimation => {
                if self
                    .commit_anim_running
                    .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    let tx = self.app_event_tx.clone();
                    let running = self.commit_anim_running.clone();
                    thread::spawn(move || {
                        while running.load(Ordering::Relaxed) {
                            thread::sleep(COMMIT_ANIMATION_TICK);
                            tx.send(AppEvent::CommitTick);
                        }
                    });
                }
            }
            AppEvent::StopCommitAnimation => {
                self.commit_anim_running.store(false, Ordering::Release);
            }
            AppEvent::CommitTick => {
                self.chat_widget.on_commit_tick();
            }
            AppEvent::ChaosEvent(event) => {
                self.enqueue_primary_event(event).await?;
            }
            AppEvent::ProcessEvent { process_id, event } => {
                self.handle_routed_process_event(process_id, event).await?;
            }
            AppEvent::ProcessStreamClosed(process_id) => {
                self.handle_process_stream_closed(tui, process_id).await?;
            }
            AppEvent::Exit(mode) => {
                return Ok(self.handle_exit_mode(mode));
            }
            AppEvent::FatalExitRequest(message) => {
                return Ok(AppRunControl::Exit(ExitReason::Fatal(message)));
            }
            AppEvent::ChaosOp(op) => {
                let replay_state_op =
                    ProcessEventStore::op_can_change_pending_replay_state(&op).then(|| op.clone());
                let submitted = self.chat_widget.submit_op(op);
                if submitted && let Some(op) = replay_state_op.as_ref() {
                    self.note_active_process_outbound_op(op).await;
                    self.refresh_pending_process_approvals().await;
                }
            }
            AppEvent::UiCommand(command) => {
                self.handle_ui_command(tui, command);
            }
            AppEvent::SubmitProcessOp { process_id, op } => {
                self.submit_op_to_process(process_id, op).await;
            }
            AppEvent::DiffResult(text) => {
                // Clear the in-progress state in the bottom pane
                self.chat_widget.on_diff_complete();
                let pager_lines: Vec<ratatui::text::Line<'static>> = if text.trim().is_empty() {
                    vec!["No changes detected.".italic().into()]
                } else {
                    text.lines().map(ansi_escape_line).collect()
                };
                self.open_overlay(
                    tui,
                    Overlay::new_static_with_lines(pager_lines, "D I F F".to_string()),
                );
                tui.frame_requester().schedule_frame();
            }
            AppEvent::OpenAppLink {
                app_id,
                title,
                description,
                instructions,
                url,
                is_installed,
                is_enabled,
            } => {
                self.chat_widget
                    .open_app_link_view(crate::bottom_pane::AppLinkViewParams {
                        app_id,
                        title,
                        description,
                        instructions,
                        url,
                        is_installed,
                        is_enabled,
                        suggest_reason: None,
                        suggestion_type: None,
                        elicitation_target: None,
                    });
            }
            AppEvent::OpenUrlInBrowser { url } => {
                let _ = self.open_url_in_browser(url);
            }
            AppEvent::OpenUrlElicitationInBrowser {
                process_id,
                server_name,
                request_id,
                url,
                on_open,
                on_error,
            } => {
                let decision = if self.open_url_in_browser(url) {
                    on_open
                } else {
                    on_error
                };
                self.submit_op_to_process(
                    process_id,
                    Op::ResolveElicitation {
                        server_name,
                        request_id,
                        decision,
                        content: None,
                        meta: None,
                    },
                )
                .await;
            }
            AppEvent::StartFileSearch(query) => {
                self.file_search.on_user_query(query);
            }
            AppEvent::FileSearchResult { query, matches } => {
                self.chat_widget.apply_file_search_result(query, matches);
            }
            AppEvent::UpdateReasoningEffort(effort) => {
                self.on_update_reasoning_effort(effort);
                self.refresh_status_line();
            }
            AppEvent::UpdateModel(model) => {
                self.chat_widget.set_model(&model);
                self.refresh_status_line();
            }
            AppEvent::UpdateCollaborationMode(mask) => {
                self.chat_widget.set_collaboration_mask(mask);
                self.refresh_status_line();
            }
            AppEvent::UpdatePersonality(personality) => {
                self.on_update_personality(personality);
            }
            AppEvent::OpenModelPopup { process_id, models } => {
                if self.chat_widget.process_id() == process_id && !crate::theme::is_clamped() {
                    self.chat_widget.open_model_popup_with_presets(models);
                }
            }
            AppEvent::OpenReasoningPopup { model } => {
                self.chat_widget.open_reasoning_popup(model);
            }
            AppEvent::OpenPlanReasoningScopePrompt { model, effort } => {
                self.chat_widget
                    .open_plan_reasoning_scope_prompt(model, effort);
            }
            AppEvent::OpenAllModelsPopup { models } => {
                self.chat_widget.open_all_models_popup(models);
            }
            AppEvent::OpenFullAccessConfirmation {
                preset,
                return_to_permissions,
            } => {
                self.chat_widget
                    .open_full_access_confirmation(preset, return_to_permissions);
            }
            AppEvent::LaunchExternalEditor => {
                if self.chat_widget.external_editor_state() == ExternalEditorState::Active {
                    self.launch_external_editor(tui).await;
                }
            }
            AppEvent::PersistModelSelection { model, effort } => {
                if crate::theme::is_clamped() {
                    tracing::debug!(%model, "skipping model persistence while clamped");
                    return Ok(AppRunControl::Continue);
                }

                let profile = self.active_profile.as_deref();
                match ConfigEditsBuilder::new(&self.config.chaos_home)
                    .with_profile(profile)
                    .set_model(Some(model.as_str()), effort)
                    .apply()
                    .await
                {
                    Ok(()) => {
                        let effort_label = effort
                            .map(|selected_effort| selected_effort.to_string())
                            .unwrap_or_else(|| "default".to_string());
                        tracing::info!("Selected model: {model}, Selected effort: {effort_label}");
                        let label =
                            chaos_kern::models_manager::catalog::ModelSelection::from_id(&model)
                                .map(|choice| format!("{} ({})", choice.model, choice.provider_id))
                                .unwrap_or_else(|| model.clone());
                        let mut message = format!("Model changed to {label}");
                        if let Some(label) = Self::reasoning_label_for(&model, effort) {
                            message.push(' ');
                            message.push_str(label);
                        }
                        if let Some(profile) = profile {
                            message.push_str(" for ");
                            message.push_str(profile);
                            message.push_str(" profile");
                        }
                        self.chat_widget.add_info_message(message, /*hint*/ None);
                    }
                    Err(err) => {
                        tracing::error!(
                            error = %err,
                            "failed to persist model selection"
                        );
                        if let Some(profile) = profile {
                            self.chat_widget.add_error_message(format!(
                                "Failed to save model for profile `{profile}`: {err}"
                            ));
                        } else {
                            self.chat_widget
                                .add_error_message(format!("Failed to save default model: {err}"));
                        }
                    }
                }
            }
            AppEvent::PersistPersonalitySelection { personality } => {
                let profile = self.active_profile.as_deref();
                match ConfigEditsBuilder::new(&self.config.chaos_home)
                    .with_profile(profile)
                    .set_personality(Some(personality))
                    .apply()
                    .await
                {
                    Ok(()) => {
                        let label = Self::personality_label(personality);
                        let mut message = format!("Personality set to {label}");
                        if let Some(profile) = profile {
                            message.push_str(" for ");
                            message.push_str(profile);
                            message.push_str(" profile");
                        }
                        self.chat_widget.add_info_message(message, /*hint*/ None);
                    }
                    Err(err) => {
                        tracing::error!(
                            error = %err,
                            "failed to persist personality selection"
                        );
                        if let Some(profile) = profile {
                            self.chat_widget.add_error_message(format!(
                                "Failed to save personality for profile `{profile}`: {err}"
                            ));
                        } else {
                            self.chat_widget.add_error_message(format!(
                                "Failed to save default personality: {err}"
                            ));
                        }
                    }
                }
            }
            AppEvent::UpdateApprovalPolicy(policy) => {
                let mut config = self.config.clone();
                if !self.try_set_approval_policy_on_config(
                    &mut config,
                    policy,
                    "Failed to set approval policy",
                    "failed to set approval policy on app config",
                ) {
                    return Ok(AppRunControl::Continue);
                }
                self.config = config;
                self.runtime_approval_policy_override =
                    Some(self.config.permissions.approval_policy.value());
                self.chat_widget
                    .set_approval_policy(self.config.permissions.approval_policy.value());
            }
            AppEvent::UpdateSandboxPolicy(policy) => {
                let policy_for_chat = policy.clone();

                let mut config = self.config.clone();
                if !self.try_set_sandbox_policy_on_config(
                    &mut config,
                    policy,
                    "Failed to set sandbox policy",
                    "failed to set sandbox policy on app config",
                ) {
                    return Ok(AppRunControl::Continue);
                }
                self.config = config;
                if let Err(err) = self.chat_widget.set_sandbox_policy(policy_for_chat) {
                    tracing::warn!(%err, "failed to set sandbox policy on chat config");
                    self.chat_widget
                        .add_error_message(format!("Failed to set sandbox policy: {err}"));
                    return Ok(AppRunControl::Continue);
                }
                self.runtime_sandbox_policy_override =
                    Some(self.config.permissions.sandbox_policy.get().clone());
            }
            AppEvent::UpdateApprovalsReviewer(policy) => {
                self.config.approvals_reviewer = policy;
                self.chat_widget.set_approvals_reviewer(policy);
                let profile = self.active_profile.as_deref();
                let segments = if let Some(profile) = profile {
                    vec![
                        "profiles".to_string(),
                        profile.to_string(),
                        "approvals_reviewer".to_string(),
                    ]
                } else {
                    vec!["approvals_reviewer".to_string()]
                };
                if let Err(err) = ConfigEditsBuilder::new(&self.config.chaos_home)
                    .with_profile(profile)
                    .with_edits([ConfigEdit::SetPath {
                        segments,
                        value: policy.to_string().into(),
                    }])
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist approvals reviewer update"
                    );
                    self.chat_widget
                        .add_error_message(format!("Failed to save approvals reviewer: {err}"));
                }
            }
            AppEvent::UpdateFullAccessWarningAcknowledged(ack) => {
                self.chat_widget.set_full_access_warning_acknowledged(ack);
            }
            AppEvent::UpdateRateLimitSwitchPromptHidden(hidden) => {
                self.chat_widget.set_rate_limit_switch_prompt_hidden(hidden);
            }
            AppEvent::UpdatePlanModeReasoningEffort(effort) => {
                self.config.plan_mode_reasoning_effort = effort;
                self.chat_widget.set_plan_mode_reasoning_effort(effort);
                self.refresh_status_line();
            }
            AppEvent::PersistFullAccessWarningAcknowledged => {
                if let Err(err) = ConfigEditsBuilder::new(&self.config.chaos_home)
                    .set_hide_full_access_warning(/*acknowledged*/ true)
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist full access warning acknowledgement"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save full access confirmation preference: {err}"
                    ));
                }
            }
            AppEvent::PersistRateLimitSwitchPromptHidden => {
                if let Err(err) = ConfigEditsBuilder::new(&self.config.chaos_home)
                    .set_hide_rate_limit_model_nudge(/*acknowledged*/ true)
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist rate limit switch prompt preference"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save rate limit reminder preference: {err}"
                    ));
                }
            }
            AppEvent::PersistPlanModeReasoningEffort(effort) => {
                let profile = self.active_profile.as_deref();
                let segments = if let Some(profile) = profile {
                    vec![
                        "profiles".to_string(),
                        profile.to_string(),
                        "plan_mode_reasoning_effort".to_string(),
                    ]
                } else {
                    vec!["plan_mode_reasoning_effort".to_string()]
                };
                let edit = if let Some(effort) = effort {
                    ConfigEdit::SetPath {
                        segments,
                        value: effort.to_string().into(),
                    }
                } else {
                    ConfigEdit::ClearPath { segments }
                };
                if let Err(err) = ConfigEditsBuilder::new(&self.config.chaos_home)
                    .with_edits([edit])
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist plan mode reasoning effort"
                    );
                    if let Some(profile) = profile {
                        self.chat_widget.add_error_message(format!(
                            "Failed to save Plan mode reasoning effort \
                             for profile `{profile}`: {err}"
                        ));
                    } else {
                        self.chat_widget.add_error_message(format!(
                            "Failed to save Plan mode reasoning effort: {err}"
                        ));
                    }
                }
            }
            AppEvent::UpdateDynamicParentEffort(enabled) => {
                self.config.dynamic_parent_effort = enabled;
                self.chat_widget
                    .submit_op(Op::SetDynamicParentEffort { enabled });
                self.refresh_status_line();
            }
            AppEvent::PersistDynamicParentEffort(enabled) => {
                let edit = ConfigEdit::SetPath {
                    segments: vec!["dynamic_parent_effort".to_string()],
                    value: enabled.into(),
                };
                if let Err(err) = ConfigEditsBuilder::new(&self.config.chaos_home)
                    .with_edits([edit])
                    .apply()
                    .await
                {
                    tracing::error!(error = %err, "failed to persist dynamic parent effort");
                    self.chat_widget.add_error_message(format!(
                        "Failed to save dynamic parent effort preference: {err}"
                    ));
                }
            }
            AppEvent::PersistChatgptContextWindow(preset) => {
                let edit = ConfigEdit::SetPath {
                    segments: vec!["chatgpt_context_window".to_string()],
                    value: preset.config_value().into(),
                };
                if let Err(err) = ConfigEditsBuilder::new(&self.config.chaos_home)
                    .with_edits([edit])
                    .apply()
                    .await
                {
                    tracing::error!(error = %err, "failed to persist ChatGPT context window");
                    self.chat_widget.add_error_message(format!(
                        "Failed to save ChatGPT context window preference: {err}"
                    ));
                } else {
                    self.chat_widget.add_info_message(
                        format!(
                            "Saved ChatGPT context window preset: {}.",
                            preset.config_value()
                        ),
                        Some(
                            "The new context window applies when you start a new Chaos session."
                                .to_string(),
                        ),
                    );
                }
            }
            AppEvent::OpenApprovalsPopup => {
                self.chat_widget.open_approvals_popup();
            }
            AppEvent::OpenAccountsPopup => {
                self.open_overlay(
                    tui,
                    Overlay::new_accounts(AccountsWidget::new(
                        tui.frame_requester(),
                        self.config.chaos_home.clone(),
                        self.config.cli_auth_credentials_store_mode,
                        self.auth_manager.clone(),
                        &self.config.model_providers,
                        &self.chat_widget.config_ref().model_provider_id,
                        self.config.forced_chatgpt_workspace_id.clone(),
                        self.config.forced_login_method,
                        self.config.animations,
                    )),
                );
                tui.frame_requester().schedule_frame();
            }
            AppEvent::OpenReflexPopup => {
                let view = self.chat_widget.reflex_picker_view();
                self.open_overlay(tui, Overlay::new_settings("reflex", view));
                tui.frame_requester().schedule_frame();
            }
            AppEvent::SetReflexEnabled(enabled) => {
                match chaos_kern::reflex::configuration::set_enabled(&self.config, enabled).await {
                    Ok(()) => {
                        self.config.reflex_enabled = enabled;
                        self.chat_widget.reflex_enabled_saved(enabled);
                        self.chat_widget.submit_op(Op::ReloadUserConfig);
                    }
                    Err(err) => self.chat_widget.add_error_message(format!(
                        "Could not save reflex preference: {err}. \
                         Use /reflex on or /reflex off to retry."
                    )),
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::SelectReflexBackend(name) => {
                match chaos_kern::reflex::configuration::select_backend(&self.config, &name).await {
                    Ok(()) => {
                        self.config.reflex_backend = Some(name.clone());
                        self.chat_widget.reflex_backend_selected(name.clone());
                        self.chat_widget.submit_op(Op::ReloadUserConfig);
                        self.chat_widget.add_info_message(
                            format!("Reflex will use {name} from the next turn."),
                            None,
                        );
                    }
                    Err(err) => self
                        .chat_widget
                        .add_error_message(format!("Could not select reflex backend: {err}")),
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::OpenReflexSetup { name, settings } => {
                if let Some(Overlay::Settings(overlay)) = &mut self.overlay
                    && overlay.title == "reflex"
                {
                    overlay.open_form(self.chat_widget.reflex_setup_view(name, settings));
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::ReflexSetupFinished {
                process_id,
                name,
                result,
            } => {
                match result {
                    Ok(settings) => {
                        self.config.reflex.insert(name.clone(), settings.clone());
                        self.chat_widget.reflex_backend_saved(name, settings);
                        if let Some(process_id) = process_id {
                            self.submit_op_to_process(process_id, Op::ReloadUserConfig)
                                .await;
                        }
                        self.chat_widget.add_info_message(
                            "Reflex settings saved. Changes apply from the next turn.".into(),
                            None,
                        );
                    }
                    Err(err) => self.chat_widget.add_error_message(format!(
                        "Could not save reflex settings: {err}. Open /reflex to retry."
                    )),
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::ReflexTestFinished { process_id, result } => {
                self.chat_widget.reflex_test_finished(process_id, result);
                tui.frame_requester().schedule_frame();
            }
            AppEvent::OpenAgentPicker => {
                self.open_agent_picker().await;
            }
            AppEvent::SelectAgentProcess(process_id) => {
                self.select_agent_process(tui, process_id).await?;
            }
            AppEvent::OpenPermissionsPopup => {
                self.chat_widget.open_permissions_popup();
            }
            AppEvent::OpenReviewBranchPicker { cwd, use_reviewer } => {
                self.chat_widget
                    .show_review_branch_picker(&cwd, use_reviewer)
                    .await;
            }
            AppEvent::OpenReviewCommitPicker { cwd, use_reviewer } => {
                self.chat_widget
                    .show_review_commit_picker(&cwd, use_reviewer)
                    .await;
            }
            AppEvent::OpenReviewCustomPrompt { use_reviewer } => {
                self.chat_widget.show_review_custom_prompt(use_reviewer);
            }
            AppEvent::OpenReviewPopup { use_reviewer } => {
                self.chat_widget.open_review_popup(use_reviewer);
            }
            AppEvent::OpenReviewMinionPicker { review_request } => {
                self.chat_widget.show_review_minion_picker(review_request);
            }
            AppEvent::SubmitUserMessageWithMode {
                text,
                collaboration_mode,
            } => {
                self.chat_widget
                    .submit_user_message_with_mode(text, collaboration_mode);
            }
            AppEvent::FullScreenApprovalRequest(request) => match request {
                ApprovalRequest::ApplyPatch { cwd, changes, .. } => {
                    let diff_summary = DiffSummary::new(changes, cwd);
                    self.open_overlay(
                        tui,
                        Overlay::new_static_with_renderables(
                            vec![diff_summary.into()],
                            "P A T C H".to_string(),
                        ),
                    );
                }
                ApprovalRequest::Exec { command, .. } => {
                    let full_cmd = strip_bash_lc_and_escape(&command);
                    let full_cmd_lines = highlight_code_to_lines(&full_cmd, "bash");
                    self.open_overlay(
                        tui,
                        Overlay::new_static_with_lines(full_cmd_lines, "E X E C".to_string()),
                    );
                }
                ApprovalRequest::Permissions {
                    permissions,
                    reason,
                    ..
                } => {
                    let mut lines = Vec::new();
                    if let Some(reason) = reason {
                        lines.push(Line::from(vec!["Reason: ".into(), reason.italic()]));
                        lines.push(Line::from(""));
                    }
                    if let Some(rule_line) =
                        crate::bottom_pane::format_requested_permissions_rule(&permissions)
                    {
                        lines.push(Line::from(vec![
                            "Permission rule: ".into(),
                            rule_line.cyan(),
                        ]));
                    }
                    self.open_overlay(
                        tui,
                        Overlay::new_static_with_renderables(
                            vec![Box::new(Paragraph::new(lines).wrap(Wrap { trim: false }))],
                            "P E R M I S S I O N S".to_string(),
                        ),
                    );
                }
                ApprovalRequest::McpElicitation {
                    server_name,
                    message,
                    url,
                    ..
                } => {
                    let mut lines = vec![
                        Line::from(vec!["Server: ".into(), server_name.bold()]),
                        Line::from(""),
                    ];
                    if let Some(url) = url {
                        lines.push(Line::from(vec!["URL: ".into(), url.cyan().underlined()]));
                        lines.push(Line::from(""));
                    }
                    lines.push(Line::from(message));
                    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
                    self.open_overlay(
                        tui,
                        Overlay::new_static_with_renderables(
                            vec![Box::new(paragraph)],
                            "E L I C I T A T I O N".to_string(),
                        ),
                    );
                }
            },
            AppEvent::StatusLineBranchUpdated { cwd, branch } => {
                self.chat_widget.set_status_line_branch(cwd, branch);
                self.refresh_status_line();
            }
            AppEvent::StatusLineScriptRendered {
                process_id,
                generation,
                rendered,
                line,
            } => {
                self.chat_widget
                    .set_status_line_script_rendered(process_id, generation, rendered, line);
            }
            AppEvent::SyntaxThemeSelected { name } => {
                let edit = chaos_kern::config::edit::syntax_theme_edit(&name);
                let apply_result = ConfigEditsBuilder::new(&self.config.chaos_home)
                    .with_edits([edit])
                    .apply()
                    .await;
                match apply_result {
                    Ok(()) => {
                        // Ensure the selected theme is active in the current
                        // session.  The preview callback covers arrow-key
                        // navigation, but if the user presses Enter without
                        // navigating, the runtime theme must still be applied.
                        if let Some(theme) = crate::render::highlight::resolve_theme_by_name(&name)
                        {
                            crate::render::highlight::set_syntax_theme(theme);
                        }
                        self.sync_tui_theme_selection(name);
                    }
                    Err(err) => {
                        self.restore_runtime_theme_from_config();
                        tracing::error!(error = %err, "failed to persist theme selection");
                        self.chat_widget
                            .add_error_message(format!("Failed to save theme: {err}"));
                    }
                }
            }
            AppEvent::ToggleToolList => {
                if self
                    .tile_manager
                    .find_pane(super::PaneKind::ToolList)
                    .is_some()
                {
                    self.tile_manager.close_kind(super::PaneKind::ToolList);
                } else {
                    self.open_tool_list();
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::AllToolsReceived(ev) => {
                self.on_all_tools_received(tui, ev);
            }
            AppEvent::OpenMcpServerActions { server } => {
                self.chat_widget.open_mcp_server_actions(&server);
            }
            AppEvent::McpAdmin(request) => {
                self.run_mcp_admin(request);
            }
            AppEvent::ReloadProjectMcpForProcess(process_id) => {
                if let Err(err) = self.server.reload_project_mcp_for_process(process_id).await {
                    tracing::warn!(
                        error = %err,
                        %process_id,
                        "failed to reload project MCP layer for process"
                    );
                }
                tui.frame_requester().schedule_frame();
            }
        }
        Ok(AppRunControl::Continue)
    }

    pub(super) fn handle_exit_mode(&mut self, mode: ExitMode) -> AppRunControl {
        match mode {
            ExitMode::ShutdownFirst => {
                // Mark the thread we are explicitly shutting down for exit so
                // its shutdown completion does not trigger agent failover.
                self.pending_shutdown_exit_process_id =
                    self.active_process_id.or(self.chat_widget.process_id());
                if self.chat_widget.submit_op(Op::Shutdown) {
                    AppRunControl::Continue
                } else {
                    self.pending_shutdown_exit_process_id = None;
                    AppRunControl::Exit(ExitReason::UserRequested)
                }
            }
            ExitMode::Immediate => {
                self.pending_shutdown_exit_process_id = None;
                AppRunControl::ExitImmediately(ExitReason::UserRequested)
            }
        }
    }

    pub(super) fn handle_codex_event_now(&mut self, event: Event) {
        let needs_refresh = matches!(
            event.msg,
            EventMsg::SessionConfigured(_) | EventMsg::TurnStarted(_) | EventMsg::TokenCount(_)
        );
        // This guard is only for intentional thread-switch shutdowns.
        // App-exit shutdowns are tracked by `pending_shutdown_exit_process_id`
        // and resolved in `handle_active_process_event`.
        if self.suppress_shutdown_complete && matches!(event.msg, EventMsg::ShutdownComplete) {
            self.suppress_shutdown_complete = false;
            return;
        }
        self.handle_backtrack_event(&event.msg);
        self.chat_widget.handle_codex_event(event);

        if needs_refresh {
            self.refresh_status_line();
        }
    }

    pub(super) fn handle_codex_event_replay(&mut self, event: Event) {
        self.chat_widget.handle_codex_event_replay(event);
    }

    /// Handles an event emitted by the currently active thread.
    ///
    /// This function enforces shutdown intent routing: unexpected non-primary
    /// thread shutdowns fail over to the primary thread, while user-requested
    /// app exits consume only the tracked shutdown completion and then proceed.
    pub(super) async fn handle_active_process_event(
        &mut self,
        tui: &mut tui::Tui,
        event: Event,
    ) -> Result<()> {
        // Capture this before any potential thread switch: we only want to clear
        // the exit marker when the currently active thread acknowledges shutdown.
        let pending_shutdown_exit_completed = matches!(&event.msg, EventMsg::ShutdownComplete)
            && self.pending_shutdown_exit_process_id == self.active_process_id;

        // Processing order matters:
        //
        // 1. handle unexpected non-primary shutdown failover first;
        // 2. clear pending exit marker for matching shutdown;
        // 3. forward the event through normal handling.
        //
        // This preserves the mental model that user-requested exits do not trigger
        // failover, while true sub-agent deaths still do.
        if let Some((closed_process_id, primary_process_id)) =
            self.active_non_primary_shutdown_target(&event.msg)
        {
            self.mark_agent_picker_process_closed(closed_process_id);
            self.return_to_primary_after_agent_closed(tui, closed_process_id, primary_process_id)
                .await?;
            return Ok(());
        }

        if pending_shutdown_exit_completed {
            // Clear only after seeing the shutdown completion for the tracked
            // thread, so unrelated shutdowns cannot consume this marker.
            self.pending_shutdown_exit_process_id = None;
        }
        self.handle_codex_event_now(event);
        if self.backtrack_render_pending {
            tui.frame_requester().schedule_frame();
        }
        Ok(())
    }
}
