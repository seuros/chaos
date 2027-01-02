use super::*;
use crate::history_cell::PlainHistoryCell;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Transcript(_) => "Transcript(..)",
            Self::Static(_) => "Static(..)",
            Self::Accounts(_) => "Accounts(..)",
            Self::Settings(_) => "Settings(..)",
        })
    }
}

fn wheel(kind: MouseEventKind) -> TuiEvent {
    wheel_at(kind, 10, 10)
}

fn wheel_at(kind: MouseEventKind, column: u16, row: u16) -> TuiEvent {
    TuiEvent::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

async fn send(app: &mut App, tui: &mut crate::tui::Tui, event: TuiEvent) {
    app.handle_tui_event(tui, event).await.unwrap();
}

async fn scroll_up_inside(app: &mut App, tui: &mut crate::tui::Tui, rect: Rect) {
    send(
        app,
        tui,
        wheel_at(MouseEventKind::ScrollUp, rect.x + 1, rect.y + 1),
    )
    .await;
}

fn receive_no_tools(app: &mut App, tui: &mut crate::tui::Tui) {
    app.on_all_tools_received(
        tui,
        chaos_ipc::protocol::AllToolsResponseEvent { tools: Vec::new() },
    );
}

fn first_thread_row(app: &mut App) -> String {
    assert!(
        app.overlay.is_none(),
        "scrolling must stay in the chat pane"
    );
    // Match the chat pane, including its pinned composer.
    let area = Rect::new(0, 1, 100, 29);
    let mut buffer = Buffer::empty(area);
    app.render_scrolled_chat(area, &mut buffer);
    (0..area.width)
        .map(|x| buffer[(x, area.y)].symbol())
        .collect::<String>()
        .trim()
        .to_string()
}

#[tokio::test]
#[serial_test::serial]
async fn mouse_scroll_routes_into_thread_and_reaches_both_ends() {
    let (mut app, _events, mut ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui();
    tui.terminal.set_viewport_area(Rect::new(0, 26, 100, 4));
    app.transcript_cells = numbered_rows("thread", 60);

    let palette = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT);
    let f2 = KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE);
    app.chat_widget
        .set_composer_text("draft".into(), Vec::new(), Vec::new());
    let draft = app.chat_widget.composer_text_with_pending();
    for (open, finish) in [
        (f2, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        (
            palette,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ),
        (palette, palette),
        (f2, f2),
    ] {
        app.handle_key_event(&mut tui, open).await;
        app.handle_key_event(
            &mut tui,
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..open
            },
        )
        .await;
        assert!(app.tile_manager.runtime.is_palette_open());
        for event in [
            wheel(MouseEventKind::ScrollUp),
            TuiEvent::Paste("private clipboard".into()),
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
        ] {
            send(&mut app, &mut tui, event).await;
        }
        assert!(app.overlay.is_none());
        app.handle_key_event(&mut tui, finish).await;
        assert!(!app.tile_manager.runtime.is_palette_open());
        assert!(app.tile_manager.is_single_pane());
        assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    }
    while ops.try_recv().is_ok() {}
    let mut tools = None;
    for open in [palette, f2] {
        app.handle_key_event(&mut tui, open).await;
        app.handle_key_event(
            &mut tui,
            KeyEvent::new_with_kind(
                KeyCode::Char('T'),
                KeyModifiers::SHIFT,
                KeyEventKind::Repeat,
            ),
        )
        .await;
        app.handle_key_event(&mut tui, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await;
        let id = app.tile_manager.find_pane(PaneKind::ToolList).unwrap();
        assert_eq!(app.tile_manager.focused(), Some(id));
        if let Some(previous) = tools {
            assert_eq!(id, previous);
            assert!(ops.try_recv().is_err(), "focusing must not reload tools");
        } else {
            assert_matches!(ops.try_recv().unwrap(), Op::ListAllTools);
            tools = Some(id);
        }
        receive_no_tools(&mut app, &mut tui);
        assert_eq!(app.tile_manager.find_pane(PaneKind::ToolList), Some(id));
    }
    app.refresh_tool_list(true);
    assert_matches!(ops.try_recv().unwrap(), Op::ListAllTools);
    assert_eq!(app.tile_manager.find_pane(PaneKind::ToolList), tools);
    app.refresh_tool_list(false);
    assert!(ops.try_recv().is_err(), "closed agents cannot reload tools");
    app.handle_key_event(&mut tui, palette).await;
    app.handle_key_event(&mut tui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await;
    app.handle_key_event(
        &mut tui,
        KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Repeat),
    )
    .await;
    assert_eq!(app.tile_manager.find_pane(PaneKind::ToolList), tools);
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    app.handle_event(&mut tui, AppEvent::ToggleToolList)
        .await
        .unwrap();
    receive_no_tools(&mut app, &mut tui);
    assert!(
        app.tile_manager.is_single_pane(),
        "late replies must not reopen tools"
    );
    app.handle_key_event(&mut tui, palette).await;
    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollUp)).await;
    assert!(app.overlay.is_none());
    app.open_transcript_overlay(&mut tui, None);
    assert!(!app.tile_manager.runtime.is_palette_open());
    app.close_transcript_overlay(&mut tui);
    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollUp)).await;
    let visible_rows = 29 - app.chat_widget.bottom_pane_renderable().desired_height(100);
    let bottom = 60 - visible_rows;
    assert_eq!(first_thread_row(&mut app), format!("thread {}", bottom - 3));
    assert!(app.tile_manager.chat_scrollback.is_scrolled());
    assert!(!tui.is_alt_screen_active());

    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollDown)).await;
    assert!(!app.tile_manager.chat_scrollback.is_scrolled());
    assert_eq!(first_thread_row(&mut app), format!("thread {bottom}"));
    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollDown)).await;
    assert_eq!(first_thread_row(&mut app), format!("thread {bottom}"));

    for _ in 0..20 {
        send(&mut app, &mut tui, wheel(MouseEventKind::ScrollUp)).await;
    }
    assert_eq!(first_thread_row(&mut app), "thread 0");

    send(
        &mut app,
        &mut tui,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
    )
    .await;
    assert!(app.overlay.is_none());
    assert!(app.tile_manager.chat_scrollback.is_scrolled());
    // Typing is paste-burst buffered; a cursor move flushes it without a
    // wall-clock sleep or leaving scrollback.
    app.handle_key_event(&mut tui, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE))
        .await;
    assert_eq!(app.chat_widget.composer_text_with_pending(), "draftq");
    app.handle_key_event(&mut tui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await;
    assert!(!app.tile_manager.chat_scrollback.is_scrolled());
    assert!(!app.backtrack.primed());
    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollUp)).await;
    assert_eq!(first_thread_row(&mut app), format!("thread {}", bottom - 3));
    // The explicit viewer remains available and closing it restores the reading position.
    app.handle_key_event(
        &mut tui,
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
    )
    .await;
    assert_matches!(app.overlay, Some(Overlay::Transcript(_)));
    app.close_transcript_overlay(&mut tui);
    assert_eq!(first_thread_row(&mut app), format!("thread {}", bottom - 3));
}

