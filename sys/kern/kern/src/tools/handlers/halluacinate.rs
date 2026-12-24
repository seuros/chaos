//! Halluacinate driver — runs Lua tools on the engine thread.
//!
//! A script never acts by itself. `chaos.call` suspends it while the kernel
//! dispatches the call as a workflow leaf, under the session's live policy.

use std::sync::Arc;

use chaos_halluacinate::HalluacinateHandle;
use chaos_halluacinate::ToolStep;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::extract_function_arguments;
use crate::tools::handlers::parse_json_arguments;
use crate::tools::registry::ToolHandler;
use crate::tools::registry::ToolKind;
use crate::tools::workflows::dispatch::Caller;

pub struct HalluacinateHandler {
    pub handle: HalluacinateHandle,
    pub calls_tools: bool,
}

impl ToolHandler for HalluacinateHandler {
    type Output = FunctionToolOutput;

    fn kind(&self) -> ToolKind {
        ToolKind::Function
    }

    /// Holding a permit across nested calls would deadlock the scheduler.
    fn is_execution_container(&self) -> bool {
        self.calls_tools
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<Self::Output, FunctionCallError> {
        let arguments =
            extract_function_arguments(invocation.payload.clone(), &invocation.tool_name)?;
        let args = parse_json_arguments(&arguments)?;
        let mut step = self.handle.call_tool(&invocation.tool_name, args).await;

        let cancellation = CancellationToken::new();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let caller = Caller {
            invocation: Arc::new(invocation),
            cancellation,
            scope: "lua".to_string(),
            tasks: TaskTracker::new(),
        };
        let mut calls = 0;
        loop {
            match step {
                ToolStep::Call(mut call) => {
                    calls += 1;
                    let result = caller
                        .call_value(&call.tool, "call", calls, false, call.args.take())
                        .await
                        .map_err(|error| error.to_string());
                    step = self.handle.resume_tool(call, result).await;
                }
                ToolStep::Done(result) if result.success => {
                    return Ok(FunctionToolOutput::from_text(result.output, Some(true)));
                }
                ToolStep::Done(result) => {
                    return Err(FunctionCallError::RespondToModel(result.output));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
