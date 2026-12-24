use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::client_common::tools::ToolSpec;
use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use chaos_dtrace::HookEvent;
use chaos_dtrace::HookEventAfterToolUse;
use chaos_dtrace::HookPayload;
use chaos_dtrace::HookResult;
use chaos_dtrace::HookToolInput;
use chaos_dtrace::HookToolInputLocalShell;
use chaos_dtrace::HookToolKind;
use chaos_ipc::models::ResponseInputItem;
use std::future::Future;
use tracing::warn;

mod api_events;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolKind {
    Function,
    Mcp,
}

pub trait ToolHandler: Send + Sync {
    type Output: ToolOutput + 'static;

    fn kind(&self) -> ToolKind;

    /// Trusted native orchestration/lifecycle handlers may omit a leaf permit.
    /// Such handlers must dispatch every effect through scheduled leaf calls;
    /// remote metadata and model-supplied tool names cannot enable this.
    fn is_execution_container(&self) -> bool {
        false
    }

    /// Only the native recovery-note writer may persist bounded session notes in
    /// read-only modes. It must recheck unresolved recovery and ownership at execution.
    fn is_recovery_checkpoint_writer(&self) -> bool {
        false
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(
            (self.kind(), payload),
            (ToolKind::Function, ToolPayload::Function { .. })
                | (ToolKind::Function, ToolPayload::ToolSearch { .. })
                | (ToolKind::Mcp, ToolPayload::Mcp { .. })
        )
    }

    /// Returns `true` if the [ToolInvocation] *might* mutate the environment of the
    /// user (through file system, OS operations, ...).
    /// This function must remains defensive and return `true` if a doubt exist on the
    /// exact effect of a ToolInvocation.
    fn is_mutating(&self, _invocation: &ToolInvocation) -> impl Future<Output = bool> + Send + '_ {
        async { false }
    }

    /// Perform the actual [ToolInvocation] and returns a [ToolOutput] containing
    /// the final output to return to the model.
    fn handle(
        &self,
        invocation: ToolInvocation,
    ) -> impl Future<Output = Result<Self::Output, FunctionCallError>> + Send + '_;
}

pub(crate) struct AnyToolResult {
    pub(crate) call_id: String,
    pub(crate) tool_name: String,
    pub(crate) payload: ToolPayload,
    pub(crate) result: Box<dyn ToolOutput>,
}

impl std::fmt::Debug for AnyToolResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnyToolResult")
            .field("call_id", &self.call_id)
            .field("tool_name", &self.tool_name)
            .field("payload", &self.payload)
            .finish_non_exhaustive()
    }
}

impl AnyToolResult {
    pub(crate) fn into_response(self) -> ResponseInputItem {
        let Self {
            call_id,
            tool_name,
            payload,
            result,
        } = self;
        let mut response = result.to_response_item(&call_id, &payload);
        match &mut response {
            ResponseInputItem::FunctionCallOutput { tool_name: tn, .. } => *tn = Some(tool_name),
            ResponseInputItem::CustomToolCallOutput { tool_name: tn, .. } => *tn = Some(tool_name),
            _ => {}
        }
        response
    }
}

trait AnyToolHandler: Send + Sync {
    fn is_execution_container(&self) -> bool;

    fn is_recovery_checkpoint_writer(&self) -> bool;

    fn matches_kind(&self, payload: &ToolPayload) -> bool;

    fn is_mutating<'a>(
        &'a self,
        invocation: &'a ToolInvocation,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

    fn handle_any(
        &self,
        invocation: ToolInvocation,
    ) -> Pin<Box<dyn Future<Output = Result<AnyToolResult, FunctionCallError>> + Send + '_>>;
}

impl<T> AnyToolHandler for T
where
    T: ToolHandler,
{
    fn is_execution_container(&self) -> bool {
        ToolHandler::is_execution_container(self)
    }

    fn is_recovery_checkpoint_writer(&self) -> bool {
        ToolHandler::is_recovery_checkpoint_writer(self)
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        ToolHandler::matches_kind(self, payload)
    }

    fn is_mutating<'a>(
        &'a self,
        invocation: &'a ToolInvocation,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(ToolHandler::is_mutating(self, invocation))
    }

    fn handle_any(
        &self,
        invocation: ToolInvocation,
    ) -> Pin<Box<dyn Future<Output = Result<AnyToolResult, FunctionCallError>> + Send + '_>> {
        Box::pin(async move {
            let call_id = invocation.call_id.clone();
            let tool_name = invocation.tool_name.clone();
            let payload = invocation.payload.clone();
            let output = self.handle(invocation).await?;
            Ok(AnyToolResult {
                call_id,
                tool_name,
                payload,
                result: Box::new(output),
            })
        })
    }
}

