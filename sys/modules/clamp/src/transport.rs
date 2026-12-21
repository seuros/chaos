//! Claude Code subprocess transport.
//!
//! Manages the lifecycle of a `claude` subprocess, speaks the stream-json
//! control protocol over stdin/stdout, and handles bidirectional message
//! routing.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use chaos_snitch::tracing::debug;
use chaos_snitch::tracing::error;
use chaos_snitch::tracing::info;
use chaos_snitch::tracing::warn;
use mcp_host::protocol::types::JsonRpcError;
use mcp_host::protocol::types::JsonRpcRequest;
use mcp_host::protocol::types::JsonRpcResponse;
use rama::futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::io::BufWriter;
use tokio::process::ChildStdin;
use tokio::process::ChildStdout;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::protocol::ControlResponse;
use crate::protocol::Message;
use crate::protocol::UserMessage;
use crate::protocol::control_request_envelope;
use crate::protocol::initialize_request;

const STDERR_TAIL_MAX_LINES: usize = 32;
const STDERR_TAIL_MAX_CHARS_PER_LINE: usize = 512;

/// Async callback for Claude Code `can_use_tool` requests.
pub type ToolPermissionHandler = Arc<
    dyn Fn(String, Value, Option<String>) -> BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;

/// Async callback for Claude Code `hook_callback` requests.
pub type HookCallbackHandler = Arc<
    dyn Fn(String, Value, Option<String>) -> BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;

/// Async callback for Claude Code `mcp_message` requests.
pub type McpMessageHandler = Arc<
    dyn Fn(String, JsonRpcRequest) -> BoxFuture<'static, Result<JsonRpcResponse, String>>
        + Send
        + Sync,
>;

/// Configuration for spawning the Claude Code subprocess.
#[derive(Clone)]
pub struct ClampConfig {
    /// Path to the `claude` binary. If None, we search PATH.
    pub cli_path: Option<PathBuf>,
    /// Daemon-only environment names that must never reach the native CLI.
    pub env_remove: Vec<String>,
    /// How long Claude Code may wait on a silent model stream; Chaos's own
    /// provider timeout, so a gateway's 5-minute default never cuts it short.
    pub stream_idle_timeout: Option<std::time::Duration>,
    /// Whether to launch Claude Code in bare mode.
    pub bare_mode: bool,
    /// Working directory for the subprocess.
    pub cwd: Option<PathBuf>,
    /// Native Claude Code session to resume, after the caller validates its checkpoint.
    pub resume_session_id: Option<String>,
    /// System prompt to send (empty string = blank).
    pub system_prompt: Option<String>,
    /// MCP server config JSON to pass via --mcp-config.
    pub mcp_config: Option<Value>,
    /// Permission mode passed through to Claude Code: `"default"` for
    /// interactive sessions, `"bypassPermissions"` for headless ones.
    pub permission_mode: Option<String>,
    /// Tools to disallow (stripped from Claude Code).
    pub disallowed_tools: Vec<String>,
    /// Additional allowed tools.
    pub allowed_tools: Vec<String>,
    /// Whether Claude Code's built-in tools may execute directly.
    pub allow_claude_code_tools: bool,
    /// When set, exported as `ANTHROPIC_BASE_URL` so the subprocess routes
    /// through the Chaos wiretap proxy instead of talking to Anthropic directly.
    pub anthropic_base_url: Option<String>,
    /// Optional handler for Claude Code permission requests.
    pub tool_permission_handler: Option<ToolPermissionHandler>,
    /// Optional handler for Claude Code hook callbacks.
    pub hook_callback_handler: Option<HookCallbackHandler>,
    /// Optional handler for Claude Code MCP messages.
    pub mcp_message_handler: Option<McpMessageHandler>,
}

impl std::fmt::Debug for ClampConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClampConfig")
            .field("cli_path", &self.cli_path)
            .field("bare_mode", &self.bare_mode)
            .field("cwd", &self.cwd)
            .field("resume_session_id", &self.resume_session_id)
            .field("system_prompt", &self.system_prompt)
            .field("mcp_config", &self.mcp_config)
            .field("permission_mode", &self.permission_mode)
            .field("disallowed_tools", &self.disallowed_tools)
            .field("allowed_tools", &self.allowed_tools)
            .field("allow_claude_code_tools", &self.allow_claude_code_tools)
            .field("anthropic_base_url", &self.anthropic_base_url)
            .field(
                "tool_permission_handler",
                &self.tool_permission_handler.as_ref().map(|_| "<handler>"),
            )
            .field(
                "hook_callback_handler",
                &self.hook_callback_handler.as_ref().map(|_| "<handler>"),
            )
            .field(
                "mcp_message_handler",
                &self.mcp_message_handler.as_ref().map(|_| "<handler>"),
            )
            .finish()
    }
}