#[tokio::test]
#[serial_test::serial]
async fn mouse_scroll_does_not_open_an_empty_thread_or_scroll_past_live_end() {
    let mut app = make_test_app().await;
    let mut tui = make_test_tui();
    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollUp)).await;
    assert!(app.overlay.is_none());
    assert!(!app.tile_manager.chat_scrollback.is_scrolled());

    app.transcript_cells = vec![Arc::new(PlainHistoryCell::new(vec!["reply".into()]))];
    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollDown)).await;
    assert!(app.overlay.is_none());
    assert!(!app.tile_manager.chat_scrollback.is_scrolled());

    // The same events in the Inspector belong to its plugin, not the transcript
    // or composer. Reuse this routing fixture rather than a separate UI suite.
    let area = Rect::new(0, 0, 140, 40);
    app.tile_manager.toggle_inspector(area.width);
    app.tile_manager.render(area, &mut Buffer::empty(area));
    let inspector = app.tile_manager.find_pane(PaneKind::Inspector).unwrap();
    app.tile_manager.runtime.focus_pane(inspector).unwrap();
    let draft = app.chat_widget.composer_text_with_pending();
    for code in [
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::Char('x'),
    ] {
        send(
            &mut app,
            &mut tui,
            TuiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)),
        )
        .await;
        assert!(app.overlay.is_none());
    }
    send(
        &mut app,
        &mut tui,
        TuiEvent::Paste("private clipboard".into()),
    )
    .await;
    let rect = app.tile_manager.pane_rect(inspector).unwrap();
    scroll_up_inside(&mut app, &mut tui, rect).await;
    assert!(app.overlay.is_none());
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);

    // Escape and overlays cancel capture without closing/moving the Inspector
    // or leaking the subsequent release into a layout gesture.
    for overlay in [false, true] {
        let mut pointer = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + rect.width / 2,
            row: rect.y + rect.height / 2,
            modifiers: KeyModifiers::ALT,
        };
        send(&mut app, &mut tui, TuiEvent::Mouse(pointer)).await;
        if overlay {
            app.open_transcript_overlay(&mut tui, None);
        } else {
            send(
                &mut app,
                &mut tui,
                TuiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            )
            .await;
        }
        assert_eq!(app.tile_manager.focused(), Some(inspector));
        pointer.kind = MouseEventKind::Up(MouseButton::Left);
        pointer.column = 10;
        pointer.modifiers = KeyModifiers::NONE;
        send(&mut app, &mut tui, TuiEvent::Mouse(pointer)).await;
        if overlay {
            app.close_transcript_overlay(&mut tui);
            send(&mut app, &mut tui, TuiEvent::Mouse(pointer)).await;
        }
        app.tile_manager.render(area, &mut Buffer::empty(area));
        assert_eq!(app.tile_manager.pane_rect(inspector), Some(rect));
        assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    }

    // Moving dispatch before global keys must still honor plugin close requests.
    app.tile_manager
        .open_or_focus(PaneKind::ToolList, ratatui::layout::Direction::Horizontal);
    app.handle_key_event(
        &mut tui,
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
    )
    .await;
    assert!(app.tile_manager.find_pane(PaneKind::ToolList).is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn scrollback_preserves_composer_and_position_during_output_then_restores_inline() {
    let mut app = make_test_app().await;
    let mut tui = make_test_tui();
    app.transcript_cells = numbered_rows("thread", 60);
    app.chat_widget
        .set_composer_text("keep this draft".into(), Vec::new(), Vec::new());
    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollUp)).await;
    let before = first_thread_row(&mut app);
    app.handle_event(
        &mut tui,
        AppEvent::InsertHistoryCell(Box::new(PlainHistoryCell::new(vec!["new output".into()]))),
    )
    .await
    .unwrap();
    assert_eq!(first_thread_row(&mut app), before);
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft"
    );
    let area = Rect::new(0, 1, 100, 29);
    let mut buffer = Buffer::empty(area);
    assert!(app.render_scrolled_chat(area, &mut buffer).is_some());
    let text: String = crate::tests::buffer_symbols(&buffer);
    assert!(text.contains("keep this draft"));
    assert!(text.contains("End / Esc to follow live"));
    assert!(!text.contains("/ Transcript"));

    app.handle_key_event(&mut tui, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
        .await;
    assert!(app.tile_manager.chat_scrollback.is_scrolled());

    // Even without a Tui draw between wheel and End, skipped native inserts
    // require a rebuild. Otherwise quick wheel gestures can lose new output.
    app.handle_key_event(&mut tui, KeyEvent::new(KeyCode::End, KeyModifiers::NONE))
        .await;
    assert!(!app.tile_manager.chat_scrollback.is_scrolled());
    assert!(app.tile_manager.needs_inline_history_restore());
    app.tile_manager.mark_inline_history_restored();
    assert!(!app.tile_manager.uses_full_viewport());

    send(&mut app, &mut tui, wheel(MouseEventKind::ScrollUp)).await;
    app.reset_app_ui_state_after_clear(&mut tui);
    assert!(!app.tile_manager.chat_scrollback.is_scrolled());
    assert!(app.transcript_cells.is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn scrollback_page_keys_keep_the_explicit_viewer_separate() {
    super::page_up_scrolls_main_view().await;
    super::page_up_keeps_log_panel_priority_when_visible().await;
}

#[tokio::test]
#[serial_test::serial]
async fn scrollback_stays_inside_chat_when_tiled() {
    let mut app = make_test_app().await;
    let mut tui = make_test_tui();
    let area = Rect::new(0, 1, 140, 39);
    app.transcript_cells = numbered_rows("thread", 100);
    app.tile_manager.toggle_inspector(area.width);
    let mut buffer = Buffer::empty(area);
    app.tile_manager.render(area, &mut buffer);
    let chat = app.tile_manager.pane_rect(PaneId::ROOT).unwrap();
    let inspector = app.tile_manager.find_pane(PaneKind::Inspector).unwrap();
    let inspector_rect = app.tile_manager.pane_rect(inspector).unwrap();
    scroll_up_inside(&mut app, &mut tui, chat).await;
    assert!(app.overlay.is_none());
    assert!(app.tile_manager.chat_scrollback.is_scrolled());
    let before = buffer.clone();
    app.render_scrolled_chat(chat, &mut buffer);
    for y in inspector_rect.y..inspector_rect.bottom() {
        for x in inspector_rect.x..inspector_rect.right() {
            assert_eq!(buffer[(x, y)], before[(x, y)]);
        }
    }
    assert_eq!(
        app.tile_manager.find_pane(PaneKind::Inspector),
        Some(inspector)
    );
}
