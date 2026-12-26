use crate::auth::AuthProvider;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::responses_adapter::ModelsListResponse;
use chaos_abi::AbiModelInfo;
use chaos_client::HttpTransport;
use chaos_client::RequestTelemetry;
use chaos_ipc::openai_models::ModelInfo;
use chaos_ipc::openai_models::ReasoningEffort;
use rama::http::HeaderMap;
use rama::http::Method;
use rama::http::header::ETAG;
use rama::telemetry::tracing::warn;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

pub struct ModelsClient<T: HttpTransport, A: AuthProvider> {
    session: EndpointSession<T, A>,
}

/// The ChatGPT backend publishes full metadata; the API lists model IDs
/// and optional capabilities, just like other OpenAI-compatible endpoints.
#[derive(Debug)]
pub enum ModelCatalog {
    Rich(Vec<ModelInfo>),
    Standard(Vec<AbiModelInfo>),
}

impl<T: HttpTransport, A: AuthProvider> ModelsClient<T, A> {
    pub fn new(transport: T, provider: Provider, auth: A) -> Self {
        Self {
            session: EndpointSession::new(transport, provider, auth),
        }
    }

    pub fn with_telemetry(self, request: Option<Arc<dyn RequestTelemetry>>) -> Self {
        Self {
            session: self.session.with_request_telemetry(request),
        }
    }

    fn path() -> &'static str {
        "models"
    }

    fn append_client_version_query(req: &mut chaos_client::Request, client_version: &str) {
        let separator = if req.url.contains('?') { '&' } else { '?' };
        req.url = format!("{}{}client_version={client_version}", req.url, separator);
    }

    pub async fn list_models(
        &self,
        client_version: &str,
        extra_headers: HeaderMap,
    ) -> Result<(ModelCatalog, Option<String>), ApiError> {
        let resp = self
            .session
            .execute_with(
                Method::GET,
                Self::path(),
                extra_headers,
                /*body*/ None,
                |req| {
                    Self::append_client_version_query(req, client_version);
                },
            )
            .await?;

        let header_etag = resp
            .headers
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string);

        let models = decode_catalog(&resp.body)
            .map_err(|e| ApiError::Stream(format!("failed to decode models response: {e}")))?;

        Ok((models, header_etag))
    }
}

#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "a `models` catalog or a `data` list of model IDs"
)]
enum CatalogResponse {
    Rich { models: Vec<Value> },
    Standard(ModelsListResponse),
}

#[derive(Deserialize)]
struct CatalogEffort {
    effort: String,
    #[serde(rename = "description")]
    _description: String,
}

fn is_known_effort(name: &str) -> bool {
    ReasoningEffort::deserialize(serde::de::value::StrDeserializer::<serde_json::Error>::new(
        name,
    ))
    .is_ok()
}

fn decode_catalog(body: &[u8]) -> serde_json::Result<ModelCatalog> {
    let entries = match serde_json::from_slice(body)? {
        CatalogResponse::Standard(response) => return Ok(ModelCatalog::Standard(response.data)),
        CatalogResponse::Rich { models } => models,
    };
    // Only the rich catalog may advertise efforts this client cannot send.
    let mut models = Vec::with_capacity(entries.len());
    for mut wire in entries {
        let slug = wire
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut dropped_choice = false;
        if let Some(Value::Array(choices)) = wire.get_mut("supported_reasoning_levels") {
            let mut recognized = Vec::with_capacity(choices.len());
            for choice in std::mem::take(choices) {
                let entry = CatalogEffort::deserialize(&choice)?;
                if is_known_effort(&entry.effort) {
                    recognized.push(choice);
                } else {
                    warn!(
                        model = %slug, effort = %entry.effort,
                        "ignoring unknown catalog reasoning effort"
                    );
                    dropped_choice = true;
                }
            }
            *choices = recognized;
        }
        let mut dropped_default = false;
        if let Some(default) = wire.get_mut("default_reasoning_level")
            && let Some(name) = default.as_str()
            && !is_known_effort(name)
        {
            warn!(
                model = %slug, effort = %name,
                "ignoring unknown catalog default reasoning effort"
            );
            *default = Value::Null;
            dropped_default = true;
        }

        let mut info: ModelInfo = serde_json::from_value(wire)?;
        let choices = &info.supported_reasoning_levels;
        if choices.is_empty() && (dropped_choice || dropped_default) {
            warn!(model = %info.slug, "skipping catalog model with no usable reasoning efforts");
            continue;
        }
        if dropped_default {
            // Match the runtime's lower-middle choice, without synthesizing `none`.
            info.default_reasoning_level = Some(choices[(choices.len() - 1) / 2].effort);
        }
        models.push(info);
    }
    Ok(ModelCatalog::Rich(models))
}

#[cfg(test)]
mod tests;
