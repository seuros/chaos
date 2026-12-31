use std::collections::BTreeMap;

use chaos_ipc::background_tasks::{
    BackgroundTask, ProcessActivity, TaskJournalEvent, TaskSource, TaskState, WakePolicy,
};
use chaos_ipc::protocol::RolloutItem;
use serde_json::Value;
use tokio::sync::{Mutex, Notify, watch};

mod delivery;
mod lifecycle;
mod task;
use delivery::TaskDeliveryEvent;
use task::TaskRecord;

#[derive(Default)]
struct RegistryState {
    tasks: BTreeMap<String, TaskRecord>,
    policy: lifecycle::DynamicWakeAdmission<()>,
    journal: Vec<TaskJournalEvent>,
    active_turn: bool,
    blocked: Option<String>,
    result_reads: BTreeMap<String, Vec<String>>,
    continuation: Option<String>,
    output_schema: Option<Value>,
    recovery_context: Option<chaos_ipc::background_tasks::TaskRecoveryContext>,
}

impl RegistryState {
    fn policy(&self) -> WakePolicy {
        lifecycle::policy(&self.policy)
    }
}

pub(crate) struct TaskRegistry {
    state: Mutex<RegistryState>,
    pub(crate) changed: Notify,
    activity: watch::Sender<ProcessActivity>,
    pub(crate) observer_cancel: tokio_util::sync::CancellationToken,
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self {
            state: Mutex::new(RegistryState::default()),
            changed: Notify::new(),
            activity: watch::channel(ProcessActivity::default()).0,
            observer_cancel: tokio_util::sync::CancellationToken::new(),
        }
    }
}

impl TaskRegistry {
    pub(crate) fn submission_id(call_id: &str) -> String {
        format!("submission:{call_id}")
    }

