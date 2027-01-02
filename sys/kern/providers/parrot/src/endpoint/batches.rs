//! Spool backends — per-provider implementations of [`chaos_abi::SpoolBackend`].

use chaos_abi::Secret;
use chaos_abi::SpoolError;
use chaos_abi::TurnRequest;
use chaos_client::ChaosHttpClient;
use chaos_client::ChaosRequestBuilder;
use rama::http::StatusCode;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub mod anthropic;
pub mod xai;

pub use anthropic::AnthropicSpoolBackend;
pub use xai::XaiSpoolBackend;

struct SpoolClient {
    base_url: String,
    api_key: Secret<String>,
    default_model: String,
    http: ChaosHttpClient,
}

impl SpoolClient {
    fn new(api_key: String, default_model: String, base_url: String) -> Self {
        Self {
            base_url,
            api_key: Secret::new(api_key),
            default_model,
            http: ChaosHttpClient::default_client(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }

    fn model_for(&self, req: &TurnRequest) -> String {
        if req.model.is_empty() {
            self.default_model.clone()
        } else {
            req.model.clone()
        }
    }
}

async fn send_for_text(
    request: ChaosRequestBuilder,
    method: &str,
    url: &str,
) -> Result<String, SpoolError> {
    let resp = request
        .send()
        .await
        .map_err(|e| SpoolError::Other(format!("{method} {url}: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| SpoolError::Other(format!("read body: {e}")))?;
    classify_status(status, &body)?;
    Ok(body)
}

fn decode_json(body: &str) -> Result<Value, SpoolError> {
    serde_json::from_str(body)
        .map_err(|e| SpoolError::Translation(format!("decode: {e}; body={body}")))
}

fn decode_as<T: DeserializeOwned>(value: Value, what: &str) -> Result<T, SpoolError> {
    serde_json::from_value(value)
        .map_err(|e| SpoolError::Translation(format!("decode {what}: {e}")))
}

/// Maps a non-success HTTP status from a spool provider onto a [`SpoolError`].
/// Shared by every provider backend, which classify batch responses identically.
fn classify_status(status: StatusCode, body: &str) -> Result<(), SpoolError> {
    if status.is_success() {
        return Ok(());
    }
    let code = status.as_u16();
    Err(match code {
        401 | 403 => SpoolError::Auth,
        429 => SpoolError::RateLimit { retry_after: None },
        _ => SpoolError::ProviderError {
            status: code,
            message: body.to_string(),
        },
    })
}
