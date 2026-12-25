//! Exec, MCP and patch handlers shared by immediate and queued events.

use chaos_ipc::protocol::ExecCommandBeginEvent;
use chaos_ipc::protocol::ExecCommandEndEvent;
use chaos_ipc::protocol::ExecCommandSource;
use chaos_ipc::protocol::McpToolCallBeginEvent;
use chaos_ipc::protocol::McpToolCallEndEvent;

use crate::app_event::AppEvent;
use crate::exec_cell::CommandOutput;
use crate::exec_cell::ExecCall;
use crate::exec_cell::ExecCell;
use crate::history_cell;
use crate::history_cell::McpToolCallCell;

use super::super::ChatWidget;
use super::super::core::ExecWaitState;
use super::super::core::RunningCommand;

impl ChatWidget {
    pub fn handle_exec_end_now(&mut self, ev: ExecCommandEndEvent) {
        let running = self.running_commands.remove(&ev.call_id);
        if self.suppressed_exec_calls.remove(&ev.call_id) {
            return;
        }
        self.had_work_activity = true;
        let (command, parsed, source) = match running {
            Some(rc) => (rc.command, rc.parsed_cmd, rc.source),
            None => (ev.command, ev.parsed_cmd, ev.source),
        };
        let output = if matches!(source, ExecCommandSource::ExecInteraction) {
            CommandOutput {
                exit_code: ev.exit_code,
                ..CommandOutput::default()
            }
        } else {
            CommandOutput {
                exit_code: ev.exit_code,
                formatted_output: ev.formatted_output,
                aggregated_output: ev.aggregated_output,
            }
        };

        let mut active = self
            .active_cell
            .as_mut()
            .and_then(|c| c.as_any_mut().downcast_mut::<ExecCell>());
        if let Some(cell) = active.as_deref_mut()
            && let Some(call) = cell.call_mut(&ev.call_id)
        {
            call.complete(output, ev.duration);
            if cell.should_flush() {
                self.flush_active_cell();
            } else {
                self.bump_active_cell_revision();
                self.request_redraw();
            }
            return;
        }

        let cell = ExecCell::new(
            ExecCall {
                call_id: ev.call_id,
                command,
                parsed,
                output: Some(output),
                source,
                start_time: None,
                duration: Some(ev.duration),
                interaction_input: ev.interaction_input,
            },
            self.config.animations,
        );
        if active.is_some_and(|other| other.is_active()) {
            // An orphan completion must not flush an unrelated running command.
            self.needs_final_message_separator = true;
            self.app_event_tx
                .send(AppEvent::InsertHistoryCell(Box::new(cell)));
            self.request_redraw();
            return;
        }
        self.flush_active_cell();
        if cell.should_flush() {
            self.add_to_history(cell);
        } else {
            self.active_cell = Some(Box::new(cell));
            self.bump_active_cell_revision();
            self.request_redraw();
        }
    }

    pub fn handle_patch_apply_end_now(&mut self, event: chaos_ipc::protocol::PatchApplyEndEvent) {
        if !event.success {
            self.add_to_history(history_cell::new_patch_apply_failure(event.stderr));
        }
        self.had_work_activity = true;
    }

    pub fn handle_exec_begin_now(&mut self, ev: ExecCommandBeginEvent) {
        self.bottom_pane.ensure_status_indicator();
        self.running_commands.insert(
            ev.call_id.clone(),
            RunningCommand {
                command: ev.command.clone(),
                parsed_cmd: ev.parsed_cmd.clone(),
                source: ev.source,
            },
        );
        if matches!(ev.source, ExecCommandSource::ExecInteraction)
            && ev.interaction_input.as_deref().is_none_or(str::is_empty)
        {
            let command_display = ev.command.join(" ");
            if self
                .last_exec_wait
                .as_ref()
                .is_some_and(|wait| wait.is_duplicate(&command_display))
            {
                self.suppressed_exec_calls.insert(ev.call_id);
                return;
            }
            self.last_exec_wait = Some(ExecWaitState::new(command_display));
        } else {
            self.last_exec_wait = None;
        }
        let call = ExecCall::active(
            ev.call_id,
            ev.command,
            ev.parsed_cmd,
            ev.source,
            ev.interaction_input,
        );
        if let Some(cell) = self
            .active_cell
            .as_mut()
            .and_then(|c| c.as_any_mut().downcast_mut::<ExecCell>())
            && cell.can_group(&call)
        {
            cell.calls.push(call);
        } else {
            self.flush_active_cell();
            self.active_cell = Some(Box::new(ExecCell::new(call, self.config.animations)));
        }
        self.bump_active_cell_revision();
        self.request_redraw();
    }

    pub fn handle_mcp_begin_now(&mut self, ev: McpToolCallBeginEvent) {
        self.flush_answer_stream_with_separator();
        self.flush_active_cell();
        self.active_cell = Some(Box::new(history_cell::new_active_mcp_tool_call(
            ev.call_id,
            ev.invocation,
            self.config.animations,
        )));
        self.bump_active_cell_revision();
        self.request_redraw();
    }

    pub fn handle_mcp_end_now(&mut self, ev: McpToolCallEndEvent) {
        self.flush_answer_stream_with_separator();
        let McpToolCallEndEvent {
            call_id,
            invocation,
            duration,
            result,
        } = ev;
        let extra_cell = match self
            .active_cell
            .as_mut()
            .and_then(|cell| cell.as_any_mut().downcast_mut::<McpToolCallCell>())
        {
            Some(cell) if cell.call_id() == call_id => cell.complete(duration, result),
            _ => {
                self.flush_active_cell();
                let mut cell = history_cell::new_active_mcp_tool_call(
                    call_id,
                    invocation,
                    self.config.animations,
                );
                let extra_cell = cell.complete(duration, result);
                self.active_cell = Some(Box::new(cell));
                extra_cell
            }
        };
        self.flush_active_cell();
        if let Some(extra) = extra_cell {
            self.add_boxed_history(extra);
        }
        self.had_work_activity = true;
    }
}
