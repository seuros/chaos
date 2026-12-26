use super::*;
use crate::provider::RetryConfig;
use chaos_client::Request;
use chaos_client::Response;
use chaos_client::StreamResponse;
use chaos_client::TransportError;
use chaos_ipc::openai_models::InputModality;
use chaos_ipc::openai_models::ModelPreset;
use chaos_ipc::openai_models::ReasoningEffort;
use chaos_ipc::openai_models::ReasoningEffortPreset;
use chaos_test_fixtures::TEST_MODEL;
use pretty_assertions::assert_eq;
use rama::http::HeaderMap;
use rama::http::StatusCode;
use serde_json::json;
use std::assert_matches;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone)]
struct CapturingTransport {
    last_request: Arc<Mutex<Option<Request>>>,
    body: serde_json::Value,
    etag: Option<String>,
}

impl Default for CapturingTransport {
    fn default() -> Self {
        Self {
            last_request: Arc::new(Mutex::new(None)),
            body: json!({"models": []}),
            etag: None,
        }
    }
}

impl HttpTransport for CapturingTransport {
    async fn execute(&self, req: Request) -> Result<Response, TransportError> {
        *self.last_request.lock().unwrap() = Some(req);
        let body = serde_json::to_vec(&self.body).unwrap();
        let mut headers = HeaderMap::new();
        if let Some(etag) = &self.etag {
            headers.insert(ETAG, etag.parse().unwrap());
        }
        Ok(Response {
            status: StatusCode::OK,
            headers,
            body: body.into(),
        })
    }

    async fn stream(&self, _req: Request) -> Result<StreamResponse, TransportError> {
        Err(TransportError::Build("stream should not run".to_string()))
    }
}

#[derive(Clone, Default)]
struct DummyAuth;

impl AuthProvider for DummyAuth {
    fn bearer_token(&self) -> Option<String> {
        None
    }
}

fn provider(base_url: &str) -> Provider {
    Provider {
        egress: None,
        name: "test".to_string(),
        base_url: base_url.to_string(),
        query_params: None,
        headers: HeaderMap::new(),
        retry: RetryConfig {
            max_attempts: 1,
            base_delay: Duration::from_millis(1),
            retry_429: false,
            retry_5xx: true,
            retry_transport: true,
        },
        stream_idle_timeout: Duration::from_secs(1),
    }
}

async fn list_rich_models(transport: CapturingTransport) -> (Vec<ModelInfo>, Option<String>) {
    let client = ModelsClient::new(
        transport,
        provider("https://example.com/api/chaos"),
        DummyAuth,
    );
    let (ModelCatalog::Rich(models), etag) = client
        .list_models("0.99.0", HeaderMap::new())
        .await
        .expect("request should succeed")
    else {
        panic!("expected rich catalog");
    };
    (models, etag)
}

#[tokio::test]
async fn appends_client_version_query() {
    let transport = CapturingTransport::default();
    let (models, _) = list_rich_models(transport.clone()).await;
    assert_eq!(models.len(), 0);

    let url = transport
        .last_request
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .url
        .clone();
    assert_eq!(
        url,
        "https://example.com/api/chaos/models?client_version=0.99.0"
    );
}

fn wire_model(slug: &str) -> serde_json::Value {
    json!({
        "slug": slug,
        "display_name": slug,
        "description": "desc",
        "default_reasoning_level": "medium",
        "supported_reasoning_levels": [{"effort": "medium", "description": "medium"}],
        "shell_type": "shell_command",
        "input_modalities": ["text", "image"],
        "visibility": "list",
        "minimal_client_version": [0, 99, 0],
        "supported_in_api": true,
        "priority": 1,
        "upgrade": null,
        "base_instructions": "base instructions",
        "supports_reasoning_summaries": false,
        "support_verbosity": false,
        "default_verbosity": null,
        "apply_patch_tool_type": null,
        "truncation_policy": {"mode": "bytes", "limit": 10_000},
        "supports_parallel_tool_calls": false,
        "supports_image_detail_original": false,
        "context_window": 272_000,
        "experimental_supported_tools": [],
    })
}

#[tokio::test]
async fn parses_models_response() {
    let mut mixed = wire_model(TEST_MODEL);
    mixed["input_modalities"] = json!(["text", "image", "audio", "video"]);
    let mut unsupported = wire_model("unsupported-input");
    unsupported["input_modalities"] = json!(["video", "future-modality"]);
    let legacy = wire_model("legacy-model");

    let (models, _) = list_rich_models(CapturingTransport {
        body: json!({"models": [mixed, unsupported, legacy]}),
        ..Default::default()
    })
    .await;

    assert_eq!(models.len(), 3);
    assert_eq!(models[0].slug, TEST_MODEL);
    assert_eq!(models[0].supported_in_api, true);
    assert_eq!(models[0].priority, 1);
    assert_eq!(
        models[0].input_modalities,
        [
            InputModality::Text,
            InputModality::Image,
            InputModality::Audio
        ]
    );
    assert!(models[1].input_modalities.is_empty());
    assert_eq!(
        models[2].input_modalities,
        [InputModality::Text, InputModality::Image]
    );
}