impl Default for ClampConfig {
    fn default() -> Self {
        Self {
            cli_path: None,
            env_remove: Vec::new(),
            stream_idle_timeout: None,
            bare_mode: false,
            cwd: None,
            resume_session_id: None,
            system_prompt: Some(String::new()),
            mcp_config: None,
            permission_mode: Some("default".to_string()),
            disallowed_tools: vec![],
            allowed_tools: vec![],
            allow_claude_code_tools: false,
            anthropic_base_url: None,
            tool_permission_handler: None,
            hook_callback_handler: None,
            mcp_message_handler: None,
        }
    }
}

/// Pending control request tracker.
struct PendingRequest {
    tx: oneshot::Sender<Result<Value, String>>,
}

/// Private configuration files retained while Claude may need to read them.
#[derive(Default)]
struct ClampConfigFiles {
    system_prompt: Option<tempfile::TempPath>,
    mcp: Option<tempfile::TempPath>,
}

/// The Claude Code subprocess transport.
///
/// Drives Claude Code via the stream-json control protocol.
/// The transport handles:
/// - Spawning the subprocess with correct flags
/// - The initialization handshake
/// - Sending user messages and control requests
/// - Receiving and routing messages from stdout
/// - Responding to Claude Code's control requests (hooks, permissions, MCP)
pub struct ClampTransport {
    /// Write end to the subprocess stdin.
    stdin: BufWriter<ChildStdin>,
    /// Channel receiving parsed messages from the reader task.
    message_rx: mpsc::Receiver<Message>,
    /// Pending control requests awaiting responses.
    pending: HashMap<String, PendingRequest>,
    /// Non-control messages received while waiting on a control response.
    queued_messages: VecDeque<Message>,
    /// Request ID counter.
    request_counter: AtomicU64,
    /// The child process handle.
    child: crate::child::NativeChild,
    /// Keep private configuration files available until the transport is dropped.
    _config_files: ClampConfigFiles,
    /// Whether the transport has been initialized.
    initialized: bool,
    /// When the subprocess was spawned.
    spawned_at: std::time::Instant,
    /// The initialization response from Claude Code (contains models, commands, etc.).
    init_response: Option<Value>,
    /// Current Claude Code session ID.
    session_id: String,
    /// Whether Claude Code may use its own built-in tools directly.
    allow_claude_code_tools: bool,
    /// Optional handler for permission requests.
    tool_permission_handler: Option<ToolPermissionHandler>,
    /// Optional handler for hook callbacks.
    hook_callback_handler: Option<HookCallbackHandler>,
    /// Optional handler for MCP messages.
    mcp_message_handler: Option<McpMessageHandler>,
    /// Bounded stderr tail retained only for classifying subprocess failures.
    /// It is never included in user-facing errors because it may contain
    /// credentials or other sensitive diagnostic context.
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
}

/// Runtime info about the clamped Claude Code subprocess.
#[derive(Debug, Clone)]
pub struct ClampInfo {
    /// OS process ID of the claude subprocess.
    pub pid: u32,
    /// How long the subprocess has been running.
    pub uptime: std::time::Duration,
}

impl std::fmt::Debug for ClampTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClampTransport")
            .field("initialized", &self.initialized)
            .finish()
    }
}

/// Find the `claude` CLI binary.
fn find_claude_cli(config: &ClampConfig) -> Result<PathBuf, ClampError> {
    if let Some(path) = &config.cli_path {
        if path.exists() {
            return Ok(path.clone());
        }
        return Err(ClampError::CliNotFound(format!(
            "specified path does not exist: {}",
            path.display()
        )));
    }

    which::which("claude").map_err(|_| {
        ClampError::CliNotFound(
            "claude not found in PATH — install with: npm install -g @anthropic-ai/claude-code"
                .to_string(),
        )
    })
}

