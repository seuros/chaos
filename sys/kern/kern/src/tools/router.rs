use crate::chaos::Session;
use crate::chaos::TurnContext;
use crate::client_common::tools::ToolSpec;
use crate::function_tool::FunctionCallError;
use crate::sandboxing::SandboxPermissions;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::ToolSearchOutput;
use crate::tools::registry::AnyToolResult;
use crate::tools::registry::ConfiguredToolSpec;
use crate::tools::registry::ToolRegistry;
use crate::tools::spec::ToolsConfig;
use crate::tools::spec::build_specs_with_discoverable_tools;
use chaos_ipc::dynamic_tools::DynamicToolSpec;
use chaos_ipc::models::LocalShellAction;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::models::SearchToolCallParams;
use chaos_ipc::models::ShellToolCallParams;
use chaos_mcp_runtime::manager::McpToolInfo;
use chaos_mcp_runtime::manager::ToolInfo;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::instrument;

pub use crate::tools::context::ToolCallSource;

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub tool_name: String,
    pub tool_namespace: Option<String>,
    pub call_id: String,
    pub payload: ToolPayload,
}

pub struct ToolRouter {
    registry: ToolRegistry,
    specs: Vec<ConfiguredToolSpec>,
    model_visible_specs: Vec<ToolSpec>,
}

pub(crate) struct ToolRouterParams<'a> {
    pub(crate) mcp_tools: Option<HashMap<String, McpToolInfo>>,
    pub(crate) app_tools: Option<HashMap<String, ToolInfo>>,
    pub(crate) dynamic_tools: &'a [DynamicToolSpec],
    /// Tools from the catalog (arsenal, cron, halluacinate, etc.) with their source module name.
    pub(crate) catalog_tools: Vec<(String, chaos_traits::catalog::CatalogTool)>,
    /// Optional halluacinate scripting engine handle (for script-defined tool execution).
    pub(crate) halluacinate: Option<chaos_halluacinate::HalluacinateHandle>,
    /// When true, exclude destructive MCP tools from the registry (plan mode).
    pub(crate) plan_mode: bool,
    pub(crate) tool_groups: Option<crate::tools::groups::ToolGroupFilter<'a>>,
}

#[cfg(test)]
impl<'a> ToolRouterParams<'a> {
    pub(crate) fn bare(dynamic_tools: &'a [DynamicToolSpec]) -> Self {
        Self {
            mcp_tools: None,
            app_tools: None,
            dynamic_tools,
            catalog_tools: vec![],
            halluacinate: None,
            plan_mode: false,
            tool_groups: None,
        }
    }
}

impl ToolRouter {
    pub fn from_config(config: &ToolsConfig, params: ToolRouterParams<'_>) -> Self {
        let ToolRouterParams {
            mcp_tools,
            app_tools,
            dynamic_tools,
            catalog_tools,
            halluacinate,
            plan_mode,
            tool_groups,
        } = params;
        let builder = build_specs_with_discoverable_tools(
            config,
            mcp_tools,
            app_tools,
            dynamic_tools,
            catalog_tools,
            halluacinate,
            plan_mode,
            tool_groups,
        );
        let (specs, registry) = builder.build();
        let model_visible_specs = specs
            .iter()
            .map(|configured_tool| configured_tool.spec.clone())
            .collect();

        Self {
            registry,
            specs,
            model_visible_specs,
        }
    }

    pub fn model_visible_specs(&self) -> Vec<ToolSpec> {
        self.model_visible_specs.clone()
    }

    pub(crate) fn visible_specs(&self) -> &[ToolSpec] {
        &self.model_visible_specs
    }

    pub(crate) fn shows(&self, tool_name: &str) -> bool {
        self.model_visible_specs
            .iter()
            .any(|spec| spec.name() == tool_name)
    }

    pub fn tool_supports_parallel(&self, tool_name: &str) -> bool {
        self.specs
            .iter()
            .rev()
            .find(|config| config.spec.name() == tool_name)
            .is_some_and(|config| config.supports_parallel_tool_calls)
    }

    pub fn tool_is_idempotent(&self, tool_name: &str) -> bool {
        self.registry.is_idempotent(tool_name, None)
    }

    pub(crate) fn is_execution_container(&self, call: &ToolCall) -> bool {
        self.registry.is_execution_container(
            &call.tool_name,
            call.tool_namespace.as_deref(),
            &call.payload,
        )
    }

