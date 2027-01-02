use std::sync::Arc;

use mcp_host::{AUTHENTICATED_PRINCIPAL_KEY, AuthenticatedPrincipal, HTTP_BEARER_PRINCIPAL_SOURCE};

use super::*;

pub(crate) type Handler<S> = for<'a> fn(&'a S, ExecutionContext<'a>) -> Fut<'a>;

/// A chaos home with its runtime database in place.
pub(crate) fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    chaos_kern::test_support::bootstrap_sqlite(home.path()).unwrap();
    home
}

/// The principal the operator token authenticates as.
pub(crate) fn operator() -> Option<AuthenticatedPrincipal> {
    Some(AuthenticatedPrincipal::new(
        HTTP_BEARER_PRINCIPAL_SOURCE,
        OPERATOR_PRINCIPAL,
    ))
}

/// Run `handler` with the principal a dispatched request would carry.
pub(crate) async fn call<S>(
    operator: &Arc<S>,
    caller: &Option<AuthenticatedPrincipal>,
    handler: Handler<S>,
    params: Value,
) -> Result<Value, String> {
    let logger = Server::builder("operator-test", "1")
        .build()
        .logger_for_session("operator");
    let state = caller
        .iter()
        .map(|principal| (AUTHENTICATED_PRINCIPAL_KEY, Value::from(principal.clone())));
    let session = Session::with_id("operator").with_request_state(state);
    handler(operator, ExecutionContext::new(params, &session, &logger))
        .await
        .map(ToolOutput::into_payload)
        .map_err(|err| err.to_string())
}

/// Assert every tool refuses a caller who is not the operator token's principal.
pub(crate) async fn assert_refuses_non_operators<S>(
    server: &Arc<S>,
    other_subject: &str,
    tools: &[(Handler<S>, Value)],
) {
    let callers = [
        None,
        // The right subject from another source is not the operator token.
        Some(AuthenticatedPrincipal::new("api-key", OPERATOR_PRINCIPAL)),
        Some(AuthenticatedPrincipal::new(
            HTTP_BEARER_PRINCIPAL_SOURCE,
            other_subject,
        )),
    ];
    for caller in callers {
        for (handler, params) in tools {
            let error = call(server, &caller, *handler, params.clone())
                .await
                .unwrap_err();
            assert!(
                error.contains("requires the operator token"),
                "{caller:?}: {error}"
            );
        }
    }
}
