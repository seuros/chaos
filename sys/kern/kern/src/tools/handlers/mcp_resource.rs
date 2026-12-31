use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use chaos_ipc::mcp::CallToolResult;
use chaos_ipc::models::function_call_output_content_items_to_text;
use chaos_mcp_runtime::ListResourceTemplatesResult;
use chaos_mcp_runtime::ListResourcesResult;
use chaos_mcp_runtime::McpToolCallResult;
use chaos_mcp_runtime::PaginatedRequestParams;
use chaos_mcp_runtime::ReadResourceResult;
use chaos_mcp_runtime::ResourceContents;
use chaos_mcp_runtime::ResourceContentsText;
use chaos_mcp_runtime::ResourceInfo;
use chaos_mcp_runtime::ResourceTemplateInfo;
use chaos_traits::catalog::CatalogResourceDriverRegistration;
use chaos_traits::catalog::CatalogResourceRequest;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::builtin_mcp_resources;
use crate::catalog::CatalogSource;
use crate::chaos::Session;
use crate::chaos::TurnContext;
use crate::function_tool::FunctionCallError;
use crate::protocol::EventMsg;
use crate::protocol::McpInvocation;
use crate::protocol::McpToolCallBeginEvent;
use crate::protocol::McpToolCallEndEvent;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::groups::ToolGroupFilter;
use crate::tools::registry::ToolHandler;
use crate::tools::registry::ToolKind;

pub struct McpResourceHandler;

mod routing;

