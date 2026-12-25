//! Approval, elicitation, and permissions request event handlers.

use chaos_ipc::approvals::ElicitationRequestEvent;
use chaos_ipc::protocol::ApplyPatchApprovalRequestEvent;
use chaos_ipc::protocol::ExecApprovalRequestEvent;
use chaos_ipc::request_permissions::RequestPermissionsEvent;
use chaos_ipc::request_user_input::RequestUserInputEvent;

use super::super::super::ChatWidget;
use super::super::super::interrupts::QueuedInterrupt;

impl ChatWidget {
    // ── Exec / patch approval events ──────────────────────────────────────────

    pub(crate) fn on_exec_approval_request(&mut self, _id: String, ev: ExecApprovalRequestEvent) {
        self.defer_or_handle(QueuedInterrupt::ExecApproval(ev));
    }

    pub(crate) fn on_apply_patch_approval_request(
        &mut self,
        _id: String,
        ev: ApplyPatchApprovalRequestEvent,
    ) {
        self.defer_or_handle(QueuedInterrupt::ApplyPatchApproval(ev));
    }

    pub(crate) fn on_elicitation_request(&mut self, ev: ElicitationRequestEvent) {
        self.defer_or_handle(QueuedInterrupt::Elicitation(ev));
    }

    pub(crate) fn on_request_user_input(&mut self, ev: RequestUserInputEvent) {
        self.defer_or_handle(QueuedInterrupt::RequestUserInput(ev));
    }

    pub(crate) fn on_request_permissions(&mut self, ev: RequestPermissionsEvent) {
        self.defer_or_handle(QueuedInterrupt::RequestPermissions(ev));
    }
}
