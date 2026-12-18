//! Unified `chaos` MCP tool — replaces the old `chaos` + `chaos-reply` pair.
//!
//! Omit `process_id` → auto-resume the session's last process, or start a new one.
//! Provide `process_id` → resume an existing process.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chaos_argv::Arg0DispatchPaths;
use chaos_conv::json_to_toml;
use chaos_ipc::ProcessId;
use chaos_ipc::config_types::SandboxMode;
use chaos_ipc::product::OS_NAME;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_kern::AuthManager;
use chaos_kern::config::Config;
use chaos_kern::config::ConfigOverrides;
use chaos_kern::models_manager::catalog::ModelSelection;
use chaos_kern::models_manager::manager::ModelsManager;
use mcp_host::prelude::*;
use mcp_host::registry::router::McpToolRouter;
use mcp_host::registry::router::tool_info_with_output;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;

use crate::chaos_runner;
use crate::outgoing_message::OutgoingMessageSender;

/// Server state shared across all MCP tool invocations.
pub(crate) struct ChaosMcpServer {
    pub(crate) config: Arc<Config>,
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) states: Arc<crate::session_state::SessionStates>,
    pub(crate) mcp_server: std::sync::Weak<Server>,
    pub(crate) arg0_paths: Arg0DispatchPaths,
    /// Runtime database for persisted process metadata.
    pub(crate) runtime_db: Option<chaos_kern::runtime_db::RuntimeDbHandle>,
}

// ---------------------------------------------------------------------------
// Tool parameters (schemars 0.8 — workspace version)
// ---------------------------------------------------------------------------

/// Parameters for the `chaos` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub struct ChaosToolParams {
    /// The user prompt to send to Chaos.
    pub prompt: String,

    /// Process ID to resume a specific process, or "new" to start a fresh one.
    /// Omit to auto-resume the last process for this session, or start a new one.
    /// Explicit turn overrides persist. Changing cwd re-evaluates trust defaults.
    /// Provider, profile, config, the instruction/prompt fields and a model
    /// qualified with another provider need a new process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_id: Option<String>,

    /// Optional model override (e.g. 'gpt-5.4', 'claude-sonnet-4-6').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// Provider to run against (e.g. 'openai', 'xai', 'anthropic').
    /// Read `chaos://models` for the providers available here and what each one serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,

    /// Configuration profile (a `profiles.<name>` user setting).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,

    /// Working directory for the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,

    /// Approval policy: `supervised` (ask before commands and edits), `interactive`
    /// (the model asks when it needs to), `headless` (never ask).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<ChaosApprovalPolicy>,

    /// Sandbox mode: `read-only`, `workspace-write`, `root-access`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<ChaosSandboxMode>,

    /// Individual config overrides (user-setting keys).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<HashMap<String, serde_json::Value>>,

    /// Replace default system instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_instructions: Option<String>,

    /// Session instructions injected as a developer role message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer_instructions: Option<String>,

    /// Prompt used when compacting the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_prompt: Option<String>,
    #[serde(default)]
    pub wait_background: bool,
    pub background_timeout_seconds: Option<std::num::NonZeroU64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ChaosApprovalPolicy {
    Supervised,
    Interactive,
    Headless,
}

