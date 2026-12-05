use super::*;
use mcp_host::{AUTHENTICATED_PRINCIPAL_KEY, AuthenticatedPrincipal, HTTP_BEARER_PRINCIPAL_SOURCE};
use pretty_assertions::assert_eq;

use crate::operator::OPERATOR_PRINCIPAL;

fn operator_server() -> (tempfile::TempDir, McpOperator) {
    chaos_vault::testing::isolate();
    let home = tempfile::tempdir().unwrap();
    chaos_kern::test_support::bootstrap_sqlite(home.path()).unwrap();
    let server = McpOperator {
        home: home.path().to_path_buf(),
        logins: Arc::new(Logins::new(home.path().to_path_buf(), None, None)),
    };
    (home, server)
}

fn session_as(principal: Option<AuthenticatedPrincipal>) -> Session {
    let session = Session::new();
    if let Some(principal) = principal {
        session.set_state(AUTHENTICATED_PRINCIPAL_KEY, principal.into());
    }
    session
}

type Handler = for<'a> fn(&'a McpOperator, ExecutionContext<'a>) -> Fut<'a>;

async fn call(
    server: &McpOperator,
    session: &Session,
    handler: Handler,
    params: Value,
) -> Result<Value, String> {
    let (tx, _rx) = NotificationSender::bounded(16);
    let logger = McpLogger::new(tx, "mcp-admin-test");
    let ctx = ExecutionContext::new(params, session, &logger);
    match handler(server, ctx).await {
        Ok(output) => Ok(output.into_payload()),
        Err(err) => Err(err.to_string()),
    }
}

#[tokio::test]
async fn every_mcp_tool_refuses_without_the_operator_principal() {
    let (_home, server) = operator_server();
    let tools: [(Handler, Value); 8] = [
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
    let callers = [
        None,
        // The right subject from another source is not the operator token.
        Some(AuthenticatedPrincipal::new("api-key", OPERATOR_PRINCIPAL)),
        Some(AuthenticatedPrincipal::new(
            HTTP_BEARER_PRINCIPAL_SOURCE,
            "chaos-client",
        )),
    ];
    for caller in callers {
        let session = session_as(caller.clone());
        for (handler, params) in &tools {
            let error = call(&server, &session, *handler, params.clone())
                .await
                .unwrap_err();
            assert!(
                error.contains("requires the operator token"),
                "{caller:?}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn the_operator_manages_global_servers() {
    let (home, server) = operator_server();
    let operator = session_as(Some(AuthenticatedPrincipal::new(
        HTTP_BEARER_PRINCIPAL_SOURCE,
        OPERATOR_PRINCIPAL,
    )));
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
