//! Async handle to the Halluacinate script engine.
//!
//! `HalluacinateHandle` is the cheaply-cloneable interface the kernel uses
//! to talk to the script engine thread. All communication goes through an
//! mpsc channel; responses come back via oneshot.

use std::collections::BTreeSet;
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

/// Lifecycle events `chaos.on` accepts, with the fields a handler may return.
pub(crate) const HOOK_EVENTS: &[(&str, &[&str])] = &[
    ("session_start", &["context", "stop"]),
    ("before_turn", &["context", "stop"]),
    ("before_tool", &["deny"]),
    ("after_tool", &[]),
    ("stop", &["stop", "continue"]),
];

/// What the handlers of one event decided together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookVerdict {
    /// Text to add to the conversation, in handler order.
    pub context: Vec<String>,
    /// End the turn, with the first reason given.
    pub stop: Option<String>,
    /// Refuse the tool call, with the first reason given.
    pub deny: Option<String>,
    /// Keep working, with the first prompt given.
    pub resume: Option<String>,
    /// Handlers that failed or answered nonsense.
    pub errors: Vec<String>,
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
        reply: oneshot::Sender<HookVerdict>,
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
    /// Render the status line via a Lua function.
    RenderStatusLine {
        ctx: JsonValue,
        reply: oneshot::Sender<Option<Vec<StatusLineSpan>>>,
    },
    /// Shut down the engine thread.
    Shutdown,
}

/// Async handle to the Halluacinate engine. Clone-friendly.
#[derive(Clone)]
pub struct HalluacinateHandle {
    tx: mpsc::Sender<ScriptRequest>,
    loaded: Arc<Loaded>,
}

/// Fixed once the user and project scripts have loaded.
#[derive(Debug, Default)]
pub(crate) struct Loaded {
    pub hooks: BTreeSet<String>,
    pub errors: Vec<String>,
}

impl HalluacinateHandle {
    pub(crate) fn new(tx: mpsc::Sender<ScriptRequest>, loaded: Loaded) -> Self {
        Self {
            tx,
            loaded: Arc::new(loaded),
        }
    }

    /// Whether any script handles `event`. Cheap enough to ask per tool call.
    pub fn has_hook(&self, event: &str) -> bool {
        self.loaded.hooks.contains(event)
    }

    /// Scripts that failed to load, one message each.
    pub fn load_errors(&self) -> &[String] {
        &self.loaded.errors
    }

    /// Run every handler of `event`. A dead engine is reported as an error.
    pub async fn dispatch_hook(&self, event: &str, payload: JsonValue) -> HookVerdict {
        let (reply, reply_rx) = oneshot::channel();
        let event = event.to_owned();
        let _ = self
            .tx
            .send(ScriptRequest::DispatchHook {
                event,
                payload,
                reply,
            })
            .await;
        reply_rx.await.unwrap_or_else(|_| HookVerdict {
            errors: vec!["halluacinate engine unavailable".to_owned()],
            ..Default::default()
        })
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
