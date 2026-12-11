//! Implements the collaboration tool surface for spawning and managing sub-agents.
//!
//! This handler translates model tool calls into `AgentControl` operations and keeps spawned
//! agents aligned with the live turn that created them. Sub-agents start from the turn's effective
//! config, inherit runtime-only state such as provider, approval policy, sandbox, and cwd, and
//! then optionally layer role-specific config on top.

use crate::chaos::Session;
use crate::chaos::TurnContext;
use crate::config::Config;
use crate::error::ChaosErr;
use crate::function_tool::FunctionCallError;
use crate::minions::AgentStatus;
use crate::models_manager::manager::RefreshStrategy;
use crate::models_manager::selection::{find_model, resolve_reasoning_effort};
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::ToolHandler;
use crate::tools::registry::ToolKind;
use chaos_ipc::ProcessId;
use chaos_ipc::config_types::ClampBackend;
use chaos_ipc::models::BaseInstructions;
use chaos_ipc::models::ResponseInputItem;
use chaos_ipc::openai_models::ReasoningEffort;
use chaos_ipc::permissions::VfsPolicy;
use chaos_ipc::protocol::CollabAgentInteractionBeginEvent;
use chaos_ipc::protocol::CollabAgentInteractionEndEvent;
use chaos_ipc::protocol::CollabAgentRef;
use chaos_ipc::protocol::CollabAgentSpawnBeginEvent;
use chaos_ipc::protocol::CollabAgentSpawnEndEvent;
use chaos_ipc::protocol::CollabAgentStatusEntry;
use chaos_ipc::protocol::CollabCloseBeginEvent;
use chaos_ipc::protocol::CollabCloseEndEvent;
use chaos_ipc::protocol::CollabResumeBeginEvent;
use chaos_ipc::protocol::CollabResumeEndEvent;
use chaos_ipc::protocol::CollabWaitingBeginEvent;
use chaos_ipc::protocol::CollabWaitingEndEvent;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::user_input::UserInput;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) use close_agent::Handler as CloseAgentHandler;
pub(crate) use resume_agent::Handler as ResumeAgentHandler;
pub(crate) use send_input::Handler as SendInputHandler;
pub(crate) use send_input::SupervisorHandler;
pub(crate) use spawn::Handler as SpawnAgentHandler;
pub(crate) use synopsis::Handler as RunSynopsisHandler;
pub(crate) use wait::Handler as WaitAgentHandler;

/// Minimum wait timeout to prevent tight polling loops from burning CPU.
pub(crate) const MIN_WAIT_TIMEOUT_MS: i64 = 10_000;
pub(crate) const DEFAULT_WAIT_TIMEOUT_MS: i64 = 30_000;
pub(crate) const MAX_WAIT_TIMEOUT_MS: i64 = 3600 * 1000;

#[derive(Debug, Deserialize)]
struct CloseAgentArgs {
    id: String,
}

fn function_arguments(payload: ToolPayload) -> Result<String, FunctionCallError> {
    match payload {
        ToolPayload::Function { arguments } => Ok(arguments),
        _ => Err(FunctionCallError::RespondToModel(
            "collab handler received unsupported payload".to_string(),
        )),
    }
}

fn tool_output_json_text<T>(value: &T, tool_name: &str) -> String
where
    T: Serialize,
{
    serde_json::to_string(value).unwrap_or_else(|err| {
        JsonValue::String(format!("failed to serialize {tool_name} result: {err}")).to_string()
    })
}

fn tool_output_response_item<T>(
    call_id: &str,
    payload: &ToolPayload,
    value: &T,
    success: Option<bool>,
    tool_name: &str,
) -> ResponseInputItem
where
    T: Serialize,
{
    FunctionToolOutput::from_text(tool_output_json_text(value, tool_name), success)
        .to_response_item(call_id, payload)
}

#[path = "tools/close_agent.rs"]
pub mod close_agent;
#[path = "tools/common.rs"]
mod common;
#[path = "tools/resume_agent.rs"]
mod resume_agent;
#[path = "tools/send_input.rs"]
mod send_input;
#[path = "tools/spawn.rs"]
mod spawn;
mod synopsis;
#[path = "tools/wait.rs"]
pub(crate) mod wait;

fn agent_id(id: &str) -> Result<ProcessId, FunctionCallError> {
    ProcessId::from_string(id)
        .map_err(|e| FunctionCallError::RespondToModel(format!("invalid agent id {id}: {e:?}")))
}