/// Write an owner-only temporary file, closing the handle before Claude opens it.
fn write_config_file(
    prefix: &str,
    suffix: &str,
    contents: &[u8],
) -> Result<tempfile::TempPath, ClampError> {
    let mut file = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(suffix)
        .tempfile()?;
    std::io::Write::write_all(&mut file, contents)?;
    Ok(file.into_temp_path())
}

/// Build the command and retain private configuration files for the subprocess.
fn build_command(
    cli_path: &PathBuf,
    config: &ClampConfig,
    version: crate::version::Version,
) -> Result<(Command, ClampConfigFiles), ClampError> {
    let mut cmd = Command::new(cli_path);
    let mut files = ClampConfigFiles::default();

    // Core stream-json flags (matching the SDK's SubprocessCLITransport)
    cmd.args(["--output-format", "stream-json"]);
    cmd.arg("--verbose");
    cmd.args(["--input-format", "stream-json"]);
    if config.bare_mode {
        cmd.arg("--bare");
    }

    // Skip all setting discovery — we provide everything explicitly.
    cmd.args(["--setting-sources", ""]);
    if let Some(session_id) = &config.resume_session_id {
        cmd.args(["--resume", session_id]);
        // Policy: a Chaos thread belongs to whoever runs this Chaos, not to
        // the Claude sign-in that served its earlier turns. The session id is
        // the one Chaos recorded for the thread; it identifies the thread but
        // does not prove the current sign-in was the one that started it.
        // Claude Code 2.1.341+ stops a resume when the sign-in has changed
        // (another claude.ai account, or between a subscription and an API
        // key), which would fail every later turn of that thread. Passing the
        // flag here lets the new sign-in continue the thread and receive its
        // history. It reaches only clamp's own child, unlike the image-wide
        // CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG, which also silences the
        // interactive cross-organization warning.
        if version >= crate::version::ALLOW_ACCOUNT_SWITCH {
            cmd.arg("--allow-account-switch");
        }
    }

    // Keep prompt contents out of argv (process listings and argument-size
    // limits). Stdin is already reserved for the stream-json control protocol.
    match config.system_prompt.as_deref() {
        Some(prompt) if !prompt.is_empty() => {
            let path = write_config_file("chaos-clamp-system-prompt-", ".txt", prompt.as_bytes())?;
            cmd.arg("--system-prompt-file").arg(&path);
            files.system_prompt = Some(path);
        }
        _ => {
            // Preserve the explicit blank override rather than Claude's default.
            cmd.args(["--system-prompt", ""]);
        }
    }

    // Permission mode
    if let Some(mode) = &config.permission_mode {
        cmd.args(["--permission-mode", mode]);
    }

    // MCP config can contain bridge credentials; keep those out of argv too.
    if let Some(mcp) = &config.mcp_config {
        let path = write_config_file(
            "chaos-clamp-mcp-config-",
            ".json",
            &serde_json::to_vec(mcp)?,
        )?;
        cmd.arg("--mcp-config").arg(&path);
        files.mcp = Some(path);
    }

    // Tool exposure: when allow_claude_code_tools is false (the default),
    // disable all built-in tools so Claude Code only sees the MCP bridge.
    // When true, leave the tool set unrestricted for direct use. Permission
    // allow-rules are independent: MCP bridge rules must still be passed when
    // built-ins are disabled, otherwise Claude Code sees the MCP tools but
    // rejects every call at its own permission layer.
    if !config.allow_claude_code_tools {
        cmd.args(["--tools", ""]);
    } else {
        if !config.disallowed_tools.is_empty() {
            cmd.args(["--disallowedTools", &config.disallowed_tools.join(",")]);
        }
    }
    if !config.allowed_tools.is_empty() {
        cmd.args(["--allowedTools", &config.allowed_tools.join(",")]);
    }

    // Working directory
    if let Some(cwd) = &config.cwd {
        cmd.current_dir(cwd);
    }

    // Stdin/stdout are piped for the control protocol
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);

    // Environment: identify ourselves as an SDK client
    cmd.env("CLAUDE_CODE_ENTRYPOINT", "sdk-chaos");

    // Route the subprocess through the Chaos wiretap proxy when configured.
    if let Some(base_url) = &config.anthropic_base_url {
        cmd.env("ANTHROPIC_BASE_URL", base_url);
    }
    crate::child_env::apply(&mut cmd, &config.env_remove, config.stream_idle_timeout);

    Ok((cmd, files))
}

