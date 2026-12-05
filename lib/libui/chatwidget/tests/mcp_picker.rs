use std::collections::HashMap;

use chaos_ipc::protocol::McpAuthStatus;
use chaos_ipc::protocol::McpListToolsResponseEvent;
use chaos_ipc::protocol::McpServerSummary;
use chaos_ipc::protocol::McpStartupStatus;
use pretty_assertions::assert_eq;

use super::*;
use crate::app_event::McpAdminAction;
use chaos_kern::config::types::McpServerConfig;

fn http(enabled: bool) -> McpServerSummary {
    McpServerSummary {
        transport: "http".into(),
        url: Some("https://play.example/mcp".into()),
        enabled,
    }
}

fn tool() -> chaos_ipc::mcp::Tool {
    serde_json::from_value(serde_json::json!({
        "name": "echo",
        "inputSchema": {"type": "object"},
    }))
    .unwrap()
}

/// `play` needs a login, `docs` is signed in with two tools, `old` is off.
fn snapshot() -> McpListToolsResponseEvent {
    McpListToolsResponseEvent {
        server_statuses: HashMap::from([
            (
                "play".to_string(),
                McpStartupStatus::Failed {
                    error: "401".into(),
                },
            ),
            ("docs".to_string(), McpStartupStatus::Ready),
        ]),
        server_capabilities: HashMap::new(),
        server_versions: HashMap::new(),
        tools: HashMap::from([
            ("mcp__docs__a".to_string(), tool()),
            ("mcp__docs__b".to_string(), tool()),
        ]),
        resources: HashMap::new(),
        resource_templates: HashMap::new(),
        auth_statuses: HashMap::from([
            ("play".to_string(), McpAuthStatus::NotLoggedIn),
            ("docs".to_string(), McpAuthStatus::OAuth),
            ("old".to_string(), McpAuthStatus::Unsupported),
        ]),
        servers: HashMap::from([
            ("play".to_string(), http(true)),
            ("docs".to_string(), http(true)),
            ("old".to_string(), http(false)),
        ]),
    }
}

fn configure_servers(chat: &mut ChatWidget) {
    let config: McpServerConfig =
        serde_json::from_value(serde_json::json!({"url": "https://play.example/mcp"})).unwrap();
    let servers = ["play", "docs", "old"]
        .map(|name| (name.to_string(), config.clone()))
        .into_iter()
        .collect();
    chat.config.mcp_servers.set(servers).unwrap();
}

/// Highlight the row named `name` and accept it.
fn choose(chat: &mut ChatWidget, name: &str) {
    for _ in 0..12 {
        if render_bottom_popup(chat, 100)
            .lines()
            .any(|line| line.trim_start().starts_with('›') && line.contains(name))
        {
            chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
            return;
        }
        chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    }
    panic!("no row `{name}` in\n{}", render_bottom_popup(chat, 100));
}

fn next_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>) -> AppEvent {
    loop {
        match rx.try_recv().expect("an event") {
            AppEvent::ForView { event, .. } => return *event,
            AppEvent::InsertHistoryCell(_) => continue,
            event => return event,
        }
    }
}

pub(super) async fn run() {
    let (mut chat, mut rx, mut ops) = make_chatwidget_manual(None).await;
    chat.process_id = Some(ProcessId::new());
    configure_servers(&mut chat);
    while rx.try_recv().is_ok() {}
    while ops.try_recv().is_ok() {}

    // `/mcp` asks for a snapshot and opens the picker on it.
    chat.dispatch_command(SlashCommand::Mcp);
    assert_matches!(ops.try_recv(), Ok(Op::ListMcpTools));
    chat.on_list_mcp_tools(snapshot());
    let popup = render_bottom_popup(&chat, 100);
    assert!(popup.contains("MCP servers"), "{popup}");
    assert!(popup.contains("2 tools across 3 servers"), "{popup}");
    assert!(popup.contains("http · failed · needs login"), "{popup}");
    assert!(
        popup.contains("http · connected · oauth · 2 tools"),
        "{popup}"
    );
    assert!(popup.contains("http · disabled"), "{popup}");
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "the picker replaces the listing"
    );

    // Choosing a server opens its actions; a login needs one.
    choose(&mut chat, "play");
    let AppEvent::OpenMcpServerActions { server } = next_event(&mut rx) else {
        panic!("expected the server's actions");
    };
    chat.open_mcp_server_actions(&server);
    let actions = render_bottom_popup(&chat, 100);
    for present in [
        "Log in",
        "Reconnect",
        "Disable",
        "Remove",
        "global registry",
    ] {
        assert!(actions.contains(present), "{present} missing:\n{actions}");
    }
    assert!(!actions.contains("Log out"), "{actions}");
    choose(&mut chat, "Log in");
    let AppEvent::McpAdmin(request) = next_event(&mut rx) else {
        panic!("expected an admin request");
    };
    assert_eq!(request.server, "play");
    assert_eq!(request.action, McpAdminAction::Login);
    assert_eq!(request.project, None);
    assert_eq!(request.process_id, chat.process_id);
    assert!(request.config.is_some());

    // A signed-in server logs out or in again; reconnect is an op.
    chat.open_mcp_server_actions("docs");
    let actions = render_bottom_popup(&chat, 100);
    assert!(actions.contains("Log in again"), "{actions}");
    choose(&mut chat, "Reconnect");
    assert_matches!(
        next_event(&mut rx),
        AppEvent::ChaosOp(Op::ResetMcpServer { name }) if name == "docs"
    );
    chat.open_mcp_server_actions("docs");
    choose(&mut chat, "Log out");
    assert_matches!(
        next_event(&mut rx),
        AppEvent::McpAdmin(request) if request.action == McpAdminAction::Logout
    );

    // A disabled server can only be enabled or removed.
    chat.open_mcp_server_actions("old");
    let actions = render_bottom_popup(&chat, 100);
    assert!(actions.contains("Enable"), "{actions}");
    assert!(!actions.contains("Reconnect"), "{actions}");
    choose(&mut chat, "Enable");
    assert_matches!(
        next_event(&mut rx),
        AppEvent::McpAdmin(request) if request.action == McpAdminAction::SetEnabled(true)
    );

    // A snapshot nobody asked a picker for is printed as before.
    chat.on_list_mcp_tools(snapshot());
    assert!(!drain_insert_history(&mut rx).is_empty());
}
