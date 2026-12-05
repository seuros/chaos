//! The `/mcp` picker: the session's servers with their state, and what can
//! be done with each one.
use super::super::*;
use crate::app_event::McpAdminAction;
use crate::app_event::McpAdminRequest;
use chaos_ipc::protocol::McpAuthStatus;
use chaos_ipc::protocol::McpStartupStatus;
use chaos_kern::project_mcp_json_path_for_cwd;
use chaos_kern::project_server_names;

impl ChatWidget {
    /// Ask the session for a snapshot; the picker opens when it arrives.
    pub(crate) fn request_mcp_picker(&mut self) {
        self.mcp_picker_pending = true;
        self.submit_op(Op::ListMcpTools);
    }

    /// The snapshot a `/mcp` picker asked for, or `false` for a plain listing.
    pub(crate) fn take_mcp_picker_request(&mut self) -> bool {
        std::mem::take(&mut self.mcp_picker_pending)
    }

    pub(crate) fn open_mcp_picker(&mut self, snapshot: McpListToolsResponseEvent) {
        let mut names: Vec<String> = snapshot.auth_statuses.keys().cloned().collect();
        names.sort();

        let mut items = vec![SelectionItem {
            name: "Tools and resources".to_string(),
            description: Some(format!(
                "{} tools across {} servers",
                snapshot.tools.len(),
                names.len()
            )),
            actions: vec![Box::new(|tx: &AppEventSender| {
                tx.send(AppEvent::ChaosOp(Op::ListMcpTools));
            })],
            dismiss_on_select: true,
            ..Default::default()
        }];
        items.extend(names.iter().map(|name| {
            let server = name.clone();
            SelectionItem {
                name: name.clone(),
                description: Some(server_line(&snapshot, name)),
                search_value: Some(name.clone()),
                actions: vec![Box::new(move |tx: &AppEventSender| {
                    tx.send(AppEvent::OpenMcpServerActions {
                        server: server.clone(),
                    });
                })],
                dismiss_on_select: true,
                ..Default::default()
            }
        }));

        self.mcp_snapshot = Some(snapshot);
        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some("MCP servers".to_string()),
            subtitle: Some("Pick a server to manage it. /mcp-add adds one.".to_string()),
            footer_hint: Some(standard_popup_hint_line()),
            items,
            is_searchable: true,
            ..Default::default()
        });
    }

    pub fn open_mcp_server_actions(&mut self, server: &str) {
        let Some(snapshot) = self.mcp_snapshot.as_ref() else {
            self.request_mcp_picker();
            return;
        };
        let summary = snapshot.servers.get(server);
        let http = summary.is_some_and(|summary| summary.transport == "http");
        let enabled = summary.is_none_or(|summary| summary.enabled);
        let auth = snapshot.auth_statuses.get(server).copied();
        let subtitle = server_line(snapshot, server);

        let project_file =
            project_mcp_json_path_for_cwd(&self.config.config_layer_stack, &self.config.cwd);
        let project = project_server_names(&project_file)
            .iter()
            .any(|name| name == server)
            .then_some(project_file);
        let request = McpAdminRequest {
            server: server.to_owned(),
            action: McpAdminAction::Login,
            project: project.clone(),
            process_id: self.process_id,
            config: self.config.mcp_servers.get().get(server).cloned(),
        };
        let admin = |name: &str, description: String, action: McpAdminAction| {
            let request = McpAdminRequest {
                action,
                ..request.clone()
            };
            SelectionItem {
                name: name.to_string(),
                description: Some(description),
                actions: vec![Box::new(move |tx: &AppEventSender| {
                    tx.send(AppEvent::McpAdmin(request.clone()));
                })],
                dismiss_on_select: true,
                ..Default::default()
            }
        };
        let place = if project.is_some() {
            "the project's .mcp.json"
        } else {
            "the global registry"
        };

        let mut items = Vec::new();
        if http
            && matches!(
                auth,
                Some(McpAuthStatus::NotLoggedIn | McpAuthStatus::OAuth)
            )
        {
            let name = if auth == Some(McpAuthStatus::OAuth) {
                "Log in again"
            } else {
                "Log in"
            };
            items.push(admin(
                name,
                "Approve access in your browser".to_string(),
                McpAdminAction::Login,
            ));
        }
        if auth == Some(McpAuthStatus::OAuth) {
            items.push(admin(
                "Log out",
                "Forget its OAuth tokens".to_string(),
                McpAdminAction::Logout,
            ));
        }
        if enabled {
            let name = server.to_owned();
            items.push(SelectionItem {
                name: "Reconnect".to_string(),
                description: Some("Reconnect it in this session".to_string()),
                actions: vec![Box::new(move |tx: &AppEventSender| {
                    tx.send(AppEvent::ChaosOp(Op::ResetMcpServer { name: name.clone() }));
                })],
                dismiss_on_select: true,
                ..Default::default()
            });
            items.push(admin(
                "Disable",
                format!("Turn it off in {place}"),
                McpAdminAction::SetEnabled(false),
            ));
        } else {
            items.push(admin(
                "Enable",
                format!("Turn it on in {place}"),
                McpAdminAction::SetEnabled(true),
            ));
        }
        items.push(admin(
            "Remove",
            format!("Delete it from {place}"),
            McpAdminAction::Remove,
        ));

        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some(server.to_owned()),
            subtitle: Some(subtitle),
            footer_hint: Some(standard_popup_hint_line()),
            items,
            ..Default::default()
        });
    }
}

/// `http · connected · oauth · 12 tools`
fn server_line(snapshot: &McpListToolsResponseEvent, name: &str) -> String {
    let summary = snapshot.servers.get(name);
    let enabled = summary.is_none_or(|summary| summary.enabled);
    let status = if enabled {
        match snapshot.server_statuses.get(name) {
            Some(McpStartupStatus::Ready) => "connected",
            Some(McpStartupStatus::Starting) => "starting",
            Some(McpStartupStatus::Failed { .. }) => "failed",
            Some(McpStartupStatus::Cancelled) => "cancelled",
            None => "not started",
        }
    } else {
        "disabled"
    };
    let auth = match snapshot.auth_statuses.get(name) {
        Some(McpAuthStatus::OAuth) => "oauth",
        Some(McpAuthStatus::BearerToken) => "token",
        Some(McpAuthStatus::NotLoggedIn) => "needs login",
        Some(McpAuthStatus::Unsupported) | None => "",
    };
    let prefix = format!("mcp__{name}__");
    let tools = snapshot
        .tools
        .keys()
        .filter(|tool| tool.starts_with(&prefix))
        .count();
    let tools = (tools > 0).then(|| format!("{tools} tools"));
    [
        summary.map(|summary| summary.transport.as_str()),
        Some(status),
        Some(auth),
    ]
    .into_iter()
    .flatten()
    .map(str::to_owned)
    .chain(tools)
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}
