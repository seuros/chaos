use std::sync::Arc;

use crate::outgoing_message::ErrorData;
use chaos_ipc::ProcessId;
use chaos_ipc::approvals::ElicitationAction as CoreElicitationAction;
use chaos_ipc::approvals::ElicitationRequest as CoreElicitationRequest;
use chaos_ipc::approvals::ElicitationRequestEvent;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::ReviewDecision;
use chaos_kern::Process;
use mcp_host::protocol::types::RequestId;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::future::Future;
use tracing::error;

use crate::outgoing_message::OutgoingMessageSender;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalElicitationAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct ApprovalElicitationResponse {
    pub action: ApprovalElicitationAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl ApprovalElicitationResponse {
    pub(crate) fn review_decision(&self) -> ReviewDecision {
        match self.action {
            ApprovalElicitationAction::Accept => ReviewDecision::Approved,
            ApprovalElicitationAction::Decline | ApprovalElicitationAction::Cancel => {
                ReviewDecision::Denied
            }
        }
    }

    pub(crate) fn core_action(&self) -> CoreElicitationAction {
        match self.action {
            ApprovalElicitationAction::Accept => CoreElicitationAction::Accept,
            ApprovalElicitationAction::Decline => CoreElicitationAction::Decline,
            ApprovalElicitationAction::Cancel => CoreElicitationAction::Cancel,
        }
    }

    fn decline() -> Self {
        Self {
            action: ApprovalElicitationAction::Decline,
            content: None,
            meta: None,
        }
    }

    fn cancel() -> Self {
        Self {
            action: ApprovalElicitationAction::Cancel,
            content: None,
            meta: None,
        }
    }
}

pub(crate) type ElicitationResponseReceiver =
    tokio::sync::oneshot::Receiver<Result<Value, ErrorData>>;

pub(crate) enum CreateFormElicitationError {
    InvalidParams,
    Unsupported,
}

#[derive(Deserialize)]
struct FormParams {
    message: String,
    #[serde(rename = "requestedSchema")]
    schema: Value,
    #[serde(rename = "_meta")]
    meta: Option<serde_json::Map<String, Value>>,
}

pub(crate) async fn create_form_elicitation_request<P: Serialize>(
    outgoing: &OutgoingMessageSender,
    request_id: RequestId,
    params: &P,
    params_label: &str,
) -> Result<ElicitationResponseReceiver, CreateFormElicitationError> {
    let params: FormParams = match serde_json::to_value(params).and_then(serde_json::from_value) {
        Ok(value) => value,
        Err(err) => {
            let message = format!("Failed to serialize {params_label}: {err}");
            // Do not manufacture a second tools/call response. The approval
            // path must submit a denial even when local serialization fails.
            error!(?request_id, "{message}");
            return Err(CreateFormElicitationError::InvalidParams);
        }
    };

    if !outgoing.supports_form_elicitation() {
        error!("client does not support form elicitation");
        return Err(CreateFormElicitationError::Unsupported);
    }

    Ok(outgoing.request_form(params.message, params.schema, params.meta))
}

pub(crate) async fn decode_approval_elicitation_response(
    receiver: ElicitationResponseReceiver,
    response_label: &str,
) -> ApprovalElicitationResponse {
    let value = match receiver.await {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            error!("elicitation request failed: {err:?}");
            return ApprovalElicitationResponse::decline();
        }
        Err(err) => {
            error!("request failed: {err:?}");
            return ApprovalElicitationResponse::decline();
        }
    };

    serde_json::from_value::<ApprovalElicitationResponse>(value).unwrap_or_else(|err| {
        error!("failed to deserialize {response_label}: {err}");
        ApprovalElicitationResponse::decline()
    })
}

pub(crate) async fn create_approval_elicitation_or_deny<P, F, Fut>(
    outgoing: &OutgoingMessageSender,
    request_id: RequestId,
    params: &P,
    params_label: &str,
    on_unsupported: F,
) -> Option<ElicitationResponseReceiver>
where
    P: Serialize,
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
{
    match create_form_elicitation_request(outgoing, request_id, params, params_label).await {
        Ok(receiver) => Some(receiver),
        Err(_) => {
            on_unsupported().await;
            None
        }
    }
}

pub(crate) fn spawn_approval_response_handler<F, Fut>(
    receiver: ElicitationResponseReceiver,
    response_label: &'static str,
    submit_decision: F,
) where
    F: FnOnce(ReviewDecision) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let response = decode_approval_elicitation_response(receiver, response_label).await;
        submit_decision(response.review_decision()).await;
    });
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum ForwardedElicitationRequestParams {
    Form {
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
        message: String,
        #[serde(rename = "requestedSchema")]
        requested_schema: Value,
    },
    Url {
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
        message: String,
        url: String,
        #[serde(rename = "elicitationId", skip_serializing_if = "Option::is_none")]
        elicitation_id: Option<String>,
    },
}

