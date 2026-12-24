//! Async handle to the Halluacinate script engine.
//!
//! `HalluacinateHandle` is the cheaply-cloneable interface the kernel uses
//! to talk to the script engine thread. All communication goes through an
//! mpsc channel; responses come back via oneshot.

use std::sync::Arc;

use serde_json::Value as JsonValue;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// One rendered segment in a Lua-defined status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusLineSpan {
    pub text: String,
    pub color: Option<String>,
    pub bold: bool,
    pub line_break: bool,
}

/// Result of dispatching a hook to Lua scripts.
#[derive(Debug, Clone)]
pub enum HookResult {
    /// All handlers succeeded (or none were registered).
    Success,
    /// A handler failed but execution should continue.
    FailedContinue(String),
    /// A handler failed and requests abort.
    FailedAbort(String),
}

/// A tool defined by a script.
#[derive(Debug, Clone)]
pub struct ScriptTool {
    pub name: String,
    pub description: String,
    pub input_schema: JsonValue,
    /// The only tools `chaos.call` may reach from this one.
    pub calls: Vec<String>,
}

/// A tool the model defined in this session, with the script that made it.
#[derive(Debug, Clone)]
pub struct AuthoredTool {
    pub tool: ScriptTool,
    pub source: String,
}

/// Where a running tool stopped: finished, or waiting on `chaos.call`.
#[derive(Debug)]
pub enum ToolStep {
    Done(ToolResult),
    Call(PendingCall),
}

/// A suspended handler. Dropping it abandons the run.
#[derive(Debug)]
pub struct PendingCall {
    pub tool: String,
    pub args: JsonValue,
    pub(crate) ticket: Arc<u64>,
}

/// Result of invoking a Lua-defined tool.
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub success: bool,
    pub output: String,
}

/// Requests sent from the async world to the engine thread.
#[derive(Debug)]
pub enum ScriptRequest {
    /// Dispatch a hook event to all registered Lua handlers.
    DispatchHook {
        event: String,
        payload: JsonValue,
        reply: oneshot::Sender<HookResult>,
    },
    /// Invoke a Lua-defined tool.
    CallTool {
        name: String,
        args: JsonValue,
        reply: oneshot::Sender<ToolStep>,
    },
    /// Continue a tool suspended in `chaos.call`.
    ResumeTool {
        ticket: Arc<u64>,
        result: Result<JsonValue, String>,
        reply: oneshot::Sender<ToolStep>,
    },
    /// Load a script written by the model during this session.
    DefineTool {
        source: String,
        check: fn(&ScriptTool) -> Result<(), String>,
        reply: oneshot::Sender<Result<ScriptTool, String>>,
    },
    /// Look up a tool the model defined in this session.
    AuthoredTool {
        name: String,
        reply: oneshot::Sender<Option<AuthoredTool>>,
    },
    /// Return all tools registered by Lua scripts.
    ListTools {
        reply: oneshot::Sender<Vec<ScriptTool>>,
    },
    /// Reload all scripts from disk.
    Reload {
        reply: oneshot::Sender<ReloadResult>,
    },
    /// Render the status line via a Lua function.
    RenderStatusLine {
        ctx: JsonValue,
        reply: oneshot::Sender<Option<Vec<StatusLineSpan>>>,
    },
    /// Shut down the engine thread.
    Shutdown,
}

/// Outcome of a reload operation.
#[derive(Debug, Clone)]
pub struct ReloadResult {
    pub scripts_loaded: usize,
    pub errors: Vec<String>,
}

/// Async handle to the Halluacinate engine. Clone-friendly.
#[derive(Clone)]
pub struct HalluacinateHandle {
    tx: mpsc::Sender<ScriptRequest>,
}

impl HalluacinateHandle {
    /// Create a new handle from a channel sender.
    pub fn new(tx: mpsc::Sender<ScriptRequest>) -> Self {
        Self { tx }
    }