#[derive(Debug, Deserialize, Default)]
struct ListResourcesArgs {
    /// Lists all resources from all servers if not specified.
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ListResourceTemplatesArgs {
    /// Lists all resource templates from all servers if not specified.
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResourceUriArgs {
    server: Option<String>,
    uri: String,
    #[serde(default)]
    parameters: Option<HashMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct ResourceSubscriptionArgs {
    server: Option<String>,
    uri: String,
    #[serde(default)]
    parameters: Option<HashMap<String, String>>,
    subscribed: bool,
    /// Wake an idle session when the resource changes. Meaningless without a subscription.
    #[serde(default)]
    wake: bool,
}

#[derive(Debug, Serialize)]
struct ResourceWithServer {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    #[serde(flatten)]
    resource: ResourceInfo,
}

impl ResourceWithServer {
    fn new(server: String, resource: ResourceInfo) -> Self {
        Self {
            server: Some(server),
            resource,
        }
    }
}

#[derive(Debug, Serialize)]
struct ResourceTemplateWithServer {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    #[serde(flatten)]
    template: ResourceTemplateInfo,
}

impl ResourceTemplateWithServer {
    fn new(server: String, template: ResourceTemplateInfo) -> Self {
        Self {
            server: Some(server),
            template,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListResourcesPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    resources: Vec<ResourceWithServer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

impl ListResourcesPayload {
    fn from_single_server(server: String, result: ListResourcesResult) -> Self {
        let resources = result
            .resources
            .into_iter()
            .map(|resource| ResourceWithServer::new(server.clone(), resource))
            .collect();
        Self {
            server: Some(server),
            resources,
            next_cursor: result.next_cursor,
        }
    }

    fn from_all_servers(resources_by_server: HashMap<String, Vec<ResourceInfo>>) -> Self {
        let mut entries: Vec<(String, Vec<ResourceInfo>)> =
            resources_by_server.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut resources = Vec::new();
        for (server, server_resources) in entries {
            for resource in server_resources {
                resources.push(ResourceWithServer::new(server.clone(), resource));
            }
        }

        Self {
            server: None,
            resources,
            next_cursor: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListResourceTemplatesPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    resource_templates: Vec<ResourceTemplateWithServer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

impl ListResourceTemplatesPayload {
    fn from_single_server(server: String, result: ListResourceTemplatesResult) -> Self {
        let resource_templates = result
            .resource_templates
            .into_iter()
            .map(|template| ResourceTemplateWithServer::new(server.clone(), template))
            .collect();
        Self {
            server: Some(server),
            resource_templates,
            next_cursor: result.next_cursor,
        }
    }

    fn from_all_servers(templates_by_server: HashMap<String, Vec<ResourceTemplateInfo>>) -> Self {
        let mut entries: Vec<(String, Vec<ResourceTemplateInfo>)> =
            templates_by_server.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut resource_templates = Vec::new();
        for (server, server_templates) in entries {
            for template in server_templates {
                resource_templates.push(ResourceTemplateWithServer::new(server.clone(), template));
            }
        }

        Self {
            server: None,
            resource_templates,
            next_cursor: None,
        }
    }
}

fn chaos_inline_resources() -> Vec<ResourceInfo> {
    builtin_mcp_resources::resource_specs()
        .iter()
        .map(|spec| ResourceInfo {
            uri: spec.uri.to_string(),
            name: spec.name.to_string(),
            title: None,
            description: Some(spec.description.to_string()),
            mime_type: Some(spec.mime_type.to_string()),
            size: None,
            icons: None,
            annotations: None,
            meta: None,
        })
        .collect()
}

fn static_resource_driver_registration(
    module: &str,
) -> Option<&'static CatalogResourceDriverRegistration> {
    inventory::iter::<CatalogResourceDriverRegistration>
        .into_iter()
        .find(|registration| registration.module == module)
}

fn chaos_static_resources(session: &Session) -> Vec<ResourceInfo> {
    let filter = ToolGroupFilter {
        catalog: &session.services.tool_group_catalog,
        state: session.tool_group_state(),
    };
    let catalog = session
        .services
        .catalog
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    catalog
        .resources()
        .iter()
        .filter_map(|(source, resource)| {
            let CatalogSource::Module(module) = source else {
                return None;
            };
            let registration = static_resource_driver_registration(module)?;
            let exposure = (registration.exposure)(&resource.uri);
            filter.is_exposure_visible(&exposure).then(|| ResourceInfo {
                uri: resource.uri.clone(),
                name: resource.name.clone(),
                title: None,
                description: resource.description.clone(),
                mime_type: resource.mime_type.clone(),
                size: None,
                icons: None,
                annotations: None,
                meta: None,
            })
        })
        .collect()
}

fn chaos_resources(session: &Session) -> Vec<ResourceInfo> {
    let mut resources = chaos_inline_resources();
    resources.extend(chaos_static_resources(session));
    resources.sort_by(|a, b| a.uri.cmp(&b.uri));
    resources
}

fn merge_chaos_resources(
    resources_by_server: HashMap<String, Vec<ResourceInfo>>,
    session: &Session,
) -> ListResourcesPayload {
    let mut payload = ListResourcesPayload::from_all_servers(resources_by_server);
    payload
        .resources
        .extend(
            chaos_resources(session)
                .into_iter()
                .map(|resource| ResourceWithServer {
                    server: None,
                    resource,
                }),
        );
    payload
}

fn chaos_inline_resource_templates() -> Vec<ResourceTemplateInfo> {
    builtin_mcp_resources::resource_template_specs()
        .iter()
        .map(|spec| ResourceTemplateInfo {
            uri_template: spec.uri_template.to_string(),
            name: spec.name.to_string(),
            title: None,
            description: Some(spec.description.to_string()),
            mime_type: Some(spec.mime_type.to_string()),
            icons: None,
            annotations: None,
            meta: None,
        })
        .collect()
}

fn chaos_static_resource_templates(session: &Session) -> Vec<ResourceTemplateInfo> {
    let filter = ToolGroupFilter {
        catalog: &session.services.tool_group_catalog,
        state: session.tool_group_state(),
    };
    let catalog = session
        .services
        .catalog
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    catalog
        .resource_templates()
        .iter()
        .filter_map(|(source, template)| {
            let CatalogSource::Module(module) = source else {
                return None;
            };
            let registration = static_resource_driver_registration(module)?;
            let exposure = (registration.exposure)(&template.uri_template);
            filter
                .is_exposure_visible(&exposure)
                .then(|| ResourceTemplateInfo {
                    uri_template: template.uri_template.clone(),
                    name: template.name.clone(),
                    title: None,
                    description: template.description.clone(),
                    mime_type: template.mime_type.clone(),
                    icons: None,
                    annotations: None,
                    meta: None,
                })
        })
        .collect()
}

fn chaos_resource_templates(session: &Session) -> Vec<ResourceTemplateInfo> {
    let mut templates = chaos_inline_resource_templates();
    templates.extend(chaos_static_resource_templates(session));
    templates.sort_by(|a, b| a.uri_template.cmp(&b.uri_template));
    templates
}

fn merge_chaos_resource_templates(
    templates_by_server: HashMap<String, Vec<ResourceTemplateInfo>>,
    session: &Session,
) -> ListResourceTemplatesPayload {
    let mut payload = ListResourceTemplatesPayload::from_all_servers(templates_by_server);
    payload
        .resource_templates
        .extend(
            chaos_resource_templates(session)
                .into_iter()
                .map(|template| ResourceTemplateWithServer {
                    server: None,
                    template,
                }),
        );
    payload
}

fn inline_text_resource_result(
    uri: impl Into<String>,
    text: String,
    mime_type: impl Into<String>,
) -> ReadResourceResult {
    ReadResourceResult {
        contents: vec![ResourceContents::Text(ResourceContentsText {
            uri: uri.into(),
            mime_type: Some(mime_type.into()),
            text,
            meta: None,
        })],
        meta: None,
    }
}

struct KernelBuiltinResourceBackend<'a> {
    session: &'a Session,
    turn: &'a TurnContext,
}

impl builtin_mcp_resources::ChaosBuiltinResourceBackend for KernelBuiltinResourceBackend<'_> {
    async fn recovery_json(&self, id: Option<i64>) -> Result<String, String> {
        self.session.recovery_resource_json(id).await
    }

    async fn hooks_json(&self, id: Option<&str>) -> Result<String, String> {
        crate::hooks::resource_json(&self.turn.config.chaos_home, &self.turn.cwd, id).await
    }
    async fn machine_json(&self) -> Result<String, String> {
        let mut resource = match self.session.machine_resource_observation().await {
            Ok(status) => serde_json::to_value(status).map_err(|error| error.to_string())?,
            Err(error) => serde_json::json!({ "observation_error": error }),
        };
        resource["scope"] = serde_json::json!("harness_host");
        resource["recovery"] = serde_json::to_value(self.session.machine_recovery_status().await)
            .map_err(|error| error.to_string())?;
        serde_json::to_string(&resource).map_err(|error| error.to_string())
    }

    async fn sessions_json(&self) -> Result<String, String> {
        let runtime_db = self.session.runtime_db();
        builtin_mcp_resources::sessions_json_from_runtime_db(runtime_db.as_ref()).await
    }

    async fn session_detail_json(
        &self,
        process_id: chaos_ipc::ProcessId,
    ) -> Result<String, String> {
        let runtime_db = self.session.runtime_db();
        builtin_mcp_resources::session_detail_json_from_runtime_db(runtime_db.as_ref(), process_id)
            .await
    }

    async fn crons_json(&self) -> Result<String, String> {
        builtin_mcp_resources::crons_json().await
    }

    async fn spool_json(&self) -> Result<String, String> {
        builtin_mcp_resources::spool_json().await
    }

    async fn models_json(&self) -> Result<String, String> {
        let groups = self
            .session
            .services
            .models_manager
            .list_models_by_provider(
                &self.turn.config.model_providers,
                &self.turn.config.model_provider_id,
            )
            .await;
        builtin_mcp_resources::models_json_from_provider_models(&groups)
    }

    async fn recall_json(&self) -> Result<String, String> {
        crate::recall::resource_json(
            &self.turn.config.chaos_home,
            self.session.services.recall.as_deref(),
        )
        .await
    }

    async fn modes_json(&self) -> Result<String, String> {
        self.session.modes_json().await
    }

    async fn mcp_json(&self) -> Result<String, String> {
        let config = self.session.get_config().await;
        let registry = &self.session.services.mcp_registry;
        let active_servers = registry.configs_snapshot();
        let startup_statuses = registry.current_manager().server_startup_statuses().await;
        builtin_mcp_resources::mcp_json_from_config(
            Some(registry.revision()),
            &config,
            Some(active_servers.as_ref()),
            Some(&startup_statuses),
        )
        .await
    }
}

async fn read_inline_resource(
    session: &Session,
    turn: &TurnContext,
    uri: &str,
) -> Result<Option<ReadResourceResult>, FunctionCallError> {
    let backend = KernelBuiltinResourceBackend { session, turn };
    let content = builtin_mcp_resources::read_resource(&backend, uri)
        .await
        .map_err(FunctionCallError::RespondToModel)?;
    Ok(content.map(|content| inline_text_resource_result(uri, content.text, content.mime_type)))
}

async fn read_static_resource(
    session: &Session,
    turn: &TurnContext,
    uri: &str,
) -> Result<Option<ReadResourceResult>, FunctionCallError> {
    let mut seen_modules = std::collections::HashSet::new();
    let mut matches = inventory::iter::<CatalogResourceDriverRegistration>
        .into_iter()
        .filter(|registration| seen_modules.insert(registration.module))
        .filter_map(|registration| {
            let driver = (registration.driver)();
            driver.matches(uri).then_some((registration, driver))
        });
    let Some((registration, driver)) = matches.next() else {
        return Ok(None);
    };
    if let Some((other, _)) = matches.next() {
        return Err(FunctionCallError::RespondToModel(format!(
            "resource URI {uri:?} is claimed by both {:?} and {:?}",
            registration.module, other.module
        )));
    }

    let filter = ToolGroupFilter {
        catalog: &session.services.tool_group_catalog,
        state: session.tool_group_state(),
    };
    let exposure = (registration.exposure)(uri);
    if !filter.is_exposure_visible(&exposure) {
        return Err(FunctionCallError::RespondToModel(format!(
            "resource {uri:?} is disabled; enable its capability group first"
        )));
    }

    let config = session.get_config().await;
    let project_root = crate::config_loader::project_mcp_json_path_for_stack(
        &config.config_layer_stack,
        &turn.cwd,
    )
    .parent()
    .map(std::path::Path::to_path_buf)
    .unwrap_or_else(|| turn.cwd.clone());
    let result = driver
        .read_resource(CatalogResourceRequest {
            uri: uri.to_string(),
            cwd: turn.cwd.clone(),
            project_root,
            session_id: session.conversation_id.to_string(),
        })
        .await
        .map_err(FunctionCallError::RespondToModel)?;

    Ok(Some(inline_text_resource_result(
        uri.to_string(),
        result.text,
        result.mime_type,
    )))
}

#[derive(Debug, Serialize)]
struct ReadResourcePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    uri: String,
    #[serde(flatten)]
    result: ReadResourceResult,
}

#[derive(Debug, Serialize)]
struct ResourceSubscriptionPayload {
    server: String,
    uri: String,
    subscribed: bool,
    /// Only reported when set, so the reply for an ordinary subscription is unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    wake: bool,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResourceSubscriptionResponse {
    Mcp(ResourceSubscriptionPayload),
    Local {
        uri: String,
        subscribed: bool,
        subscription_supported: bool,
        fallback: &'static str,
        message: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        snapshot: Option<ReadResourceResult>,
    },
}

impl ToolHandler for McpResourceHandler {
    type Output = FunctionToolOutput;

    fn kind(&self) -> ToolKind {
        ToolKind::Function
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<Self::Output, FunctionCallError> {
        let ToolInvocation {
            session,
            turn,
            call_id,
            tool_name,
            payload,
            ..
        } = invocation;

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "mcp_resource handler received unsupported payload".to_string(),
                ));
            }
        };

        let arguments_value = parse_arguments(arguments.as_str())?;

        match tool_name.as_str() {
            "list_mcp_resources" => {
                handle_list_resources(
                    Arc::clone(&session),
                    Arc::clone(&turn),
                    call_id.clone(),
                    arguments_value.clone(),
                )
                .await
            }
            "list_mcp_resource_templates" => {
                handle_list_resource_templates(
                    Arc::clone(&session),
                    Arc::clone(&turn),
                    call_id.clone(),
                    arguments_value.clone(),
                )
                .await
            }
            "read_mcp_resource" => {
                handle_read_resource(
                    Arc::clone(&session),
                    Arc::clone(&turn),
                    call_id.clone(),
                    arguments_value.clone(),
                )
                .await
            }
            "set_mcp_resource_subscription" => {
                handle_resource_subscription(
                    Arc::clone(&session),
                    Arc::clone(&turn),
                    call_id,
                    arguments_value,
                )
                .await
            }
            other => Err(FunctionCallError::RespondToModel(format!(
                "unsupported MCP resource tool: {other}"
            ))),
        }
    }
}

async fn handle_list_resources(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    call_id: String,
    arguments: Option<Value>,
) -> Result<FunctionToolOutput, FunctionCallError> {
    let args: ListResourcesArgs = parse_args_with_default(arguments.clone())?;
    let ListResourcesArgs { server, cursor } = args;
    let server = normalize_resource_server(server)?;
    let cursor = normalize_optional_string(cursor);

    let invocation = McpInvocation {
        server: None,
        tool: "list_mcp_resources".to_string(),
        arguments: arguments.clone(),
    };

    emit_tool_call_begin(&session, turn.as_ref(), &call_id, invocation.clone()).await;
    let start = Instant::now();

    let payload_result: Result<ListResourcesPayload, FunctionCallError> = async {
        if let Some(server_name) = server.clone() {
            let result = {
                let params = cursor.clone().map(|value| PaginatedRequestParams {
                    cursor: Some(value),
                });
                session
                    .list_resources(&server_name, params)
                    .await
                    .map_err(|err| {
                        FunctionCallError::RespondToModel(format!("resources/list failed: {err:#}"))
                    })?
            };
            Ok(ListResourcesPayload::from_single_server(
                server_name,
                result,
            ))
        } else {
            if cursor.is_some() {
                return Err(FunctionCallError::RespondToModel(
                    "cursor can only be used when a server is specified".to_string(),
                ));
            }

            let resources = session.services.mcp_registry.list_all_resources().await;
            Ok(merge_chaos_resources(resources, &session))
        }
    }
    .await;

    finish_resource_call(
        &session,
        turn.as_ref(),
        &call_id,
        invocation,
        start,
        payload_result,
    )
    .await
}

async fn handle_list_resource_templates(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    call_id: String,
    arguments: Option<Value>,
) -> Result<FunctionToolOutput, FunctionCallError> {
    let args: ListResourceTemplatesArgs = parse_args_with_default(arguments.clone())?;
    let ListResourceTemplatesArgs { server, cursor } = args;
    let server = normalize_resource_server(server)?;
    let cursor = normalize_optional_string(cursor);

    let invocation = McpInvocation {
        server: None,
        tool: "list_mcp_resource_templates".to_string(),
        arguments: arguments.clone(),
    };

    emit_tool_call_begin(&session, turn.as_ref(), &call_id, invocation.clone()).await;
    let start = Instant::now();

    let payload_result: Result<ListResourceTemplatesPayload, FunctionCallError> = async {
        if let Some(server_name) = server.clone() {
            let result = {
                let params = cursor.clone().map(|value| PaginatedRequestParams {
                    cursor: Some(value),
                });
                session
                    .list_resource_templates(&server_name, params)
                    .await
                    .map_err(|err| {
                        FunctionCallError::RespondToModel(format!(
                            "resources/templates/list failed: {err:#}"
                        ))
                    })?
            };
            Ok(ListResourceTemplatesPayload::from_single_server(
                server_name,
                result,
            ))
        } else {
            if cursor.is_some() {
                return Err(FunctionCallError::RespondToModel(
                    "cursor can only be used when a server is specified".to_string(),
                ));
            }

            let templates = session
                .services
                .mcp_registry
                .list_all_resource_templates()
                .await;
            Ok(merge_chaos_resource_templates(templates, &session))
        }
    }
    .await;

    finish_resource_call(
        &session,
        turn.as_ref(),
        &call_id,
        invocation,
        start,
        payload_result,
    )
    .await
}

enum TaskUri<'a> {
    List,
    Get { task_id: &'a str },
    Result { task_id: &'a str },
}

/// Parse a `tasks://` URI into its operation variant.
///
/// - `tasks://`                → list all tasks on the server
/// - `tasks://get/<task_id>`   → poll task status (tasks/get)
/// - `tasks://result/<task_id>`→ retrieve task result (tasks/result, blocking)
///
/// The fixed path prefix ensures task IDs are treated as opaque strings; no
/// suffix stripping is used so IDs containing `/` remain unambiguous.
fn parse_task_uri(uri: &str) -> Option<TaskUri<'_>> {
    let rest = uri.strip_prefix("tasks://")?;
    if rest.is_empty() {
        return Some(TaskUri::List);
    }
    if let Some(task_id) = rest.strip_prefix("get/")
        && !task_id.is_empty()
    {
        return Some(TaskUri::Get { task_id });
    }
    if let Some(task_id) = rest.strip_prefix("result/")
        && !task_id.is_empty()
    {
        return Some(TaskUri::Result { task_id });
    }
    None
}

async fn read_task_resource(
    session: &Session,
    server: Option<&str>,
    uri: &str,
    op: TaskUri<'_>,
) -> Result<ReadResourceResult, FunctionCallError> {
    let text = match op {
        TaskUri::List => {
            let result = if let Some(server) = server {
                session.list_mcp_tasks(server).await.map_err(|e| {
                    FunctionCallError::RespondToModel(format!("tasks/list failed: {e:#}"))
                })?
            } else {
                session.list_internal_tasks().await
            };
            serde_json::to_string(&result)
        }
        TaskUri::Get { task_id } => {
            let task = if let Some(server) = server {
                session.get_mcp_task(server, task_id).await.map_err(|e| {
                    FunctionCallError::RespondToModel(format!("tasks/get failed: {e:#}"))
                })?
            } else {
                session.get_internal_task(task_id).await.map_err(|e| {
                    FunctionCallError::RespondToModel(format!("tasks/get failed: {e:#}"))
                })?
            };
            serde_json::to_string(&task)
        }
        TaskUri::Result { task_id } => {
            let result = if let Some(server) = server {
                let result: McpToolCallResult = session
                    .get_mcp_task_result(server, task_id)
                    .await
                    .map_err(|e| {
                        FunctionCallError::RespondToModel(format!("tasks/result failed: {e:#}"))
                    })?;
                serde_json::to_value(result).map_err(|e| {
                    FunctionCallError::RespondToModel(format!(
                        "failed to serialize task result payload: {e}"
                    ))
                })?
            } else {
                session
                    .get_internal_task_result(task_id)
                    .await
                    .map_err(|e| {
                        FunctionCallError::RespondToModel(format!("tasks/result failed: {e:#}"))
                    })?
            };
            serde_json::to_string(&result)
        }
    }
    .map_err(|e| {
        FunctionCallError::RespondToModel(format!("failed to serialize task response: {e}"))
    })?;

    Ok(ReadResourceResult {
        contents: vec![ResourceContents::Text(ResourceContentsText {
            uri: uri.to_string(),
            mime_type: Some("application/json".to_string()),
            text,
            meta: None,
        })],
        meta: None,
    })
}

async fn handle_read_resource(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    call_id: String,
    arguments: Option<Value>,
) -> Result<FunctionToolOutput, FunctionCallError> {
    let args: ResourceUriArgs = parse_args(arguments.clone())?;
    let ResourceUriArgs {
        server,
        uri,
        parameters,
    } = args;
    let server = normalize_resource_server(server)?;
    let uri = resolve_resource_uri(uri, parameters)?;

    let invocation = McpInvocation {
        server: None,
        tool: "read_mcp_resource".to_string(),
        arguments: arguments.clone(),
    };

    emit_tool_call_begin(&session, turn.as_ref(), &call_id, invocation.clone()).await;
    let start = Instant::now();

    let payload_result: Result<ReadResourcePayload, FunctionCallError> = async {
        let (server, result) = if server.is_some() || uri.starts_with("tasks://") {
            let result =
                read_resource_contents(&session, turn.as_ref(), server.as_deref(), &uri).await?;
            (server, result)
        } else if let Some(result) = read_local_resource(&session, turn.as_ref(), &uri).await? {
            (None, result)
        } else if uri.starts_with("chaos://") {
            return Err(unknown_inline_resource(&uri));
        } else {
            let (server, result) = routing::read_advertised_resource(&session, &uri).await?;
            (Some(server), result)
        };
        if let Some(TaskUri::Result { task_id }) = parse_task_uri(&uri) {
            let id = if let Some(server) = server.as_deref() {
                if let Some(source) = session.mcp_task_source(server, task_id) {
                    session
                        .services
                        .internal_task_store
                        .find_source(&source)
                        .await
                        .map(|task| task.id)
                } else {
                    None
                }
            } else {
                Some(task_id.to_owned())
            };
            if let Some(id) = id {
                session
                    .services
                    .internal_task_store
                    .result_read(id, &call_id)
                    .await;
            }
        }

        Ok(ReadResourcePayload {
            server,
            uri,
            result,
        })
    }
    .await;

    finish_resource_call(
        &session,
        turn.as_ref(),
        &call_id,
        invocation,
        start,
        payload_result,
    )
    .await
}

fn resolve_resource_uri(
    uri: String,
    parameters: Option<HashMap<String, String>>,
) -> Result<String, FunctionCallError> {
    let uri = normalize_required_string("uri", uri)?;
    match parameters {
        Some(parameters) => mcp_host::registry::resources::expand_uri_template(&uri, &parameters)
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "could not expand resource URI template: {error}"
                ))
            }),
        None => Ok(uri),
    }
}

