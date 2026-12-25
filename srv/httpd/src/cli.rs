use std::path::PathBuf;

/// CLI arguments for `chaos serve`.
#[derive(Debug, usage_rs::Args)]
#[cfg_attr(test, derive(Default))]
pub struct ServeCli {
    /// TCP bind address.
    #[usage(long = "bind", default = "127.0.0.1")]
    pub bind: String,

    /// TCP listen port.
    #[usage(long = "port", default = "4000")]
    pub port: u16,

    /// Opt in to the separate HTTPS-only phone listener on a concrete LAN IP:port.
    /// Requires a loopback monitor, Postgres and the three mobile credential files.
    #[usage(long = "mobile-listen")]
    pub mobile_listen: Option<std::net::SocketAddr>,

    /// PEM leaf certificate for the phone listener. Its fingerprint is in the QR.
    #[usage(long = "mobile-cert")]
    pub mobile_cert: Option<PathBuf>,

    /// Private PEM key for the phone listener.
    #[usage(long = "mobile-key")]
    pub mobile_key: Option<PathBuf>,

    /// File containing the separate random operator secret used to pair/revoke.
    #[usage(long = "mobile-admin-file")]
    pub mobile_admin_file: Option<PathBuf>,

    /// Bearer token for triggers, live monitoring and MCP. Falls back to `CHAOS_BEARER_TOKEN`
    /// env var. Empty tokens are rejected.
    #[usage(long = "bearer-token", env = "CHAOS_BEARER_TOKEN")]
    pub bearer_token: Option<String>,

    /// Trigger/retained-turn deadline and body-read/MCP response timeout, in seconds.
    #[usage(long = "timeout", default = "600")]
    pub timeout: u64,

    /// Shared trigger/retained-turn and MCP POST ingress capacity. MCP releases
    /// its slot at response creation, not SSE completion; MCP root workflows
    /// separately allow 4 per session.
    #[usage(long = "max-concurrent", default = "4")]
    pub max_concurrent: usize,

    /// MCP SSE connections per session: the standalone GET stream and one per
    /// request in flight.
    #[usage(long = "mcp-max-streams", default = "10")]
    pub mcp_max_streams: usize,

    /// Maximum JSON request body size in bytes.
    #[usage(long = "body-limit", default = "1048576")]
    pub body_limit: usize,

    /// Enable the experimental retained-session API alongside /api/trigger.
    #[usage(long = "sessions")]
    pub sessions: bool,

    /// Enable authenticated MCP Streamable HTTP at the fixed /mcp endpoint.
    #[cfg(feature = "mcpd")]
    #[usage(long = "mcp")]
    pub mcp: bool,

    /// Viewer token for /monitor. Without it the monitor needs no token; set it
    /// to share the pane over an untrusted network. Must differ from the bearer,
    /// recovery and operator tokens. Falls back to `CHAOS_MONITOR_TOKEN` env var.
    #[usage(long = "monitor-token", env = "CHAOS_MONITOR_TOKEN")]
    pub monitor_token: Option<String>,

    /// Operator token for project trust, MCP server administration, imports and Recall
    /// reindexing over MCP. Requires --mcp and must differ from the bearer and recovery
    /// tokens; without it the operator tools are not served.
    /// Falls back to `CHAOS_OPERATOR_TOKEN` env var.
    #[cfg(feature = "mcpd")]
    #[usage(long = "operator-token", env = "CHAOS_OPERATOR_TOKEN")]
    pub operator_token: Option<String>,

    /// Allow this browser Origin for MCP (repeatable).
    #[cfg(feature = "mcpd")]
    #[usage(long = "mcp-allowed-origin", var)]
    pub mcp_allowed_origin: Vec<String>,

    /// Persist retained-session identity/outcomes in journald under this namespace.
    /// Requires --sessions and forbids --ephemeral.
    #[usage(long = "session-scope")]
    pub session_scope: Option<String>,

    /// Enable operator recovery mutations with a separate token.
    /// Requires --session-scope; also accepts CHAOS_RECOVERY_TOKEN.
    #[usage(long = "recovery-token", env = "CHAOS_RECOVERY_TOKEN")]
    pub recovery_token: Option<String>,

    /// Inspect/drain retained records without booting or admitting execution.
    /// Requires --session-scope and a separate --recovery-token.
    #[usage(long = "session-recovery-only")]
    pub session_recovery_only: bool,

    /// Deliver durable terminal events to this trusted, server-owned URL.
    /// HTTPS required, except literal loopback HTTP for local development.
    #[usage(long = "session-webhook-url")]
    pub session_webhook_url: Option<String>,

    /// Environment variable containing the webhook HMAC key (at least 32 bytes).
    #[usage(
        long = "session-webhook-secret-env",
        default = "CHAOS_SESSION_WEBHOOK_SECRET"
    )]
    pub session_webhook_secret_env: String,

    /// Maximum retained records (including tombstones), and MCP sessions per transport.
    #[usage(long = "max-sessions", default = "32")]
    pub max_sessions: usize,

    /// Retained-session lifetime and MCP session inactivity timeout, in seconds.
    #[usage(long = "session-ttl", default = "3600")]
    pub session_ttl: u64,

    /// Default model for triggers and retained sessions.
    #[usage(short = 'm', long = "model")]
    pub model: Option<String>,

    /// Sandbox policy for model-generated commands.
    #[usage(long = "sandbox", value_enum)]
    pub sandbox: Option<chaos_getopt::SandboxModeCliArg>,

    /// Match `chaos exec` behavior for headless runs outside trusted repos.
    #[usage(long = "skip-git-repo-check")]
    pub skip_git_repo_check: bool,

    /// Run without persisting session history.
    #[usage(long = "ephemeral")]
    pub ephemeral: bool,

    /// Working root for triggered processes.
    #[usage(short = 'C', long = "cd")]
    pub cd: Option<PathBuf>,
}