fn build_wait_agent_statuses(
    statuses: &HashMap<ProcessId, AgentStatus>,
    receiver_agents: &[CollabAgentRef],
) -> Vec<CollabAgentStatusEntry> {
    if statuses.is_empty() {
        return Vec::new();
    }

    let mut entries = Vec::with_capacity(statuses.len());
    let mut seen = HashMap::with_capacity(receiver_agents.len());
    for receiver_agent in receiver_agents {
        seen.insert(receiver_agent.process_id, ());
        if let Some(status) = statuses.get(&receiver_agent.process_id) {
            entries.push(CollabAgentStatusEntry {
                process_id: receiver_agent.process_id,
                agent_nickname: receiver_agent.agent_nickname.clone(),
                agent_role: receiver_agent.agent_role.clone(),
                status: status.clone(),
            });
        }
    }

    let mut extras = statuses
        .iter()
        .filter(|(process_id, _)| !seen.contains_key(process_id))
        .map(|(process_id, status)| CollabAgentStatusEntry {
            process_id: *process_id,
            agent_nickname: None,
            agent_role: None,
            status: status.clone(),
        })
        .collect::<Vec<_>>();
    extras.sort_by(|left, right| {
        left.process_id
            .to_string()
            .cmp(&right.process_id.to_string())
    });
    entries.extend(extras);
    entries
}

fn collab_spawn_error(err: ChaosErr) -> FunctionCallError {
    match err {
        ChaosErr::UnsupportedOperation(_) => {
            FunctionCallError::RespondToModel("collab manager unavailable".to_string())
        }
        err => FunctionCallError::RespondToModel(format!("collab spawn failed: {err}")),
    }
}

fn collab_agent_error(agent_id: ProcessId, err: ChaosErr) -> FunctionCallError {
    match err {
        ChaosErr::ProcessNotFound(id) => {
            FunctionCallError::RespondToModel(format!("agent with id {id} not found"))
        }
        ChaosErr::InternalAgentDied => {
            FunctionCallError::RespondToModel(format!("agent with id {agent_id} is closed"))
        }
        ChaosErr::UnsupportedOperation(_) => {
            FunctionCallError::RespondToModel("collab manager unavailable".to_string())
        }
        err => FunctionCallError::RespondToModel(format!("collab tool failed: {err}")),
    }
}

fn process_spawn_source(
    parent_process_id: ProcessId,
    depth: i32,
    agent_role: Option<&str>,
) -> SessionSource {
    SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id,
        depth,
        agent_nickname: None,
        agent_role: agent_role.map(str::to_string),
    })
}

fn parse_collab_input(
    message: Option<String>,
    items: Option<Vec<UserInput>>,
) -> Result<Vec<UserInput>, FunctionCallError> {
    match (message, items) {
        (Some(_), Some(_)) => Err(FunctionCallError::RespondToModel(
            "Provide either message or items, but not both".to_string(),
        )),
        (None, None) => Err(FunctionCallError::RespondToModel(
            "Provide one of: message or items".to_string(),
        )),
        (Some(message), None) => {
            if message.trim().is_empty() {
                return Err(FunctionCallError::RespondToModel(
                    "Empty message can't be sent to an agent".to_string(),
                ));
            }
            Ok(vec![UserInput::Text {
                text: message,
                text_elements: Vec::new(),
            }])
        }
        (None, Some(items)) => {
            if items.is_empty() {
                return Err(FunctionCallError::RespondToModel(
                    "Items can't be empty".to_string(),
                ));
            }
            if items
                .iter()
                .any(|item| matches!(item, UserInput::LocalAudio { .. }))
            {
                return Err(FunctionCallError::RespondToModel(
                    "Local audio attachments cannot be sent by agent tools".to_string(),
                ));
            }
            Ok(items)
        }
    }
}

fn input_preview(items: &[UserInput]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|item| match item {
            UserInput::Text { text, .. } => text.clone(),
            UserInput::Image { .. } => "[image]".to_string(),
            UserInput::LocalImage { path } => format!("[local_image:{}]", path.display()),
            UserInput::Mention { name, path } => format!("[mention:${name}]({path})"),
            _ => "[input]".to_string(),
        })
        .collect();

    parts.join("\n")
}