#[tokio::test]
async fn keeps_models_and_known_choices_when_a_catalog_effort_is_unknown() {
    let legacy = wire_model("legacy-model");
    let mut astra = wire_model("gpt-6.3-astra");
    astra["default_reasoning_level"] = json!("persistent");
    astra["supported_reasoning_levels"] = json!([
        {"effort": "low", "description": "low"},
        {"effort": "medium", "description": "medium"},
        {"effort": "persistent", "description": "persistent"},
        {"effort": "high", "description": "high"},
    ]);
    let mut unknown_only = wire_model("unknown-only");
    unknown_only["default_reasoning_level"] = json!("persistent");
    unknown_only["supported_reasoning_levels"] =
        json!([{"effort": "persistent", "description": "persistent"}]);
    let mut legitimately_empty = wire_model("no-efforts");
    legitimately_empty["default_reasoning_level"] = Value::Null;
    legitimately_empty["supported_reasoning_levels"] = json!([]);
    let (models, _) = list_rich_models(CapturingTransport {
        body: json!({"models": [legacy, unknown_only, astra, legitimately_empty]}),
        ..Default::default()
    })
    .await;
    assert_eq!(models.len(), 3);
    assert_eq!(models[0].slug, "legacy-model");
    assert_eq!(
        models[0].default_reasoning_level,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(models[1].slug, "gpt-6.3-astra");
    assert_eq!(
        models[1].default_reasoning_level,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(
        ModelPreset::from(models[1].clone()).default_reasoning_effort,
        ReasoningEffort::Medium
    );
    assert_eq!(
        models[1].supported_reasoning_levels,
        [
            ReasoningEffortPreset {
                effort: ReasoningEffort::Low,
                description: "low".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::Medium,
                description: "medium".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::High,
                description: "high".to_string(),
            },
        ]
    );
    assert_eq!(models[2].slug, "no-efforts");
    assert_eq!(models[2].default_reasoning_level, None);
    assert!(models[2].supported_reasoning_levels.is_empty());
}

#[test]
fn standard_catalog_uses_declared_capabilities_and_rejects_malformed_entries() {
    let body = json!({"object": "list", "data": [
        {"id": "unlisted", "capabilities": {"chat": false}},
        {"id": "chat", "context_window": 128000, "capabilities": {"vision": true}}
    ]});
    let ModelCatalog::Standard(models) = decode_catalog(body.to_string().as_bytes()).unwrap()
    else {
        panic!("expected standard catalog");
    };
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "chat");
    assert_eq!(models[0].max_input_tokens, Some(128000));
    assert!(models[0].supports_images);

    for invalid in [
        json!({}),
        json!({"data": [{}]}),
        json!({"data": [{"id": 42}]}),
    ] {
        assert!(decode_catalog(invalid.to_string().as_bytes()).is_err());
    }
}

#[test]
fn rejects_malformed_catalog_reasoning_efforts() {
    for (field, invalid) in [
        ("default_reasoning_level", json!(123)),
        ("supported_reasoning_levels", json!(null)),
        (
            "supported_reasoning_levels",
            json!([{"effort": 123, "description": "invalid"}]),
        ),
        (
            "supported_reasoning_levels",
            json!([{"effort": "persistent", "description": 123}]),
        ),
    ] {
        let mut malformed = wire_model(TEST_MODEL);
        malformed[field] = invalid;
        let body = json!({"models": [malformed]}).to_string();
        assert!(
            decode_catalog(body.as_bytes()).is_err(),
            "accepted malformed {field}"
        );
    }
    assert!(serde_json::from_str::<ReasoningEffort>(r#""persistent""#).is_err());
}

#[tokio::test]
async fn rejects_non_string_input_modality() {
    let mut malformed = wire_model(TEST_MODEL);
    malformed["input_modalities"] = json!(["text", 1]);
    let client = ModelsClient::new(
        CapturingTransport {
            body: json!({"models": [malformed]}),
            ..Default::default()
        },
        provider("https://example.com/api/chaos"),
        DummyAuth,
    );
    assert_matches!(
        client.list_models("0.99.0", HeaderMap::new()).await,
        Err(ApiError::Stream(_))
    );
}

#[tokio::test]
async fn list_models_includes_etag() {
    let transport = CapturingTransport {
        etag: Some("\"abc\"".to_string()),
        ..Default::default()
    };

    let (models, etag) = list_rich_models(transport).await;
    assert_eq!(models.len(), 0);
    assert_eq!(etag, Some("\"abc\"".to_string()));
}