/// Errors from the clamp transport.
#[derive(Debug, thiserror::Error)]
pub enum ClampError {
    #[error("Claude CLI not found: {0}")]
    CliNotFound(String),

    #[error(
        "clamp protocol v2 needs Claude Code {} or later ({cli}: {found}); \
         update with: npm install -g @anthropic-ai/claude-code@latest",
        crate::version::MIN_CLAUDE_CODE
    )]
    UnsupportedClaudeCode { cli: String, found: String },

    #[error("failed to spawn claude subprocess: {0}")]
    SpawnFailed(#[from] std::io::Error),

    #[error("control request timed out: {0}")]
    Timeout(String),

    #[error("control request failed: {0}")]
    ControlError(String),

    #[error("Claude Code subscription authentication is unavailable")]
    AuthenticationUnavailable,

    /// Claude Code ended the turn with an error result. `detail` is what it
    /// said (its `result` text, or its `errors` list), bounded and with
    /// credential shapes redacted, so a host can tell an upstream blip (an
    /// API 5xx, a Cloudflare challenge page) from a failure of its own.
    #[error("Claude Code reported a failed result{}", failed_result_suffix(.subtype.as_deref(), .detail.as_deref()))]
    TurnFailed {
        subtype: Option<String>,
        detail: Option<String>,
    },

    #[error("transport closed")]
    Closed,

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl ClampTransport {
    /// Spawn a Claude Code subprocess and set up the transport.
    pub async fn spawn(config: ClampConfig) -> Result<Self, ClampError> {
        let cli_path = find_claude_cli(&config)?;
        let version =
            crate::version::ensure_supported(&cli_path, config.cwd.as_deref(), &config.env_remove)
                .await?;
        info!(cli = %cli_path.display(), %version, "spawning claude subprocess for clamping");

        let (mut cmd, config_files) = build_command(&cli_path, &config, version)?;
        let mut child = crate::child::NativeChild::spawn(&mut cmd)?;
        let process = child.child();

        let stdin = process
            .stdin
            .take()
            .ok_or_else(|| ClampError::Protocol("no stdin on child".to_string()))?;
        let stdout = process
            .stdout
            .take()
            .ok_or_else(|| ClampError::Protocol("no stdout on child".to_string()))?;

        let stderr_tail = Arc::new(StdMutex::new(VecDeque::new()));

        // Drain stderr in the background. Keep only a small bounded tail for
        // failure classification; never expose the captured text directly.
        if let Some(stderr) = process.stderr.take() {
            let stderr_tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let reader = BufReader::new(stderr);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!(target: "chaos_clamp::stderr", "{}", line);
                    let line = line
                        .chars()
                        .take(STDERR_TAIL_MAX_CHARS_PER_LINE)
                        .collect::<String>();
                    let mut tail = stderr_tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if tail.len() == STDERR_TAIL_MAX_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            });
        }

        // Spawn a reader task that parses stdout line by line
        let (msg_tx, msg_rx) = mpsc::channel::<Message>(64);
        tokio::spawn(read_stdout(stdout, msg_tx));

        Ok(Self {
            stdin: BufWriter::new(stdin),
            message_rx: msg_rx,
            pending: HashMap::new(),
            queued_messages: VecDeque::new(),
            request_counter: AtomicU64::new(0),
            child,
            _config_files: config_files,
            initialized: false,
            spawned_at: std::time::Instant::now(),
            init_response: None,
            session_id: config
                .resume_session_id
                .unwrap_or_else(|| "default".to_string()),
            allow_claude_code_tools: config.allow_claude_code_tools,
            tool_permission_handler: config.tool_permission_handler,
            hook_callback_handler: config.hook_callback_handler,
            mcp_message_handler: config.mcp_message_handler,
            stderr_tail,
        })
    }

    /// Run the initialization handshake.
    ///
    /// This pumps the message loop internally while waiting for the
    /// control response, since no external caller is driving `next_message()`
    /// yet during initialization.
    pub async fn initialize(&mut self) -> Result<Value, ClampError> {
        let id = self.next_request_id();
        let envelope = control_request_envelope(&id, initialize_request());
        self.write_json(&envelope).await?;

        // Pump messages until we get the initialize response.
        // Any non-control messages received during init are discarded.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let msg = tokio::time::timeout_at(deadline, self.message_rx.recv())
                .await
                .map_err(|_| ClampError::Timeout(id.clone()))?;
            let Some(msg) = msg else {
                return Err(self.closed_error().await);
            };

            let Some(resp_id) = control_response_request_id(&msg) else {
                if let Some(queued) = self.handle_message(msg).await? {
                    self.queued_messages.push_back(queued);
                }
                continue;
            };

            if resp_id != id {
                if let Some(queued) = self.handle_message(msg).await? {
                    self.queued_messages.push_back(queued);
                }
                continue;
            }

            let Message::ControlResponse { response } = msg else {
                continue;
            };
            let subtype = response
                .get("subtype")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if subtype == "error" {
                let err = response
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error")
                    .to_string();
                return Err(self.classify_control_error(err));
            }
            let result = response
                .get("response")
                .cloned()
                .unwrap_or(Value::Object(Default::default()));
            if let Some(models) = result.get("models").cloned() {
                crate::set_cached_models(models);
            }
            self.initialized = true;
            self.init_response = Some(result.clone());
            info!("claude subprocess initialized");
            return Ok(result);
        }
    }

    /// Get the initialization response (contains models, commands, agents, etc.).
    pub fn init_response(&self) -> Option<&Value> {
        self.init_response.as_ref()
    }

    /// Get runtime info about the subprocess.
    pub fn info(&self) -> Option<ClampInfo> {
        self.child.id().map(|pid| ClampInfo {
            pid,
            uptime: self.spawned_at.elapsed(),
        })
    }

    /// Switch the model on the running Claude Code subprocess.
    pub async fn set_model(&mut self, model: &str) -> Result<Value, ClampError> {
        self.send_control_request(serde_json::json!({
            "subtype": "set_model",
            "model": model
        }))
        .await
    }

    /// Send a user message (prompt) to Claude Code.
    pub async fn send_user_message(&mut self, content: &str) -> Result<(), ClampError> {
        let msg = UserMessage::new(content.to_string(), self.session_id.clone());
        self.write_json(&serde_json::to_value(msg)?).await
    }

    /// Send a control request and wait for the response.
    pub async fn send_control_request(&mut self, request: Value) -> Result<Value, ClampError> {
        let id = self.next_request_id();
        let envelope = control_request_envelope(&id, request);
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id.clone(), PendingRequest { tx });
        self.write_json(&envelope).await?;
        let mut rx = rx;
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(60));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                result = &mut rx => {
                    let result = match result {
                        Ok(result) => result,
                        Err(_) => return Err(self.closed_error().await),
                    };
                    return result.map_err(|err| self.classify_control_error(err));
                }
                _ = &mut timeout => {
                    self.pending.remove(&id);
                    return Err(ClampError::Timeout(id));
                }
                maybe_msg = self.message_rx.recv() => {
                    let Some(msg) = maybe_msg else {
                        return Err(self.closed_error().await);
                    };
                    if let Some(queued) = self.handle_message(msg).await? {
                        self.queued_messages.push_back(queued);
                    }
                }
            }
        }
    }

    /// Read the next message from Claude Code, handling control messages internally.
    ///
    /// This is the main message pump. It:
    /// 1. Reads messages from the subprocess stdout
    /// 2. Routes control responses to pending requests
    /// 3. Handles incoming control requests (hooks, permissions, MCP)
    /// 4. Returns assistant/result/system messages to the caller
    pub async fn next_message(&mut self) -> Result<Option<Message>, ClampError> {
        loop {
            // Resume failures can arrive during initialize/set_model. Validate
            // queued results too, before callers can checkpoint them as success.
            let message = if let Some(msg) = self.queued_messages.pop_front() {
                Some(msg)
            } else {
                let msg = match self.message_rx.recv().await {
                    Some(msg) => msg,
                    None => return Err(self.closed_error().await),
                };
                self.handle_message(msg).await?
            };

            if let Some(message) = message {
                if let Message::Result {
                    result,
                    subtype,
                    is_error,
                    errors,
                    ..
                } = &message
                    && result_indicates_error(subtype.as_deref(), *is_error)
                {
                    return Err(self.classify_result_error(result, subtype.as_deref(), errors));
                }
                return Ok(Some(message));
            }
        }
    }

    /// Shut down the subprocess gracefully.
    pub async fn shutdown(mut self) -> Result<(), ClampError> {
        // Close stdin to signal EOF
        drop(self.stdin);

        // Wait for graceful exit
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), self.child.child().wait())
                .await;

        match result {
            Ok(Ok(status)) => {
                info!(?status, "claude subprocess exited");
            }
            Ok(Err(e)) => {
                return Err(ClampError::SpawnFailed(e));
            }
            Err(_) => {
                warn!("claude subprocess did not exit in time, killing");
            }
        }

        self.child.terminate().await?;
        Ok(())
    }

    /// Stop and reap the native child before acknowledging cancellation.
    /// Keep ownership on failure so containment can be retried.
    pub async fn terminate(&mut self) -> Result<(), ClampError> {
        self.child.terminate().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn next_request_id(&self) -> String {
        let n = self.request_counter.fetch_add(1, Ordering::Relaxed);
        format!("chaos_req_{n}")
    }

    async fn closed_error(&self) -> ClampError {
        // Give the stderr drain task one scheduling turn to record diagnostics
        // emitted immediately before the subprocess closed stdout.
        tokio::task::yield_now().await;
        if stderr_indicates_auth_failure(&self.stderr_tail) {
            ClampError::AuthenticationUnavailable
        } else {
            ClampError::Closed
        }
    }

    fn classify_control_error(&self, error: String) -> ClampError {
        if text_indicates_auth_failure(&error) || stderr_indicates_auth_failure(&self.stderr_tail) {
            ClampError::AuthenticationUnavailable
        } else {
            ClampError::ControlError(error)
        }
    }

    fn classify_result_error(
        &self,
        result: &Value,
        subtype: Option<&str>,
        errors: &[Value],
    ) -> ClampError {
        classify_failed_result(
            result,
            subtype,
            errors,
            stderr_indicates_auth_failure(&self.stderr_tail),
        )
    }

    async fn write_json(&mut self, value: &Value) -> Result<(), ClampError> {
        let line = serde_json::to_string(value)?;
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| ClampError::Protocol(format!("stdin write failed: {e}")))?;
        self.stdin
            .write_all(b"\n")
            .await
            .map_err(|e| ClampError::Protocol(format!("stdin write failed: {e}")))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| ClampError::Protocol(format!("stdin flush failed: {e}")))?;
        Ok(())
    }

    async fn handle_message(&mut self, msg: Message) -> Result<Option<Message>, ClampError> {
        match msg {
            Message::ControlResponse { response } => {
                self.route_control_response(response);
                Ok(None)
            }
            Message::ControlRequestIncoming {
                request_id,
                request,
            } => {
                self.handle_incoming_control_request(request_id, request)
                    .await?;
                Ok(None)
            }
            Message::ControlCancelRequest { request_id } => {
                debug!(request_id, "control request cancelled");
                self.pending.remove(&request_id);
                Ok(None)
            }
            Message::Result {
                session_id: Some(session_id),
                result,
                subtype,
                is_error,
                errors,
                total_cost_usd,
                usage,
                model_usage,
            } => {
                self.session_id = session_id.clone();
                Ok(Some(Message::Result {
                    result,
                    subtype,
                    is_error,
                    errors,
                    total_cost_usd,
                    session_id: Some(session_id),
                    usage,
                    model_usage,
                }))
            }
            msg @ (Message::Assistant { .. }
            | Message::Result { .. }
            | Message::System { .. }
            | Message::RateLimitEvent { .. }) => Ok(Some(msg)),
            Message::Unknown => Ok(None),
        }
    }

    fn route_control_response(&mut self, response: Value) {
        let request_id = response
            .get("request_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if let Some(pending) = self.pending.remove(&request_id) {
            let subtype = response
                .get("subtype")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let result = if subtype == "error" {
                let err = response
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error")
                    .to_string();
                Err(err)
            } else {
                Ok(response
                    .get("response")
                    .cloned()
                    .unwrap_or(Value::Object(Default::default())))
            };

            let _ = pending.tx.send(result);
        }
    }

    async fn handle_incoming_control_request(
        &mut self,
        request_id: String,
        request: Value,
    ) -> Result<(), ClampError> {
        let subtype = request
            .get("subtype")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        debug!(subtype, request_id, "incoming control request from claude");

        match subtype {
            "hook_callback" => {
                let callback_id = request
                    .get("callback_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let input = request.get("input").cloned().unwrap_or(Value::Null);
                let tool_use_id = request
                    .get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let payload = if let Some(handler) = &self.hook_callback_handler {
                    handler(callback_id, input, tool_use_id)
                        .await
                        .map_err(ClampError::ControlError)?
                } else {
                    serde_json::json!({})
                };
                let response = ControlResponse::success(request_id, payload);
                self.write_json(&serde_json::to_value(response)?).await?;
            }
            "can_use_tool" => {
                let tool_name = request
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let input = request.get("input").cloned().unwrap_or(Value::Null);
                let tool_use_id = request
                    .get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let payload = if let Some(handler) = &self.tool_permission_handler {
                    handler(tool_name.to_string(), input.clone(), tool_use_id)
                        .await
                        .map_err(ClampError::ControlError)?
                } else if self.allow_claude_code_tools {
                    debug!(tool_name, "allowing Claude Code built-in tool use");
                    default_tool_permission_response(/*allow*/ true, input, None)
                } else {
                    debug!(tool_name, "denying Claude Code built-in tool use");
                    default_tool_permission_response(
                        /*allow*/ false,
                        input,
                        Some("Claude Code built-in tools are disabled in clamp mode; use Chaos-managed tools instead.".to_string()),
                    )
                };
                let response = ControlResponse::success(request_id, payload);
                self.write_json(&serde_json::to_value(response)?).await?;
            }
            "mcp_message" => {
                let server_name = request
                    .get("server_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let mcp_message = JsonRpcRequest::from_value(
                    request.get("message").cloned().unwrap_or(Value::Null),
                )?;

                debug!(server_name, "MCP message from claude");

                let mcp_response = if let Some(handler) = &self.mcp_message_handler {
                    handler(server_name.to_string(), mcp_message)
                        .await
                        .map_err(ClampError::ControlError)?
                } else {
                    default_mcp_error_response(server_name, &mcp_message)
                };

                let response = ControlResponse::success(
                    request_id,
                    serde_json::json!({"mcp_response": serde_json::to_value(mcp_response)?}),
                );
                self.write_json(&serde_json::to_value(response)?).await?;
            }
            _ => {
                warn!(subtype, "unhandled control request subtype");
                let response = ControlResponse::error(
                    request_id,
                    format!("unsupported control request: {subtype}"),
                );
                self.write_json(&serde_json::to_value(response)?).await?;
            }
        }

        Ok(())
    }
}

