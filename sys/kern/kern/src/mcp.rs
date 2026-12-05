pub mod auth;
pub mod oauth_types;

pub use chaos_concierge::oauth;

#[cfg(test)]
mod snapshot_tests;

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use async_channel::unbounded;
use chaos_ipc::mcp::Resource;
use chaos_ipc::mcp::ResourceTemplate;
use chaos_ipc::mcp::Tool;
use chaos_ipc::permissions::SocketPolicy;
use chaos_ipc::permissions::VfsPolicy;
use chaos_ipc::protocol::McpListToolsResponseEvent;
use chaos_ipc::protocol::McpStartupStatus;
use serde_json::Value;

use crate::config::Config;
use crate::config::types::McpServerConfig;
use crate::mcp::auth::discover_auth_statuses;
use chaos_mcp_runtime::manager::McpClientIdentity;
use chaos_mcp_runtime::manager::McpConnectionManager;
use chaos_mcp_runtime::manager::SandboxState;

const MCP_TOOL_NAME_PREFIX: &str = "mcp";
const MCP_TOOL_NAME_DELIMITER: &str = "__";

pub struct McpManager;

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    pub fn new() -> Self {
        Self
    }

    pub fn configured_servers(&self, config: &Config) -> HashMap<String, McpServerConfig> {
        config.mcp_servers.get().clone()
    }

    pub fn effective_servers(&self, config: &Config) -> HashMap<String, McpServerConfig> {
        config.mcp_servers.get().clone()
    }
}

pub async fn collect_mcp_snapshot(config: &Config) -> McpListToolsResponseEvent {
    let mcp_manager = McpManager::new();
    let mcp_servers = mcp_manager.effective_servers(config);
    if mcp_servers.is_empty() {
        return McpListToolsResponseEvent {
            server_statuses: HashMap::new(),
            server_capabilities: HashMap::new(),
            server_versions: HashMap::new(),
            tools: HashMap::new(),
            resources: HashMap::new(),
            resource_templates: HashMap::new(),
            auth_statuses: HashMap::new(),
            servers: HashMap::new(),
        };
    }

    let auth_status_entries = discover_auth_statuses(mcp_servers.iter(), &config.chaos_home).await;

    let (tx_event, rx_event) = unbounded();
    drop(rx_event);

    // Use ReadOnly sandbox policy for MCP snapshot collection (safest default)
    let sandbox_state = SandboxState {
        vfs_policy: VfsPolicy::restricted(vec![
            chaos_ipc::permissions::VfsEntry {
                path: chaos_ipc::permissions::VfsPath::Special {
                    value: chaos_ipc::permissions::VfsSpecialPath::CurrentWorkingDirectory,
                },
                access: chaos_ipc::permissions::VfsAccessMode::Read,
            },
            chaos_ipc::permissions::VfsEntry {
                path: chaos_ipc::permissions::VfsPath::Special {
                    value: chaos_ipc::permissions::VfsSpecialPath::Minimal,
                },
                access: chaos_ipc::permissions::VfsAccessMode::Read,
            },
        ]),
        socket_policy: SocketPolicy::Restricted,
        alcatraz_exe: config.alcatraz_exe.clone(),
        sandbox_cwd: env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    };

    // Snapshot collection uses a throwaway catalog — notifications are irrelevant here.
    let snapshot_catalog = Arc::new(crate::catalog::CatalogSink::new(
        crate::catalog::Catalog::from_inventory(),
    ));
    let client_identities = mcp_servers
        .keys()
        .cloned()
        .map(|server_name| (server_name, McpClientIdentity::new()))
        .collect();
    let (mcp_connection_manager, cancel_token) = McpConnectionManager::new(
        &mcp_servers,
        &client_identities,
        auth_status_entries.clone(),
        &config.permissions.approval_policy,
        tx_event,
        None,
        sandbox_state,
        config.chaos_home.clone(),
        snapshot_catalog,
    )
    .await;

    let snapshot =
        collect_mcp_snapshot_from_manager(&mcp_connection_manager, auth_status_entries).await;

    cancel_token.cancel();
    if let Err(error) = mcp_connection_manager.shutdown().await {
        tracing::warn!("failed to shut down MCP snapshot connections: {error:#}");
    }

    snapshot
}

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

pub(crate) async fn collect_mcp_snapshot_from_manager(
    mcp_connection_manager: &McpConnectionManager,
    auth_status_entries: HashMap<String, crate::mcp::auth::McpAuthStatusEntry>,
) -> McpListToolsResponseEvent {
    let (tools, resources, resource_templates) = tokio::join!(
        mcp_connection_manager.list_all_tools(),
        mcp_connection_manager.list_all_resources(),
        mcp_connection_manager.list_all_resource_templates(),
    );
    let server_statuses = mcp_connection_manager.server_startup_statuses().await;
    let server_capabilities = mcp_connection_manager.server_capabilities().await;
    let server_versions = mcp_connection_manager.server_versions().await;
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
        .filter_map(|(name, tool)| match serde_json::to_value(tool.tool) {
            Ok(value) => match Tool::from_mcp_value(value) {
                Ok(tool) => Some((name, tool)),
                Err(err) => {
                    tracing::warn!("Failed to convert MCP tool '{name}': {err}");
                    None
                }
            },
            Err(err) => {
                tracing::warn!("Failed to serialize MCP tool '{name}': {err}");
                None
            }
        })
        .collect();

    let resources = resources
        .into_iter()
        .map(|(name, resources)| {
            let resources = resources
                .into_iter()
                .filter_map(|resource| match serde_json::to_value(resource) {
                    Ok(value) => match Resource::from_mcp_value(value.clone()) {
                        Ok(resource) => Some(resource),
                        Err(err) => {
                            let (uri, resource_name) = match value {
                                Value::Object(obj) => (
                                    obj.get("uri")
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                    obj.get("name")
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                ),
                                _ => (None, None),
                            };

                            tracing::warn!(
                                "Failed to convert MCP resource (uri={uri:?}, name={resource_name:?}): {err}"
                            );
                            None
                        }
                    },
                    Err(err) => {
                        tracing::warn!("Failed to serialize MCP resource: {err}");
                        None
                    }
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
                .filter_map(|template| match serde_json::to_value(template) {
                    Ok(value) => match ResourceTemplate::from_mcp_value(value.clone()) {
                        Ok(template) => Some(template),
                        Err(err) => {
                            let (uri_template, template_name) = match value {
                                Value::Object(obj) => (
                                    obj.get("uriTemplate")
                                        .or_else(|| obj.get("uri_template"))
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                    obj.get("name")
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                ),
                                _ => (None, None),
                            };

                            tracing::warn!(
                                "Failed to convert MCP resource template (uri_template={uri_template:?}, name={template_name:?}): {err}"
                            );
                            None
                        }
                    },
                    Err(err) => {
                        tracing::warn!("Failed to serialize MCP resource template: {err}");
                        None
                    }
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
