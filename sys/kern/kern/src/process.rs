use crate::chaos::Chaos;
use crate::chaos::SteerInputError;
use crate::chaos::Submitted;
use crate::chaos::spawn::TurnAdmission;
use crate::config::ConstraintResult;
use crate::error::ChaosErr;
use crate::error::Result as ChaosResult;
use crate::file_watcher::WatchRegistration;
use crate::minions::AgentStatus;
use crate::protocol::Event;
use crate::protocol::Op;
use crate::protocol::Submission;
use chaos_ipc::config_types::ApprovalsReviewer;
use chaos_ipc::config_types::Personality;
use chaos_ipc::config_types::ServiceTier;
#[cfg(test)]
use chaos_ipc::models::{ContentItem, ResponseInputItem, ResponseItem};
use chaos_ipc::openai_models::ReasoningEffort;
use chaos_ipc::permissions::SocketPolicy;
use chaos_ipc::permissions::VfsPolicy;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::W3cTraceContext;
use chaos_ipc::user_input::UserInput;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tokio::sync::watch;

use crate::runtime_db::RuntimeDbHandle;

pub(crate) mod editor;
mod resources;
mod settings;
pub(crate) mod workflows;

pub use editor::{EditorFileAccess, EditorFileFuture, EditorFileScope};
pub use settings::{ProcessControlError, ProcessMode, ProcessSessionControls};
pub use workflows::WorkflowOwner;
pub use workflows::WorkflowScope;

#[derive(Clone, Debug)]
pub struct ProcessConfigSnapshot {
    pub model: String,
    pub model_provider_id: String,
    pub service_tier: Option<ServiceTier>,
    pub approval_policy: ApprovalPolicy,
    pub approvals_reviewer: ApprovalsReviewer,
    pub vfs_policy: VfsPolicy,
    pub socket_policy: SocketPolicy,
    pub cwd: PathBuf,
    pub ephemeral: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub personality: Option<Personality>,
    pub session_source: SessionSource,
}

pub struct Process {
    pub(crate) chaos: Chaos,
    out_of_band_elicitation_count: Mutex<u64>,
    _watch_registration: WatchRegistration,
}

#[derive(Debug)]
pub struct TurnSubmission {
    pub id: String,
    pub recovery: oneshot::Receiver<TurnSubmission>,
}

impl TurnSubmission {
    pub fn new(id: String) -> (Self, oneshot::Sender<Self>) {
        let (sender, recovery) = oneshot::channel();
        (Self { id, recovery }, sender)
    }
}

struct PendingAdmission<'a> {
    process: &'a Process,
    result: oneshot::Receiver<ChaosResult<TurnSubmission>>,
}

impl Drop for PendingAdmission<'_> {
    fn drop(&mut self) {
        // Closing first puts the interrupt on exactly one side of the send.
        self.result.close();
        if let Ok(Ok(_)) = self.result.try_recv() {
            self.process.request_interrupt();
        }
    }
}

/// Conduit for the bidirectional stream of messages that compose a process
/// (formerly called a thread, and earlier a conversation) in ChaOS.
impl Process {
    pub(crate) fn new(chaos: Chaos, watch_registration: WatchRegistration) -> Self {
        Self {
            chaos,
            out_of_band_elicitation_count: Mutex::new(0),
            _watch_registration: watch_registration,
        }
    }

    pub async fn submit(&self, op: Op) -> ChaosResult<String> {
        self.chaos.submit(op).await
    }

    pub fn request_interrupt(&self) {
        let tx = &self.chaos.tx_sub;
        if let Err(async_channel::TrySendError::Full(interrupt)) =
            tx.try_send(Submitted::new(Op::Interrupt, None))
        {
            let tx = tx.clone();
            tokio::spawn(async move {
                let _ = tx.send(interrupt).await;
            });
        }
    }

    /// Admit a user turn without steering or changing the active turn's settings.
    pub async fn submit_new_turn(
        &self,
        op: Op,
        config: Option<Arc<crate::config::Config>>,
    ) -> ChaosResult<TurnSubmission> {
        self.admit_turn(op, true, config).await
    }

    /// Return the turn ID that will emit the response, even if the input steers.
    pub async fn submit_or_steer(&self, op: Op) -> ChaosResult<TurnSubmission> {
        self.admit_turn(op, false, None).await
    }

    async fn admit_turn(
        &self,
        op: Op,
        new_only: bool,
        config: Option<Arc<crate::config::Config>>,
    ) -> ChaosResult<TurnSubmission> {
        if !matches!(op, Op::UserTurn { .. }) {
            return Err(ChaosErr::InvalidRequest("expected a user turn".into()));
        }
        let (reply, result) = tokio::sync::oneshot::channel();
        let mut pending = PendingAdmission {
            process: self,
            result,
        };
        self.chaos
            .submit_scoped(Submitted {
                admission: Some(TurnAdmission {
                    new_only,
                    config,
                    reply,
                }),
                ..Submitted::new(op, None)
            })
            .await?;
        (&mut pending.result)
            .await
            .map_err(|_| ChaosErr::InternalAgentDied)?
    }

    /// Install before submitting retained work. Native descendants must obtain
    /// their own durably admitted sink; unsupported process families fail closed.
    pub fn set_provider_invocation_sink(
        &self,
        sink: std::sync::Arc<dyn crate::invocation::ProviderInvocationSink>,
    ) -> ChaosResult<()> {
        self.chaos
            .session
            .services
            .model_client
            .set_invocation_sink(sink)
    }