fn stderr_indicates_auth_failure(stderr_tail: &StdMutex<VecDeque<String>>) -> bool {
    let tail = stderr_tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tail.iter().any(|line| text_indicates_auth_failure(line))
}

fn text_indicates_auth_failure(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "not logged in",
        "not authenticated",
        "authentication required",
        "authentication failed",
        "oauth token",
        "invalid api key",
        "please run /login",
        "please run claude auth login",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn result_indicates_error(subtype: Option<&str>, is_error: bool) -> bool {
    is_error || subtype.is_some_and(|subtype| subtype != "success")
}

/// Longest failed-result detail carried in a `TurnFailed`, in characters.
const FAILED_RESULT_DETAIL_LIMIT: usize = 400;

fn failed_result_suffix(subtype: Option<&str>, detail: Option<&str>) -> String {
    let subtype = subtype.filter(|subtype| !subtype.is_empty() && *subtype != "success");
    match (subtype, detail) {
        (Some(subtype), Some(detail)) => format!(" ({subtype}): {detail}"),
        (Some(subtype), None) => format!(" ({subtype})"),
        (None, Some(detail)) => format!(": {detail}"),
        (None, None) => String::new(),
    }
}

/// A failed result as an error. Classification and the carried detail read
/// one reason source (`failed_result_reason`), so a login failure reported
/// only in `errors` is still `AuthenticationUnavailable`; a Cloudflare 403
/// matches no auth marker and stays a `TurnFailed` that names itself.
fn classify_failed_result(
    result: &Value,
    subtype: Option<&str>,
    errors: &[Value],
    stderr_says_auth: bool,
) -> ClampError {
    let reason = failed_result_reason(result, errors).unwrap_or_default();
    if stderr_says_auth || text_indicates_auth_failure(&reason) {
        ClampError::AuthenticationUnavailable
    } else {
        ClampError::TurnFailed {
            subtype: subtype.map(str::to_owned),
            detail: failed_result_detail(result, errors),
        }
    }
}

/// What Claude Code said about a failed turn, raw: the result text, or the
/// errors list joined when the result is empty.
fn failed_result_reason(result: &Value, errors: &[Value]) -> Option<String> {
    let value_text = |value: &Value| match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    };
    value_text(result)
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            let joined = errors
                .iter()
                .filter_map(value_text)
                .collect::<Vec<_>>()
                .join("; ");
            (!joined.trim().is_empty()).then_some(joined)
        })
}

