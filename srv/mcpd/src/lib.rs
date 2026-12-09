//! Chaos MCP server — built on mcp-host.
#![deny(clippy::print_stdout, clippy::print_stderr)]

use std::collections::HashMap;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::path::PathBuf;
use std::sync::Arc;

use chaos_argv::Arg0DispatchPaths;
use chaos_getopt::CliConfigOverrides;
use chaos_ipc::product::CHAOS_VERSION;
use chaos_kern::config::Config;
use chaos_kern::config::types::McpServerConfig;
use chaos_kern::config::types::McpServerTransportConfig;
use chaos_snitch::tracing::subscriber as tracing_subscriber;
use chaos_snitch::tracing::subscriber::EnvFilter;
use mcp_host::prelude::*;
use tracing_subscriber::prelude::*;

/// Environment variable used to detect when `chaos mcp serve` is running
/// inside another `chaos mcp serve` — see [`guard_against_recursive_mcpd`].
const CHAOS_MCPD_DEPTH_ENV: &str = "CHAOS_MCPD_DEPTH";

/// Hard cap on nested chaos-mcpd instances. One level of nesting is enough
/// to support running `chaos mcp serve` from inside a chaos session that
/// spawned it (e.g. a debugging scenario); anything beyond that is
/// guaranteed to be a configuration-induced skynet attack (or AI overtake).
const CHAOS_MCPD_MAX_DEPTH: u32 = 1;

mod builtin_resources;
mod chaos_runner;
mod chaos_tool;
mod elicitation;
mod exec_approval;
mod factory;
mod import_tools;
mod mcp_admin_tools;
mod models_tool;
mod operator;
mod outgoing_message;
mod patch_approval;
mod recall_tools;
mod session_state;
mod telemetry;
mod trust_tools;
mod workflow_app;
mod workflows;

pub use crate::chaos_tool::ChaosToolParams;
pub use crate::elicitation::ApprovalElicitationAction;
pub use crate::elicitation::ApprovalElicitationResponse;
pub use crate::exec_approval::ExecApprovalElicitRequestMeta;
pub use crate::exec_approval::ExecApprovalElicitRequestParams;
pub use crate::exec_approval::ExecApprovalResponse;
pub use crate::factory::McpServerHandle;
pub use crate::factory::build_server;
pub use crate::import_tools::register_operator_import_tools;
pub use crate::mcp_admin_tools::register_operator_mcp_tools;
pub use crate::operator::OPERATOR_PRINCIPAL;
pub use crate::patch_approval::PatchApprovalElicitRequestMeta;
pub use crate::patch_approval::PatchApprovalElicitRequestParams;
pub use crate::patch_approval::PatchApprovalResponse;
pub use crate::recall_tools::register_operator_recall_tools;
pub use crate::trust_tools::register_operator_trust_tools;

const DEFAULT_ANALYTICS_ENABLED: bool = true;
const OTEL_SERVICE_NAME: &str = "chaos_mcpd";
const CHAOS_WEBSITE_URL: &str = "https://github.com/seuros/chaos";
const MCP_SERVER_DESCRIPTION: &str = "Command center for the Agents of ChaOS";

pub async fn run_main(
    arg0_paths: Arg0DispatchPaths,
    cli_config_overrides: CliConfigOverrides,
) -> IoResult<()> {
    // Refuse to boot if we're already running inside another chaos-mcpd
    // beyond the permitted nesting depth. Catches the fork-bomb / skynet
    // scenario where a project `.mcp.json` lists `chaos mcp serve` as one
    // of its servers and each nested session spawns another sidecar.
    guard_against_recursive_mcpd()?;

    // Parse CLI overrides and load base Config.
    let cli_kv_overrides = cli_config_overrides.parse_overrides().map_err(|e| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("error parsing -c overrides: {e}"),
        )
    })?;
    let mut config = Config::load_with_cli_overrides(cli_kv_overrides)
        .await
        .map_err(|e| {
            std::io::Error::new(ErrorKind::InvalidData, format!("error loading config: {e}"))
        })?;

    // Second layer of defense: strip any `chaos mcp serve` self-reference
    // from the merged mcp_servers table. Project `.mcp.json` files in the
    // wild list `chaos` as a server (useful when editing from Claude Code
    // or another host), and we don't want to spawn a child chaos-mcpd from
    // our own session.
    strip_chaos_self_reference_from_mcp_servers(&mut config);

    // OpenTelemetry setup.
    let otel = chaos_kern::otel_init::build_provider(
        &config,
        CHAOS_VERSION,
        Some(OTEL_SERVICE_NAME),
        DEFAULT_ANALYTICS_ENABLED,
    )
    .map_err(|e| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("error loading otel config: {e}"),
        )
    })?;

    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(EnvFilter::from_default_env());
    let otel_logger_layer = otel.as_ref().and_then(|provider| provider.logger_layer());
    let otel_tracing_layer = otel.as_ref().and_then(|provider| provider.tracing_layer());

    let _ = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(otel_logger_layer)
        .with(otel_tracing_layer)
        .try_init();

    // The same factory can be embedded with HTTP or in-process transports.
    // Keep recursion guards and telemetry in the stdio entry point.
    let mut handle = build_server(Arc::new(config), arg0_paths).await?;
    let result = handle
        .server
        .run(StdioTransport::new())
        .await
        .map_err(|e| std::io::Error::other(format!("mcp server error: {e}")));
    let cleanup = handle.shutdown().await;
    result.and(cleanup)
}

