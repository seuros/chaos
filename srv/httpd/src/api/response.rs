use rama::http::{Body, HeaderValue, Response, StatusCode};

use super::INTERNAL_SERVER_ERROR;
use crate::ingress::BodyError;
use crate::protocol::{ApiErrorResponse, HealthResponse};

pub(super) fn handle_health() -> Response {
    json_response(
        StatusCode::OK,
        &HealthResponse {
            status: "ok",
            version: chaos_ipc::product::CHAOS_VERSION,
        },
    )
}

/// Return the same sanitized execution failure with caller correlation.
pub(super) fn execution_error_response(
    process_id: chaos_ipc::ProcessId,
    caller_session_id: Option<String>,
    conversation_id: String,
) -> Response {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &ApiErrorResponse::error(INTERNAL_SERVER_ERROR)
            .with_process_id(process_id)
            .with_caller_fields(caller_session_id, Some(conversation_id)),
    )
}

/// Preserve the legacy timeout status for body-read deadlines.
pub(super) fn body_error_response(error: BodyError) -> Response {
    let body = if matches!(error, BodyError::Deadline) {
        ApiErrorResponse::timeout(error.message())
    } else {
        ApiErrorResponse::error(error.message())
    };
    json_response(error.status(), &body)
}

/// 405 response with the correct `Allow` header.
pub(super) fn method_not_allowed(allowed: &'static str) -> Response {
    let mut response = json_response(
        StatusCode::METHOD_NOT_ALLOWED,
        &ApiErrorResponse::error("method not allowed"),
    );
    response
        .headers_mut()
        .insert("allow", HeaderValue::from_static(allowed));
    response
}

pub(crate) fn json_response<T: serde::Serialize>(status: StatusCode, body: &T) -> Response {
    let json = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(json));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    response
}