    /// Dispatch a hook event. Returns `HookResult::Success` if the engine
    /// is unreachable (graceful degradation).
    pub async fn dispatch_hook(&self, event: &str, payload: JsonValue) -> HookResult {
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = ScriptRequest::DispatchHook {
            event: event.to_owned(),
            payload,
            reply: reply_tx,
        };
        if self.tx.send(req).await.is_err() {
            return HookResult::Success;
        }
        reply_rx.await.unwrap_or(HookResult::Success)
    }

    /// Start a Lua-defined tool. It runs until it finishes or needs a tool call.
    pub async fn call_tool(&self, name: &str, args: JsonValue) -> ToolStep {
        self.step(|reply| ScriptRequest::CallTool {
            name: name.to_owned(),
            args,
            reply,
        })
        .await
    }

    /// Hand a suspended tool the outcome of its call and keep running it.
    pub async fn resume_tool(
        &self,
        call: PendingCall,
        result: Result<JsonValue, String>,
    ) -> ToolStep {
        self.step(|reply| ScriptRequest::ResumeTool {
            ticket: call.ticket,
            result,
            reply,
        })
        .await
    }

    async fn step(
        &self,
        request: impl FnOnce(oneshot::Sender<ToolStep>) -> ScriptRequest,
    ) -> ToolStep {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self.tx.send(request(reply_tx)).await.is_ok()
            && let Ok(step) = reply_rx.await
        {
            return step;
        }
        ToolStep::Done(ToolResult {
            success: false,
            output: "halluacinate engine unavailable".to_owned(),
        })
    }

    /// Load a script that defines exactly one tool. `check` can veto it before
    /// it becomes callable. Redefining a name replaces the earlier version.
    pub async fn define_tool(
        &self,
        source: String,
        check: fn(&ScriptTool) -> Result<(), String>,
    ) -> Result<ScriptTool, String> {
        let (reply, reply_rx) = oneshot::channel();
        let request = ScriptRequest::DefineTool {
            source,
            check,
            reply,
        };
        let _ = self.tx.send(request).await;
        reply_rx
            .await
            .unwrap_or_else(|_| Err("halluacinate engine unavailable".to_owned()))
    }

    /// A tool defined earlier in this session by `define_tool`.
    pub async fn authored_tool(&self, name: &str) -> Option<AuthoredTool> {
        let (reply, reply_rx) = oneshot::channel();
        let name = name.to_owned();
        let _ = self
            .tx
            .send(ScriptRequest::AuthoredTool { name, reply })
            .await;
        reply_rx.await.ok().flatten()
    }

    /// Get all tools registered by Lua scripts.
    pub async fn list_tools(&self) -> Vec<ScriptTool> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = ScriptRequest::ListTools { reply: reply_tx };
        if self.tx.send(req).await.is_err() {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Trigger a hot-reload of all scripts.
    pub async fn reload(&self) -> ReloadResult {
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = ScriptRequest::Reload { reply: reply_tx };
        if self.tx.send(req).await.is_err() {
            return ReloadResult {
                scripts_loaded: 0,
                errors: vec!["engine unavailable".to_owned()],
            };
        }
        reply_rx.await.unwrap_or(ReloadResult {
            scripts_loaded: 0,
            errors: vec!["engine did not respond".to_owned()],
        })
    }

    /// Render a status line using a registered Lua function.
    ///
    /// Returns `None` if no renderer is registered or the engine is unreachable.
    pub async fn render_statusline(&self, ctx: JsonValue) -> Option<Vec<StatusLineSpan>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = ScriptRequest::RenderStatusLine {
            ctx,
            reply: reply_tx,
        };
        if self.tx.send(req).await.is_err() {
            return None;
        }
        reply_rx.await.unwrap_or(None)
    }

    /// Request engine shutdown.
    pub async fn shutdown(&self) {
        let _ = self.tx.send(ScriptRequest::Shutdown).await;
    }
}
