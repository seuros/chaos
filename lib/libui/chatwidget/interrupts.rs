use chaos_ipc::approvals::ElicitationRequestEvent;
use chaos_ipc::protocol::ApplyPatchApprovalRequestEvent;
use chaos_ipc::protocol::ExecApprovalRequestEvent;
use chaos_ipc::protocol::ExecCommandBeginEvent;
use chaos_ipc::protocol::ExecCommandEndEvent;
use chaos_ipc::protocol::McpToolCallBeginEvent;
use chaos_ipc::protocol::McpToolCallEndEvent;
use chaos_ipc::protocol::PatchApplyEndEvent;
use chaos_ipc::request_permissions::RequestPermissionsEvent;
use chaos_ipc::request_user_input::RequestUserInputEvent;

use super::ChatWidget;

#[derive(Debug)]
pub enum QueuedInterrupt {
    ExecApproval(ExecApprovalRequestEvent),
    ApplyPatchApproval(ApplyPatchApprovalRequestEvent),
    Elicitation(ElicitationRequestEvent),
    RequestPermissions(RequestPermissionsEvent),
    RequestUserInput(RequestUserInputEvent),
    ExecBegin(ExecCommandBeginEvent),
    ExecEnd(ExecCommandEndEvent),
    McpBegin(McpToolCallBeginEvent),
    McpEnd(McpToolCallEndEvent),
    PatchEnd(PatchApplyEndEvent),
}

impl QueuedInterrupt {
    pub(super) fn handle(self, chat: &mut ChatWidget) {
        match self {
            Self::ExecApproval(ev) => chat.handle_exec_approval_now(ev),
            Self::ApplyPatchApproval(ev) => chat.handle_apply_patch_approval_now(ev),
            Self::Elicitation(ev) => chat.handle_elicitation_request_now(ev),
            Self::RequestPermissions(ev) => chat.handle_request_permissions_now(ev),
            Self::RequestUserInput(ev) => chat.handle_request_user_input_now(ev),
            Self::ExecBegin(ev) => chat.handle_exec_begin_now(ev),
            Self::ExecEnd(ev) => chat.handle_exec_end_now(ev),
            Self::McpBegin(ev) => chat.handle_mcp_begin_now(ev),
            Self::McpEnd(ev) => chat.handle_mcp_end_now(ev),
            Self::PatchEnd(ev) => chat.handle_patch_apply_end_now(ev),
        }
    }
}

#[derive(Default)]
pub struct InterruptManager {
    queue: Vec<QueuedInterrupt>,
    // The queue is always drained as a batch, so attention can only turn on
    // between flushes. Avoid scanning the queue on every title refresh.
    requires_user_attention: bool,
}

impl InterruptManager {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn requires_user_attention(&self) -> bool {
        self.requires_user_attention
    }

    pub fn push(&mut self, event: QueuedInterrupt) {
        self.requires_user_attention |= matches!(
            event,
            QueuedInterrupt::ExecApproval(_)
                | QueuedInterrupt::ApplyPatchApproval(_)
                | QueuedInterrupt::Elicitation(_)
                | QueuedInterrupt::RequestPermissions(_)
                | QueuedInterrupt::RequestUserInput(_)
        );
        self.queue.push(event);
    }

    pub fn flush_all(&mut self, chat: &mut ChatWidget) {
        self.requires_user_attention = false;
        for event in self.queue.drain(..) {
            event.handle(chat);
        }
    }
}