pub(crate) fn tool_handler_key(tool_name: &str, namespace: Option<&str>) -> String {
    if let Some(namespace) = namespace {
        format!("{namespace}:{tool_name}")
    } else {
        tool_name.to_string()
    }
}

pub struct ToolRegistry {
    handlers: HashMap<String, Arc<dyn AnyToolHandler>>,
    idempotent_handlers: HashSet<String>,
}

impl ToolRegistry {
    fn new(handlers: HashMap<String, Arc<dyn AnyToolHandler>>) -> Self {
        Self {
            handlers,
            idempotent_handlers: HashSet::new(),
        }
    }

    fn handler(&self, name: &str, namespace: Option<&str>) -> Option<Arc<dyn AnyToolHandler>> {
        self.handlers
            .get(&tool_handler_key(name, namespace))
            .map(Arc::clone)
    }

    pub(crate) fn is_execution_container(
        &self,
        name: &str,
        namespace: Option<&str>,
        payload: &ToolPayload,
    ) -> bool {
        namespace.is_none()
            && matches!(payload, ToolPayload::Function { .. })
            && self.handler(name, namespace).is_some_and(|handler| {
                handler.matches_kind(payload) && handler.is_execution_container()
            })
    }

    pub(crate) fn is_registered(&self, name: &str, namespace: Option<&str>) -> bool {
        self.handlers
            .contains_key(&tool_handler_key(name, namespace))
    }

    pub(crate) fn is_idempotent(&self, name: &str, namespace: Option<&str>) -> bool {
        let key = tool_handler_key(name, namespace);
        self.handlers.contains_key(&key) && self.idempotent_handlers.contains(&key)
    }

    // TODO(jif) for dynamic tools.
    // pub fn register(&mut self, name: impl Into<String>, handler: Arc<dyn ToolHandler>) {
    //     let name = name.into();
    //     if self.handlers.insert(name.clone(), handler).is_some() {
    //         warn!("overwriting handler for tool {name}");
    //     }
    // }