impl From<ChaosApprovalPolicy> for ApprovalPolicy {
    fn from(value: ChaosApprovalPolicy) -> Self {
        match value {
            ChaosApprovalPolicy::Supervised => ApprovalPolicy::Supervised,
            ChaosApprovalPolicy::Interactive => ApprovalPolicy::Interactive,
            ChaosApprovalPolicy::Headless => ApprovalPolicy::Headless,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ChaosSandboxMode {
    ReadOnly,
    WorkspaceWrite,
    RootAccess,
}

impl From<ChaosSandboxMode> for SandboxMode {
    fn from(value: ChaosSandboxMode) -> Self {
        match value {
            ChaosSandboxMode::ReadOnly => SandboxMode::ReadOnly,
            ChaosSandboxMode::WorkspaceWrite => SandboxMode::WorkspaceWrite,
            ChaosSandboxMode::RootAccess => SandboxMode::RootAccess,
        }
    }
}

impl ChaosToolParams {
    /// Settings a live process cannot change, named as the caller passed them.
    /// A model qualified with another provider changes the provider.
    fn process_fields(&self, provider_id: &str) -> Result<Vec<&'static str>, ToolError> {
        let mut fields: Vec<&'static str> = [
            ("provider", self.provider.is_some()),
            ("profile", self.profile.is_some()),
            ("config", self.config.is_some()),
            ("base-instructions", self.base_instructions.is_some()),
            (
                "developer-instructions",
                self.developer_instructions.is_some(),
            ),
            ("compact-prompt", self.compact_prompt.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect();
        if let Some(model) = self.model.as_deref().filter(|m| ModelSelection::is_id(m)) {
            let selection = ModelSelection::from_id(model)
                .ok_or_else(|| ToolError::InvalidArguments(format!("invalid model id {model}")))?;
            if selection.provider_id != provider_id {
                fields.push("model (another provider)");
            }
        }
        Ok(fields)
    }

    /// Build a `Config` from the supplied parameters and return (prompt, config).
    pub async fn into_config(
        self,
        arg0_paths: Arg0DispatchPaths,
    ) -> std::io::Result<(String, Config)> {
        let Self {
            prompt,
            process_id: _,
            model,
            provider,
            profile,
            cwd,
            approval_policy,
            sandbox,
            config: cli_overrides,
            base_instructions,
            developer_instructions,
            compact_prompt,
            wait_background: _,
            background_timeout_seconds: _,
        } = self;

        let overrides = ConfigOverrides {
            model,
            // An explicitly chosen provider must not inherit the global default
            // model, which usually belongs to a different provider.
            provider_user_override: provider.is_some(),
            model_provider: provider,
            config_profile: profile,
            cwd: cwd.map(PathBuf::from),
            approval_policy: approval_policy.map(Into::into),
            sandbox_mode: sandbox.map(Into::into),
            alcatraz_exe: Some(arg0_paths.alcatraz_exe.clone()),
            base_instructions,
            developer_instructions,
            compact_prompt,
            ..Default::default()
        };

        let cli_overrides = cli_overrides
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, json_to_toml(v)))
            .collect();

        // An unknown provider id is rejected by config loading itself, so a
        // typo never silently falls back to the default provider.
        let cfg =
            Config::load_with_cli_overrides_and_harness_overrides(cli_overrides, overrides).await?;

        Ok((prompt, cfg))
    }
}

// ---------------------------------------------------------------------------
// Tool handler — manual registration (avoids schemars version conflict)
// ---------------------------------------------------------------------------

impl ChaosMcpServer {
    pub(crate) fn session_state(
        &self,
        session: &Session,
    ) -> Result<Arc<crate::session_state::McpSessionState>, ToolError> {
        let active = self
            .mcp_server
            .upgrade()
            .and_then(|server| server.get_session(session.id()));
        if !active
            .as_ref()
            .is_some_and(|active| crate::session_state::same_session(active, session))
        {
            return Err(ToolError::Execution(
                "MCP session is no longer active".into(),
            ));
        }
        self.states.get(session, &self.config, &self.auth_manager)
    }