/// Returns `Err(ErrorKind::WouldBlock)` if the current process is already
/// nested deeper than `CHAOS_MCPD_MAX_DEPTH` layers of `chaos mcp serve`.
/// On success, bumps the depth counter so children inherit the new value.
fn guard_against_recursive_mcpd() -> IoResult<()> {
    let depth: u32 = std::env::var(CHAOS_MCPD_DEPTH_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    if depth > CHAOS_MCPD_MAX_DEPTH {
        return Err(std::io::Error::new(
            ErrorKind::WouldBlock,
            format!(
                "chaos mcp serve refusing to start: already nested {depth} level(s) deep \
                 (max {CHAOS_MCPD_MAX_DEPTH}). This means a parent chaos session spawned \
                 us as an MCP server — check your project `.mcp.json` or user config for \
                 a `chaos` server entry that points at this binary."
            ),
        ));
    }

    // SAFETY: single-threaded at startup; nothing else is reading env yet.
    // `set_var` is `unsafe` on newer rustc because concurrent getenv is UB
    // on some platforms, but we're pre-tokio-runtime here.
    unsafe {
        std::env::set_var(CHAOS_MCPD_DEPTH_ENV, (depth + 1).to_string());
    }
    Ok(())
}

/// Canonicalizes a path without panicking if it doesn't exist. Falls back
/// to the original path when canonicalization fails so caller-side equality
/// checks still work against non-existent paths (e.g. removed binaries).
fn canonicalize_lossy(path: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn resolve_command_path(command_path: &std::path::Path) -> Option<PathBuf> {
    if command_path.components().count() > 1 {
        return Some(canonicalize_lossy(command_path));
    }

    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(command_path))
        .find(|candidate| candidate.exists())
        .map(|candidate| canonicalize_lossy(&candidate))
}

/// Filter `config.mcp_servers` in place, removing any stdio entry that
/// resolves to the current chaos binary invoking `mcp serve`. Anything
/// else (dictator, necromancer, third-party servers, streamable-http) is
/// left untouched.
fn strip_chaos_self_reference_from_mcp_servers(config: &mut Config) {
    let self_exe = std::env::current_exe().ok().map(|p| canonicalize_lossy(&p));
    let self_stem = self_exe
        .as_ref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::to_string);

    let original: HashMap<String, McpServerConfig> = config.mcp_servers.get().clone();
    let mut filtered = HashMap::with_capacity(original.len());
    let mut dropped: Vec<String> = Vec::new();

    for (name, entry) in original {
        if is_chaos_self_reference(&entry, self_exe.as_deref(), self_stem.as_deref()) {
            dropped.push(name);
        } else {
            filtered.insert(name, entry);
        }
    }

    for name in &dropped {
        tracing::warn!(
            server = %name,
            "dropping chaos self-reference from mcp_servers to avoid recursive chaos-mcpd spawn"
        );
    }

    if !dropped.is_empty()
        && let Err(e) = config.mcp_servers.set(filtered)
    {
        tracing::error!(
            error = %e,
            "failed to apply filtered mcp_servers after stripping self-references"
        );
    }
}

fn is_chaos_self_reference(
    entry: &McpServerConfig,
    self_exe: Option<&std::path::Path>,
    self_stem: Option<&str>,
) -> bool {
    let McpServerTransportConfig::Stdio { command, args, .. } = &entry.transport else {
        return false;
    };

    // Only `mcp serve` (or `mcp` alone, which the cli also routes to serve
    // in future subcommands) counts as recursive. Plain `chaos exec ...`
    // etc. is fine — it's a different role.
    let invokes_mcp = args.iter().any(|a| a == "mcp");
    if !invokes_mcp {
        return false;
    }

    let command_path = std::path::Path::new(command);
    let resolved_command = resolve_command_path(command_path);

    // `resolved_command` is already canonicalized via `canonicalize_lossy`;
    // mirror that on `self_exe` so platforms with symlinked tmp/var dirs
    // (notably macOS `/var -> /private/var`) compare equal.
    if let Some(exe) = self_exe {
        let canonical_exe = canonicalize_lossy(exe);
        if resolved_command.as_deref() == Some(canonical_exe.as_path()) {
            return true;
        }
    }

    // Fallback: match unresolved bare `chaos` by basename. Explicit paths
    // that resolve elsewhere on PATH are not self-references.
    if let Some(stem) = self_stem
        && resolved_command.is_none()
        && command_path.components().count() == 1
        && let Some(cmd_stem) = command_path.file_stem().and_then(|s| s.to_str())
        && cmd_stem == stem
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests;
