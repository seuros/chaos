use std::time::Duration;

use mcp_host::protocol::types::{JsonRpcResponse, RequestId};
use mcp_test_support::McpProcess;
use tokio::time::timeout;

#[path = "chaos_tool.rs"]
mod chaos_tool;
#[path = "lifecycle.rs"]
mod lifecycle;

// Allow ample time on slower CI or under load to avoid flakes.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(20);

async fn request(
    mcp: &mut McpProcess,
    method: &str,
    params: Option<serde_json::Value>,
) -> anyhow::Result<JsonRpcResponse> {
    let id = mcp.send_custom_request(method, params).await?;
    response(mcp, id).await
}

async fn response(mcp: &mut McpProcess, id: RequestId) -> anyhow::Result<JsonRpcResponse> {
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(id),
    )
    .await?
}
