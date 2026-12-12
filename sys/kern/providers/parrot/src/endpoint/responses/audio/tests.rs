use super::splice;
use crate::auth::AuthProvider;
use crate::common::ResponsesApiRequest;
use crate::endpoint::responses::{ResponsesClient, ResponsesOptions};
use crate::error::ApiError;
use crate::provider::Provider;
use chaos_client::{Egress, HttpTransport, Request, Response, StreamResponse, TransportError};
use chaos_services::openai::CHATGPT_BACKEND_BASE;
use serde_json::{Value, json};

const NONCE: &str = "0123456789ab4def";
const LIVE: &str = "[audio clip: intro, id old.wav, 1.0s, id 0123456789ab4def]";
const STALE: &str = "[audio clip: stale.wav, 1.0s, id 123456789abc4def]";
const URL: &str = "data:audio/wav;base64,AAAA";

fn text(value: &str) -> Value {
    json!({"type": "input_text", "text": value})
}

fn message(role: &str, content: Vec<Value>) -> Value {
    json!({"type": "message", "role": role, "content": content})
}

#[test]
fn replaces_only_the_live_user_text_placeholder_in_place() {
    let mut body = json!({"input": [
        message("user", vec![
            text(STALE),
            text(&format!("Quote: {LIVE}")),
            json!({"type": "output_text", "text": LIVE}),
        ]),
        message("developer", vec![text(LIVE)]),
        message("assistant", vec![text(LIVE)]),
        message("user", vec![
            text("before"),
            text(LIVE),
            json!({"type": "input_image", "image_url": "https://example.test/image.png"}),
            text("after"),
        ]),
        {"type": "function_call_output", "call_id": "call_1", "output": LIVE},
    ]});
    let mut expected = body.clone();
    expected["input"][3]["content"][1] = json!({"type": "input_audio", "audio_url": URL});

    splice(&mut body, NONCE, URL.to_string()).unwrap();

    assert_eq!(body, expected);
}

#[test]
fn fails_without_mutating_the_body_on_missing_or_duplicate_placeholder() {
    for (input, error) in [
        (
            vec![
                message("user", vec![text(STALE)]),
                message("assistant", vec![text(LIVE)]),
            ],
            "missing Responses audio placeholder",
        ),
        (
            vec![message("user", vec![text(LIVE), text(LIVE)])],
            "duplicate Responses audio placeholder nonce",
        ),
        (
            vec![
                message("user", vec![text(LIVE)]),
                message("user", vec![text(LIVE)]),
            ],
            "duplicate Responses audio placeholder nonce",
        ),
    ] {
        let mut body = json!({"input": input});
        let original = body.clone();
        assert_eq!(splice(&mut body, NONCE, URL.to_string()), Err(error));
        assert_eq!(body, original);
    }
}

struct NoAuth;

impl AuthProvider for NoAuth {
    fn bearer_token(&self) -> Option<String> {
        None
    }
}

struct TestTransport(Option<Value>);

impl HttpTransport for TestTransport {
    async fn execute(&self, _request: Request) -> Result<Response, TransportError> {
        panic!("unexpected non-streaming request");
    }

    async fn stream(&self, request: Request) -> Result<StreamResponse, TransportError> {
        let expected = self.0.as_ref().expect("request must not reach transport");
        let body = request
            .body_bytes
            .expect("request must have an encoded body");
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(&body, expected);
        Err(TransportError::Build("fake transport reached".into()))
    }
}

fn request(store: bool) -> ResponsesApiRequest {
    ResponsesApiRequest {
        model: "test-model".into(),
        instructions: String::new(),
        input: serde_json::from_value(json!([message("user", vec![text(LIVE)])])).unwrap(),
        tools: vec![],
        tool_choice: "auto".into(),
        parallel_tool_calls: false,
        reasoning: None,
        store,
        stream: true,
        include: vec![],
        service_tier: None,
        prompt_cache_key: None,
        text: None,
        max_output_tokens: None,
    }
}

fn provider(base_url: &str, egress: bool) -> Provider {
    let mut provider =
        Provider::from_base_url_with_default_streaming_config("test", base_url.into(), false);
    if egress {
        provider.egress = Some(Egress::parse("https://gateway.example.test/egress").unwrap());
    }
    provider
}

#[tokio::test]
async fn live_audio_requires_a_direct_non_storing_chatgpt_route() {
    let wrong_path = format!("{CHATGPT_BACKEND_BASE}/other");
    for (base_url, store, egress) in [
        ("https://api.openai.com/v1", false, false),
        (wrong_path.as_str(), false, false),
        (CHATGPT_BACKEND_BASE, true, false),
        (CHATGPT_BACKEND_BASE, false, true),
    ] {
        let client = ResponsesClient::new(TestTransport(None), provider(base_url, egress), NoAuth);
        let options = ResponsesOptions {
            audio_clips: vec![(NONCE.into(), URL.into())],
            ..Default::default()
        };
        let result = client.stream_request(request(store), options).await;
        assert!(
            matches!(result, Err(ApiError::Stream(message)) if message == "unsupported audio destination"),
            "expected rejection for {base_url} (store={store}, egress={egress})",
        );
    }
}

#[tokio::test]
async fn rejects_multiple_live_clips_before_transport() {
    let client = ResponsesClient::new(
        TestTransport(None),
        provider(CHATGPT_BACKEND_BASE, false),
        NoAuth,
    );
    for second_nonce in [NONCE, "123456789abc4def"] {
        let options = ResponsesOptions {
            audio_clips: vec![
                (NONCE.into(), URL.into()),
                (second_nonce.into(), URL.into()),
            ],
            ..Default::default()
        };
        let result = client.stream_request(request(false), options).await;
        assert!(
            matches!(result, Err(ApiError::Stream(message)) if message == "at most one Responses audio clip may be sent per request"),
        );
    }
}

#[tokio::test]
async fn sends_audio_on_the_allowed_route_and_keeps_audio_free_requests_unchanged() {
    let direct = format!("{CHATGPT_BACKEND_BASE}/");
    for (base_url, store, egress, live_audio) in [
        (direct.as_str(), false, false, true),
        ("https://api.openai.com/v1", true, true, false),
    ] {
        let request = request(store);
        let mut expected = serde_json::to_value(&request).unwrap();
        let mut options = ResponsesOptions::default();
        if live_audio {
            options.audio_clips.push((NONCE.into(), URL.into()));
            expected["input"][0]["content"][0] = json!({"type": "input_audio", "audio_url": URL});
        }
        let client = ResponsesClient::new(
            TestTransport(Some(expected)),
            provider(base_url, egress),
            NoAuth,
        );
        let result = client.stream_request(request, options).await;
        assert!(
            matches!(result, Err(ApiError::Transport(TransportError::Build(message))) if message == "fake transport reached"),
            "expected request to reach fake transport for {base_url} (live_audio={live_audio})",
        );
    }
}