/// What Claude Code said about a failed turn, made safe to log and to hand
/// to a host: markup stripped (an HTML error page keeps its words), runs of
/// whitespace collapsed, credential shapes redacted, length bounded.
fn failed_result_detail(result: &Value, errors: &[Value]) -> Option<String> {
    let raw = failed_result_reason(result, errors)?;
    let text = crate::antigravity::sanitise_diagnostic(&strip_markup(&raw));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    if text.chars().count() > FAILED_RESULT_DETAIL_LIMIT {
        let mut bounded: String = text.chars().take(FAILED_RESULT_DETAIL_LIMIT - 1).collect();
        bounded.push('…');
        return Some(bounded);
    }
    Some(text)
}

fn strip_markup(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    // Patterns that fail to compile leave the text as it was; a test pins
    // that both strip a real challenge page.
    static SCRIPT: std::sync::LazyLock<Option<regex_lite::Regex>> =
        std::sync::LazyLock::new(|| {
            regex_lite::Regex::new(r"(?is)<(script|style)\b.*?</(script|style)\s*>").ok()
        });
    static TAG: std::sync::LazyLock<Option<regex_lite::Regex>> =
        std::sync::LazyLock::new(|| regex_lite::Regex::new(r"(?s)<[!/?]?[A-Za-z][^<>]*>").ok());
    let mut text = text.to_owned();
    for pattern in [&*SCRIPT, &*TAG].into_iter().flatten() {
        text = pattern.replace_all(&text, " ").into_owned();
    }
    text
}

