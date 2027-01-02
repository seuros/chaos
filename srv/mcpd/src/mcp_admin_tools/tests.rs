use super::*;
use pretty_assertions::assert_eq;

use crate::operator::testing::{Handler, assert_refuses_non_operators, call, home, operator};

fn operator_server() -> (tempfile::TempDir, Arc<McpOperator>) {
    chaos_vault::testing::isolate();
    let home = home();
    let server = Arc::new(McpOperator {
        home: home.path().to_path_buf(),
        logins: Arc::new(Logins::new(home.path().to_path_buf(), None, None)),
    });
    (home, server)
}

#[tokio::test]
async fn every_mcp_tool_refuses_without_the_operator_principal() {
    let (_home, server) = operator_server();
    let tools: [(Handler<McpOperator>, Value); 8] = [
        (list_handler, json!({})),
        (login_handler, json!({"server": "docs"})),
        (
            complete_handler,
            json!({"login_id": "x", "redirect_url": "http://x/callback"}),
        ),
        (status_handler, json!({"login_id": "x"})),
        (cancel_handler, json!({"login_id": "x"})),
        (logout_handler, json!({"server": "docs"})),
        (
            set_enabled_handler,
            json!({"server": "docs", "enabled": false}),
        ),
        (remove_handler, json!({"server": "docs"})),
    ];
    assert_refuses_non_operators(&server, "chaos-client", &tools).await;
}

#[tokio::test]
async fn the_operator_manages_global_servers() {
    let (home, server) = operator_server();
    let operator = operator();
    let config: chaos_kern::config::types::McpServerConfig =
        serde_json::from_value(json!({"command": "docs-server"})).unwrap();
    chaos_kern::config::upsert_global_mcp_server(home.path(), "docs", &config)
        .await
        .unwrap();

    let listed = call(&server, &operator, list_handler, json!({}))
        .await
        .unwrap();
    assert_eq!(listed["servers"][0]["name"], "docs");
    assert_eq!(listed["servers"][0]["enabled"], true);
    assert_eq!(listed["logins"], json!([]));

    let disabled = call(
        &server,
        &operator,
        set_enabled_handler,
        json!({"server": "docs", "enabled": false}),
    )
    .await
    .unwrap();
    assert_eq!(disabled["enabled"], false);

    let refused = call(&server, &operator, login_handler, json!({"server": "docs"}))
        .await
        .unwrap_err();
    assert!(refused.contains("streamable HTTP"), "{refused}");
    let missing = call(
        &server,
        &operator,
        status_handler,
        json!({"login_id": "nope"}),
    )
    .await
    .unwrap_err();
    assert!(missing.contains("no MCP login"), "{missing}");

    let logged_out = call(
        &server,
        &operator,
        logout_handler,
        json!({"server": "docs"}),
    )
    .await
    .unwrap();
    assert_eq!(logged_out["logged_out"], false);
    let removed = call(
        &server,
        &operator,
        remove_handler,
        json!({"server": "docs"}),
    )
    .await
    .unwrap();
    assert_eq!(removed["removed"], true);
    let listed = call(&server, &operator, list_handler, json!({}))
        .await
        .unwrap();
    assert_eq!(listed["servers"], json!([]));
}