    #[instrument(level = "trace", skip_all, err)]
    pub async fn build_tool_call(
        session: &Session,
        item: ResponseItem,
    ) -> Result<Option<ToolCall>, FunctionCallError> {
        match item {
            ResponseItem::FunctionCall {
                name,
                namespace,
                arguments,
                call_id,
                ..
            } => {
                if let Some((server, tool)) = session.parse_mcp_tool_name(&name, &namespace).await {
                    Ok(Some(ToolCall {
                        tool_name: name,
                        tool_namespace: namespace,
                        call_id,
                        payload: ToolPayload::Mcp {
                            server,
                            tool,
                            raw_arguments: arguments,
                        },
                    }))
                } else {
                    Ok(Some(ToolCall {
                        tool_name: name,
                        tool_namespace: namespace,
                        call_id,
                        payload: ToolPayload::Function { arguments },
                    }))
                }
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                arguments,
                ..
            } if execution == "client" => {
                let arguments: SearchToolCallParams =
                    serde_json::from_value(arguments).map_err(|err| {
                        FunctionCallError::RespondToModel(format!(
                            "failed to parse tool_search arguments: {err}"
                        ))
                    })?;
                Ok(Some(ToolCall {
                    tool_name: "tool_search".to_string(),
                    tool_namespace: None,
                    call_id,
                    payload: ToolPayload::ToolSearch { arguments },
                }))
            }
            ResponseItem::ToolSearchCall { .. } => Ok(None),
            ResponseItem::CustomToolCall {
                name,
                input,
                call_id,
                ..
            } => Ok(Some(ToolCall {
                tool_name: name,
                tool_namespace: None,
                call_id,
                payload: ToolPayload::Custom { input },
            })),
            ResponseItem::LocalShellCall {
                call_id, action, ..
            } => {
                let call_id = call_id.ok_or(FunctionCallError::MissingLocalShellCallId)?;

                match action {
                    LocalShellAction::Exec(exec) => {
                        let params = ShellToolCallParams {
                            command: exec.command,
                            workdir: exec.working_directory,
                            timeout_ms: exec.timeout_ms,
                            sandbox_permissions: Some(SandboxPermissions::UseDefault),
                            additional_permissions: None,
                            prefix_rule: None,
                            justification: None,
                        };
                        Ok(Some(ToolCall {
                            tool_name: "local_shell".to_string(),
                            tool_namespace: None,
                            call_id,
                            payload: ToolPayload::LocalShell { params },
                        }))
                    }
                }
            }
            _ => Ok(None),
        }
    }

    #[instrument(level = "trace", skip_all, err)]
    pub async fn dispatch_tool_call(
        &self,
        session: Arc<Session>,
        turn: Arc<TurnContext>,
        tracker: SharedTurnDiffTracker,
        call: ToolCall,
        source: ToolCallSource,
    ) -> Result<AnyToolResult, FunctionCallError> {
        if let ToolCallSource::Workflow { replay, .. } = source {
            self.check_workflow_call(&call, replay)?;
        }
        let ToolCall {
            tool_name,
            tool_namespace,
            call_id,
            payload,
        } = call;
        let payload_outputs_custom = matches!(payload, ToolPayload::Custom { .. });
        let payload_outputs_tool_search = matches!(payload, ToolPayload::ToolSearch { .. });
        let wait_requested = {
            let state = session.state.lock().await;
            state.machine_recovery.parked() || state.machine_recovery.requested_turn().is_some()
        };
        if wait_requested && tool_name != crate::tools::handlers::machine_recovery::NAME {
            return Ok(Self::failure_result(
                call_id, tool_name, payload_outputs_custom, payload_outputs_tool_search,
                FunctionCallError::RespondToModel("Recovery wait requested; do not dispatch more work in this response. Call the wait tool alone.".into()),
            ));
        }
        let failure_call_id = call_id.clone();
        let failure_tool_name = tool_name.clone();

        let invocation = ToolInvocation {
            session,
            turn,
            tracker,
            call_id,
            tool_name,
            tool_namespace,
            payload,
        };

        match self.registry.dispatch_any(invocation).await {
            Ok(response) => Ok(response),
            Err(FunctionCallError::Fatal(message)) => Err(FunctionCallError::Fatal(message)),
            Err(err) => Ok(Self::failure_result(
                failure_call_id,
                failure_tool_name,
                payload_outputs_custom,
                payload_outputs_tool_search,
                err,
            )),
        }
    }

    fn check_workflow_call(&self, call: &ToolCall, replay: bool) -> Result<(), FunctionCallError> {
        let canonical = match &call.payload {
            ToolPayload::Mcp { tool, .. } => tool.as_str(),
            _ => call.tool_name.as_str(),
        };
        if chaos_synopsis::tree::is_control_tool(canonical)
            || chaos_synopsis::tree::is_control_tool(&call.tool_name)
            || self.is_execution_container(call)
        {
            return Err(FunctionCallError::RespondToModel(
                "workflow leaves cannot call runners or authority-changing controls".into(),
            ));
        }
        if !self
            .registry
            .is_registered(&call.tool_name, call.tool_namespace.as_deref())
        {
            return Err(FunctionCallError::RespondToModel(
                "workflow tool is no longer available to this caller".into(),
            ));
        }
        if replay
            && !self
                .registry
                .is_idempotent(&call.tool_name, call.tool_namespace.as_deref())
        {
            return Err(FunctionCallError::RespondToModel(
                "workflow replay requires current affirmative idempotency metadata".into(),
            ));
        }
        Ok(())
    }

    fn failure_result(
        call_id: String,
        tool_name: String,
        payload_outputs_custom: bool,
        payload_outputs_tool_search: bool,
        err: FunctionCallError,
    ) -> AnyToolResult {
        let message = err.to_string();
        if payload_outputs_tool_search {
            AnyToolResult {
                call_id,
                tool_name,
                payload: ToolPayload::ToolSearch {
                    arguments: SearchToolCallParams {
                        query: String::new(),
                        limit: None,
                    },
                },
                result: Box::new(ToolSearchOutput { tools: Vec::new() }),
            }
        } else if payload_outputs_custom {
            AnyToolResult {
                call_id,
                tool_name,
                payload: ToolPayload::Custom {
                    input: String::new(),
                },
                result: Box::new(FunctionToolOutput::from_text(message, Some(false))),
            }
        } else {
            AnyToolResult {
                call_id,
                tool_name,
                payload: ToolPayload::Function {
                    arguments: "{}".to_string(),
                },
                result: Box::new(FunctionToolOutput::from_text(message, Some(false))),
            }
        }
    }
}
#[cfg(test)]
mod tests;
