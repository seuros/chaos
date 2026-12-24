//! Runs `chaos.on` handlers at the session's lifecycle events.
//!
//! These add to the command hooks and cannot undo them: either kind may stop
//! a turn, and nothing here can turn a refusal into permission.

use chaos_dtrace::StopOutcome;
use chaos_halluacinate::{HalluacinateHandle, HookVerdict};
use serde_json::{Value, json};

use crate::chaos::{Session, TurnContext};
use crate::protocol::{EventMsg, WarningEvent};
use crate::tools::context::{ToolInvocation, ToolPayload};

fn handler<'a>(session: &'a Session, event: &str) -> Option<&'a HalluacinateHandle> {
    session
        .services
        .halluacinate
        .as_ref()
        .filter(|handle| handle.has_hook(event))
}

pub(crate) fn listens(session: &Session, event: &str) -> bool {
    handler(session, event).is_some()
}

/// `payload` is only built when a script listens.
pub(crate) async fn run(
    session: &Session,
    turn: &TurnContext,
    event: &str,
    payload: impl FnOnce() -> Value,
) -> HookVerdict {
    let Some(handle) = handler(session, event) else {
        return HookVerdict::default();
    };
    let mut payload = payload();
    payload["turn_id"] = json!(turn.sub_id);
    let verdict = handle.dispatch_hook(event, payload).await;
    let failures = verdict
        .errors
        .iter()
        .map(|error| format!("Lua {event} hook failed: {error}"));
    let stopped = verdict
        .stop
        .iter()
        .map(|reason| format!("Lua {event} hook stopped the turn: {reason}"));
    for message in failures.chain(stopped) {
        session
            .send_event(turn, EventMsg::Warning(WarningEvent { message }))
            .await;
    }
    verdict
}

/// Let `stop` handlers extend what the command hooks decided.
pub(crate) async fn run_stop(
    session: &Session,
    turn: &TurnContext,
    payload: impl FnOnce() -> Value,
    outcome: &mut StopOutcome,
) {
    if outcome.should_stop {
        return;
    }
    let verdict = run(session, turn, "stop", payload).await;
    if verdict.stop.is_some() {
        outcome.should_stop = true;
        outcome.should_block = false;
    } else if let Some(prompt) = verdict.resume {
        outcome.should_block = true;
        outcome.continuation_prompt = Some(match outcome.continuation_prompt.take() {
            Some(earlier) => format!("{earlier}\n\n{prompt}"),
            None => prompt,
        });
    }
}

/// Why this tool call must not run. A guard that breaks refuses the call: a
/// bug in it must not open what it protects.
pub(crate) async fn veto(invocation: &ToolInvocation, mutating: bool) -> Option<String> {
    let verdict = run(&invocation.session, &invocation.turn, "before_tool", || {
        tool_payload(invocation, mutating)
    })
    .await;
    verdict.deny.or_else(|| {
        let error = verdict.errors.into_iter().next()?;
        Some(format!("the before_tool hook failed: {error}"))
    })
}

pub(crate) async fn after_tool(
    invocation: &ToolInvocation,
    mutating: bool,
    success: bool,
    duration: std::time::Duration,
    output: &str,
) {
    run(&invocation.session, &invocation.turn, "after_tool", || {
        let mut payload = tool_payload(invocation, mutating);
        payload["success"] = json!(success);
        payload["duration_ms"] = json!(duration.as_millis() as u64);
        payload["output"] = json!(output);
        payload
    })
    .await;
}

fn tool_payload(invocation: &ToolInvocation, mutating: bool) -> Value {
    let mut payload = json!({
        "tool": invocation.tool_name,
        "call_id": invocation.call_id,
        "mutating": mutating,
    });
    let parsed = |text: &str| serde_json::from_str(text).unwrap_or_else(|_| json!(text));
    payload["arguments"] = match &invocation.payload {
        ToolPayload::Function { arguments } => parsed(arguments),
        ToolPayload::Mcp {
            server,
            tool,
            raw_arguments,
        } => {
            payload["server"] = json!(server);
            payload["server_tool"] = json!(tool);
            parsed(raw_arguments)
        }
        ToolPayload::Custom { input } => json!({"input": input}),
        ToolPayload::LocalShell { params } => {
            json!({"command": params.command, "workdir": params.workdir})
        }
        ToolPayload::ToolSearch { arguments } => json!({"query": arguments.query}),
    };
    payload
}
