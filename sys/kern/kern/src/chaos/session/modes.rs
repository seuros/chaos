use std::sync::Arc;

use chaos_ipc::models::DeveloperInstructions;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::SessionModeChangedEvent;
use chaos_ipc::protocol::SessionSource;
use serde::Serialize;

use super::Session;
use crate::chaos::TurnContext;
use crate::config::AgentCompactionControl;
use crate::config::Constrained;
use crate::config::TerminalTitleMode;
use crate::modes::ModePolicy;
use crate::tools::spec::ToolsConfig;
use crate::tools::spec::ToolsConfigParams;

#[derive(Debug, Serialize)]
pub(crate) struct ModeSwitchResult {
    pub(crate) previous_mode: String,
    pub(crate) active_mode: String,
    pub(crate) changed: bool,
}

impl Session {
    pub(crate) async fn modes_json(&self) -> Result<String, String> {
        let state = self.state.lock().await;
        state
            .session_configuration
            .mode_registry
            .resource_json(&state.session_configuration.mode_policy)
    }

    pub(crate) async fn child_mode_policy(
        &self,
        turn_context: &TurnContext,
        requested_mode: Option<&str>,
        requested_allowed_modes: Option<&[String]>,
        requested_switching: Option<bool>,
    ) -> Result<ModePolicy, String> {
        let state = self.state.lock().await;
        turn_context.mode_policy.child(
            &state.session_configuration.mode_registry,
            turn_context.mode_capabilities,
            requested_mode,
            requested_allowed_modes,
            requested_switching,
        )
    }

    pub(crate) async fn switch_mode(
        &self,
        mode_id: &str,
        turn_context: &TurnContext,
    ) -> Result<ModeSwitchResult, String> {
        let mode_id = mode_id.trim();
        let (previous_mode, collaboration_mode, mode_title, sync_main_ui) = {
            let mut state = self.state.lock().await;
            let session_configuration = &mut state.session_configuration;
            if !session_configuration.mode_policy.switching_allowed {
                return Err("mode switching is disabled for this session".to_string());
            }
            if !session_configuration
                .mode_policy
                .allowed_modes
                .contains(mode_id)
            {
                return Err(format!(
                    "mode `{mode_id}` is not allowed for this session; \
                     read chaos://modes for the caller-filtered catalog"
                ));
            }
            let previous_mode = session_configuration.mode_policy.active_mode.clone();
            if previous_mode == mode_id {
                return Ok(ModeSwitchResult {
                    previous_mode: previous_mode.clone(),
                    active_mode: previous_mode,
                    changed: false,
                });
            }
            let mode_title = session_configuration
                .mode_registry
                .get(mode_id)
                .unwrap_or_else(|| panic!("allowed mode must be registered"))
                .title
                .clone();
            let collaboration_mode = session_configuration.mode_registry.apply_mode(
                mode_id,
                &session_configuration.collaboration_mode.with_updates(
                    /*model*/ None,
                    Some(session_configuration.mode_base_reasoning_effort),
                    /*developer_instructions*/ None,
                ),
            )?;
            session_configuration.mode_policy.active_mode = mode_id.to_string();
            session_configuration.collaboration_mode = collaboration_mode.clone();
            let sync_main_ui = !matches!(
                &session_configuration.session_source,
                SessionSource::SubAgent(_)
            );
            (previous_mode, collaboration_mode, mode_title, sync_main_ui)
        };

        let transition = DeveloperInstructions::new(format!(
            "<mode_switch>\nChaOS switched this session from `{previous_mode}` to `{mode_id}`. \
             The following collaboration mode instructions are authoritative for \
             subsequent samples, including the next sample in this user turn.\n</mode_switch>"
        ));
        let instructions = DeveloperInstructions::from_collaboration_mode(&collaboration_mode)
            .map_or(transition.clone(), |mode| transition.concat(mode));
        let item: ResponseItem = instructions.into();
        self.record_conversation_items(turn_context, std::slice::from_ref(&item))
            .await;
        self.confirm_session_controls()
            .await
            .map_err(|error| error.to_string())?;
        if sync_main_ui {
            self.send_transient_event(
                turn_context,
                EventMsg::SessionModeChanged(SessionModeChangedEvent {
                    session_id: self.conversation_id,
                    mode_id: mode_id.to_string(),
                    mode_title,
                    mode_kind: collaboration_mode.mode,
                    model: collaboration_mode.model().to_string(),
                    reasoning_effort: collaboration_mode.reasoning_effort(),
                }),
            )
            .await;
        }

        Ok(ModeSwitchResult {
            previous_mode,
            active_mode: mode_id.to_string(),
            changed: true,
        })
    }

    pub(crate) async fn effective_turn_context(&self, base: &Arc<TurnContext>) -> Arc<TurnContext> {
        self.try_effective_turn_context(base)
            .await
            .unwrap_or_else(|_| {
                panic!("permission actor stopped while reading turn permissions");
            })
    }

