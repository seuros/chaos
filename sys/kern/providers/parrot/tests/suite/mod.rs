mod adapter_selection;
mod anthropic_spool_live;
mod egress;
mod lsd_trips;
mod moonshootai;
mod xai_spool_live;

use chaos_abi::ContentItem;
use chaos_abi::ResponseItem;
use chaos_abi::TurnRequest;

fn post_inference() -> wiremock::MockBuilder {
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/inference"))
}

fn gateway_egress(gateway: &wiremock::MockServer) -> chaos_client::Egress {
    chaos_client::Egress::parse(&format!("{}/egress/chaos", gateway.uri())).unwrap()
}

fn user(text: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "user".into(),
        content: vec![ContentItem::InputText { text: text.into() }],
        end_turn: None,
        phase: None,
    }
}

fn spool_request(prompt: &str) -> TurnRequest {
    TurnRequest {
        ephemeral: Vec::new(),
        continuation: None,
        model: String::new(),
        instructions: "Reply with a single short sentence.".into(),
        input: vec![user(prompt)],
        tools: vec![],
        parallel_tool_calls: false,
        reasoning: None,
        output_schema: None,
        verbosity: None,
        turn_state: None,
        extensions: serde_json::Map::new(),
    }
}
