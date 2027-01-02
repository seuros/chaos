//! Turn-scoped state and active turn metadata scaffolding.

use indexmap::IndexMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use chaos_ipc::dynamic_tools::DynamicToolResponse;
use chaos_ipc::models::ResponseInputItem;
use chaos_ipc::request_permissions::RequestPermissionsResponse;
use chaos_ipc::request_user_input::RequestUserInputResponse;
use chaos_mcp_runtime::ElicitationResponse;
use chaos_mcp_runtime::McpRequestId as RequestId;
use tokio::sync::oneshot;

use crate::chaos::TurnContext;
use crate::protocol::ReviewDecision;
use crate::protocol::TokenUsage;
use crate::sandboxing::merge_permission_profiles;
use crate::tasks::SessionTask;
use chaos_ipc::models::PermissionProfile;

/// Metadata about the currently running turn.
pub(crate) struct ActiveTurn {
    pub(crate) tasks: IndexMap<String, RunningTask>,
    pub(crate) turn_state: Arc<Mutex<TurnState>>,
    pub(crate) recovery: Option<oneshot::Sender<crate::TurnSubmission>>,
    pub(crate) waiting: Option<WaitingTurn>,
}

/// An owner turn held back until the running operation ends.
pub(crate) struct WaitingTurn {
    pub(crate) context: Arc<TurnContext>,
    pub(crate) input: Vec<chaos_ipc::user_input::UserInput>,
}