    /// Attached executions may race with the owning turn's normal teardown.
    /// Unknown/removed turns fail closed; never rebuild them from defaults.
    pub(crate) async fn try_effective_turn_context(
        &self,
        base: &Arc<TurnContext>,
    ) -> Result<Arc<TurnContext>, crate::chaos::permissions::PermissionUpdateError> {
        let planning = self
            .runtime_db()
            .map(|db| db.planning_capabilities())
            .unwrap_or_default();
        // Re-read before every model sample. Attachments can change in a previous
        // tool call or through an operator on another client.
        let attached_plan = match self.runtime_db() {
            Some(db) => match db
                .planning_attachment(&self.conversation_id.to_string())
                .await
            {
                Ok(plan) => plan,
                Err(error) => {
                    tracing::warn!(%error, "planning attachment unavailable");
                    None
                }
            },
            None => None,
        };
        let configuration = {
            let state = self.state.lock().await;
            state.session_configuration.clone()
        };
        let collaboration_mode = configuration.collaboration_mode.clone();
        let mode_registry = configuration.mode_registry.clone();
        let mode_policy = configuration.mode_policy.clone();
        // Preserve the owning turn's limits; a picker changes inference
        // identity and effort, never the turn's permission/config snapshot.
        let mut model_config = (*base.config).clone();
        model_config.model_provider_id = configuration
            .original_config_do_not_use
            .model_provider_id
            .clone();
        model_config.model_provider = configuration.provider.clone();
        model_config.model = Some(collaboration_mode.model().to_string());
        model_config.model_reasoning_effort = collaboration_mode.reasoning_effort();
        // A model picker change can arrive while a prompt is running. Rebuild
        // model metadata and model-dependent tools at the next sample, without
        // cancelling/replaying an in-flight request. Provider transport state is
        // rebound separately at the next sampling boundary.
        let refreshed = if base.model_info.slug != collaboration_mode.model()
            || base.config.model_provider_id != model_config.model_provider_id
            || base.provider != model_config.model_provider
        {
            Some(Arc::new(
                base.with_model_config(
                    model_config,
                    configuration.models(&self.services.models_manager),
                )
                .await,
            ))
        } else {
            None
        };
        let collaboration_mode = match &refreshed {
            Some(turn) => collaboration_mode.with_updates(None, Some(turn.reasoning_effort), None),
            None => collaboration_mode,
        };
        let base = refreshed.as_ref().unwrap_or(base);
        let permission_snapshot = self.permission_actor.snapshot(base.sub_id.clone()).await?;
        let effective_vfs_policy = permission_snapshot.effective_vfs_policy();
        let effective_socket_policy = permission_snapshot.effective_socket_policy();
        let permissions_unchanged = base.approval_policy.value()
            == permission_snapshot.approval_policy
            && base.vfs_policy == effective_vfs_policy
            && base.socket_policy == effective_socket_policy;
        if base.mode_id == mode_policy.active_mode
            && base.mode_policy == mode_policy
            && base.collaboration_mode == collaboration_mode
            && permissions_unchanged
            && base.tools_config.attached_plan == attached_plan
            && base.tools_config.planning == planning
        {
            return Ok(Arc::clone(base));
        }

        let mode_capabilities = mode_registry
            .get(&mode_policy.active_mode)
            .unwrap_or_else(|| {
                panic!("validated session mode policy must reference a registered mode");
            })
            .capabilities;
        let mut config = (*base.config).clone();
        let models_manager = configuration
            .models(&self.services.models_manager)
            .for_config(&config)
            .await;
        config.model_reasoning_effort = collaboration_mode.reasoning_effort();
        config.mode_policy_override = Some(mode_policy.clone());
        let mut tools_config = ToolsConfig::new(&ToolsConfigParams {
            model_info: &base.model_info,
            available_models: &models_manager.try_list_models().unwrap_or_default(),
            approval_policy: permission_snapshot.approval_policy,
            minion_jobs_allowed: config.minion_jobs_allowed,
            web_search_mode: base.tools_config.web_search_mode,
            session_source: base.session_source.clone(),
            collab_enabled: config.collab_enabled,
        })
        .with_agent_compaction_control(matches!(
            config.agent_compaction_control,
            AgentCompactionControl::Bounded
        ))
        .with_agent_session_title(
            matches!(config.terminal_title, TerminalTitleMode::Agent),
            &base.session_source,
        )
        .with_dynamic_parent_effort(config.dynamic_parent_effort, &base.session_source)
        .with_web_search_config(base.tools_config.web_search_config.clone())
        .with_allow_login_shell(base.tools_config.allow_login_shell)
        .with_agent_roles(config.agent_roles.clone())
        .with_mode_policy(mode_capabilities, mode_policy.switching_allowed);
        tools_config.attached_plan = attached_plan;
        tools_config.planning = planning;

        let mut effective = (**base).clone();
        effective.config = Arc::new(config);
        effective.reasoning_effort = collaboration_mode.reasoning_effort();
        effective.collaboration_mode = collaboration_mode;
        effective.mode_id = mode_policy.active_mode.clone();
        effective.mode_capabilities = mode_capabilities;
        effective.mode_policy = mode_policy;
        if effective
            .approval_policy
            .set(permission_snapshot.approval_policy)
            .is_err()
        {
            effective.approval_policy = Constrained::allow_any(permission_snapshot.approval_policy);
        }
        effective.vfs_policy = effective_vfs_policy;
        effective.socket_policy = effective_socket_policy;
        effective.tools_config = tools_config;
        Ok(Arc::new(effective))
    }
}
