use super::*;
use crate::common::RawMemory;
use crate::common::RawMemoryMetadata;
use crate::endpoint::test_support::DummyAuth;
use crate::endpoint::test_support::provider;
use chaos_client::Request;
use chaos_client::Response;
use chaos_client::StreamResponse;
use chaos_client::TransportError;
use chaos_test_fixtures::TEST_MODEL;
use pretty_assertions::assert_eq;
use rama::http::HeaderMap;
use rama::http::Method;
use rama::http::StatusCode;
use serde_json::json;
use std::sync::Arc;
use std::sync::Mutex;

#[derive(Clone)]
struct CapturingTransport {
    last_request: Arc<Mutex<Option<Request>>>,
    response_body: Arc<Vec<u8>>,
}

impl CapturingTransport {
    fn new(response_body: Vec<u8>) -> Self {
        Self {
            last_request: Arc::new(Mutex::new(None)),
            response_body: Arc::new(response_body),
        }
    }
}

impl HttpTransport for CapturingTransport {
    async fn execute(&self, req: Request) -> Result<Response, TransportError> {
        *self.last_request.lock().expect("lock request store") = Some(req);
        Ok(Response {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: self.response_body.as_ref().clone().into(),
        })
    }

    async fn stream(&self, _req: Request) -> Result<StreamResponse, TransportError> {
        Err(TransportError::Build("stream should not run".to_string()))
    }
}

#[tokio::test]
async fn summarize_input_posts_expected_payload_and_parses_output() {
    let transport = CapturingTransport::new(
        serde_json::to_vec(&json!({
            "output": [
                {
                    "trace_summary": "raw summary",
                    "memory_summary": "memory summary"
                }
            ]
        }))
        .expect("serialize response"),
    );
    let client = MemoriesClient::new(
        transport.clone(),
        provider("https://example.com/api/chaos"),
        DummyAuth,
    );

    let input = MemorySummarizeInput {
        model: TEST_MODEL.to_string(),
        raw_memories: vec![RawMemory {
            id: "trace-1".to_string(),
            metadata: RawMemoryMetadata {
                source_path: "/tmp/trace.json".to_string(),
            },
            items: vec![json!({"type": "message", "role": "user", "content": []})],
        }],
        reasoning: None,
    };

    let output = client
        .summarize_input(&input, HeaderMap::new())
        .await
        .expect("summarize input request should succeed");
    assert_eq!(output.len(), 1);
    assert_eq!(output[0].raw_memory, "raw summary");
    assert_eq!(output[0].memory_summary, "memory summary");

    let request = transport
        .last_request
        .lock()
        .expect("lock request store")
        .clone()
        .expect("request should be captured");
    assert_eq!(request.method, Method::POST);
    assert_eq!(
        request.url,
        "https://example.com/api/chaos/memories/trace_summarize"
    );
    let body = request.body.expect("request body should be present");
    assert_eq!(body["model"], TEST_MODEL);
    assert_eq!(body["traces"][0]["id"], "trace-1");
    assert_eq!(
        body["traces"][0]["metadata"]["source_path"],
        "/tmp/trace.json"
    );
}