    pub(crate) async fn dispatch_any(
        &self,
        invocation: ToolInvocation,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let tool_name = invocation.tool_name.clone();
        let tool_namespace = invocation.tool_namespace.clone();
        let call_id_owned = invocation.call_id.clone();
        let otel = invocation.turn.session_telemetry.clone();
        let payload_for_response = invocation.payload.clone();
        let log_payload = if self.is_execution_container(
            &tool_name,
            tool_namespace.as_deref(),
            &payload_for_response,
        ) {
            std::borrow::Cow::Borrowed("[orchestration payload redacted]")
        } else {
            payload_for_response.log_payload()
        };
        let metric_tags = [
            (
                "sandbox",
                crate::sandbox_tags::sandbox_tag_for_vfs_policy(&invocation.turn.vfs_policy),
            ),
            (
                "sandbox_policy",
                crate::sandbox_tags::sandbox_policy_tag_for_policies(
                    &invocation.turn.vfs_policy,
                    invocation.turn.socket_policy,
                    &invocation.turn.cwd,
                ),
            ),
        ];
        let (mcp_server, mcp_server_origin) = match &invocation.payload {
            ToolPayload::Mcp { server, .. } => {
                let origin = invocation
                    .session
                    .services
                    .mcp_registry
                    .server_origin(server);
                (Some(server.clone()), origin)
            }
            _ => (None, None),
        };
        let mcp_server_ref = mcp_server.as_deref();
        let mcp_server_origin_ref = mcp_server_origin.as_deref();

        {
            let mut active = invocation.session.active_turn.lock().await;
            if let Some(active_turn) = active.as_mut() {
                let mut turn_state = active_turn.turn_state.lock().await;
                turn_state.tool_calls = turn_state.tool_calls.saturating_add(1);
            }
        }

        let handler = match self.handler(tool_name.as_ref(), tool_namespace.as_deref()) {
            Some(handler) => handler,
            None => {
                let message = unsupported_tool_call_message(
                    &invocation.payload,
                    tool_name.as_ref(),
                    tool_namespace.as_deref(),
                );
                otel.tool_result_with_tags(
                    tool_name.as_ref(),
                    &call_id_owned,
                    log_payload.as_ref(),
                    Duration::ZERO,
                    /*success*/ false,
                    &message,
                    &metric_tags,
                    mcp_server_ref,
                    mcp_server_origin_ref,
                );
                return Err(FunctionCallError::RespondToModel(message));
            }
        };

        if !handler.matches_kind(&invocation.payload) {
            let message = format!("tool {tool_name} invoked with incompatible payload");
            otel.tool_result_with_tags(
                tool_name.as_ref(),
                &call_id_owned,
                log_payload.as_ref(),
                Duration::ZERO,
                /*success*/ false,
                &message,
                &metric_tags,
                mcp_server_ref,
                mcp_server_origin_ref,
            );
            return Err(FunctionCallError::Fatal(message));
        }

        let is_mutating = handler.is_mutating(&invocation).await;
        let planning_write = matches!(tool_name.as_ref(), "plan" | "plan_progress")
            && invocation.turn.mode_capabilities.planning_records;
        // This built-in only writes bounded notes for its own session, and rechecks live
        // recovery eligibility itself. Emergency notes remain usable in read-only modes.
        let recovery_note = tool_namespace.is_none()
            && matches!(&invocation.payload, ToolPayload::Function { .. })
            && handler.is_recovery_checkpoint_writer();
        if is_mutating
            && !invocation.turn.mode_capabilities.mutation
            && !planning_write
            && !recovery_note
        {
            return Err(FunctionCallError::RespondToModel(format!(
                "tool `{tool_name}` would mutate state, but mutation is disabled in mode `{}`",
                invocation.turn.mode_id
            )));
        }
        if let Some(reason) = crate::lua_hooks::veto(&invocation, is_mutating).await {
            return Err(FunctionCallError::RespondToModel(format!(
                "tool `{tool_name}` was refused by a Lua hook: {reason}"
            )));
        }
        let response_cell = tokio::sync::Mutex::new(None);
        let invocation_for_tool = invocation.clone();

        let api_events = api_events::ToolEvents::start(&invocation, log_payload.as_ref()).await;
        let started = Instant::now();
        let result = otel
            .log_tool_result_with_tags(
                tool_name.as_ref(),
                &call_id_owned,
                log_payload.as_ref(),
                &metric_tags,
                mcp_server_ref,
                mcp_server_origin_ref,
                || {
                    let handler = handler.clone();
                    let response_cell = &response_cell;
                    async move {
                        match handler.handle_any(invocation_for_tool).await {
                            Ok(result) => {
                                let preview = result.result.log_preview();
                                let success = result.result.success_for_logging();
                                let mut guard = response_cell.lock().await;
                                *guard = Some(result);
                                Ok((preview, success))
                            }
                            Err(err) => Err(err),
                        }
                    }
                },
            )
            .await;
        let duration = started.elapsed();
        let (output_preview, success) = match &result {
            Ok((preview, success)) => (preview.clone(), *success),
            Err(err) => (err.to_string(), false),
        };
        crate::lua_hooks::after_tool(&invocation, is_mutating, success, duration, &output_preview)
            .await;
        // Memory subsystem evicted — tool-read metric removed.
        let hook_abort_error = dispatch_after_tool_use_hook(AfterToolUseHookDispatch {
            invocation: &invocation,
            output_preview: output_preview.clone(),
            success,
            executed: true,
            duration,
            mutating: is_mutating,
        })
        .await;

        if let Some(events) = api_events {
            events
                .finish(
                    &invocation,
                    duration,
                    success && hook_abort_error.is_none(),
                    output_preview,
                )
                .await;
        }
        if let Some(err) = hook_abort_error {
            return Err(err);
        }

        match result {
            Ok(_) => {
                let mut guard = response_cell.lock().await;
                let result = guard.take().ok_or_else(|| {
                    FunctionCallError::Fatal("tool produced no output".to_string())
                })?;
                Ok(result)
            }
            Err(err) => Err(err),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfiguredToolSpec {
    pub spec: ToolSpec,
    pub supports_parallel_tool_calls: bool,
}

impl ConfiguredToolSpec {
    pub fn new(spec: ToolSpec, supports_parallel_tool_calls: bool) -> Self {
        Self {
            spec,
            supports_parallel_tool_calls,
        }
    }
}

pub struct ToolRegistryBuilder {
    handlers: HashMap<String, Arc<dyn AnyToolHandler>>,
    specs: Vec<ConfiguredToolSpec>,
    idempotent_handlers: HashSet<String>,
}

impl ToolRegistryBuilder {
    pub fn new() -> Self {
        Self {
            handlers: HashMap::new(),
            specs: Vec::new(),
            idempotent_handlers: HashSet::new(),
        }
    }

    pub fn push_spec(&mut self, spec: ToolSpec) {
        self.push_spec_with_parallel_support(spec, /*supports_parallel_tool_calls*/ false);
    }

    pub fn push_spec_with_parallel_support(
        &mut self,
        spec: ToolSpec,
        supports_parallel_tool_calls: bool,
    ) {
        self.specs
            .push(ConfiguredToolSpec::new(spec, supports_parallel_tool_calls));
    }

    pub fn register_handler<H>(&mut self, name: impl Into<String>, handler: Arc<H>)
    where
        H: ToolHandler + 'static,
    {
        self.register_handler_with_idempotency(name, handler, false);
    }

    /// Bind affirmative replay metadata to this exact handler registration.
    /// Replacing a handler through the default API clears previous metadata.
    pub(crate) fn register_handler_with_idempotency<H>(
        &mut self,
        name: impl Into<String>,
        handler: Arc<H>,
        idempotent: bool,
    ) where
        H: ToolHandler + 'static,
    {
        let name = name.into();
        if idempotent {
            self.idempotent_handlers.insert(name.clone());
        } else {
            self.idempotent_handlers.remove(&name);
        }
        let handler: Arc<dyn AnyToolHandler> = handler;
        match self.handlers.entry(name) {
            Entry::Occupied(mut slot) => {
                warn!("overwriting handler for tool {}", slot.key());
                slot.insert(handler);
            }
            Entry::Vacant(slot) => {
                slot.insert(handler);
            }
        }
    }

    pub(crate) fn retain_tools<F>(&mut self, mut is_visible: F)
    where
        F: FnMut(&str) -> bool,
    {
        self.specs
            .retain(|configured| is_visible(configured.spec.name()));
        self.handlers.retain(|name, _| is_visible(name));
        self.idempotent_handlers
            .retain(|name| self.handlers.contains_key(name));
    }

    // TODO(jif) for dynamic tools.
    // pub fn register_many<I>(&mut self, names: I, handler: Arc<dyn ToolHandler>)
    // where
    //     I: IntoIterator,
    //     I::Item: Into<String>,
    // {
    //     for name in names {
    //         let name = name.into();
    //         if self
    //             .handlers
    //             .insert(name.clone(), handler.clone())
    //             .is_some()
    //         {
    //             warn!("overwriting handler for tool {name}");
    //         }
    //     }
    // }

    pub fn build(self) -> (Vec<ConfiguredToolSpec>, ToolRegistry) {
        let mut registry = ToolRegistry::new(self.handlers);
        registry.idempotent_handlers = self.idempotent_handlers;
        (self.specs, registry)
    }
}

fn unsupported_tool_call_message(
    payload: &ToolPayload,
    tool_name: &str,
    namespace: Option<&str>,
) -> String {
    let tool_name = tool_handler_key(tool_name, namespace);
    match payload {
        ToolPayload::Custom { .. } => format!("unsupported custom tool call: {tool_name}"),
        _ => format!("unsupported call: {tool_name}"),
    }
}

// Hooks use a separate wire-facing input type so hook payload JSON stays stable
// and decoupled from core's internal tool runtime representation.
impl From<&ToolPayload> for HookToolInput {
    fn from(payload: &ToolPayload) -> Self {
        match payload {
            ToolPayload::Function { arguments } => HookToolInput::Function {
                arguments: arguments.clone(),
            },
            ToolPayload::ToolSearch { arguments } => HookToolInput::Function {
                arguments: serde_json::json!({
                    "query": arguments.query,
                    "limit": arguments.limit,
                })
                .to_string(),
            },
            ToolPayload::Custom { input } => HookToolInput::Custom {
                input: input.clone(),
            },
            ToolPayload::LocalShell { params } => HookToolInput::LocalShell {
                params: HookToolInputLocalShell {
                    command: params.command.clone(),
                    workdir: params.workdir.clone(),
                    timeout_ms: params.timeout_ms,
                    sandbox_permissions: params.sandbox_permissions,
                    prefix_rule: params.prefix_rule.clone(),
                    justification: params.justification.clone(),
                },
            },
            ToolPayload::Mcp {
                server,
                tool,
                raw_arguments,
            } => HookToolInput::Mcp {
                server: server.clone(),
                tool: tool.clone(),
                arguments: raw_arguments.clone(),
            },
        }
    }
}

fn hook_tool_kind(tool_input: &HookToolInput) -> HookToolKind {
    match tool_input {
        HookToolInput::Function { .. } => HookToolKind::Function,
        HookToolInput::Custom { .. } => HookToolKind::Custom,
        HookToolInput::LocalShell { .. } => HookToolKind::LocalShell,
        HookToolInput::Mcp { .. } => HookToolKind::Mcp,
    }
}

struct AfterToolUseHookDispatch<'a> {
    invocation: &'a ToolInvocation,
    output_preview: String,
    success: bool,
    executed: bool,
    duration: Duration,
    mutating: bool,
}

async fn dispatch_after_tool_use_hook(
    dispatch: AfterToolUseHookDispatch<'_>,
) -> Option<FunctionCallError> {
    let AfterToolUseHookDispatch { invocation, .. } = dispatch;
    let session = invocation.session.as_ref();
    let turn = invocation.turn.as_ref();
    let tool_input = HookToolInput::from(&invocation.payload);
    let hook_outcomes = session
        .hooks()
        .dispatch(HookPayload {
            session_id: session.conversation_id,
            cwd: turn.cwd.clone(),
            client: turn.app_server_client_name.clone(),
            triggered_at: jiff::Timestamp::now(),
            hook_event: HookEvent::AfterToolUse {
                event: HookEventAfterToolUse {
                    turn_id: turn.sub_id.clone(),
                    call_id: invocation.call_id.clone(),
                    tool_name: invocation.tool_name.clone(),
                    tool_kind: hook_tool_kind(&tool_input),
                    tool_input,
                    executed: dispatch.executed,
                    success: dispatch.success,
                    duration_ms: u64::try_from(dispatch.duration.as_millis()).unwrap_or(u64::MAX),
                    mutating: dispatch.mutating,
                    sandbox: crate::sandbox_tags::sandbox_tag_for_vfs_policy(&turn.vfs_policy)
                        .to_string(),
                    sandbox_policy: crate::sandbox_tags::sandbox_policy_tag_for_policies(
                        &turn.vfs_policy,
                        turn.socket_policy,
                        &turn.cwd,
                    )
                    .to_string(),
                    output_preview: dispatch.output_preview.clone(),
                },
            },
        })
        .await;

    for hook_outcome in hook_outcomes {
        let hook_name = hook_outcome.hook_name;
        match hook_outcome.result {
            HookResult::Success => {}
            HookResult::FailedContinue(error) => {
                warn!(
                    call_id = %invocation.call_id,
                    tool_name = %invocation.tool_name,
                    hook_name = %hook_name,
                    error = %error,
                    "after_tool_use hook failed; continuing"
                );
            }
            HookResult::FailedAbort(error) => {
                warn!(
                    call_id = %invocation.call_id,
                    tool_name = %invocation.tool_name,
                    hook_name = %hook_name,
                    error = %error,
                    "after_tool_use hook failed; aborting operation"
                );
                return Some(FunctionCallError::Fatal(format!(
                    "after_tool_use hook '{hook_name}' failed and aborted operation: {error}"
                )));
            }
        }
    }

    None
}

#[cfg(test)]
mod tests;
