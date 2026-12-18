use std::sync::{Arc, Mutex};

use mcp_host::protocol::types::JsonRpcRequest;
use mcp_host::registry::router::tool_info;
use mcp_host::{AUTHENTICATED_PRINCIPAL_KEY, AuthenticatedPrincipal};

use super::*;

pub(crate) type Handler<S> = for<'a> fn(&'a S, ExecutionContext<'a>) -> Fut<'a>;

struct Probe<S> {
    operator: Arc<S>,
    handler: Handler<S>,
    outcome: Mutex<Option<Result<Value, String>>>,
}

fn run_probed<'a, S: Send + Sync>(probe: &'a Probe<S>, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(async move {
        let outcome = (probe.handler)(&probe.operator, ctx)
            .await
            .map(ToolOutput::into_payload)
            .map_err(|err| err.to_string());
        *probe.outcome.lock().unwrap() = Some(outcome);
        Ok(ToolOutput::text(""))
    })
}

/// Principals reach a handler only through a dispatched request, so run it
/// inside one `tools/call` as `serve --mcp` would.
pub(crate) async fn call<S: Send + Sync + 'static>(
    operator: &Arc<S>,
    caller: &Option<AuthenticatedPrincipal>,
    handler: Handler<S>,
    params: Value,
) -> Result<Value, String> {
    let server = Server::builder("operator-test", "1").build();
    let probe = Arc::new(Probe {
        operator: operator.clone(),
        handler,
        outcome: Mutex::new(None),
    });
    McpToolRouter::new()
        .with_tool(
            tool_info("probe", None, any_object()),
            run_probed::<S>,
            None,
        )
        .register_all(server.tool_registry(), probe.clone())
        .unwrap();
    let initialize = json!({
        "protocolVersion": "2025-11-25",
        "clientInfo": {"name": "operator-test", "version": "1"},
        "capabilities": {}
    });
    server
        .handle_request(
            "operator",
            JsonRpcRequest::new(json!(1), "initialize", Some(initialize)),
        )
        .await;
    server
        .handle_request(
            "operator",
            JsonRpcRequest::notification("notifications/initialized", None),
        )
        .await;
    let request = JsonRpcRequest::new(
        json!(2),
        "tools/call",
        Some(json!({"name": "probe", "arguments": params})),
    );
    let state = caller
        .iter()
        .map(|principal| (AUTHENTICATED_PRINCIPAL_KEY, Value::from(principal.clone())));
    let response = server
        .handle_request_with_request_state("operator", request, state)
        .await
        .unwrap();
    assert!(response.error.is_none(), "{response:?}");
    probe.outcome.lock().unwrap().take().unwrap()
}
