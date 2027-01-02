use crate::auth::AuthProvider;
use crate::provider::Provider;
use crate::provider::RetryConfig;
use rama::http::HeaderMap;
use std::time::Duration;

#[derive(Clone, Default)]
pub(crate) struct DummyAuth;

impl AuthProvider for DummyAuth {
    fn bearer_token(&self) -> Option<String> {
        None
    }
}

pub(crate) fn empty_turn_request(model: &str) -> chaos_abi::TurnRequest {
    chaos_abi::TurnRequest {
        ephemeral: Vec::new(),
        continuation: None,
        model: model.to_string(),
        instructions: String::new(),
        input: vec![],
        tools: vec![],
        parallel_tool_calls: false,
        reasoning: None,
        output_schema: None,
        verbosity: None,
        turn_state: None,
        extensions: serde_json::Map::new(),
    }
}

pub(crate) fn text_message(role: &str, text: &str) -> chaos_abi::ResponseItem {
    chaos_abi::ResponseItem::Message {
        id: None,
        role: role.into(),
        content: vec![chaos_abi::ContentItem::InputText { text: text.into() }],
        end_turn: None,
        phase: None,
    }
}

pub(crate) fn provider(base_url: &str) -> Provider {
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
