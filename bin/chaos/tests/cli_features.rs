use anyhow::Result;
use assert_cmd::Command;
use tempfile::TempDir;

fn command(home: &TempDir) -> Command {
    chaos_kern::test_support::bootstrap_sqlite(home.path())
        .unwrap_or_else(|err| panic!("bootstrap test home: {err}"));
    // Test this feature selection, not a separately installed/exported TUI binary.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chaos"));
    cmd.env("CHAOS_HOME", home.path())
        .env_remove("CHAOS_STORAGE_URL")
        .env_remove("CHAOS_BEARER_TOKEN")
        .env("TERM", "dumb")
        .env("NO_COLOR", "1")
        .timeout(std::time::Duration::from_secs(10));
    cmd
}

#[cfg(not(feature = "tui"))]
#[test]
fn headless_startup_reports_available_commands_and_requires_serve_auth() -> Result<()> {
    use predicates::str::contains;

    let home = TempDir::new()?;
    let no_command = command(&home)
        .assert()
        .failure()
        .stderr(contains("this build has no TUI"));
    if !cfg!(feature = "mcpd") {
        assert!(
            !String::from_utf8_lossy(&no_command.get_output().stderr).contains("mcp serve"),
            "headless error must not suggest the unavailable MCP daemon"
        );
    }
    command(&home)
        .arg("serve")
        .assert()
        .failure()
        .stderr(contains("bearer token is required"));
    Ok(())
}

#[test]
fn clamp_bridge_entrypoint_is_independent_of_mcpd() -> Result<()> {
    let home = TempDir::new()?;
    // Reaching bridge-specific configuration validation proves this is the
    // real clamp entrypoint, even when the MCP daemon feature is disabled.
    command(&home)
        .arg("clamp-session-bridge")
        .env_remove("CHAOS_CLAMP_MCP_SOCKET")
        .env_remove("CHAOS_CLAMP_MCP_TOKEN")
        .assert()
        .failure()
        .stdout(predicates::str::is_empty())
        .stderr(predicates::str::contains("missing CHAOS_CLAMP_MCP_SOCKET"));
    Ok(())
}
