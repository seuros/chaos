use crate::rate_limits::RateLimitError;
use chaos_client::TransportError;
use rama::http::StatusCode;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ApiError {
    #[error(transparent)]
    Transport(TransportError),
    #[error("api error {status}: {message}")]
    Api { status: StatusCode, message: String },
    #[error("stream error: {0}")]
    Stream(String),
    #[error("context window exceeded")]
    ContextWindowExceeded,
    #[error("Incomplete response: max_output_tokens reached")]
    OutputLimitExceeded {
        usage: Option<Box<chaos_abi::TokenUsage>>,
    },
    #[error("quota exceeded")]
    QuotaExceeded,
    #[error("usage not included")]
    UsageNotIncluded,
    #[error("retryable error: {message}")]
    Retryable {
        message: String,
        delay: Option<Duration>,
    },
    #[error("rate limit: {0}")]
    RateLimit(String),
    #[error("invalid request: {message}")]
    InvalidRequest { message: String },
    #[error("invalid encrypted content: {message}")]
    InvalidEncryptedContent { message: String },
    #[error("server overloaded")]
    ServerOverloaded,
    #[error("service unavailable")]
    ServiceUnavailable,
}

/// Recognize context refusals without treating arbitrary validation failures
/// (notably invalid output limits) as permission to compact the conversation.
pub fn is_context_window_error(error: &serde_json::Value) -> bool {
    if matches!(
        error["code"].as_str(),
        Some("context_length_exceeded" | "input_too_large")
    ) {
        return true;
    }
    let message = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .unwrap_or_default();
    // Grok's subscription proxy can embed the code in the message. vLLM
    // reports a numeric HTTP code instead of a machine-readable error code.
    is_grok_input_error(message)
        || (error["param"] == "input_tokens"
            && message.contains("maximum context length")
            && message.contains("exceeds this limit"))
}

fn is_grok_input_error(message: &str) -> bool {
    message
        .strip_prefix("Failed to start sampling: ")
        .unwrap_or(message)
        .starts_with("[input_too_large]")
}

pub fn is_context_window_body(body: &str) -> bool {
    let body = body.trim();
    is_grok_input_error(body)
        || serde_json::from_str::<serde_json::Value>(body).is_ok_and(|value| {
            is_context_window_error(&value)
                || value.get("error").is_some_and(is_context_window_error)
        })
}

impl From<TransportError> for ApiError {
    fn from(err: TransportError) -> Self {
        if let Some(message) = invalid_encrypted_content_message(&err) {
            Self::InvalidEncryptedContent { message }
        } else if is_chatgpt_backend_outage(&err) {
            Self::ServiceUnavailable
        } else {
            Self::Transport(err)
        }
    }
}

fn invalid_encrypted_content_message(err: &TransportError) -> Option<String> {
    let TransportError::Http {
        body: Some(body), ..
    } = err
    else {
        return None;
    };
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    if value["error"]["code"].as_str() != Some("invalid_encrypted_content") {
        return None;
    }
    Some(
        value["error"]["message"]
            .as_str()
            .unwrap_or("provider rejected encrypted reasoning content")
            .to_owned(),
    )
}

fn is_chatgpt_backend_outage(err: &TransportError) -> bool {
    // Cloudflare can return a blank 404 for valid ChatGPT backend routes during
    // an outage. Provider 404s with a body still carry meaningful API details.
    let TransportError::Http {
        status, url, body, ..
    } = err
    else {
        return false;
    };
    if *status != StatusCode::NOT_FOUND
        || body.as_deref().is_some_and(|body| !body.trim().is_empty())
    {
        return false;
    }

    let Some(url) = url.as_deref() else {
        return false;
    };
    url.strip_prefix(chaos_services::openai::CHATGPT_BACKEND_BASE)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

impl From<RateLimitError> for ApiError {
    fn from(err: RateLimitError) -> Self {
        Self::RateLimit(err.to_string())
    }
}