fn control_response_request_id(msg: &Message) -> Option<&str> {
    let Message::ControlResponse { response } = msg else {
        return None;
    };
    response.get("request_id").and_then(|v| v.as_str())
}

fn default_tool_permission_response(
    allow: bool,
    input: Value,
    deny_message: Option<String>,
) -> Value {
    if allow {
        serde_json::json!({
            "behavior": "allow",
            "updatedInput": input
        })
    } else {
        serde_json::json!({
            "behavior": "deny",
            "message": deny_message.unwrap_or_else(|| "tool use denied".to_string())
        })
    }
}

fn default_mcp_error_response(
    server_name: &str,
    request_message: &JsonRpcRequest,
) -> JsonRpcResponse {
    JsonRpcResponse::error(
        request_message.id.clone(),
        JsonRpcError::method_not_found(format!(
            "MCP routing not yet implemented for server '{server_name}'"
        )),
    )
}

/// Background task: read stdout line-by-line, parse JSON, send to channel.
async fn read_stdout(stdout: ChildStdout, tx: mpsc::Sender<Message>) {
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();
    let mut json_buffer = String::new();

    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break, // EOF
            Err(e) => {
                error!("stdout read error: {e}");
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Skip non-JSON lines when not mid-buffer
        if json_buffer.is_empty() && !trimmed.starts_with('{') {
            debug!(
                "skipping non-JSON stdout line: {}",
                &trimmed[..trimmed.len().min(200)]
            );
            continue;
        }

        json_buffer.push_str(trimmed);

        // Try to parse — Claude Code may split long JSON across lines
        match serde_json::from_str::<Value>(&json_buffer) {
            Ok(value) => {
                json_buffer.clear();

                // Parse as a typed Message
                let msg = match Message::deserialize(&value) {
                    Ok(msg) => msg,
                    Err(_) => {
                        debug!("unrecognized message type: {:?}", value.get("type"));
                        Message::Unknown
                    }
                };

                if tx.send(msg).await.is_err() {
                    break; // Receiver dropped
                }
            }
            Err(_) => {
                // Incomplete JSON, keep buffering
                if json_buffer.len() > 1_048_576 {
                    error!("JSON buffer exceeded 1MB, dropping");
                    json_buffer.clear();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