pub(super) fn normalize_resource_server(
    server: Option<String>,
) -> Result<Option<String>, FunctionCallError> {
    let server = server
        .map(|server| normalize_required_string("server", server))
        .transpose()?;
    if server.as_deref() == Some("chaos_local") {
        return Err(FunctionCallError::RespondToModel(
            "chaos_local is no longer supported; omit server for internal resources and tasks"
                .into(),
        ));
    }
    Ok(server)
}

async fn read_local_resource(
    session: &Session,
    turn: &TurnContext,
    uri: &str,
) -> Result<Option<ReadResourceResult>, FunctionCallError> {
    match read_static_resource(session, turn, uri).await? {
        Some(result) => Ok(Some(result)),
        None => read_inline_resource(session, turn, uri).await,
    }
}

fn unknown_inline_resource(uri: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("unknown inline ChaOS resource: {uri}"))
}

async fn read_resource_contents(
    session: &Session,
    turn: &TurnContext,
    server: Option<&str>,
    uri: &str,
) -> Result<ReadResourceResult, FunctionCallError> {
    if let Some(op) = parse_task_uri(uri) {
        read_task_resource(session, server, uri, op).await
    } else if let Some(server) = server {
        routing::read_external_resource(session, server, uri)
            .await
            .map_err(|err| {
                FunctionCallError::RespondToModel(format!("resources/read failed: {err:#}"))
            })
    } else {
        read_local_resource(session, turn, uri)
            .await?
            .ok_or_else(|| unknown_inline_resource(uri))
    }
}