    pub(crate) async fn begin_submission(&self, call_id: &str) {
        let now = jiff::Timestamp::now().to_string();
        self.register(BackgroundTask {
            id: Self::submission_id(call_id),
            source: None,
            state: TaskState::Submitting,
            status_message: None,
            created_at: now.clone(),
            updated_at: now,
            result: None,
            origin_call_id: Some(call_id.into()),
            ready: false,
            notify: true,
            delivered: false,
            origin_turn_id: None,
            execution_id: None,
        })
        .await;
    }
    fn publish(&self, state: &RegistryState) {
        self.activity.send_replace(ProcessActivity {
            active_turn: state.active_turn,
            outstanding_tasks: state
                .tasks
                .values()
                .filter(|t| !t.state().is_terminal())
                .count(),
            pending_completions: state.tasks.values().filter(|t| t.pending()).count(),
            wake_policy: state.policy(),
            blocked: state.blocked.clone().or_else(|| {
                state
                    .tasks
                    .values()
                    .any(|task| task.state() == TaskState::InputRequired)
                    .then(|| "background task requires input".into())
            }),
        });
        self.changed.notify_one();
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<ProcessActivity> {
        self.activity.subscribe()
    }

    pub(crate) async fn register(&self, mut task: BackgroundTask) {
        task.result = task.result.map(bound_result);
        let mut state = self.state.lock().await;
        let id = task.id.clone();
        let task = if let Some(previous) = state.tasks.get_mut(&id) {
            if !previous.replace(task) {
                return;
            }
            previous.snapshot()
        } else {
            let record = TaskRecord::restore(task);
            let task = record.snapshot();
            state.tasks.insert(id, record);
            task
        };
        state.journal.push(TaskJournalEvent::Upsert {
            task: Box::new(task),
        });
        self.publish(&state);
    }

    pub(crate) async fn get(&self, id: &str) -> Option<BackgroundTask> {
        self.state
            .lock()
            .await
            .tasks
            .get(id)
            .map(TaskRecord::snapshot)
    }

    /// Revoke a session-local wake, including a success already queued for admission.
    pub(crate) async fn cancel_machine_wake(&self, id: &str) {
        let mut state = self.state.lock().await;
        let Some(task) = state.tasks.get_mut(id) else {
            return;
        };
        if task.data().source != Some(TaskSource::MachineRecovery) {
            return;
        }
        if !task.transition(TaskState::Cancelled) {
            return;
        }
        task.data_mut().notify = false;
        task.delivery(TaskDeliveryEvent::Deliver);
        let task = task.snapshot();
        state.journal.push(TaskJournalEvent::Upsert {
            task: Box::new(task),
        });
        self.publish(&state);
    }

    /// Atomically coalesce wake retries without reopening delivered records.
    pub(crate) async fn register_wakes_if_absent(&self, tasks: Vec<BackgroundTask>) {
        let mut state = self.state.lock().await;
        let mut changed = false;
        for mut task in tasks {
            if state.tasks.contains_key(&task.id) {
                continue;
            }
            task.result = task.result.map(bound_result);
            state.journal.push(TaskJournalEvent::Upsert {
                task: Box::new(task.clone()),
            });
            state
                .tasks
                .insert(task.id.clone(), TaskRecord::restore(task));
            changed = true;
        }
        if changed {
            self.publish(&state);
        }
    }

    /// Register `task` unless a wake from the same source is still waiting for delivery, so a
    /// burst of updates costs one model turn. Once that wake is delivered the next one registers
    /// again, which `register_wakes_if_absent` (fixed ids, never reopened) cannot do.
    /// Returns whether the wake was registered.
    pub(crate) async fn register_wake_unless_pending(&self, task: BackgroundTask) -> bool {
        let mut state = self.state.lock().await;
        if state
            .tasks
            .values()
            .any(|other| other.data().source == task.source && !other.delivered())
        {
            return false;
        }
        state.journal.push(TaskJournalEvent::Upsert {
            task: Box::new(task.clone()),
        });
        state
            .tasks
            .insert(task.id.clone(), TaskRecord::restore(task));
        self.publish(&state);
        true
    }

    pub(crate) async fn list(&self) -> Vec<BackgroundTask> {
        self.state
            .lock()
            .await
            .tasks
            .values()
            .map(TaskRecord::snapshot)
            .collect()
    }

    pub(crate) async fn find_source(&self, source: &TaskSource) -> Option<BackgroundTask> {
        self.state
            .lock()
            .await
            .tasks
            .values()
            .filter(|task| task.data().source.as_ref() == Some(source))
            .max_by_key(|task| &task.data().created_at)
            .map(TaskRecord::snapshot)
    }

    pub(crate) async fn complete(
        &self,
        id: &str,
        task_state: TaskState,
        message: Option<String>,
        result: Option<Value>,
    ) -> Option<BackgroundTask> {
        let mut state = self.state.lock().await;
        let task = state.tasks.get_mut(id)?;
        if task.state().is_terminal() {
            return Some(task.snapshot());
        }
        if !task.transition(task_state) {
            return Some(task.snapshot());
        }
        task.data_mut().status_message = message;
        task.data_mut().updated_at = jiff::Timestamp::now().to_string();
        if result.is_some() {
            task.data_mut().result = result.map(bound_result);
        }
        let task = task.snapshot();
        state.journal.push(TaskJournalEvent::Upsert {
            task: Box::new(task.clone()),
        });
        self.publish(&state);
        Some(task)
    }

    pub(crate) async fn set_origin(&self, id: &str, call_id: &str) {
        let mut state = self.state.lock().await;
        if let Some(task) = state.tasks.get_mut(id) {
            task.data_mut().origin_call_id = Some(call_id.to_owned());
            task.delivery(TaskDeliveryEvent::BindOrigin);
            let task = task.snapshot();
            state.journal.push(TaskJournalEvent::Upsert {
                task: Box::new(task),
            });
            self.publish(&state);
        }
    }

    pub(crate) async fn correlate(
        &self,
        id: &str,
        origin_turn: Option<String>,
        execution: Option<String>,
    ) {
        let mut state = self.state.lock().await;
        if let Some(task) = state.tasks.get_mut(id) {
            if origin_turn.is_some() {
                task.data_mut().origin_turn_id = origin_turn;
            }
            if execution.is_some() {
                task.data_mut().execution_id = execution;
            }
            let task = task.snapshot();
            state.journal.push(TaskJournalEvent::Upsert {
                task: Box::new(task),
            });
            self.publish(&state);
        }
    }

    /// Called by the history owner, not by a tool handler.
    pub(crate) async fn response_recorded(&self, call_id: &str) {
        let mut state = self.state.lock().await;
        let mut updates = Vec::new();
        for task in state.tasks.values_mut() {
            if task.data().origin_call_id.as_deref() == Some(call_id) && !task.ready() {
                if task.state() == TaskState::Submitting {
                    // An error response does not establish whether a remote
                    // server accepted the submission. Never retry it implicitly.
                    task.transition(TaskState::SubmissionUnknown);
                    task.data_mut().notify = false;
                }
                task.delivery(TaskDeliveryEvent::CommitOrigin);
                updates.push(TaskJournalEvent::Upsert {
                    task: Box::new(task.snapshot()),
                });
            }
        }
        if let Some(ids) = state.result_reads.remove(call_id) {
            let mut delivered = Vec::new();
            for id in ids {
                if let Some(task) = state.tasks.get_mut(&id)
                    && !task.delivered()
                {
                    task.delivery(TaskDeliveryEvent::Deliver);
                    delivered.push(id);
                }
            }
            if !delivered.is_empty() {
                updates.push(TaskJournalEvent::Delivered {
                    task_ids: delivered,
                    turn_id: format!("tool-result:{call_id}"),
                });
            }
        }
        if !updates.is_empty() {
            state.journal.extend(updates);
            self.publish(&state);
        }
    }

    pub(crate) async fn result_read(&self, id: String, call_id: &str) {
        self.state
            .lock()
            .await
            .result_reads
            .entry(call_id.to_owned())
            .or_default()
            .push(id);
    }

    pub(crate) async fn pending(&self) -> Vec<BackgroundTask> {
        let state = self.state.lock().await;
        if state.policy() != WakePolicy::Enabled
            || state.blocked.is_some()
            || state
                .tasks
                .values()
                .any(|task| task.state() == TaskState::InputRequired)
        {
            return Vec::new();
        }
        state
            .tasks
            .values()
            .filter(|task| task.pending())
            .map(TaskRecord::snapshot)
            .collect()
    }

    pub(crate) async fn acknowledge(&self, ids: &[String], turn_id: &str) {
        let mut state = self.state.lock().await;
        let mut delivered = Vec::new();
        for id in ids {
            if let Some(task) = state.tasks.get_mut(id)
                && task.state().is_terminal()
                && !task.delivered()
            {
                task.delivery(TaskDeliveryEvent::Deliver);
                delivered.push(id.clone());
            }
        }
        if !delivered.is_empty() {
            state.journal.push(TaskJournalEvent::Delivered {
                task_ids: delivered,
                turn_id: turn_id.to_owned(),
            });
            self.publish(&state);
        }
    }

    pub(crate) async fn set_policy(&self, policy: WakePolicy) {
        if policy == WakePolicy::Closed {
            self.observer_cancel.cancel();
        }
        let mut state = self.state.lock().await;
        if state.policy() != policy && lifecycle::set_policy(&mut state.policy, policy) {
            state.journal.push(TaskJournalEvent::WakePolicy { policy });
            self.publish(&state);
        }
    }

    pub(crate) async fn set_active(&self, active: bool) {
        let mut state = self.state.lock().await;
        if state.active_turn != active {
            state.active_turn = active;
            self.publish(&state);
        }
    }

    pub(crate) async fn set_blocked(&self, reason: Option<String>) {
        let mut state = self.state.lock().await;
        if state.blocked != reason {
            state.blocked = reason;
            self.publish(&state);
        }
    }

    pub(crate) async fn take_journal(&self) -> Vec<RolloutItem> {
        std::mem::take(&mut self.state.lock().await.journal)
            .into_iter()
            .map(RolloutItem::BackgroundTask)
            .collect()
    }

    pub(crate) async fn continuation_started(&self, turn_id: &str) {
        let mut state = self.state.lock().await;
        state.continuation = Some(turn_id.into());
        state.journal.push(TaskJournalEvent::ContinuationStarted {
            turn_id: turn_id.into(),
        });
    }

    pub(crate) async fn continuation_finished(&self, turn_id: &str) {
        let mut state = self.state.lock().await;
        if state.continuation.as_deref() == Some(turn_id) {
            state.continuation = None;
            state.journal.push(TaskJournalEvent::ContinuationFinished {
                turn_id: turn_id.into(),
            });
        }
    }

    pub(crate) async fn output_schema(&self) -> Option<Value> {
        self.state.lock().await.output_schema.clone()
    }

    pub(crate) async fn set_output_schema(&self, schema: Option<Value>) {
        let mut state = self.state.lock().await;
        if state.output_schema != schema {
            state.output_schema = schema.clone();
            state
                .journal
                .push(TaskJournalEvent::OutputSchema { schema });
        }
    }

    pub(crate) async fn set_recovery_context(
        &self,
        context: chaos_ipc::background_tasks::TaskRecoveryContext,
    ) {
        let mut state = self.state.lock().await;
        if state.recovery_context.as_ref() != Some(&context) {
            state.recovery_context = Some(context.clone());
            state
                .journal
                .push(TaskJournalEvent::RecoveryContext { context });
        }
    }

    pub(crate) async fn clear_journal_block(&self) {
        let mut state = self.state.lock().await;
        if state
            .blocked
            .as_ref()
            .is_some_and(|reason| reason.starts_with("background journal unavailable:"))
        {
            state.blocked = None;
            self.publish(&state);
        }
    }

    /// Replay durable state without authorizing a new live session. Background
    /// recovery discovery must continue to treat a saved Closed policy as closed.
    pub(crate) async fn restore(&self, items: &[RolloutItem]) {
        self.restore_inner(items, false).await;
    }

    /// Resume the same process in a new session lifetime, never a fork/rollback.
    /// Shutdown closed the previous owner's observers, not all future owners.
    /// Keep wakes interrupted until explicit operator input enables them.
    pub(crate) async fn restore_for_session(&self, items: &[RolloutItem]) {
        self.restore_inner(items, true).await;
    }

    async fn restore_inner(&self, items: &[RolloutItem], new_session: bool) {
        let mut state = self.state.lock().await;
        if new_session && self.observer_cancel.is_cancelled() {
            // A live shutdown is irreversible; only a fresh registry can resume.
            return;
        }
        for item in items {
            let RolloutItem::BackgroundTask(event) = item else {
                continue;
            };
            match event {
                TaskJournalEvent::Upsert { task } => {
                    state
                        .tasks
                        .insert(task.id.clone(), TaskRecord::restore(task.as_ref().clone()));
                }
                TaskJournalEvent::Delivered { task_ids, .. } => {
                    for id in task_ids {
                        if let Some(task) = state.tasks.get_mut(id) {
                            task.delivery(TaskDeliveryEvent::Deliver);
                        }
                    }
                }
                TaskJournalEvent::WakePolicy { policy } => {
                    state.policy = lifecycle::restore_policy(*policy)
                }
                TaskJournalEvent::ContinuationStarted { turn_id } => {
                    state.continuation = Some(turn_id.clone())
                }
                TaskJournalEvent::ContinuationFinished { turn_id } => {
                    if state.continuation.as_ref() == Some(turn_id) {
                        state.continuation = None;
                    }
                }
                TaskJournalEvent::OutputSchema { schema } => state.output_schema = schema.clone(),
                TaskJournalEvent::RecoveryContext { context } => {
                    state.recovery_context = Some(context.clone())
                }
            }
        }
        if new_session && state.policy() == WakePolicy::Closed {
            state.policy = lifecycle::restore_policy(WakePolicy::Interrupted);
            state.journal.push(TaskJournalEvent::WakePolicy {
                policy: WakePolicy::Interrupted,
            });
        }
        // Host observations and opt-in waits belong only to the live session.
        for task in state.tasks.values_mut() {
            if task.data().source == Some(TaskSource::MachineRecovery) {
                let mut record = task.snapshot();
                record.state = TaskState::Cancelled;
                record.notify = false;
                record.delivered = true;
                *task = TaskRecord::restore(record);
            }
        }
        // Never blindly replay a model continuation which may already have
        // performed side effects before its owner crashed.
        if state.continuation.is_some() && state.policy() == WakePolicy::Enabled {
            lifecycle::set_policy(&mut state.policy, WakePolicy::Interrupted);
        }
        // A saved handle without a committed tool response needs owner
        // reconciliation, not an out-of-order automatic notification.
        if state.tasks.values().any(|task| !task.ready()) && state.policy() == WakePolicy::Enabled {
            lifecycle::set_policy(&mut state.policy, WakePolicy::Interrupted);
        }
        self.publish(&state);
    }
}

/// Keep a bounded diagnostic result, not an unbounded copy of producer output.
/// Large payloads remain explicitly marked as truncated at the resource boundary.
fn bound_result(value: Value) -> Value {
    const LIMIT: usize = 64 * 1024;
    let Ok(encoded) = serde_json::to_string(&value) else {
        return Value::Null;
    };
    if encoded.len() <= LIMIT {
        return value;
    }
    let mut end = LIMIT / 3;
    while !encoded.is_char_boundary(end) {
        end -= 1;
    }
    serde_json::json!({"truncated": true, "preview": &encoded[..end]})
}

#[cfg(test)]
mod tests;
