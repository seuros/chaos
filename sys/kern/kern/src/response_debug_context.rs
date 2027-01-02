use base64::Engine;
use chaos_parrot::TransportError;
use chaos_parrot::error::ApiError;
use rama::http::HeaderMap;

pub(crate) const REQUEST_ID_HEADER: &str = "x-request-id";
const OAI_REQUEST_ID_HEADER: &str = "x-oai-request-id";
pub(crate) const CF_RAY_HEADER: &str = "cf-ray";
pub(crate) const AUTH_ERROR_HEADER: &str = "x-openai-authorization-error";
pub(crate) const X_ERROR_JSON_HEADER: &str = "x-error-json";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ResponseDebugContext {
    pub(crate) request_id: Option<String>,
    pub(crate) cf_ray: Option<String>,
    pub(crate) auth_error: Option<String>,
    pub(crate) auth_error_code: Option<String>,
}

pub(crate) fn extract_response_debug_context(transport: &TransportError) -> ResponseDebugContext {
    let mut context = ResponseDebugContext::default();

    let TransportError::Http { headers, .. } = transport else {
        return context;
    };

    let headers = headers.as_ref();
    context.request_id = extract_request_id(headers);
    context.cf_ray = extract_header(headers, CF_RAY_HEADER);
    context.auth_error = extract_header(headers, AUTH_ERROR_HEADER);
    context.auth_error_code = extract_x_error_json_code(headers);

    context
}

pub(crate) fn extract_request_id(headers: Option<&HeaderMap>) -> Option<String> {
    extract_header(headers, REQUEST_ID_HEADER)
        .or_else(|| extract_header(headers, OAI_REQUEST_ID_HEADER))
}

pub(crate) fn extract_header(headers: Option<&HeaderMap>, name: &str) -> Option<String> {
    headers.and_then(|map| {
        map.get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    })
}

pub(crate) fn extract_x_error_json_code(headers: Option<&HeaderMap>) -> Option<String> {
    x_error_json_code(extract_header(headers, X_ERROR_JSON_HEADER)?)
}

fn x_error_json_code(encoded: String) -> Option<String> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let parsed = serde_json::from_slice::<serde_json::Value>(&decoded).ok()?;
    parsed
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn telemetry_transport_error_message(error: &TransportError) -> String {
    match error {
        TransportError::Http { status, .. } => format!("http {}", status.as_u16()),
        TransportError::RetryLimit => "retry limit reached".to_string(),
        TransportError::Timeout => "timeout".to_string(),
        TransportError::Network(err) => err.to_string(),
        TransportError::Build(err) => err.to_string(),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn telemetry_api_error_message(error: &ApiError) -> String {
    match error {
        ApiError::Transport(transport) => telemetry_transport_error_message(transport),
        ApiError::Api { status, .. } => format!("api error {}", status.as_u16()),
        ApiError::Stream(err) => err.to_string(),
        ApiError::ContextWindowExceeded => "context window exceeded".to_string(),
        ApiError::OutputLimitExceeded { .. } => "output limit exceeded".to_string(),
        ApiError::QuotaExceeded => "quota exceeded".to_string(),
        ApiError::UsageNotIncluded => "usage not included".to_string(),
        ApiError::Retryable { .. } => "retryable error".to_string(),
        ApiError::RateLimit(_) => "rate limit".to_string(),
        ApiError::InvalidRequest { .. } => "invalid request".to_string(),
        ApiError::InvalidEncryptedContent { .. } => "invalid encrypted content".to_string(),
        ApiError::ServerOverloaded => "server overloaded".to_string(),
        ApiError::ServiceUnavailable => "service unavailable".to_string(),
    }
}

#[cfg(test)]
mod tests;
