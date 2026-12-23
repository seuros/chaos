//! Shared transport loop for adapters whose SSE data frames contain JSON.

use chaos_abi::{AbiError, TurnEvent};
use rama::bytes::Bytes;
use rama::error::BoxError;
use rama::futures;
use rama::futures::StreamExt;
use rama::http::sse::EventStream;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

/// How long a finished response may still wait for its trailing usage frame.
const FINISH_GRACE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct JsonSseState {
    pub(crate) response_id: String,
    /// Set by the parser once the model is done. A stream that then stalls or
    /// breaks completes the response instead of failing it.
    pub(crate) finished: bool,
}

pub(crate) async fn process_json_sse<S, E, F>(
    data_stream: S,
    idle_timeout: Duration,
    tx: mpsc::Sender<Result<TurnEvent, AbiError>>,
    mut parse: F,
) -> Result<(), AbiError>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: Into<BoxError> + std::fmt::Display,
    F: FnMut(&Value, &mut JsonSseState) -> Result<Vec<TurnEvent>, AbiError>,
{
    let mut stream = EventStream::<_, String>::new(data_stream);
    let mut state = JsonSseState::default();
    let mut finish_by = None;

    loop {
        let idle_by = Instant::now() + idle_timeout;
        if state.finished && finish_by.is_none() {
            finish_by = Some(idle_by.min(Instant::now() + FINISH_GRACE));
        }
        let sse = match timeout_at(finish_by.unwrap_or(idle_by), stream.next()).await {
            Ok(Some(Ok(sse))) => sse,
            _ if state.finished => break,
            Ok(Some(Err(err))) => return Err(AbiError::Stream(err.to_string())),
            Ok(None) => break,
            Err(_) => return Err(AbiError::Stream("idle timeout waiting for SSE".to_string())),
        };
        let data = match sse.data() {
            Some(data) => data.trim(),
            None => continue,
        };
        if data == "[DONE]" {
            break;
        }
        let json = match serde_json::from_str::<Value>(data) {
            Ok(json) => json,
            Err(_) => continue,
        };
        for event in parse(&json, &mut state)? {
            let completed = matches!(&event, TurnEvent::Completed { .. });
            if tx.send(Ok(event)).await.is_err() || completed {
                return Ok(());
            }
        }
    }

    // Neither [DONE] nor EOF supplies usage. Explicit completion returns above,
    // so this fallback is sent exactly once; a disconnected consumer needs no error.
    let _ = tx
        .send(Ok(TurnEvent::Completed {
            response_id: state.response_id,
            token_usage: None,
        }))
        .await;
    Ok(())
}

#[cfg(test)]
mod tests;
