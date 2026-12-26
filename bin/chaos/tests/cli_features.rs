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

#[tokio::test]
async fn doctor_checks_effective_settings_and_mcp_without_printing_references() -> Result<()> {
    use predicates::str::contains;

    let home = TempDir::new()?;
    command(&home).args(["config", "doctor"]).assert().success();
    let reference = "keyring:chaos-settings/7b795f3b-2586-45d4-ac42-dbd17e8f1ad7";
    let server = toml::from_str(&format!(
        "command = 'never-start-this-server'\n[env]\nPRIVATE_NAME = '{reference}'"
    ))?;
    chaos_kern::config::upsert_global_mcp_server(home.path(), "docs", &server).await?;
    for (scope, key) in [
        (vec!["-g"], "keyring:chaos-settings/not-a-uuid"),
        (vec![], reference),
    ] {
        let backend = serde_json::json!({"kind":"jev","api_key":key}).to_string();
        command(&home)
            .arg("config")
            .args(scope)
            .args(["set", "reflex.typesafe", &backend])
            .assert()
            .success();
    }
    for (args, issue) in [
        (vec!["config", "doctor"], "missing from the local vault"),
        (
            vec!["config", "-g", "doctor"],
            "invalid credential reference",
        ),
    ] {
        let result = command(&home)
            .args(args)
            .assert()
            .failure()
            .stdout(contains("Local credentials: 0/2 available"))
            .stdout(contains("mcp.docs.env"))
            .stdout(contains("/reflex"));
        let output = result.get_output();
        let message = String::from_utf8_lossy(&output.stdout);
        assert!(
            message
                .lines()
                .any(|line| line.contains("reflex.typesafe.api_key") && line.contains(issue))
        );
        for text in ["keyring:", "7b795f3b", "not-a-uuid", "PRIVATE_NAME"] {
            assert!(!message.contains(text));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(text));
        }
    }
    assert!(!home.path().join("secrets/local.age").exists());
    Ok(())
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
