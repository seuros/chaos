use std::sync::Arc;

use crate::AuthManager;
use crate::RolloutRecorder;
use crate::catalog::CatalogSink;
use crate::client::ModelClient;
use crate::config::StartedNetworkProxy;
use crate::exec::ExecProcessManager;
use crate::exec_policy::ExecPolicyManager;
use crate::file_watcher::FileWatcher;
use crate::internal_tasks::InternalTaskStore;
use crate::mcp::McpManager;
use crate::mcp_registry::McpRefreshActor;
use crate::mcp_registry::McpRegistryActor;
use crate::minions::AgentControl;
use crate::models_manager::manager::ModelsManager;
use crate::runtime_db::RuntimeDbHandle;
use crate::shell_environment::ShellEnvironmentActor;
use crate::tools::network_approval::NetworkApprovalService;
use crate::tools::sandboxing::ApprovalStore;
use chaos_dtrace::Hooks;
use chaos_snitch::SessionTelemetry;
use mcp_host::prelude::{ToolGroupCatalog, ToolGroupState};
use tokio::sync::Mutex;

pub(crate) struct SessionServices {
    pub(crate) editor_files: crate::process::editor::EditorFiles,
    /// Live workflow/synopsis ownership and budgets; never restored from history.
    pub(crate) workflow_runs: chaos_synopsis::runs::RunRegistry,
    pub(crate) external_workflow_owner: std::sync::OnceLock<crate::process::WorkflowOwner>,
    /// Host-only admission, serialized with ordinary process submissions.
    pub(crate) workflow_control: crate::process::workflows::WorkflowControl,
    /// Native fallback. Dispatch must use `Session::tool_scheduler()` so sibling
    /// external operation processes retain their owner's serialization boundary.
    pub(crate) tool_scheduler: crate::tools::parallel::ToolSchedulerActor,
    pub(crate) catalog: Arc<CatalogSink>,
    pub(crate) tool_group_catalog: ToolGroupCatalog,
    pub(crate) tool_group_state: ToolGroupState,
    pub(crate) mcp_registry: McpRegistryActor,
    pub(crate) mcp_refresh: McpRefreshActor,
    /// The access token last tried per server awaiting a login.
    pub(crate) mcp_logins_tried: std::sync::Mutex<std::collections::HashMap<String, String>>,
    pub(crate) internal_task_store: InternalTaskStore,
    pub(crate) exec_manager: ExecProcessManager,
    pub(crate) hooks: Hooks,
    pub(crate) rollout: Mutex<Option<RolloutRecorder>>,
    pub(crate) user_shell: Arc<crate::shell::Shell>,
    pub(crate) shell_environment: ShellEnvironmentActor,

    pub(crate) exec_policy: ExecPolicyManager,
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) models_manager: Arc<ModelsManager>,
    pub(crate) session_telemetry: SessionTelemetry,
    pub(crate) tool_approvals: Mutex<ApprovalStore>,
    pub(crate) mcp_manager: Arc<McpManager>,
    pub(crate) file_watcher: Arc<FileWatcher>,
    pub(crate) agent_control: AgentControl,
    pub(crate) network_proxy: Option<StartedNetworkProxy>,
    pub(crate) network_approval: Arc<NetworkApprovalService>,
    pub(crate) runtime_db: Option<RuntimeDbHandle>,
    pub(crate) message_history: Option<crate::message_history::MessageHistory>,
    /// PostgreSQL-gated shared handle; no preparation until first enable.
    pub(crate) recall: Option<Arc<crate::recall::RecallRuntime>>,
    /// Session-scoped model client shared across turns.
    pub(crate) model_client: ModelClient,
    /// Halluacinate scripting engine handle (Lua/WASM user scripts).
    pub(crate) halluacinate: Option<chaos_halluacinate::HalluacinateHandle>,
}