/// Builds the base config snapshot for a newly spawned sub-agent.
///
/// The returned config starts from the parent's effective config and then refreshes the
/// runtime-owned fields carried on `turn`, including model selection, reasoning settings,
/// approval policy, sandbox, and cwd. Role-specific overrides are layered after this step;
/// skipping this helper and cloning stale config state directly can send the minion out with
/// the wrong provider or runtime policy.
pub(crate) fn build_agent_spawn_config(
    base_instructions: &BaseInstructions,
    turn: &TurnContext,
) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_shared_config(turn)?;
    config.base_instructions = Some(base_instructions.text.clone());
    Ok(config)
}

fn build_agent_resume_config(
    turn: &TurnContext,
    child_depth: i32,
) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_shared_config(turn)?;
    apply_spawn_agent_overrides(&mut config, child_depth);
    // For resume, keep base instructions sourced from rollout/session metadata.
    config.base_instructions = None;
    Ok(config)
}

fn build_agent_shared_config(turn: &TurnContext) -> Result<Config, FunctionCallError> {
    let base_config = turn.config.clone();
    let mut config = (*base_config).clone();
    config.model = Some(turn.model_info.slug.clone());
    config.model_provider = turn.provider.clone();
    config.model_reasoning_effort = turn.reasoning_effort;
    config.model_reasoning_summary = Some(turn.reasoning_summary);
    config.developer_instructions = turn.developer_instructions.clone();
    config.compact_prompt = turn.compact_prompt.clone();
    config.mode_policy_override = Some(turn.mode_policy.clone());
    apply_spawn_agent_runtime_overrides(&mut config, turn)?;

    Ok(config)
}

/// Copies runtime-only turn state onto a child config before it is handed to `AgentControl`.
///
/// These values are chosen by the live turn rather than persisted config, so leaving them stale
/// can make a minion disagree with its parent about approval policy, cwd, or sandboxing.
fn apply_spawn_agent_runtime_overrides(
    config: &mut Config,
    turn: &TurnContext,
) -> Result<(), FunctionCallError> {
    config
        .permissions
        .approval_policy
        .set(turn.approval_policy.value())
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("approval_policy is invalid: {err}"))
        })?;
    config.permissions.shell_environment_policy = turn.shell_environment_policy.clone();
    config.alcatraz_exe = turn.alcatraz_exe.clone();
    config.cwd = turn.cwd.clone();
    let sandbox_policy =
        VfsPolicy::to_sandbox_policy(&turn.vfs_policy, turn.socket_policy, &turn.cwd).map_err(
            |err| FunctionCallError::RespondToModel(format!("sandbox_policy is invalid: {err}")),
        )?;
    config
        .permissions
        .sandbox_policy
        .set(sandbox_policy)
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("sandbox_policy is invalid: {err}"))
        })?;
    config.permissions.vfs_policy = turn.vfs_policy.clone();
    config.permissions.socket_policy = turn.socket_policy;
    Ok(())
}

pub(crate) fn apply_spawn_agent_overrides(config: &mut Config, child_depth: i32) {
    if child_depth >= config.agent_max_depth {
        config.minion_jobs_allowed = false;
        config.collab_enabled = false;
    }
}

