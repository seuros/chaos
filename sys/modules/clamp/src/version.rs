use std::path::Path;
use std::time::Duration;

use tokio::process::Command;

use crate::antigravity::AntigravityError;
use crate::transport::ClampError;

/// Clamp protocol v2 requires `--allow-account-switch` for native resumes.
pub const MIN_CLAUDE_CODE: Version = Version(2, 1, 341);

/// The first `agy` that accepts `--input-format stream-json`. Its finished model
/// steps report their own `usage`, which the context load is read from, on a
/// first turn and on a resumed one.
pub const MIN_ANTIGRAVITY: Version = Version(1, 1, 15);

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A CLI release, `major.minor.patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u32, pub u32, pub u32);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The release in `--version` output: `2.1.341 (Claude Code)` from Claude Code,
/// a bare `1.6.4` from `agy`.
pub fn parse(output: &str) -> Option<Version> {
    let word = output.split_whitespace().next()?;
    let mut parts = word.split('.').map(str::parse::<u32>);
    let version = Version(
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    parts.next().is_none().then_some(version)
}

/// Refuse a Claude Code older than [`MIN_CLAUDE_CODE`]. The binary is asked
/// on every spawn, from the directory the child will run in: a version-manager
/// shim resolves per directory and per pin, so no earlier answer is trusted.
pub async fn ensure_supported(
    cli: &Path,
    cwd: Option<&Path>,
    env_remove: &[String],
) -> Result<Version, ClampError> {
    let mut probe = Command::new(cli);
    probe.arg("--version").kill_on_drop(true);
    if let Some(cwd) = cwd {
        probe.current_dir(cwd);
    }
    crate::child_env::strip(&mut probe, env_remove);
    at_least(MIN_CLAUDE_CODE, probe)
        .await
        .map_err(|found| ClampError::UnsupportedClaudeCode {
            cli: cli.display().to_string(),
            found,
        })
}

/// Refuse an `agy` older than [`MIN_ANTIGRAVITY`]. `command` starts `cli` the
/// way the turn will (sandbox, home, directory, proxy), with no session bridge
/// and no arguments for the CLI yet.
pub(crate) async fn ensure_antigravity_supported(
    cli: &Path,
    mut command: Command,
) -> Result<Version, AntigravityError> {
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    at_least(MIN_ANTIGRAVITY, command)
        .await
        .map_err(|found| AntigravityError::UnsupportedCli {
            cli: cli.display().to_string(),
            found,
        })
}

/// Run a `--version` probe and compare its answer with `minimum`. The error
/// says what was found instead, and never repeats output that is not a version.
async fn at_least(minimum: Version, mut probe: Command) -> Result<Version, String> {
    let output = tokio::time::timeout(VERSION_PROBE_TIMEOUT, probe.output())
        .await
        .map_err(|_| "no answer to --version".to_owned())?
        .map_err(|error| format!("cannot run --version: {error}"))?;
    if !output.status.success() {
        return Err(format!("--version failed: {}", output.status));
    }
    let version = parse(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| "unrecognized --version output".to_owned())?;
    if version < minimum {
        return Err(format!("found {version}"));
    }
    Ok(version)
}

#[cfg(test)]
mod tests;
