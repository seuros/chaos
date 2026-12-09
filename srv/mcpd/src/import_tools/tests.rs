use super::*;
use mcp_host::{AUTHENTICATED_PRINCIPAL_KEY, AuthenticatedPrincipal, HTTP_BEARER_PRINCIPAL_SOURCE};
use pretty_assertions::assert_eq;
use serde_json::Value;

use crate::operator::OPERATOR_PRINCIPAL;

fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    chaos_kern::test_support::bootstrap_sqlite(home.path()).unwrap();
    home
}

fn session_as(principal: Option<AuthenticatedPrincipal>) -> Session {
    let session = Session::new();
    if let Some(principal) = principal {
        session.set_state(AUTHENTICATED_PRINCIPAL_KEY, principal.into());
    }
    session
}

fn operator() -> Option<AuthenticatedPrincipal> {
    Some(AuthenticatedPrincipal::new(
        HTTP_BEARER_PRINCIPAL_SOURCE,
        OPERATOR_PRINCIPAL,
    ))
}

type Handler = for<'a> fn(&'a ImportOperator, ExecutionContext<'a>) -> Fut<'a>;

async fn call(
    server: &ImportOperator,
    session: &Session,
    handler: Handler,
    params: Value,
) -> Result<Value, String> {
    let (tx, _rx) = NotificationSender::bounded(16);
    let logger = McpLogger::new(tx, "import-test");
    let ctx = ExecutionContext::new(params, session, &logger);
    match handler(server, ctx).await {
        Ok(output) => Ok(output.into_payload()),
        Err(err) => Err(err.to_string()),
    }
}

fn append_params(cwd: &Path, process_id: &str, start_index: u64) -> Value {
    json!({
        "format": import_admin::FORMAT,
        "session": {
            "process_id": process_id,
            "origin": {"agent": "claude-code", "version": "2.1.332"},
            "cwd": cwd,
            "created_at": "2026-12-01T10:00:00Z"
        },
        "start_index": start_index,
        "items": [
            {
                "kind": "user",
                "timestamp": "2026-12-01T10:00:01Z",
                "parts": [{"kind": "text", "text": "hi"}]
            },
            {"kind": "assistant", "timestamp": "2026-12-01T10:00:02Z", "text": "hello"}
        ]
    })
}

#[tokio::test]
async fn every_import_tool_refuses_without_the_operator_principal() {
    let home = home();
    let server = ImportOperator {
        home: home.path().to_path_buf(),
    };
    let cwd = tempfile::tempdir().unwrap();
    let id = ProcessId::new().to_string();
    let callers = [
        None,
        Some(AuthenticatedPrincipal::new("api-key", OPERATOR_PRINCIPAL)),
        Some(AuthenticatedPrincipal::new(
            HTTP_BEARER_PRINCIPAL_SOURCE,
            "someone-else",
        )),
    ];
    let tools: [(Handler, Value); 4] = [
        (capabilities_handler, json!({})),
        (
            status_handler,
            json!({"format": import_admin::FORMAT, "process_id": id}),
        ),
        (append_handler, append_params(cwd.path(), &id, 0)),
        (
            memory_handler,
            json!({
                "format": import_admin::FORMAT,
                "memory": {"cwd": cwd.path(), "id": "m", "content": "c"}
            }),
        ),
    ];
    for caller in callers {
        let session = session_as(caller);
        for (handler, params) in &tools {
            let err = call(&server, &session, *handler, params.clone())
                .await
                .unwrap_err();
            assert!(err.contains("requires the operator token"), "{err}");
        }
    }
    let status = call(
        &server,
        &session_as(operator()),
        status_handler,
        json!({"format": import_admin::FORMAT, "process_id": id}),
    )
    .await
    .unwrap();
    assert_eq!(status, json!({"exists": false, "next_index": 0}));
}

#[tokio::test]
async fn the_operator_imports_and_resumes_a_session() {
    let home = home();
    let server = ImportOperator {
        home: home.path().to_path_buf(),
    };
    let session = session_as(operator());
    let cwd = tempfile::tempdir().unwrap();
    let id = ProcessId::new().to_string();

    let capabilities = call(&server, &session, capabilities_handler, json!({}))
        .await
        .unwrap();
    assert_eq!(capabilities["format"], import_admin::FORMAT);

    let append = |start_index| {
        call(
            &server,
            &session,
            append_handler,
            append_params(cwd.path(), &id, start_index),
        )
    };
    assert_eq!(
        append(0).await.unwrap(),
        json!({"exists": true, "next_index": 2})
    );
    let replay = append(0).await.unwrap_err();
    assert!(replay.contains("continues at index 2"), "{replay}");
    let second = append(2).await.unwrap();
    assert_eq!(second, json!({"exists": true, "next_index": 4}));
}

#[tokio::test]
async fn a_refusal_is_a_bad_request_not_a_failure() {
    let home = home();
    let server = ImportOperator {
        home: home.path().to_path_buf(),
    };
    let cwd = tempfile::tempdir().unwrap();
    let err = call(
        &server,
        &session_as(operator()),
        memory_handler,
        json!({
            "format": import_admin::FORMAT,
            "memory": {"cwd": cwd.path(), "id": "m", "content": "c"}
        }),
    )
    .await
    .unwrap_err();
    assert!(err.starts_with("Invalid arguments:"), "{err}");
    assert!(err.contains("pass a workspace"), "{err}");
}