    pub async fn user_turn(
        &self,
        items: Vec<UserInput>,
        final_output_json_schema: Option<serde_json::Value>,
    ) -> Op {
        self.chaos.user_turn(items, final_output_json_schema).await
    }

    pub async fn shutdown_and_wait(&self) -> ChaosResult<()> {
        self.chaos.shutdown_and_wait().await
    }

    pub async fn submit_with_trace(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
    ) -> ChaosResult<String> {
        self.chaos.submit_with_trace(op, trace).await
    }

    pub async fn steer_input(
        &self,
        input: Vec<UserInput>,
        expected_turn_id: Option<&str>,
    ) -> Result<String, SteerInputError> {
        self.chaos.steer_input(input, expected_turn_id).await
    }

    /// Replace (Some) or withdraw (None) the host notice for this process.
    /// It is delivered once, at the next delivery boundary, if still valid.
    pub fn set_host_notice(&self, notice: Option<crate::host_notice::HostNotice>) {
        self.chaos.set_host_notice(notice);
    }

    /// Offer a host notice from a request that may be retried or reordered:
    /// an id already posted or delivered is ignored. Returns whether it is pending.
    pub fn post_host_notice(&self, notice: crate::host_notice::HostNotice) -> bool {
        self.chaos.post_host_notice(notice)
    }

    /// Withdraw the pending host notice; with `Some(id)`, only that notice.
    pub fn withdraw_host_notice(&self, id: Option<&str>) -> bool {
        self.chaos.withdraw_host_notice(id)
    }

    pub async fn set_app_server_client_name(
        &self,
        app_server_client_name: Option<String>,
    ) -> ConstraintResult<()> {
        self.chaos
            .set_app_server_client_name(app_server_client_name)
            .await
    }

    /// Use sparingly: this is intended to be removed soon.
    pub async fn submit_with_id(&self, sub: Submission) -> ChaosResult<()> {
        self.chaos.submit_with_id(sub).await
    }

    pub async fn submit_scoped(&self, sub: Submission, scope: crate::TurnScope) -> ChaosResult<()> {
        self.chaos
            .submit_scoped(Submitted {
                sub,
                scope,
                admission: None,
            })
            .await
    }

    pub async fn next_event(&self) -> ChaosResult<Event> {
        self.chaos.next_event().await
    }

    pub async fn agent_status(&self) -> AgentStatus {
        self.chaos.agent_status().await
    }

    pub(crate) fn subscribe_status(&self) -> watch::Receiver<AgentStatus> {
        self.chaos.agent_status.clone()
    }

    pub fn subscribe_activity(
        &self,
    ) -> watch::Receiver<chaos_ipc::background_tasks::ProcessActivity> {
        self.chaos.session.services.internal_task_store.subscribe()
    }

    /// Stop a recovery worker without declaring its durable tasks closed.
    /// Does not detach local execution: only recorded outcomes/remote handles
    /// can be reconciled by a later owner.
    pub async fn release_background_ownership(&self) -> ChaosResult<()> {
        self.chaos
            .session
            .completions
            .releasing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.shutdown_and_wait().await
    }

    /// Records a user-role session-prefix message without creating a new user turn boundary.
    #[cfg(test)]
    pub(crate) async fn inject_user_message_without_turn(&self, message: String) {
        let pending_item = ResponseInputItem::Message {
            role: "user".to_string(),
            content: vec![ContentItem::InputText { text: message }],
        };
        let pending_items = vec![pending_item];
        let Err(items_without_active_turn) = self
            .chaos
            .session
            .inject_response_items(pending_items)
            .await
        else {
            return;
        };

        let turn_context = self.chaos.session.new_default_turn().await;
        let items: Vec<ResponseItem> = items_without_active_turn
            .into_iter()
            .map(ResponseItem::from)
            .collect();
        self.chaos
            .session
            .record_conversation_items(turn_context.as_ref(), &items)
            .await;
    }

    pub fn runtime_db(&self) -> Option<RuntimeDbHandle> {
        self.chaos.runtime_db()
    }

    /// The configuration the process runs with, including its session flags.
    pub async fn config(&self) -> std::sync::Arc<crate::config::Config> {
        self.chaos.session.get_config().await
    }

    pub async fn config_snapshot(&self) -> ProcessConfigSnapshot {
        self.chaos.process_config_snapshot().await
    }

    pub fn halluacinate_handle(&self) -> Option<chaos_halluacinate::HalluacinateHandle> {
        self.chaos.session.services.halluacinate.clone()
    }

    pub async fn increment_out_of_band_elicitation_count(&self) -> ChaosResult<u64> {
        let mut guard = self.out_of_band_elicitation_count.lock().await;
        let was_zero = *guard == 0;
        *guard = guard.checked_add(1).ok_or_else(|| {
            ChaosErr::Fatal("out-of-band elicitation count overflowed".to_string())
        })?;

        if was_zero {
            self.chaos
                .session
                .set_out_of_band_elicitation_pause_state(/*paused*/ true);
        }

        Ok(*guard)
    }

    pub async fn decrement_out_of_band_elicitation_count(&self) -> ChaosResult<u64> {
        let mut guard = self.out_of_band_elicitation_count.lock().await;
        if *guard == 0 {
            return Err(ChaosErr::InvalidRequest(
                "out-of-band elicitation count is already zero".to_string(),
            ));
        }

        *guard -= 1;
        let now_zero = *guard == 0;
        if now_zero {
            self.chaos
                .session
                .set_out_of_band_elicitation_pause_state(/*paused*/ false);
        }

        Ok(*guard)
    }
}