impl Default for ActiveTurn {
    fn default() -> Self {
        Self {
            tasks: IndexMap::new(),
            turn_state: Arc::new(Mutex::new(TurnState::default())),
            recovery: None,
            waiting: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskKind {
    Regular,
    Review,
    Compact,
    Workflow,
}

pub(crate) struct RunningTask {
    pub(crate) done: Arc<Notify>,
    pub(crate) kind: TaskKind,
    pub(crate) task: Arc<dyn SessionTask>,
    pub(crate) cancellation_token: CancellationToken,
    pub(crate) handle: AbortOnDropHandle<()>,
    pub(crate) turn_context: Arc<TurnContext>,
    pub(crate) unrecorded_input: Arc<Mutex<Vec<chaos_ipc::user_input::UserInput>>>,
    // Timer recorded when the task drops to capture the full turn duration.
    pub(crate) _timer: Option<chaos_snitch::Timer>,
}

impl RunningTask {
    pub(crate) fn is_live(&self) -> bool {
        !self.handle.is_finished() && !self.cancellation_token.is_cancelled()
    }
}

impl ActiveTurn {
    pub(crate) fn add_task(&mut self, task: RunningTask) {
        let sub_id = task.turn_context.sub_id.clone();
        self.tasks.insert(sub_id, task);
    }

    pub(crate) fn remove_completed_task(&mut self, sub_id: &str) -> bool {
        if let Some(task) = self.tasks.swap_remove(sub_id) {
            // Completion ends the turn's authority lifetime too. Attached
            // executions must be revoked before its permissions are removed,
            // not only when the turn is explicitly interrupted.
            task.cancellation_token.cancel();
            task.handle.detach();
        }
        self.tasks.is_empty()
    }

    pub(crate) fn drain_tasks(&mut self) -> Vec<RunningTask> {
        self.tasks.drain(..).map(|(_, task)| task).collect()
    }
}

/// Tracks whether pending mailbox input should be delivered to the
/// current turn or held for the next one.
///
/// The state machine has two states:
///
/// - `CurrentTurn` (default) — mailbox items are deliverable now.
/// - `NextTurn` — the model emitted a final answer; hold items for
///   the next turn.
///
/// Transitions:
/// - `record_answer_emitted()` → `NextTurn` (guarded: only if the
///   mailbox is empty; if input already arrived, stay `CurrentTurn`)
/// - `record_tool_call_emitted()` → `CurrentTurn` (tool calls
///   reopen the turn)
/// - `record_steered_input()` → `CurrentTurn` (new user input
///   always reopens delivery; called atomically from
///   `push_pending_input`)
mod mailbox;

/// Distinguishes the kind of approval so `call_id` cannot collide across
/// different approval flows (exec vs patch). Each kind has its own namespace
/// in the pending-approvals map.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) enum ApprovalKind {
    Exec,
    Patch,
}

/// Result of attempting to insert a pending responder. Rejects duplicates
/// by construction so racing callers cannot silently clobber a prior
/// oneshot — the unused sender is handed back to the caller to synthesize
/// an immediate abort response.
#[must_use]
#[derive(Debug)]
pub(crate) enum PendingInsert<T> {
    Inserted,
    Duplicate(oneshot::Sender<T>),
}

/// Mutable state for a single turn.
#[derive(Default)]
pub(crate) struct TurnState {
    pending_approvals: HashMap<(ApprovalKind, String), oneshot::Sender<ReviewDecision>>,
    pending_request_permissions: HashMap<String, oneshot::Sender<RequestPermissionsResponse>>,
    pending_user_input: HashMap<String, (String, oneshot::Sender<RequestUserInputResponse>)>,
    pending_elicitations: HashMap<(String, RequestId), oneshot::Sender<ElicitationResponse>>,
    pending_dynamic_tools: HashMap<String, oneshot::Sender<DynamicToolResponse>>,
    pending_input: VecDeque<ResponseInputItem>,
    steering_closed: bool,
    mailbox_delivery_phase: mailbox::Mailbox,
    granted_permissions: Option<PermissionProfile>,
    pub(crate) tool_calls: u64,
    pub(crate) token_usage_at_turn_start: TokenUsage,
}

impl TurnState {
    /// Inserts a pending approval responder keyed by (`kind`, `key`).
    /// Rejects duplicates rather than overwriting — the silent-overwrite
    /// warning used to mask a real race. Callers on `Duplicate` must treat
    /// it as an immediate abort.
    pub(crate) fn insert_pending_approval(
        &mut self,
        kind: ApprovalKind,
        key: String,
        tx: oneshot::Sender<ReviewDecision>,
    ) -> PendingInsert<ReviewDecision> {
        use std::collections::hash_map::Entry;
        match self.pending_approvals.entry((kind, key)) {
            Entry::Occupied(_) => PendingInsert::Duplicate(tx),
            Entry::Vacant(slot) => {
                slot.insert(tx);
                PendingInsert::Inserted
            }
        }
    }

    pub(crate) fn remove_pending_approval(
        &mut self,
        kind: ApprovalKind,
        key: &str,
    ) -> Option<oneshot::Sender<ReviewDecision>> {
        self.pending_approvals.remove(&(kind, key.to_string()))
    }

    pub(crate) fn clear_pending(&mut self) {
        self.pending_approvals.clear();
        self.pending_request_permissions.clear();
        self.pending_user_input.clear();
        self.pending_elicitations.clear();
        self.pending_dynamic_tools.clear();
        self.pending_input.clear();
    }

    pub(crate) fn insert_pending_request_permissions(
        &mut self,
        key: String,
        tx: oneshot::Sender<RequestPermissionsResponse>,
    ) -> PendingInsert<RequestPermissionsResponse> {
        use std::collections::hash_map::Entry;
        match self.pending_request_permissions.entry(key) {
            Entry::Occupied(_) => PendingInsert::Duplicate(tx),
            Entry::Vacant(slot) => {
                slot.insert(tx);
                PendingInsert::Inserted
            }
        }
    }

    pub(crate) fn remove_pending_request_permissions(
        &mut self,
        key: &str,
    ) -> Option<oneshot::Sender<RequestPermissionsResponse>> {
        self.pending_request_permissions.remove(key)
    }

    pub(crate) fn insert_pending_user_input(
        &mut self,
        key: String,
        call_id: String,
        tx: oneshot::Sender<RequestUserInputResponse>,
    ) -> PendingInsert<RequestUserInputResponse> {
        use std::collections::hash_map::Entry;
        self.remove_closed_user_input(&key);
        match self.pending_user_input.entry(key) {
            Entry::Occupied(_) => PendingInsert::Duplicate(tx),
            Entry::Vacant(slot) => {
                slot.insert((call_id, tx));
                PendingInsert::Inserted
            }
        }
    }

    /// A dropped receiver must not block a later interaction in the same turn.
    /// Never remove a live replacement registered while cleanup was queued.
    pub(crate) fn remove_closed_user_input(&mut self, key: &str) {
        if self
            .pending_user_input
            .get(key)
            .is_some_and(|(_, sender)| sender.is_closed())
        {
            self.pending_user_input.remove(key);
        }
    }

    pub(crate) fn remove_pending_user_input(
        &mut self,
        key: &str,
    ) -> Option<oneshot::Sender<RequestUserInputResponse>> {
        self.pending_user_input
            .remove(key)
            .map(|(_, sender)| sender)
    }

    /// A late reply must not consume the next question's mailbox in the same turn.
    pub(crate) fn take_user_input_call(
        &mut self,
        turn: &str,
        call: &str,
    ) -> Option<oneshot::Sender<RequestUserInputResponse>> {
        let (pending, _) = self.pending_user_input.get(turn)?;
        if pending != call {
            return None;
        }
        self.remove_pending_user_input(turn)
    }

    pub(crate) fn insert_pending_elicitation(
        &mut self,
        server_name: String,
        request_id: RequestId,
        tx: oneshot::Sender<ElicitationResponse>,
    ) -> Option<oneshot::Sender<ElicitationResponse>> {
        self.pending_elicitations
            .insert((server_name, request_id), tx)
    }

    pub(crate) fn remove_pending_elicitation(
        &mut self,
        server_name: &str,
        request_id: &RequestId,
    ) -> Option<oneshot::Sender<ElicitationResponse>> {
        self.pending_elicitations
            .remove(&(server_name.to_string(), request_id.clone()))
    }

    pub(crate) fn insert_pending_dynamic_tool(
        &mut self,
        key: String,
        tx: oneshot::Sender<DynamicToolResponse>,
    ) -> Option<oneshot::Sender<DynamicToolResponse>> {
        self.pending_dynamic_tools.insert(key, tx)
    }

    pub(crate) fn remove_pending_dynamic_tool(
        &mut self,
        key: &str,
    ) -> Option<oneshot::Sender<DynamicToolResponse>> {
        self.pending_dynamic_tools.remove(key)
    }

    // ── Mailbox delivery phase ────────────────────────────────────

    /// Returns `true` when mailbox items should be delivered to the
    /// current turn.
    pub(crate) fn accepts_mailbox_delivery(&self) -> bool {
        self.mailbox_delivery_phase.accepts_delivery()
    }

    /// Called when the model completes a final answer item. Defers
    /// mailbox delivery to the next turn, but only when the mailbox
    /// is empty — if the user has already steered input the turn
    /// must stay open.
    pub(crate) fn record_answer_emitted(&mut self) {
        self.mailbox_delivery_phase
            .answer(self.pending_input.is_empty());
        // If pending_input is non-empty, the user steered input
        // before the answer boundary; keep CurrentTurn so it is
        // consumed on the next follow-up iteration.
    }

    /// Called when a tool call is emitted. Reopens mailbox delivery
    /// for the current turn.
    pub(crate) fn record_tool_call_emitted(&mut self) {
        self.mailbox_delivery_phase.reopen();
    }

    /// Called atomically from `push_pending_input`. Any steered
    /// input reopens delivery for the current turn, preventing a
    /// stale `NextTurn` phase from hiding the new input.
    fn record_steered_input(&mut self) {
        self.mailbox_delivery_phase.reopen();
    }

    // ── Pending input ─────────────────────────────────────────────

    /// Push an item into the mailbox and atomically reopen mailbox
    /// delivery for the current turn.
    pub(crate) fn push_pending_input(&mut self, input: ResponseInputItem) {
        self.pending_input.push_back(input);
        self.record_steered_input();
    }

    pub(crate) fn has_pending_input(&self) -> bool {
        !self.pending_input.is_empty()
    }

    /// Pop the next pending item in FIFO order, leaving remaining items queued
    /// until each has been recorded.
    pub(crate) fn pop_pending_input(&mut self) -> Option<ResponseInputItem> {
        self.pending_input.pop_front()
    }

    /// Drain and return all pending items regardless of phase. Used
    /// at the start of the next turn after `needs_follow_up` is set.
    pub(crate) fn take_pending_input(&mut self) -> Vec<ResponseInputItem> {
        std::mem::take(&mut self.pending_input).into()
    }

    /// `true` if there are pending items AND the phase allows
    /// delivery to the current turn.
    pub(crate) fn has_deliverable_input(&self) -> bool {
        self.accepts_mailbox_delivery() && !self.pending_input.is_empty()
    }

    /// Whether this turn has closed steering and will not consume any more
    /// pending input.
    pub(crate) fn is_steering_closed(&self) -> bool {
        self.steering_closed
    }

    /// Atomically close steering if no pending input is waiting to be consumed.
    /// Returns `true` when steering is now closed and the turn may finish, or
    /// `false` if pending input arrived and must be answered first.
    pub(crate) fn try_close_steering(&mut self) -> bool {
        if !self.pending_input.is_empty() {
            return false;
        }
        self.steering_closed = true;
        true
    }

    /// Unconditionally close steering once a task has exited and will never
    /// read pending input again.
    pub(crate) fn close_steering(&mut self) {
        self.steering_closed = true;
    }

    pub(crate) fn record_granted_permissions(&mut self, permissions: PermissionProfile) {
        self.granted_permissions =
            merge_permission_profiles(self.granted_permissions.as_ref(), Some(&permissions));
    }

    pub(crate) fn granted_permissions(&self) -> Option<PermissionProfile> {
        self.granted_permissions.clone()
    }
}

impl ActiveTurn {
    /// Clear any pending approvals and input buffered for the current turn.
    pub(crate) async fn clear_pending(&self) {
        let mut ts = self.turn_state.lock().await;
        ts.clear_pending();
    }
}

#[cfg(test)]
mod tests;