    async fn handle_chaos<'a>(&self, ctx: ExecutionContext<'a>) -> Result<ToolOutput, ToolError> {
        let state = self.session_state(ctx.session)?;
        let _conversation = tokio::select! {
            biased;
            _ = state.cancelled() => return Err(ToolError::Execution("MCP session closed".into())),
            guard = state.conversation.lock() => guard,
        };
        let session_id = ctx.session.id().to_owned();
        // Preserve the originating tools/call ID; never invent a requester or
        // request identity for approval routing.
        let request_id = ctx.request_id().cloned().ok_or_else(|| {
            ToolError::Execution("chaos requires an originating MCP request".into())
        })?;
        let progress = ctx.progress().cloned();
        let outgoing = Arc::new(
            OutgoingMessageSender::new(
                self.mcp_server.clone(),
                session_id.clone(),
                ctx.client_requester().cloned(),
                state.url_elicitations.clone(),
            )
            .with_lifetime(state.close_signal()),
        );
        let params: ChaosToolParams = serde_json::from_value(ctx.params)
            .map_err(|e| ToolError::InvalidArguments(format!("invalid params: {e}")))?;

        // Resolve process_id: explicit > auto-resume from session > new
        // Pass "new" or "" to force a new process instead of auto-resuming.
        let requested = match params.process_id.as_deref() {
            Some(pid) if pid.is_empty() || pid.eq_ignore_ascii_case("new") => None,
            Some(pid) => Some((
                ProcessId::from_string(pid)
                    .map_err(|e| ToolError::Execution(format!("invalid process_id: {e}")))?,
                true,
            )),
            None => state
                .session_processes
                .lock()
                .await
                .get(&session_id)
                .copied()
                .map(|id| (id, false)),
        };
        let resumed = match requested {
            Some((id, explicit)) => {
                // Never consult persistent history for a process belonging to
                // another MCP session, even when its ID is known to the caller.
                let process = state.owned_process(id).await.ok_or_else(|| {
                    ToolError::Execution("process not owned by this MCP session".into())
                })?;
                let process_config = process.config().await;
                let fields = params.process_fields(&process_config.model_provider_id)?;
                if fields.is_empty() {
                    Some((id, process, process_config))
                } else if explicit {
                    return Err(ToolError::InvalidArguments(format!(
                        "fixed for an existing process: {}; omit them or pass process-id \"new\"",
                        fields.join(", ")
                    )));
                } else {
                    None
                }
            }
            None => None,
        };

        let wait_background = params.wait_background;
        let background_timeout = params
            .background_timeout_seconds
            .map(|seconds| std::time::Duration::from_secs(seconds.get()))
            .unwrap_or(chaos_session::background::DEFAULT_BACKGROUND_TIMEOUT);
        let (prompt, config, existing_process, turn, warnings) = match resumed {
            Some((id, process, process_config)) => {
                let (prompt, turn, warnings) = resume_overrides(&process_config, params).await?;
                (prompt, None, Some((id, process)), turn, warnings)
            }
            None => {
                let explicit_model = params.model.is_some();
                let (prompt, mut cfg) = params
                    .into_config(self.arg0_paths.clone())
                    .await
                    .map_err(|e| ToolError::Execution(format!("failed to load config: {e}")))?;
                let models = Arc::new(ModelsManager::from_config(
                    &cfg,
                    self.auth_manager.clone(),
                    crate::session_state::collaboration_modes(),
                ));
                if explicit_model && let Some(model) = cfg.model.take() {
                    cfg.model = Some(explicit_model_id(model, &cfg.model_provider_id));
                    models
                        .resolve_model_selection(&mut cfg)
                        .await
                        .map_err(|e| ToolError::InvalidArguments(format!("model: {e}")))?;
                }
                let turn = chaos_runner::TurnOverrides::default();
                (prompt, Some((cfg, models)), None, turn, Vec::new())
            }
        };

        let run = chaos_runner::run_chaos_session(chaos_runner::RunChaosSessionArgs {
            request_id,
            prompt,
            config,
            existing_process,
            turn,
            warnings,
            outgoing,
            state: &state,
            session_id,
            progress,
            wait_background,
            background_timeout,
        });
        let outcome = tokio::select! {
            biased;
            _ = state.cancelled() => return Err(ToolError::Execution("MCP session closed".into())),
            outcome = run => outcome,
        };

        if outcome.is_error {
            Err(ToolError::Execution(outcome.text))
        } else {
            structured(json!({
                "processId": outcome.process_id.to_string(),
                "content": outcome.text,
            }))
        }
    }
}

