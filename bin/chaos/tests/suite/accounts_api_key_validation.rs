use assert_cmd::Command;
use chaos_kern::OPENAI_PROVIDER_ID;
use chaos_kern::auth::AuthCredentialsStoreMode;
use chaos_kern::auth::load_auth_dot_json;
use predicates::str::contains;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

fn accounts(home: &TempDir, provider: &str) -> Command {
    chaos_kern::test_support::bootstrap_sqlite(home.path())
        .unwrap_or_else(|err| panic!("bootstrap test home: {err}"));
    let mut command = Command::new(env!("CARGO_BIN_EXE_chaos"));
    command
        .current_dir(home.path())
        .env("CHAOS_HOME", home.path())
        .env_remove("CHAOS_STORAGE_URL")
        .env("NO_COLOR", "1")
        .timeout(std::time::Duration::from_secs(15))
        .args([
            "-c",
            "cli_auth_credentials_store=\"file\"",
            "-c",
            &format!("model_provider=\"{provider}\""),
            "accounts",
        ]);
    command
}

fn account_command(home: &TempDir, provider: &str) -> Command {
    let mut command = accounts(home, provider);
    command.arg("--with-api-key");
    command
}

fn assert_anthropic_key_rejected(home: &TempDir, key: &str) -> assert_cmd::assert::Assert {
    account_command(home, "anthropic")
        .write_stdin(key)
        .assert()
        .failure()
        .stderr(contains("Invalid API key for Anthropic"))
}

#[test]
fn cli_lists_and_switches_between_accounts_across_invocations() {
    let home = TempDir::new().unwrap();
    for key in ["sk-proj-first-test", "sk-proj-second-test"] {
        account_command(&home, OPENAI_PROVIDER_ID)
            .write_stdin(key)
            .assert()
            .success();
    }
    for key in ["sk-proj-work-test", "sk-proj-work-rotated"] {
        account_command(&home, OPENAI_PROVIDER_ID)
            .args(["--label", "work"])
            .write_stdin(key)
            .assert()
            .success();
    }
    let list = accounts(&home, OPENAI_PROVIDER_ID)
        .arg("list")
        .assert()
        .success()
        .stdout(contains("* api-key (API key)"))
        .stdout(contains("default (API key)"))
        .stdout(contains("work (API key)"));
    assert!(!String::from_utf8_lossy(&list.get_output().stdout).contains("sk-proj-"));
    accounts(&home, OPENAI_PROVIDER_ID)
        .args(["use", "default"])
        .assert()
        .success();
    let stored = load_auth_dot_json(home.path(), AuthCredentialsStoreMode::File)
        .unwrap()
        .unwrap();
    assert_eq!(stored.provider_accounts(OPENAI_PROVIDER_ID).len(), 3);
    assert_eq!(
        stored.providers[OPENAI_PROVIDER_ID].api_key.as_deref(),
        Some("sk-proj-first-test")
    );
    assert_eq!(
        stored.standby[OPENAI_PROVIDER_ID]["work"]
            .api_key
            .as_deref(),
        Some("sk-proj-work-rotated")
    );
}

#[test]
fn cli_account_key_validation_rejects_without_creating_or_overwriting_credentials() {
    let home = TempDir::new().unwrap();
    let wrong_key = "sk-proj-wrong-provider-secret";
    let rejected = assert_anthropic_key_rejected(&home, wrong_key);
    assert!(!String::from_utf8_lossy(&rejected.get_output().stderr).contains(wrong_key));
    assert!(!home.path().join("auth.json").exists());

    let valid_key = "sk-ant-api03-cli-fixture";
    account_command(&home, "anthropic")
        .write_stdin(format!(" {valid_key}\n"))
        .assert()
        .success();
    let path = home.path().join("auth.json");
    let before = std::fs::read(&path).unwrap();
    assert_eq!(
        load_auth_dot_json(home.path(), AuthCredentialsStoreMode::File)
            .unwrap()
            .unwrap()
            .provider_record("anthropic")
            .unwrap()
            .api_key
            .as_deref(),
        Some(valid_key)
    );

    assert_anthropic_key_rejected(&home, wrong_key);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
