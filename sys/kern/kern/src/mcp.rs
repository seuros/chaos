pub use chaos_concierge::{auth, oauth};

#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use chaos_ipc::mcp::Resource;
use chaos_ipc::mcp::ResourceTemplate;
use chaos_ipc::mcp::Tool;
use chaos_ipc::protocol::McpListToolsResponseEvent;
use chaos_ipc::protocol::McpStartupStatus;
use serde_json::Value;

use crate::config::types::McpServerConfig;

const MCP_TOOL_NAME_PREFIX: &str = "mcp";
const MCP_TOOL_NAME_DELIMITER: &str = "__";

pub fn split_qualified_tool_name(qualified_name: &str) -> Option<(String, String)> {
    let mut parts = qualified_name.splitn(3, MCP_TOOL_NAME_DELIMITER);
    let prefix = parts.next()?;
    if prefix != MCP_TOOL_NAME_PREFIX {
        return None;
    }
    let server_name = parts.next()?;
    let tool_name = parts.next()?;
    if tool_name.is_empty() {
        return None;
    }
    Some((server_name.to_string(), tool_name.to_owned()))
}

pub fn group_tools_by_server(
    tools: &HashMap<String, Tool>,
) -> HashMap<String, HashMap<String, Tool>> {
    let mut grouped = HashMap::new();
    for (qualified_name, tool) in tools {
        if let Some((server_name, tool_name)) = split_qualified_tool_name(qualified_name) {
            grouped
                .entry(server_name)
                .or_insert_with(HashMap::new)
                .insert(tool_name, tool.clone());
        }
    }
    grouped
}

pub(crate) async fn collect_mcp_snapshot_from_registry(
    registry: &crate::mcp_registry::McpRegistryActor,
    auth_status_entries: HashMap<String, crate::mcp::auth::McpAuthStatusEntry>,
) -> McpListToolsResponseEvent {
    let manager = registry.current_manager();
    let (tools, resources, resource_templates) = tokio::join!(
        manager.list_all_tools(),
        registry.list_all_resources(),
        registry.list_all_resource_templates(),
    );
    let server_statuses = manager.server_startup_statuses().await;
    let server_capabilities = manager.server_capabilities().await;
    let server_versions = manager.server_versions().await;
    build_mcp_snapshot(
        tools,
        resources,
        resource_templates,
        auth_status_entries,
        server_statuses,
        server_capabilities,
        server_versions,
    )
}

fn build_mcp_snapshot(
    tools: HashMap<String, chaos_mcp_runtime::manager::ToolInfo>,
    resources: HashMap<String, Vec<chaos_mcp_runtime::ResourceInfo>>,
    resource_templates: HashMap<String, Vec<chaos_mcp_runtime::ResourceTemplateInfo>>,
    auth_status_entries: HashMap<String, crate::mcp::auth::McpAuthStatusEntry>,
    server_statuses: HashMap<String, McpStartupStatus>,
    server_capabilities: HashMap<String, Value>,
    server_versions: HashMap<String, String>,
) -> McpListToolsResponseEvent {
    let auth_statuses = auth_status_entries
        .iter()
        .map(|(name, entry)| (name.clone(), entry.auth_status))
        .collect();
    let servers = auth_status_entries
        .iter()
        .map(|(name, entry)| (name.clone(), server_summary(&entry.config)))
        .collect();

    let tools = tools
        .into_iter()
        .filter_map(|(name, tool)| {
            serde_json::to_value(tool.tool)
                .and_then(serde_json::from_value::<Tool>)
                .inspect_err(|err| tracing::warn!(%name, %err, "Failed to convert MCP tool"))
                .ok()
                .map(|tool| (name, tool))
        })
        .collect();

    let resources = resources
        .into_iter()
        .map(|(name, resources)| {
            let resources = resources
                .into_iter()
                .filter_map(|resource| {
                    serde_json::to_value(&resource)
                        .and_then(Resource::from_mcp_value)
                        .inspect_err(|err| {
                            tracing::warn!(uri = %resource.uri, name = %resource.name, %err, "Failed to convert MCP resource");
                        })
                        .ok()
                })
                .collect::<Vec<_>>();
            (name, resources)
        })
        .collect();

    let resource_templates = resource_templates
        .into_iter()
        .map(|(name, templates)| {
            let templates = templates
                .into_iter()
                .filter_map(|template| {
                    serde_json::to_value(&template)
                        .and_then(serde_json::from_value::<ResourceTemplate>)
                        .inspect_err(|err| {
                            tracing::warn!(uri_template = %template.uri_template, name = %template.name, %err, "Failed to convert MCP resource template");
                        })
                        .ok()
                })
                .collect::<Vec<_>>();
            (name, templates)
        })
        .collect();

    McpListToolsResponseEvent {
        server_statuses,
        server_capabilities,
        server_versions,
        tools,
        resources,
        resource_templates,
        auth_statuses,
        servers,
    }
}

fn server_summary(config: &McpServerConfig) -> chaos_ipc::protocol::McpServerSummary {
    let (transport, url) = match &config.transport {
        crate::config::types::McpServerTransportConfig::Stdio { .. } => ("stdio", None),
        crate::config::types::McpServerTransportConfig::StreamableHttp { url, .. } => {
            ("http", Some(url.clone()))
        }
    };
    chaos_ipc::protocol::McpServerSummary {
        transport: transport.to_owned(),
        url,
        enabled: config.enabled,
    }
}