fn explicit_model_id(model: String, provider_id: &str) -> String {
    if ModelSelection::is_id(&model) {
        return model;
    }
    ModelSelection {
        provider_id: provider_id.to_owned(),
        model,
    }
    .id()
}

/// Per-turn settings for a resumed process, and the config warnings they raise
/// that the process has not shown. Cwd and sandbox resolve by reloading the
/// process's own config, so its session flags and profile still apply.
async fn resume_overrides(
    process_config: &Config,
    params: ChaosToolParams,
) -> Result<(String, chaos_runner::TurnOverrides, Vec<String>), ToolError> {
    let ChaosToolParams {
        prompt,
        model,
        cwd,
        approval_policy,
        sandbox,
        ..
    } = params;
    let mut turn = chaos_runner::TurnOverrides {
        model: model.map(|model| explicit_model_id(model, &process_config.model_provider_id)),
        config: None,
    };
    if cwd.is_none() && sandbox.is_none() && approval_policy.is_none() {
        return Ok((prompt, turn, Vec::new()));
    }
    let cwd = cwd.map_or_else(|| process_config.cwd.clone(), PathBuf::from);
    let cfg = process_config
        .reload_for_turn(
            cwd,
            sandbox.map(Into::into),
            approval_policy.map(Into::into),
        )
        .await
        .map_err(|e| ToolError::Execution(format!("failed to load config: {e}")))?;
    let warnings = cfg
        .startup_warnings
        .iter()
        .filter(|warning| !process_config.startup_warnings.contains(warning))
        .cloned()
        .collect();
    turn.config = Some(Arc::new(cfg));
    Ok((prompt, turn, warnings))
}

// ---------------------------------------------------------------------------
// Schema and router
// ---------------------------------------------------------------------------

fn chaos_input_schema() -> serde_json::Value {
    let schema = schemars::schema_for!(ChaosToolParams);
    let mut schema_value = match serde_json::to_value(&schema) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(error = %error, "failed to serialize chaos tool schema");
            return json!({ "type": "object" });
        }
    };

    // Extract only the keys MCP needs.
    if let serde_json::Value::Object(ref mut obj) = schema_value {
        let mut input_schema = serde_json::Map::new();
        for key in ["properties", "required", "type", "$defs", "definitions"] {
            if let Some(value) = obj.remove(key) {
                input_schema.insert(key.to_string(), value);
            }
        }
        return serde_json::Value::Object(input_schema);
    }
    schema_value
}

fn chaos_output_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "processId": { "type": "string" },
            "content": { "type": "string" }
        },
        "required": ["processId", "content"],
    })
}

fn chaos_tool_info() -> ToolInfo {
    let mut info = tool_info_with_output(
        "chaos",
        None,
        Some(format!(
            "Run a {OS_NAME} session. Auto-resumes the last process per session; \
             pass process-id to target a specific one."
        )),
        chaos_input_schema(),
        chaos_output_schema(),
    );
    // Sessions run long; let task-capable clients poll instead of blocking.
    info.execution = Some(mcp_host::protocol::types::ToolExecution {
        task_support: Some(mcp_host::protocol::types::TaskSupport::Optional),
    });
    info
}

fn chaos_handler<'a>(
    server: &'a ChaosMcpServer,
    ctx: ExecutionContext<'a>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>>
{
    Box::pin(crate::telemetry::tool("chaos", server.handle_chaos(ctx)))
}

pub(crate) fn tool_router() -> McpToolRouter<ChaosMcpServer> {
    McpToolRouter::new().with_tool(chaos_tool_info(), chaos_handler, None)
}

#[cfg(test)]
mod tests;