impl ForwardedElicitationRequestParams {
    fn from_protocol_request(request: CoreElicitationRequest) -> Self {
        match request {
            CoreElicitationRequest::Form {
                meta,
                message,
                requested_schema,
            } => Self::Form {
                meta,
                message,
                requested_schema,
            },
            CoreElicitationRequest::Url {
                meta,
                message,
                url,
                elicitation_id,
            } => Self::Url {
                meta,
                message,
                url,
                elicitation_id,
            },
        }
    }

    fn is_supported_by(&self, outgoing: &OutgoingMessageSender) -> bool {
        match self {
            Self::Form { .. } => outgoing.supports_form_elicitation(),
            Self::Url { .. } => outgoing.supports_url_elicitation(),
        }
    }
}

pub(crate) async fn handle_mcp_server_elicitation_request(
    request: ElicitationRequestEvent,
    outgoing: Arc<OutgoingMessageSender>,
    process: Arc<Process>,
    process_id: ProcessId,
) {
    let params = ForwardedElicitationRequestParams::from_protocol_request(request.request);
    if !params.is_supported_by(outgoing.as_ref()) {
        error!(
            server_name = request.server_name,
            request_id = ?request.id,
            "client does not support requested elicitation mode; cancelling request"
        );
        submit_resolve_elicitation(
            request.server_name,
            request.id,
            ApprovalElicitationResponse::cancel(),
            process,
        )
        .await;
        return;
    }

    let server_name = request.server_name;
    let request_id = request.id;
    let on_response = match params {
        ForwardedElicitationRequestParams::Form {
            meta,
            message,
            requested_schema,
        } => match decode_meta(meta) {
            Ok(meta) => outgoing.request_form(message, requested_schema, meta),
            Err(error) => {
                error!(%error, "invalid forwarded elicitation metadata");
                submit_resolve_elicitation(
                    server_name,
                    request_id,
                    ApprovalElicitationResponse::cancel(),
                    process,
                )
                .await;
                return;
            }
        },
        ForwardedElicitationRequestParams::Url {
            meta,
            message,
            url,
            elicitation_id,
        } => match decode_meta(meta) {
            Ok(meta) => outgoing.request_url(
                process_id,
                server_name.clone(),
                elicitation_id,
                message,
                url,
                meta,
            ),
            Err(error) => {
                error!(%error, "invalid forwarded elicitation metadata");
                submit_resolve_elicitation(
                    server_name,
                    request_id,
                    ApprovalElicitationResponse::cancel(),
                    process,
                )
                .await;
                return;
            }
        },
    };

    tokio::spawn(async move {
        on_mcp_server_elicitation_response(server_name, request_id, on_response, process).await;
    });
}

pub(crate) async fn handle_mcp_server_elicitation_complete(
    process_id: ProcessId,
    server_name: String,
    elicitation_id: String,
    outgoing: Arc<OutgoingMessageSender>,
) {
    outgoing.complete_url(process_id, server_name, elicitation_id);
}

fn decode_meta(
    meta: Option<Value>,
) -> Result<Option<serde_json::Map<String, Value>>, &'static str> {
    match meta {
        None => Ok(None),
        Some(Value::Object(meta)) => Ok(Some(meta)),
        Some(_) => Err("_meta must be an object"),
    }
}

async fn on_mcp_server_elicitation_response(
    server_name: String,
    request_id: chaos_ipc::mcp::RequestId,
    receiver: tokio::sync::oneshot::Receiver<Result<Value, ErrorData>>,
    process: Arc<Process>,
) {
    let response = match receiver.await {
        Ok(Ok(value)) => serde_json::from_value::<ApprovalElicitationResponse>(value)
            .unwrap_or_else(|err| {
                error!(
                    error = %err,
                    server_name,
                    request_id = ?request_id,
                    "failed to deserialize elicitation response"
                );
                ApprovalElicitationResponse::decline()
            }),
        Ok(Err(err)) => {
            error!(
                error = ?err,
                server_name,
                request_id = ?request_id,
                "elicitation request failed with client error"
            );
            ApprovalElicitationResponse::decline()
        }
        Err(err) => {
            error!(
                error = ?err,
                server_name,
                request_id = ?request_id,
                "elicitation request failed"
            );
            ApprovalElicitationResponse::decline()
        }
    };

    submit_resolve_elicitation(server_name, request_id, response, process).await;
}

async fn submit_resolve_elicitation(
    server_name: String,
    request_id: chaos_ipc::mcp::RequestId,
    response: ApprovalElicitationResponse,
    process: Arc<Process>,
) {
    if let Err(err) = process
        .submit(Op::ResolveElicitation {
            server_name,
            request_id,
            decision: response.core_action(),
            content: response.content,
            meta: response.meta,
        })
        .await
    {
        error!("failed to submit ResolveElicitation: {err}");
    }
}

#[cfg(test)]
mod tests;