async fn handle_resource_subscription(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    call_id: String,
    arguments: Option<Value>,
) -> Result<FunctionToolOutput, FunctionCallError> {
    let args: ResourceSubscriptionArgs = parse_args(arguments.clone())?;
    let ResourceSubscriptionArgs {
        server,
        uri,
        parameters,
        subscribed,
        wake,
    } = args;
    if wake && !subscribed {
        return Err(FunctionCallError::RespondToModel(
            "wake requires subscribed=true; unsubscribing already clears it".to_string(),
        ));
    }
    let server = normalize_resource_server(server)?;
    let uri = resolve_resource_uri(uri, parameters)?;

    let invocation = McpInvocation {
        server: None,
        tool: "set_mcp_resource_subscription".to_string(),
        arguments: arguments.clone(),
    };

    emit_tool_call_begin(&session, turn.as_ref(), &call_id, invocation.clone()).await;
    let start = Instant::now();

    let payload_result: Result<ResourceSubscriptionResponse, FunctionCallError> = async {
        let Some(server) = server else {
            if wake {
                return Err(FunctionCallError::RespondToModel(
                    "Internal resources cannot wake you: they never send update notifications. \
                     Name the MCP server, or use read_mcp_resource to refresh."
                        .to_string(),
                ));
            }
            let snapshot = if subscribed {
                Some(read_resource_contents(&session, turn.as_ref(), None, &uri).await?)
            } else {
                None
            };
            return Ok(ResourceSubscriptionResponse::Local {
                uri,
                subscribed: false,
                subscription_supported: false,
                fallback: if subscribed { "read_once" } else { "no_op" },
                message: "Internal resources do not support update notifications. \
                          No subscription is active. Use read_mcp_resource to refresh when needed.",
                snapshot,
            });
        };

        let (method, result) = if subscribed {
            (
                "resources/subscribe",
                session.subscribe_resource(&server, uri.clone()).await,
            )
        } else {
            (
                "resources/unsubscribe",
                session.unsubscribe_resource(&server, uri.clone()).await,
            )
        };
        result.map_err(|err| {
            FunctionCallError::RespondToModel(format!("{method} failed: {err:#}"))
        })?;
        // The subscription is the source of truth; a later subscribe without wake demotes it.
        if subscribed {
            session.set_resource_wake(&server, &uri, wake);
        }

        Ok(ResourceSubscriptionResponse::Mcp(
            ResourceSubscriptionPayload {
                server,
                uri,
                subscribed,
                wake,
            },
        ))
    }
    .await;

    finish_resource_call(
        &session,
        turn.as_ref(),
        &call_id,
        invocation,
        start,
        payload_result,
    )
    .await
}

