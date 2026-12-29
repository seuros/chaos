//! Only these resident defaults may reach a viewer. Never serialize the
//! configuration, provider records, MCP definitions or permission roots.

use chaos_kern::activity::fleet;
use minijinja::Value;

use crate::ServerState;

pub(super) fn snapshot(state: &ServerState) -> Value {
    let config = &state.config;
    let permissions = &config.permissions;
    let access = &state.monitor.access;
    let sessions = match state.sessions.as_deref() {
        None => "Off",
        Some(manager) if manager.recovery_only() => "Recovery only",
        Some(manager) if manager.store.is_some() => "Durable",
        Some(_) => "In memory",
    };
    #[cfg(feature = "mcpd")]
    let mcp_endpoint = state.mcp.is_some();
    #[cfg(not(feature = "mcpd"))]
    let mcp_endpoint = false;

    minijinja::context! {
        host => fleet::local_host(),
        version => chaos_ipc::product::CHAOS_VERSION,
        loopback => access.loopback_bind,
        token_required => access.token.is_some(),
        shared => fleet::database::shared(&config.storage_url),
        ephemeral => config.ephemeral,
        sessions,
        session_ttl => state.sessions.as_ref().map(|manager| manager.ttl.as_secs()),
        max_concurrent => state.max_concurrent,
        timeout => state.timeout.as_secs(),
        body_limit => body_limit(state.body_limit),
        mcp_endpoint,
        mcp_servers => config.mcp_servers.get().len(),
        provider => identifier(&config.model_provider_id),
        model => config.model.as_deref().map(identifier),
        review_model => config.review_model.as_deref().map(identifier),
        effort => config.model_reasoning_effort.map(|v| v.to_string()),
        verbosity => config.model_verbosity.map(|v| v.to_string()),
        service_tier => config.service_tier.map(|v| v.to_string()),
        context_window => config.model_context_window,
        auto_compact => config.model_auto_compact_token_limit,
        compact_scope => super::name(&config.model_auto_compact_token_limit_scope),
        tool_output => config.tool_output_token_limit,
        protected_files => config.protected_context_files.len(),
        recall => config.recall_automatic,
        approval => permissions.approval_policy.get().to_string(),
        sandbox => permissions.sandbox_policy.get().to_string(),
        network => permissions.socket_policy.to_string(),
        login_shell => permissions.allow_login_shell,
        web_search => config.web_search_mode.get().to_string(),
        hook_approval => super::name(&config.hook_approval_policy),
        collaboration => config.collab_enabled,
        threads => config.agent_max_threads,
        depth => config.agent_max_depth,
        roles => config.agent_roles.len(),
        minion_jobs => config.minion_jobs_allowed,
        job_timeout => config.minion_job_max_runtime_seconds,
    }
}

/// Allow ordinary provider/model names, including `vendor/model:tag`, not
/// arbitrary URLs, paths or free-form configuration strings.
fn identifier(value: &str) -> &str {
    let plain = value.split('/').all(|part| {
        part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
    });
    if plain { value } else { "Custom" }
}

fn body_limit(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = KIB * KIB;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}
