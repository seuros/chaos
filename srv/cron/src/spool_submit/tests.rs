use std::sync::Arc;

use super::*;
use crate::test_support::RecordingBackend;
use crate::test_support::SpoolFuture;
use crate::test_support::sqlite_provider;
use chaos_abi::SpoolBackend;
use chaos_abi::SpoolError;
use chaos_abi::SpoolItem;
use chaos_abi::SpoolPhase;
use chaos_abi::SpoolStatusReport;

mod compensate;
mod resume;
mod submit;

struct FailingBackend;

impl SpoolBackend for FailingBackend {
    fn name(&self) -> &'static str {
        "failing"
    }

    fn submit(&self, _items: Vec<(String, TurnRequest)>) -> SpoolFuture<'_, String> {
        Box::pin(async { Err(SpoolError::Other("submit exploded".into())) })
    }

    fn poll(&self, _batch_id: &str) -> SpoolFuture<'_, SpoolStatusReport> {
        Box::pin(async {
            Ok(SpoolStatusReport {
                phase: SpoolPhase::InProgress,
                raw_provider_status: "unreachable".into(),
            })
        })
    }

    fn fetch_results(&self, _batch_id: &str) -> SpoolFuture<'_, Vec<SpoolItem>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn cancel(&self, _batch_id: &str) -> SpoolFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn recording_registry() -> (Arc<RecordingBackend>, SpoolRegistry) {
    let backend = Arc::new(RecordingBackend::new());
    let recorder = backend.clone();
    let mut registry = SpoolRegistry::new();
    registry.register(backend);
    (recorder, registry)
}

fn dummy_turn_request(model: &str) -> TurnRequest {
    TurnRequest {
        continuation: None,
        ephemeral: Vec::new(),
        model: model.into(),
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

fn poll_wiring(name: &str) -> PollWiring {
    PollWiring {
        name: name.into(),
        schedule_json: crate::schedule::Schedule::Interval { seconds: 300 }.to_json(),
        project_path: "/tmp/project".into(),
    }
}
