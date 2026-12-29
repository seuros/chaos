use chaos_ipc::ProcessId;
use chaos_kern::activity::{Activity, ActivityEvent, McpState, Station};

use super::Session;
use crate::monitor::board::Board;

fn apply(board: &mut Board, id: ProcessId, at_ms: i64, activity: Activity) {
    board.apply(&ActivityEvent {
        process_id: id,
        at_ms,
        activity,
    });
}

fn server(name: &str, state: McpState) -> Activity {
    Activity::McpServer {
        server: name.into(),
        state,
    }
}

fn chips(board: &Board, id: ProcessId) -> Vec<(String, String, bool)> {
    Session::from(board, id, &board.sessions[&id])
        .mcp
        .into_iter()
        .map(|chip| (chip.name, chip.state, chip.busy))
        .collect()
}

#[test]
fn an_mcp_server_lights_up_only_while_its_tool_runs() {
    let mut board = Board::default();
    let id = ProcessId::new();
    apply(&mut board, id, 1, server("sky", McpState::Ready));
    apply(&mut board, id, 1, server("skipper", McpState::Ready));
    apply(
        &mut board,
        id,
        2,
        Activity::CallStarted {
            call_id: "call-1".into(),
            station: Station::Mcp,
            label: "skipper.git_status".into(),
            check: None,
        },
    );
    assert_eq!(
        chips(&board, id),
        vec![
            ("skipper".into(), "ready".into(), true),
            ("sky".into(), "ready".into(), false),
        ]
    );
    apply(
        &mut board,
        id,
        3,
        Activity::CallEnded {
            call_id: "call-1".into(),
            station: Station::Mcp,
            label: "skipper.git_status".into(),
            outcome: chaos_kern::activity::CallOutcome::Ok,
            duration_ms: Some(40),
            check: None,
        },
    );
    assert!(chips(&board, id).iter().all(|(.., busy)| !busy));
}

#[test]
fn a_failed_mcp_server_is_news_once_not_every_heartbeat() {
    let mut board = Board::default();
    let id = ProcessId::new();
    apply(&mut board, id, 1, server("vein", McpState::Starting));
    for at in 2..5 {
        apply(&mut board, id, at, server("vein", McpState::Failed));
    }
    let failures: Vec<_> = board.feed.iter().map(|entry| entry.text.as_str()).collect();
    assert_eq!(failures, vec!["vein failed to start"]);
    assert_eq!(
        chips(&board, id),
        vec![("vein".into(), "failed".into(), false)]
    );
}

mod mcp_servers {
    use chaos_ipc::protocol::McpAuthStatus;
    use chaos_kern::mcp_admin::{LoginState, LoginStatus, ServerEntry};

    use crate::monitor::view::Widget;
    use crate::monitor::widgets::McpServers;

    fn server(name: &str, enabled: bool, auth: McpAuthStatus) -> ServerEntry {
        ServerEntry {
            name: name.into(),
            transport: "http",
            url: Some(format!("https://{name}.example/mcp")),
            enabled,
            auth,
        }
    }

    fn login(state: LoginState) -> LoginStatus {
        LoginStatus {
            login_id: "login-1".into(),
            server: "play".into(),
            state,
            error: None,
            authorization_url: "https://auth.example/authorize?state=secret-state".into(),
            expires_at: 1_000 + 150,
        }
    }

    #[test]
    fn shows_auth_state_and_pending_logins_without_their_urls() {
        let html = McpServers::from(
            &[
                server("play", true, McpAuthStatus::NotLoggedIn),
                server("docs", true, McpAuthStatus::OAuth),
                server("old", false, McpAuthStatus::OAuth),
            ],
            &[login(LoginState::Pending)],
            None,
            1_000,
        )
        .render()
        .unwrap();

        assert!(!html.contains(" hidden"), "{html}");
        assert!(
            html.contains(r#"data-tone="warn">not logged in<"#),
            "{html}"
        );
        assert!(html.contains(r#"data-tone="ok">oauth<"#), "{html}");
        assert!(html.contains(r#"data-tone="unknown">off<"#), "{html}");
        assert!(html.contains("waiting for approval"), "{html}");
        assert!(html.contains("2m30s left"), "{html}");
        assert!(
            !html.contains("secret-state"),
            "a viewer must not get the URL"
        );
        assert!(
            !html.contains("auth.example"),
            "a viewer must not get the URL"
        );
    }

    #[test]
    fn hides_for_other_machines_and_when_empty() {
        let servers = [server("play", true, McpAuthStatus::OAuth)];
        let elsewhere = McpServers::from(&servers, &[], Some("not-this-host"), 0);
        assert!(!elsewhere.shown);
        assert!(elsewhere.render().unwrap().contains(" hidden"));
        let empty = McpServers::from(&[], &[], None, 0).render().unwrap();
        assert!(empty.contains(r#"id="w-mcp-servers""#));
        assert!(empty.contains(" hidden"));
    }
}