async fn apply_requested_spawn_agent_model_overrides(
    session: &Session,
    turn: &TurnContext,
    config: &mut Config,
    requested_model: Option<&str>,
    requested_reasoning_effort: Option<ReasoningEffort>,
) -> Result<(), FunctionCallError> {
    if requested_model.is_none() && requested_reasoning_effort.is_none() {
        return Ok(());
    }

    if let Some(requested_model) = requested_model {
        // A clamped Claude Code session has no API catalog: its models are
        // whatever the Claude Code subprocess advertised at initialization,
        // and the child runs on the same subscription through its own clamp
        // transport. Validate against that list, failing closed as below.
        if session.services.model_client.is_clamped()
            && session.services.model_client.clamp_backend() == ClampBackend::ClaudeCode
        {
            let available_models = chaos_clamp::cached_model_presets();
            let selected = find_model(&available_models, requested_model, "spawn_agent")?;
            config.model_reasoning_effort = resolve_reasoning_effort(
                &selected.model,
                &selected.supported_reasoning_efforts,
                requested_reasoning_effort,
                config.model_reasoning_effort,
            )?;
            config.model = Some(selected.model.clone());
            return Ok(());
        }

        // A clamped Antigravity session usually has no catalog either: OAuth
        // lives inside `agy`, so there is no API key to refresh one, and the
        // model list lives in the CLI. The parent passes its own Gemini slug
        // through and lets `agy` refuse a name it does not know; a child gets
        // the same treatment rather than being refused against an empty list.
        if session.services.model_client.is_clamped()
            && session.services.model_client.clamp_backend() == ClampBackend::Antigravity
        {
            // An inherited `[antigravity] model` pin is passed to `agy` ahead
            // of the session model, so it would silently replace the model
            // the caller asked for. An explicit request wins.
            config.antigravity.model = None;
            let available_models = session
                .services
                .models_manager
                .list_models(RefreshStrategy::Offline)
                .await;
            if find_model(&available_models, requested_model, "spawn_agent").is_err() {
                let model = antigravity_spawn_model(requested_model)?;
                if let Some(effort) = requested_reasoning_effort {
                    config.model_reasoning_effort = Some(effort);
                }
                config.model = Some(model);
                return Ok(());
            }
        }

        let available_models = session
            .services
            .models_manager
            .list_models(RefreshStrategy::Offline)
            .await;
        let selected_model_name = find_model(&available_models, requested_model, "spawn_agent")?
            .model
            .clone();
        let selected_model_info = session
            .services
            .models_manager
            .get_model_info(&selected_model_name, config)
            .await;

        config.model_reasoning_effort = resolve_reasoning_effort(
            &selected_model_name,
            &selected_model_info.supported_reasoning_levels,
            requested_reasoning_effort,
            selected_model_info.default_reasoning_level,
        )?;
        config.model = Some(selected_model_name);

        return Ok(());
    }

    config.model_reasoning_effort = resolve_reasoning_effort(
        &turn.model_info.slug,
        &turn.model_info.supported_reasoning_levels,
        requested_reasoning_effort,
        config.model_reasoning_effort,
    )?;

    Ok(())
}

/// The model name a clamped Antigravity child passes to `agy`: a Gemini slug,
/// trimmed and without a provider prefix. The reasoning tier is not part of
/// it; the transport adds it from the child's effort, as it does for the
/// parent.
fn antigravity_spawn_model(requested: &str) -> Result<String, FunctionCallError> {
    let trimmed = requested.trim();
    let bare = trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    if antigravity_accepts(&bare) {
        Ok(bare)
    } else {
        Err(FunctionCallError::RespondToModel(format!(
            "Model `{trimmed}` cannot run on the clamped Antigravity transport. \
             Choose a Gemini model (for example `gemini-4-hydrogen`), or bind an \
             explicit model_provider."
        )))
    }
}

fn antigravity_accepts(model: &str) -> bool {
    let model = model.rsplit('/').next().unwrap_or(model);
    model.len() > "gemini-".len() && model.to_ascii_lowercase().starts_with("gemini-")
}

/// Decide the child's model transport once every role, provider and model
/// override has been applied.
///
/// The answer comes from the parent's *live* model client, not the persisted
/// config: `/clamp` toggles change the client without touching config, so a
/// cloned config can say either thing.
///
/// - Parent direct: child direct.
/// - Parent clamped, child bound to a different provider: child direct on that
///   provider's own transport (an explicit binding is honoured, never
///   silently rerouted through the parent's subscription).
/// - Parent clamped, same provider: child clamped on the parent's backend. On
///   Claude Code the child's model must be one the subprocess accepts;
///   anything else is refused rather than silently replaced by the
///   subscription default. On Antigravity it must be a Gemini slug.
pub(crate) fn resolve_spawn_agent_transport(
    session: &Session,
    turn: &TurnContext,
    config: &mut Config,
) -> Result<(), FunctionCallError> {
    let client = &session.services.model_client;
    if !client.is_clamped() || config.model_provider_id != turn.config.model_provider_id {
        config.clamp = false;
        return Ok(());
    }
    let backend = client.clamp_backend();
    if backend == ClampBackend::ClaudeCode
        && let Some(model) = config.model.as_deref()
        && !clamp_claude_code_accepts(model)
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "Model `{model}` cannot run on the clamped Claude Code transport. \
             Choose a Claude model, or bind an explicit model_provider."
        )));
    }
    if backend == ClampBackend::Antigravity
        && let Some(model) = config.model.as_deref()
        && !antigravity_accepts(model)
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "Model `{model}` cannot run on the clamped Antigravity transport. \
             Choose a Gemini model, or bind an explicit model_provider."
        )));
    }
    config.clamp = true;
    config.clamp_backend = backend;
    Ok(())
}

fn clamp_claude_code_accepts(model: &str) -> bool {
    model == "default" || model.starts_with("claude") || chaos_clamp::is_cached_model(model)
}

#[cfg(test)]
mod tests;