fn call_tool_result_from_content(content: &str, success: Option<bool>) -> CallToolResult {
    CallToolResult {
        content: vec![serde_json::json!({"type": "text", "text": content})],
        structured_content: None,
        is_error: success.map(|value| !value),
        meta: None,
    }
}

async fn emit_tool_call_begin(
    session: &Arc<Session>,
    turn: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
) {
    session
        .send_event(
            turn,
            EventMsg::McpToolCallBegin(McpToolCallBeginEvent {
                call_id: call_id.to_string(),
                invocation,
            }),
        )
        .await;
}

async fn emit_tool_call_end(
    session: &Arc<Session>,
    turn: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    duration: Duration,
    result: Result<CallToolResult, String>,
) {
    session
        .send_event(
            turn,
            EventMsg::McpToolCallEnd(McpToolCallEndEvent {
                call_id: call_id.to_string(),
                invocation,
                duration,
                result,
            }),
        )
        .await;
}

async fn finish_resource_call<T: Serialize>(
    session: &Arc<Session>,
    turn: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    start: Instant,
    payload_result: Result<T, FunctionCallError>,
) -> Result<FunctionToolOutput, FunctionCallError> {
    match payload_result {
        Ok(payload) => match serialize_function_output(payload) {
            Ok(output) => {
                let content =
                    function_call_output_content_items_to_text(&output.body).unwrap_or_default();
                emit_tool_call_end(
                    session,
                    turn,
                    call_id,
                    invocation,
                    start.elapsed(),
                    Ok(call_tool_result_from_content(&content, output.success)),
                )
                .await;
                Ok(output)
            }
            Err(err) => {
                emit_tool_call_end(
                    session,
                    turn,
                    call_id,
                    invocation,
                    start.elapsed(),
                    Err(err.to_string()),
                )
                .await;
                Err(err)
            }
        },
        Err(err) => {
            emit_tool_call_end(
                session,
                turn,
                call_id,
                invocation,
                start.elapsed(),
                Err(err.to_string()),
            )
            .await;
            Err(err)
        }
    }
}

