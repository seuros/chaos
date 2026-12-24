//! Explicit human consent for changes that outlive the session.

use crate::chaos::{Session, TurnContext};
use anyhow::{Context, ensure};
use chaos_ipc::api::{McpServerElicitationRequest, McpServerElicitationRequestParams};
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_mcp_runtime::{ElicitationAction, McpRequestId};
use std::time::Duration;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// Show `message` and return only once the user approves exactly that.
/// Fails when nobody can be asked, so unattended sessions never consent.
pub(crate) async fn confirm(
    session: &Session,
    turn: &TurnContext,
    requester: &str,
    subject: &str,
    message: String,
) -> anyhow::Result<()> {
    let policy = session.permission_snapshot(turn).await.approval_policy;
    ensure!(
        match policy {
            ApprovalPolicy::Headless => false,
            ApprovalPolicy::Granular(g) => g.allows_mcp_elicitations(),
            _ => true,
        },
        "human elicitation is unavailable; {subject} denied"
    );
    let params = McpServerElicitationRequestParams {
        process_id: session.conversation_id.to_string(),
        turn_id: Some(turn.sub_id.clone()),
        server_name: requester.into(),
        request: McpServerElicitationRequest::Form {
            meta: None,
            message,
            requested_schema: serde_json::from_value(serde_json::json!({
                "type": "object", "properties": {
                    "approve": {
                        "type": "boolean",
                        "title": "Approve this exact change",
                        "default": false
                    }
                }, "required": ["approve"]
            }))?,
        },
    };
    let response = tokio::time::timeout(
        APPROVAL_TIMEOUT,
        session.request_mcp_server_elicitation(
            turn,
            McpRequestId::String(uuid::Uuid::new_v4().to_string()),
            params,
        ),
    )
    .await
    .with_context(|| format!("{subject} approval timed out; no change made"))?
    .with_context(|| format!("{subject} approval cancelled; no change made"))?;
    ensure!(
        response.action == ElicitationAction::Accept
            && response
                .content
                .as_ref()
                .and_then(|v| v.get("approve"))
                .and_then(serde_json::Value::as_bool)
                == Some(true),
        "{subject} declined; no change made"
    );
    Ok(())
}