fn normalize_optional_string(input: Option<String>) -> Option<String> {
    input.and_then(|value| {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

fn normalize_required_string(field: &str, value: String) -> Result<String, FunctionCallError> {
    match normalize_optional_string(Some(value)) {
        Some(normalized) => Ok(normalized),
        None => Err(FunctionCallError::RespondToModel(format!(
            "{field} must be provided"
        ))),
    }
}

fn serialize_function_output<T>(payload: T) -> Result<FunctionToolOutput, FunctionCallError>
where
    T: Serialize,
{
    let content = serde_json::to_string(&payload).map_err(|err| {
        FunctionCallError::RespondToModel(format!(
            "failed to serialize MCP resource response: {err}"
        ))
    })?;

    Ok(FunctionToolOutput::from_text(content, Some(true)))
}

fn parse_arguments(raw_args: &str) -> Result<Option<Value>, FunctionCallError> {
    if raw_args.trim().is_empty() {
        Ok(None)
    } else {
        let value: Value = serde_json::from_str(raw_args).map_err(|err| {
            FunctionCallError::RespondToModel(format!("failed to parse function arguments: {err}"))
        })?;
        if value.is_null() {
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }
}

fn parse_args<T>(arguments: Option<Value>) -> Result<T, FunctionCallError>
where
    T: DeserializeOwned,
{
    match arguments {
        Some(value) => serde_json::from_value(value).map_err(|err| {
            FunctionCallError::RespondToModel(format!("failed to parse function arguments: {err}"))
        }),
        None => Err(FunctionCallError::RespondToModel(
            "failed to parse function arguments: expected value".to_string(),
        )),
    }
}

fn parse_args_with_default<T>(arguments: Option<Value>) -> Result<T, FunctionCallError>
where
    T: DeserializeOwned + Default,
{
    match arguments {
        Some(value) => parse_args(Some(value)),
        None => Ok(T::default()),
    }
}

#[cfg(test)]
mod tests;
