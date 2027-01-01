use super::*;

#[test]
fn native_command_removes_daemon_credentials_after_environment_overrides() {
    let names = [
        "CHAOS_BEARER_TOKEN",
        "CHAOS_RECOVERY_TOKEN",
        "CUSTOM_WEBHOOK_SIGNING_KEY",
    ];
    let config = AntigravityConfig {
        env_remove: names.iter().map(|name| (*name).into()).collect(),
        ..Default::default()
    };
    let command = build_command(Path::new("agy"), &config, None);
    for name in names {
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(key, value)| key == name && value.is_none())
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_turn_keeps_the_native_child_owned_until_explicit_termination() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("agy");
    std::fs::write(
        &path,
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 999.0.0; exit 0; fi
IFS= read -r input
printf '{"event":"init","conversation_id":"cancelled-native","init":{"model":"gemini-test"}}\n'
exec sleep 600
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut transport = AntigravityTransport::new(AntigravityConfig {
        cli_path: Some(path),
        home: Some(directory.path().join("home")),
        bridge: Some(test_bridge(directory.path())),
        ..Default::default()
    })
    .unwrap();
    let (events, mut observed) = mpsc::channel(1);
    {
        let turn = transport.run_turn_streamed("hello", Some(&events));
        tokio::pin!(turn);
        tokio::select! {
            event = observed.recv() => std::assert_matches!(event, Some(AntigravityEvent::Init { .. })),
            result = &mut turn => panic!("native turn exited before cancellation: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("native peer did not become ready"),
        }
    }
    assert!(
        transport.child.is_some(),
        "dropping inference must not detach its child"
    );
    transport.terminate().await.unwrap();
    assert!(transport.child.is_none());
    transport.terminate().await.unwrap();
}

fn test_bridge(dir: &Path) -> AntigravityBridgeConfig {
    AntigravityBridgeConfig {
        socket_path: dir.join("bridge.sock"),
        token: "ephemeral-test-token".to_string(),
        chaos_executable: dir.join("chaos"),
    }
}

const OBSERVED_STREAM: &[u8] = br#"{"event":"init","conversation_id":"conversation-1","init":{"model":"gemini-3.1-pro-low","permission_mode":"request-review","tools":["run_command"]}}
{"event":"step_update","step_update":{"conversation_id":"conversation-1","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"hello\n","usage":{"input_tokens":11,"output_tokens":7,"thinking_tokens":5,"cache_read_tokens":3,"total_tokens":26}}}
{"event":"step_update","step_update":{"conversation_id":"conversation-1","step_index":4,"state":"DONE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"parameters":{"ServerName":"chaos","ToolName":"read_file"},"output":"ok"}}}
{"event":"step_update","step_update":{"conversation_id":"conversation-1","step_index":5,"state":"DONE","step_type":"future_checkpoint_kind"}}
{"event":"result","result":{"conversation_id":"conversation-1","status":"SUCCESS","response":"hello\n","duration_seconds":1.5,"num_turns":1,"usage":{"input_tokens":11,"output_tokens":7,"thinking_tokens":5,"cache_read_tokens":3,"total_tokens":26}}}
"#;

/// One realistic stream covers init, text, tool, forward-compatible step
/// kinds, and the terminal result — and proves each is forwarded to the
/// sink before the invocation ends.
#[tokio::test]
async fn streams_observed_events_to_the_sink_as_they_parse() {
    let (tx, mut rx) = mpsc::channel(16);
    let events = read_events(OBSERVED_STREAM, Some(&tx))
        .await
        .expect("events should parse");
    drop(tx);

    let mut streamed = Vec::new();
    while let Some(event) = rx.recv().await {
        streamed.push(event);
    }
    assert_eq!(streamed, events);
    assert_eq!(events.len(), 5);

    let AntigravityEvent::StepUpdate { step_update } = &events[1] else {
        panic!("expected text step");
    };
    assert_eq!(step_update.text_delta.as_deref(), Some("hello\n"));
    let AntigravityEvent::StepUpdate { step_update } = &events[2] else {
        panic!("expected tool step");
    };
    assert_eq!(step_update.tool_name.as_deref(), Some("call_mcp_tool"));
    assert_eq!(
        step_update.tool_info.as_ref().expect("tool info")["output"],
        "ok"
    );
    let AntigravityEvent::StepUpdate { step_update } = &events[3] else {
        panic!("expected unknown step");
    };
    assert_eq!(step_update.step_type, "future_checkpoint_kind");
    let AntigravityEvent::Result { result } = &events[4] else {
        panic!("expected result event");
    };
    assert_eq!(result.response, "hello\n");
    assert_eq!(result.usage.as_ref().expect("usage").thinking_tokens, 5);
}

#[tokio::test]
async fn rejects_stdout_beyond_the_stream_limit() {
    let oversized = vec![b'x'; usize::try_from(STDOUT_LIMIT).expect("limit fits usize") + 1];
    let error = read_events(oversized.as_slice(), None)
        .await
        .expect_err("oversized stdout should be rejected");
    std::assert_matches!(error, AntigravityError::Protocol(_), "{error}");
}

#[test]
fn rejects_unknown_effort_and_unsafe_resume_ids() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let base = AntigravityConfig {
        home: Some(directory.path().join("home")),
        bridge: Some(test_bridge(directory.path())),
        ..Default::default()
    };
    std::assert_matches!(
        AntigravityTransport::new(AntigravityConfig {
            effort: Some("ultra".to_string()),
            ..base.clone()
        })
        .err(),
        Some(AntigravityError::Protocol(_))
    );
    std::assert_matches!(
        AntigravityTransport::with_conversation_id(base, "../other-session".to_string()).err(),
        Some(AntigravityError::Protocol(_))
    );
}

#[test]
fn auth_errors_are_classified_without_returning_diagnostics() {
    assert!(text_indicates_auth_failure(
        "Authentication failed: OAuth token expired"
    ));
    assert!(!text_indicates_auth_failure("model backend unavailable"));
    assert!(!text_indicates_auth_failure(
        "the sign in button was not found on the page"
    ));
}

#[cfg(unix)]
#[test]
fn non_executable_cli_paths_are_rejected() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let script = directory.path().join("agy");
    std::fs::write(&script, "#!/bin/sh\n").expect("write fake agy");
    let config = AntigravityConfig {
        cli_path: Some(script),
        home: Some(directory.path().join("home")),
        bridge: Some(test_bridge(directory.path())),
        ..Default::default()
    };
    std::assert_matches!(find_agy_cli(&config), Err(AntigravityError::CliNotFound(_)));
}

#[cfg(unix)]
#[tokio::test]
async fn transport_runs_fresh_then_resumed_turn_without_api_keys() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    let script = dir.join("agy");
    std::fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 999.0.0; exit 0; fi
case "$*" in
  *--dangerously-skip-permissions*) exit 90 ;;
esac
for argument in "$@"; do
  case "$argument" in
    --print|--print=*) exit 93 ;;
  esac
done
case "$*" in
  *"--input-format stream-json"*) ;;
  *) exit 93 ;;
esac
if [ -n "${GEMINI_API_KEY+x}" ] || [ -n "${GOOGLE_API_KEY+x}" ]; then
  exit 91
fi
case "$CHAOS_CLAMP_MCP_SOCKET" in
  */bridge.sock) ;;
  *) exit 92 ;;
esac
if [ "$CHAOS_CLAMP_MCP_TOKEN" != "ephemeral-test-token" ]; then
  exit 92
fi
cat >> "$HOME/inputs.jsonl"
case "$*" in
  *"--conversation conversation-1"*)
    turns=2
    response=second
    ;;
  *)
    turns=1
    response=first
    ;;
esac
printf '{"event":"init","conversation_id":"conversation-1","init":{"model":"gemini-test","permission_mode":"request-review"}}\n'
printf '{"event":"step_update","step_update":{"conversation_id":"conversation-1","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"%s"}}\n' "$response"
printf '{"event":"result","result":{"conversation_id":"conversation-1","status":"SUCCESS","response":"%s","num_turns":%s,"usage":{"input_tokens":1,"output_tokens":2,"thinking_tokens":3,"cache_read_tokens":4,"total_tokens":10}}}\n' "$response" "$turns"
"#,
    )
    .expect("write fake agy");
    let mut permissions = std::fs::metadata(&script)
        .expect("fake agy metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("make fake agy executable");

    let config = AntigravityConfig {
        cli_path: Some(script),
        home: Some(dir.join("home")),
        cwd: Some(dir.to_path_buf()),
        model: "gemini-test".to_string(),
        print_timeout: Duration::from_secs(5),
        bridge: Some(test_bridge(dir)),
        ..Default::default()
    };
    let mut transport = AntigravityTransport::new(config).expect("create transport");

    let (tx, mut rx) = mpsc::channel(16);
    let first_prompt = "x".repeat(150_000);
    let fresh = transport
        .run_turn_streamed(&first_prompt, Some(&tx))
        .await
        .expect("fresh turn");
    let resumed = transport
        .run_turn("second prompt")
        .await
        .expect("resumed turn");
    drop(tx);

    assert_eq!(fresh.response, "first");
    assert_eq!(resumed.response, "second");
    assert_eq!(transport.conversation_id(), Some("conversation-1"));
    let AntigravityEvent::Result { result } = resumed.events.last().expect("result event") else {
        panic!("expected result event");
    };
    assert_eq!(result.num_turns, Some(2));

    let input_lines =
        std::fs::read_to_string(dir.join("home/inputs.jsonl")).expect("read captured stdin");
    let messages = input_lines
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("valid stream input"))
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["event"], "user");
    assert_eq!(messages[0]["message"]["content"], first_prompt);
    assert_eq!(messages[1]["event"], "user");
    assert_eq!(messages[1]["message"]["content"], "second prompt");

    let mut streamed = Vec::new();
    while let Some(event) = rx.recv().await {
        streamed.push(event);
    }
    assert_eq!(streamed.len(), 3, "only the streamed turn feeds the sink");
}

#[test]
fn command_removes_metered_api_keys_and_never_auto_approves() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    let config = AntigravityConfig {
        home: Some(dir.join("home")),
        bridge: Some(test_bridge(dir)),
        sandbox: Some(AntigravitySandbox {
            env: Default::default(),
            program: PathBuf::from("/usr/lib/chaos/alcatraz"),
            arg0: Some("alcatraz".to_string()),
            args: vec!["--allow-network-for-proxy".to_string(), "--".to_string()],
        }),
        egress: Some(AntigravityEgress {
            proxy_url: "http://127.0.0.1:41234".to_string(),
            ca_bundle_path: Some(dir.join("egress-ca.pem")),
        }),
        ..Default::default()
    };
    let command = build_command(&PathBuf::from("/tmp/agy"), &config, None);
    let std_command = command.as_std();

    // The sandbox helper is what runs; `agy` is an argument to it.
    assert_eq!(
        std_command.get_program().to_string_lossy(),
        "/usr/lib/chaos/alcatraz"
    );
    // A multicall helper dispatches on argv[0]; the standard library has no
    // getter for it, but its `Debug` output brackets the program path and
    // renders an overridden argv[0] as the first argument.
    assert!(
        format!("{std_command:?}").contains("[\"/usr/lib/chaos/alcatraz\"] \"alcatraz\""),
        "helper must be launched under its multicall name: {std_command:?}"
    );
    let args = std_command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(args.iter().any(|arg| arg == "--sandbox"));
    assert!(!args.iter().any(|arg| arg.contains("dangerously")));
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .expect("sandbox argument separator");
    assert_eq!(args[separator + 1], "/tmp/agy");

    let removed = std_command
        .get_envs()
        .filter(|(_, value)| value.is_none())
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(removed.iter().any(|name| name == "GEMINI_API_KEY"));
    assert!(removed.iter().any(|name| name == "GOOGLE_API_KEY"));
    // An inherited NO_PROXY would exempt hosts from the only permitted route.
    assert!(removed.iter().any(|name| name == "NO_PROXY"));
    assert!(removed.iter().any(|name| name == "no_proxy"));
    let envs = std_command
        .get_envs()
        .filter_map(|(name, value)| {
            Some((
                name.to_string_lossy().into_owned(),
                value?.to_string_lossy().into_owned(),
            ))
        })
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(
        envs.get(BRIDGE_TOKEN_ENV).map(String::as_str),
        Some("ephemeral-test-token")
    );
    assert_eq!(
        envs.get(BRIDGE_SOCKET_ENV).map(String::as_str),
        Some(dir.join("bridge.sock").to_string_lossy().as_ref())
    );
    assert_eq!(
        envs.get("HTTPS_PROXY").map(String::as_str),
        Some("http://127.0.0.1:41234")
    );
    assert_eq!(
        envs.get("SSL_CERT_FILE").map(String::as_str),
        Some(dir.join("egress-ca.pem").to_string_lossy().as_ref())
    );
}

#[test]
fn managed_config_exposes_only_chaos_mcp_without_persisting_capability() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    let settings_path = dir.join(".gemini/antigravity-cli/settings.json");
    std::fs::create_dir_all(settings_path.parent().expect("settings parent"))
        .expect("create settings parent");
    std::fs::write(
        &settings_path,
        r#"{"theme":"dark","permissions":{"allow":["command(*)"]}}"#,
    )
    .expect("seed settings");

    let config = AntigravityConfig {
        home: Some(dir.to_path_buf()),
        bridge: Some(test_bridge(dir)),
        ..Default::default()
    };
    prepare_managed_home(&config).expect("prepare managed home");

    let mcp_bytes =
        std::fs::read(dir.join(".gemini/config/mcp_config.json")).expect("read MCP config");
    let mcp: Value = serde_json::from_slice(&mcp_bytes).expect("parse MCP config");
    assert_eq!(
        mcp["mcpServers"]["chaos"]["args"],
        serde_json::json!(["clamp-session-bridge"])
    );
    assert_eq!(
        mcp["mcpServers"]["chaos"]["command"],
        dir.join("chaos").to_string_lossy().as_ref()
    );
    assert!(!String::from_utf8_lossy(&mcp_bytes).contains("ephemeral-test-token"));
    assert!(!String::from_utf8_lossy(&mcp_bytes).contains("bridge.sock"));

    let settings_bytes = std::fs::read(&settings_path).expect("read settings");
    let settings: Value = serde_json::from_slice(&settings_bytes).expect("parse settings");
    assert_eq!(settings["theme"], "dark");
    assert_eq!(
        settings["permissions"]["allow"],
        serde_json::json!([CHAOS_MCP_ALLOW_RULE])
    );
    assert_eq!(
        settings["permissions"]["deny"],
        serde_json::json!(NATIVE_TOOL_DENY_RULES)
    );
    assert!(!String::from_utf8_lossy(&settings_bytes).contains("ephemeral-test-token"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [dir.join(".gemini/config/mcp_config.json"), settings_path] {
            assert_eq!(
                std::fs::metadata(&path)
                    .expect("managed config metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}

#[test]
fn conversation_store_round_trips_only_for_matching_model_and_safe_ids() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = AntigravityConversationStore::new(directory.path().join("state/conversation.json"));

    assert_eq!(store.load("gemini-3.1-pro-low"), None);
    store
        .save("gemini-3.1-pro-low", "conversation-123")
        .expect("save conversation state");
    assert_eq!(
        store.load("gemini-3.1-pro-low"),
        Some("conversation-123".to_string())
    );
    assert_eq!(store.load("gemini-3.1-pro-high"), None);

    store
        .save("gemini-3.1-pro-low", "../other-session")
        .expect("save unsafe conversation state");
    assert_eq!(store.load("gemini-3.1-pro-low"), None);

    store.clear();
    assert_eq!(store.load("gemini-3.1-pro-low"), None);
    store.clear();
}

#[test]
fn managed_config_initializes_placeholders_but_rejects_invalid_existing_data() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("config.json");
    assert_eq!(
        read_json_object_or_empty(&path).unwrap(),
        serde_json::json!({})
    );
    for placeholder in ["", " \t\r\n"] {
        std::fs::write(&path, placeholder).unwrap();
        assert_eq!(
            read_json_object_or_empty(&path).unwrap(),
            serde_json::json!({})
        );
    }
    for invalid in ["{", "[]", "null", "42", "\u{00a0}"] {
        std::fs::write(&path, invalid).unwrap();
        std::assert_matches!(
            read_json_object_or_empty(&path),
            Err(AntigravityError::Protocol(_))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
    }
    std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    assert_eq!(
        read_json_object_or_empty(&path).unwrap(),
        serde_json::json!({"theme": "dark"})
    );
    assert!(read_json_object_or_empty(directory.path()).is_err());
}

const AGY_UNKNOWN_MODEL_LOG: &str = "ERROR: logging before google.Init: I1013 19:41:04.749298       1 server_oauth.go:190] applyAuthResult: email=someone@example.com, authMethod=consumer, quotaProject=
ERROR: logging before google.Init: E1013 19:41:04.749499      97 errorreport.go:223] admin controls not applicable
ERROR: logging before google.Init: W1013 19:41:05.807560       1 model_config_manager.go:76] Failed to resolve model flag gemini-4-argon-medium
ERROR: logging before google.Init: E1013 19:41:07.548929       1 printmode.go:265] Print mode: invalid model selection (--model \"gemini-4-argon-medium\" --effort \"\"): model gemini-4-argon-medium is not recognized as a known model or custom model in settings
Available models:
  Gemini 3.8 Flash (High)
  Gemini 3.8 Flash (Low)
ERROR: logging before google.Init: I1013 19:41:07.549056       1 manager.go:751] CLI store manager shutting down
";

#[test]
fn agy_log_errors_keep_only_the_last_error_and_its_continuation() {
    let lifted = agy_log_error_lines(AGY_UNKNOWN_MODEL_LOG).expect("an error is found");
    assert_eq!(
        lifted,
        "Print mode: invalid model selection (--model \"gemini-4-argon-medium\" --effort \"\"): model gemini-4-argon-medium is not recognized as a known model or custom model in settings\nAvailable models:\nGemini 3.8 Flash (High)\nGemini 3.8 Flash (Low)"
    );
    assert!(
        !lifted.contains("someone@example.com"),
        "info lines stay out"
    );
    assert!(
        !lifted.contains("admin controls"),
        "earlier errors stay out"
    );
    assert_eq!(
        agy_log_error_lines("I1013 19:41:04.1 1 x.go:1] fine\n"),
        None
    );
}

#[tokio::test]
async fn failed_invocation_with_silent_stderr_reports_the_agy_log_error() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    let log_body = dir.join("log-body.txt");
    std::fs::write(&log_body, AGY_UNKNOWN_MODEL_LOG).expect("write log body");
    let script = dir.join("agy");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo 999.0.0; exit 0; fi
cat > /dev/null
mkdir -p "$HOME/.gemini/antigravity-cli/log"
cp "{}" "$HOME/.gemini/antigravity-cli/log/cli-20261013_194104.log"
exit 1
"#,
            log_body.display()
        ),
    )
    .expect("write fake agy");
    let mut permissions = std::fs::metadata(&script)
        .expect("fake agy metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("make fake agy executable");

    let config = AntigravityConfig {
        cli_path: Some(script),
        home: Some(dir.join("home")),
        cwd: Some(dir.to_path_buf()),
        model: "gemini-4-argon-medium".to_string(),
        print_timeout: Duration::from_secs(5),
        bridge: Some(test_bridge(dir)),
        ..Default::default()
    };
    let mut transport = AntigravityTransport::new(config).expect("create transport");
    let error = transport.run_turn("hello").await.expect_err("agy exits 1");
    let message = error.to_string();
    assert!(
        message.contains(
            "status 1; candidate recent agy log diagnostic: Print mode: invalid model selection"
        ),
        "{message}"
    );
    assert!(message.contains("Available models:"), "{message}");
}

fn write_agy_log(home: &Path, name: &str, body: &str) -> PathBuf {
    let dir = home.join(".gemini/antigravity-cli/log");
    std::fs::create_dir_all(&dir).expect("log dir");
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write log");
    path
}

#[test]
fn agy_log_attribution_ignores_logs_that_predate_the_invocation() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let home = directory.path();
    write_agy_log(home, "cli-20261013_194000.log", AGY_UNKNOWN_MODEL_LOG);
    let before = agy_log_files(home);
    // The child wrote no log of its own: the earlier failure must not be lifted.
    assert_eq!(candidate_agy_log_diagnostic(home, &before), None);
}

#[test]
fn agy_log_attribution_gives_up_when_two_new_logs_overlap() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let home = directory.path();
    let before = agy_log_files(home);
    write_agy_log(home, "cli-20261013_194104.log", AGY_UNKNOWN_MODEL_LOG);
    write_agy_log(
        home,
        "cli-20261013_194105.log",
        "E1013 19:41:05.000000 1 x.go:1] another turn's failure\n",
    );
    assert_eq!(candidate_agy_log_diagnostic(home, &before), None);
}

#[test]
fn agy_log_attribution_lifts_the_single_new_log() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let home = directory.path();
    write_agy_log(
        home,
        "cli-20261013_194000.log",
        "E1013 19:40:00.0 1 x.go:1] stale\n",
    );
    let before = agy_log_files(home);
    write_agy_log(home, "cli-20261013_194104.log", AGY_UNKNOWN_MODEL_LOG);
    let lifted = candidate_agy_log_diagnostic(home, &before).expect("attributed");
    assert!(
        lifted.starts_with("Print mode: invalid model selection"),
        "{lifted}"
    );
}

#[test]
fn agy_log_reads_only_a_bounded_tail_of_a_large_log() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let mut body = "I1013 19:41:04.000000 1 x.go:1] chatter\n".repeat(200_000);
    body.push_str(AGY_UNKNOWN_MODEL_LOG);
    assert!(body.len() as u64 > 8 * AGY_LOG_READ_LIMIT);
    let path = write_agy_log(directory.path(), "cli-big.log", &body);
    let tail = read_bounded_tail(&path, AGY_LOG_READ_LIMIT).expect("readable");
    assert!(tail.len() as u64 <= AGY_LOG_READ_LIMIT);
    let lifted = agy_log_error_lines(&tail).expect("error in tail");
    assert!(lifted.contains("Available models:"), "{lifted}");
}

#[test]
fn glog_headers_need_a_clock_so_continuations_stay_in_their_group() {
    let log = "E1013 19:41:07.548929 1 printmode.go:265] real failure\nE12345: detail line\nW12345: more detail\n";
    assert_eq!(
        agy_log_error_lines(log).as_deref(),
        Some("real failure\nE12345: detail line\nW12345: more detail")
    );
}

#[tokio::test]
async fn failed_invocation_does_not_borrow_a_stale_log_error() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    write_agy_log(
        &dir.join("home"),
        "cli-20261013_194000.log",
        AGY_UNKNOWN_MODEL_LOG,
    );
    let script = dir.join("agy");
    std::fs::write(&script, "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 999.0.0; exit 0; fi\ncat > /dev/null\nexit 1\n").expect("write fake agy");
    let mut permissions = std::fs::metadata(&script)
        .expect("fake agy metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("make fake agy executable");

    let config = AntigravityConfig {
        cli_path: Some(script),
        home: Some(dir.join("home")),
        cwd: Some(dir.to_path_buf()),
        model: "gemini-test".to_string(),
        print_timeout: Duration::from_secs(5),
        bridge: Some(test_bridge(dir)),
        ..Default::default()
    };
    let mut transport = AntigravityTransport::new(config).expect("create transport");
    let error = transport.run_turn("hello").await.expect_err("agy exits 1");
    assert_eq!(
        error.to_string(),
        "Antigravity invocation failed with status 1"
    );
}

#[test]
fn candidate_diagnostic_can_belong_to_an_overlapping_run_and_says_so() {
    // This child wrote no log; an overlapping invocation wrote exactly one.
    // The helper cannot tell, which is why callers label its result a
    // candidate instead of claiming it.
    let directory = tempfile::tempdir().expect("temporary directory");
    let home = directory.path();
    let before = agy_log_files(home);
    write_agy_log(
        home,
        "cli-20261013_194105.log",
        "E1013 19:41:05.000000 1 x.go:1] another turn's failure\n",
    );
    assert_eq!(
        candidate_agy_log_diagnostic(home, &before).as_deref(),
        Some("another turn's failure")
    );
}

#[tokio::test]
async fn auth_looking_log_text_does_not_drive_classification() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    let script = dir.join("agy");
    std::fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 999.0.0; exit 0; fi
cat > /dev/null
mkdir -p "$HOME/.gemini/antigravity-cli/log"
printf 'E1013 19:41:05.000000 1 x.go:1] not authenticated\n' > "$HOME/.gemini/antigravity-cli/log/cli-20261013_194105.log"
exit 1
"#,
    )
    .expect("write fake agy");
    let mut permissions = std::fs::metadata(&script)
        .expect("fake agy metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("make fake agy executable");

    let config = AntigravityConfig {
        cli_path: Some(script),
        home: Some(dir.join("home")),
        cwd: Some(dir.to_path_buf()),
        model: "gemini-test".to_string(),
        print_timeout: Duration::from_secs(5),
        bridge: Some(test_bridge(dir)),
        ..Default::default()
    };
    let mut transport = AntigravityTransport::new(config).expect("create transport");
    let error = transport.run_turn("hello").await.expect_err("agy exits 1");
    assert!(
        matches!(error, AntigravityError::InvocationFailed(_)),
        "log text must not classify: {error}"
    );
    assert_eq!(
        error.to_string(),
        "Antigravity invocation failed with status 1; candidate recent agy log diagnostic: not authenticated"
    );
}

#[tokio::test]
async fn non_success_result_keeps_its_reason_but_not_the_model_text() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    let script = dir.join("agy");
    std::fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 999.0.0; exit 0; fi
cat > /dev/null
printf '%s\n' '{"event":"step_update","step_update":{"conversation_id":"conversation-1","step_index":7,"state":"ERROR","step_type":"tool","tool_name":"call_mcp_tool","text_delta":"private model words"}}'
printf '%s\n' '{"event":"result","result":{"conversation_id":"conversation-1","status":"ERROR","response":"partial private reply","num_turns":3,"error":{"code":503,"message":"model overloaded"}}}'
printf 'upstream said 503\n' >&2
exit 0
"#,
    )
    .expect("write fake agy");
    let mut permissions = std::fs::metadata(&script)
        .expect("fake agy metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("make fake agy executable");

    let config = AntigravityConfig {
        cli_path: Some(script),
        home: Some(dir.join("home")),
        cwd: Some(dir.to_path_buf()),
        model: "gemini-test".to_string(),
        print_timeout: Duration::from_secs(5),
        bridge: Some(test_bridge(dir)),
        ..Default::default()
    };
    let mut transport = AntigravityTransport::new(config).expect("create transport");
    let error = transport
        .run_turn("hello")
        .await
        .expect_err("ERROR result fails the turn");
    assert!(matches!(error, AntigravityError::InvocationFailed(_)));
    assert_eq!(
        error.to_string(),
        "Antigravity invocation failed with status ERROR; result detail: \
         error.code=503, error.message=model overloaded; \
         last step 7: tool ERROR (call_mcp_tool); stderr: upstream said 503"
    );
}

#[test]
fn bare_non_success_result_says_only_what_it_has() {
    let result: AntigravityResult =
        serde_json::from_str(r#"{"conversation_id":"c","status":"ERROR","response":"private"}"#)
            .expect("result parses");
    assert!(result.extra.is_empty());
    assert_eq!(failed_result_detail(&result, &[], "  \n"), "ERROR");
}

#[test]
fn failed_result_detail_reads_only_allow_listed_error_fields() {
    let result: AntigravityResult = serde_json::from_value(serde_json::json!({
        "conversation_id": "c",
        "status": "ERROR",
        "response": "PRIVATE-RESPONSE",
        "prompt": "PRIVATE-PROMPT",
        "messages": [{"role": "user", "content": "PRIVATE-MESSAGE"}],
        "request": {"body": {"contents": "PRIVATE-BODY"}, "error": "PRIVATE-NESTED"},
        "credentials": {"access_token": "PRIVATE-TOKEN"},
        "error": {
            "code": 500,
            "message": "internal key AIzaSyA0123456789abcdefghijklmnopqrstu",
            "details": [{"request": "PRIVATE-DETAILS"}],
            "metadata": {"prompt": "PRIVATE-METADATA"}
        },
        "error_reason": "INTERNAL"
    }))
    .expect("result parses");
    let detail = failed_result_detail(&result, &[], "");
    assert_eq!(
        detail,
        "ERROR; result detail: error.code=500, error.message=internal key [redacted], \
         error_reason=INTERNAL"
    );
    assert!(!detail.contains("PRIVATE"), "{detail}");
}

#[test]
fn failed_result_identifiers_are_kept_to_a_safe_alphabet() {
    let step: AntigravityEvent = serde_json::from_value(serde_json::json!({
        "event": "step_update",
        "step_update": {
            "conversation_id": "c",
            "step_index": 1,
            "state": format!("ERROR {}", "x".repeat(5000)),
            "step_type": "tool\n kind",
            "tool_name": "call; rm"
        }
    }))
    .expect("step parses");
    let result: AntigravityResult = serde_json::from_value(serde_json::json!({
        "conversation_id": "c",
        "status": "y".repeat(5000),
    }))
    .expect("result parses");
    let detail = failed_result_detail(&result, &[step], "");
    assert_eq!(
        detail,
        format!(
            "{}; last step 1: toolkind ERROR{} (callrm)",
            "y".repeat(64),
            "x".repeat(59)
        )
    );
}

#[test]
fn failed_result_detail_is_bounded_on_character_boundaries() {
    let result: AntigravityResult = serde_json::from_value(serde_json::json!({
        "conversation_id": "c",
        "status": "ERROR",
        "error": "é ".repeat(FAILED_RESULT_VALUE_LIMIT),
        "reason": "ü ".repeat(FAILED_RESULT_VALUE_LIMIT),
    }))
    .expect("result parses");
    let detail = failed_result_detail(&result, &[], &"ö ".repeat(FAILED_RESULT_DETAIL_LIMIT));
    assert!(detail.len() <= FAILED_RESULT_DETAIL_LIMIT);
    let (_, stderr) = detail.split_once("; stderr: ").expect("stderr part");
    assert!(stderr.chars().all(|c| c == 'ö' || c == ' '));
}

#[test]
fn sanitise_diagnostic_redacts_contextual_credentials() {
    assert_eq!(CONTEXTUAL_REDACTIONS.len(), REDACTION_RULE_COUNT);
    for (input, expected) in [
        (
            "Authorization: Bearer abcdefghijklmnop",
            "Authorization: [redacted]",
        ),
        (
            "upstream sent Bearer abcdefghijklmnop",
            "upstream sent Bearer [redacted]",
        ),
        (
            "proxy said Basic dXNlcjpwYXNz; retry",
            "proxy said Basic [redacted]; retry",
        ),
        ("password=two secret words", "password=[redacted]"),
        (
            "password=two secret words; code=7",
            "password=[redacted]; code=7",
        ),
        (
            r#"{"password":"two secret words"}"#,
            r#"{"password":"[redacted]"}"#,
        ),
        (
            r#"{"client_secret":"synthetic-secret"}"#,
            r#"{"client_secret":"[redacted]"}"#,
        ),
        (
            r#"{"token":"say \"hi\" there"}"#,
            r#"{"token":"[redacted]"}"#,
        ),
        ("api_key='a b c'", "api_key='[redacted]'"),
        ("key sk-short1 rejected", "key [redacted] rejected"),
        (
            "GET https://x.test/v1?key=abc&sig=def failed",
            "GET https://x.test/v1?[redacted] failed",
        ),
        ("quota exceeded (code 429)", "quota exceeded (code 429)"),
    ] {
        assert_eq!(sanitise_diagnostic(input), expected, "input: {input}");
    }
}

#[test]
fn failed_result_detail_redacts_credentials_in_message_and_stderr() {
    let result: AntigravityResult = serde_json::from_value(serde_json::json!({
        "conversation_id": "c",
        "status": "ERROR",
        "error": {
            "code": 401,
            "message": "rejected Authorization: Bearer abcdefghijklmnop with password=two secret words"
        },
    }))
    .expect("result parses");
    let detail = failed_result_detail(
        &result,
        &[],
        "retrying\nAuthorization: Bearer abcdefghijklmnop\npassword=two secret words\n",
    );
    for fragment in ["abcdefghijklmnop", "two secret", "secret words"] {
        assert!(!detail.contains(fragment), "{fragment} leaked: {detail}");
    }
    assert!(detail.contains("error.code=401"), "{detail}");
    assert!(detail.contains("stderr: retrying"), "{detail}");
}

#[test]
fn stderr_credentials_are_redacted_before_the_tail_clip() {
    // The tail clip falls inside the token. Clipping first would drop the
    // "Bearer " that marks it and leave a run too short to look opaque.
    let stderr = format!(
        "Authorization: Bearer abcdefghijklmnop{}",
        " y".repeat((FAILED_RESULT_STDERR_LIMIT - 10) / 2)
    );
    let result: AntigravityResult =
        serde_json::from_value(serde_json::json!({"conversation_id": "c", "status": "ERROR"}))
            .expect("result parses");
    let detail = failed_result_detail(&result, &[], &stderr);
    assert!(!detail.contains("klmnop"), "{detail}");
}

/// Multi-step and resumed streams abridged from live `agy --output-format stream-json`
/// runs (steps dropped and renumbered, totals adjusted to match):
/// `step_update.usage` is emitted per completed `agent_response` step (`input_tokens`
/// uncached-only, `output_tokens` including `thinking_tokens`), while `result.usage`
/// accumulates every step across every resumed turn of the conversation.
#[tokio::test]
async fn parses_multi_step_and_resumed_usage_streams() {
    const TURN_1: &[u8] = br#"{"event":"init","conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","init":{"model":"gemini-4-carbon-low","permission_mode":"auto"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":0,"state":"DONE","step_type":"user_input"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":11961,"output_tokens":46,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":12007}}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":2,"state":"DONE","step_type":"tool","tool_name":"call_mcp_tool"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"OK1"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":2355,"output_tokens":37,"thinking_tokens":12,"cache_read_tokens":9736,"total_tokens":2392}}}
{"event":"result","result":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","status":"SUCCESS","response":"OK1\n","num_turns":1,"usage":{"input_tokens":14316,"output_tokens":83,"thinking_tokens":12,"cache_read_tokens":9736,"total_tokens":14399}}}
"#;
    const TURN_2: &[u8] = br#"{"event":"init","conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","init":{"model":"gemini-4-carbon-low","permission_mode":"auto"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":4,"state":"DONE","step_type":"user_input"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":5,"state":"ACTIVE","step_type":"agent_response","text_delta":"OK2"}}
{"event":"step_update","step_update":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":2130,"output_tokens":3,"thinking_tokens":0,"cache_read_tokens":11784,"total_tokens":2133}}}
{"event":"result","result":{"conversation_id":"085e8977-6914-41ce-9305-efd93b0397db","status":"SUCCESS","response":"OK2\n","num_turns":2,"usage":{"input_tokens":16446,"output_tokens":86,"thinking_tokens":12,"cache_read_tokens":21520,"total_tokens":16532}}}
"#;

    let Ok(turn_1) = read_events(TURN_1, None).await else {
        panic!("turn 1 events should parse");
    };
    let step_1_usages: Vec<&AntigravityUsage> = turn_1
        .iter()
        .filter_map(|event| match event {
            AntigravityEvent::StepUpdate { step_update } => step_update.usage.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(step_1_usages.len(), 2);
    assert_eq!(step_1_usages[0].input_tokens, 11_961);
    assert_eq!(step_1_usages[1].cache_read_tokens, 9_736);
    assert_eq!(step_1_usages[1].thinking_tokens, 12);

    let Ok(turn_2) = read_events(TURN_2, None).await else {
        panic!("turn 2 events should parse");
    };
    let step_2_usages: Vec<&AntigravityUsage> = turn_2
        .iter()
        .filter_map(|event| match event {
            AntigravityEvent::StepUpdate { step_update } => step_update.usage.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(step_2_usages.len(), 1);
    assert_eq!(step_2_usages[0].input_tokens, 2_130);
    assert_eq!(step_2_usages[0].cache_read_tokens, 11_784);
    let Some(AntigravityEvent::Result { result }) = turn_2.last() else {
        panic!("expected turn 2 result");
    };
    assert_eq!(result.num_turns, Some(2));
    assert_eq!(
        result.usage,
        Some(AntigravityUsage {
            input_tokens: 16_446,
            output_tokens: 86,
            thinking_tokens: 12,
            cache_read_tokens: 21_520,
            total_tokens: 16_532,
        })
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_old_agy_is_refused_before_it_gets_the_prompt() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("temporary directory");
    let dir = directory.path();
    let script = dir.join("agy");
    // The probe must see the turn's own home but not its bridge, and the prompt
    // must not arrive.
    std::fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = --version ] && [ $# = 1 ]; then
  env | grep ^CHAOS_CLAMP_MCP_ >> "$HOME/probe-bridge"
  cat "$HOME/version"
  exit "$(cat "$HOME/probe-exit")"
fi
env | grep ^CHAOS_CLAMP_MCP_ | sort > "$HOME/ran-a-turn"
exit 1
"#,
    )
    .expect("write fake agy");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make fake agy executable");
    let home = dir.join("home");
    std::fs::create_dir(&home).expect("home");
    std::fs::write(home.join("version"), "1.0.16\n").expect("write version");
    std::fs::write(home.join("probe-exit"), "0").expect("write exit code");

    let mut transport = AntigravityTransport::new(AntigravityConfig {
        cli_path: Some(script),
        home: Some(home.clone()),
        cwd: Some(dir.to_path_buf()),
        model: "gemini-test".to_string(),
        bridge: Some(test_bridge(dir)),
        ..Default::default()
    })
    .expect("create transport");

    let error = transport.run_turn("hello").await.expect_err("too old");
    std::assert_matches!(error, AntigravityError::UnsupportedCli { .. });
    let message = error.to_string();
    let needs = format!("needs agy {} or later", crate::version::MIN_ANTIGRAVITY);
    assert!(message.contains(&needs), "{message}");
    assert!(message.contains("found 1.0.16"), "{message}");
    assert!(!home.join("ran-a-turn").exists());

    // A good version from a probe that failed does not count.
    std::fs::write(
        home.join("version"),
        crate::version::MIN_ANTIGRAVITY.to_string(),
    )
    .expect("write version");
    std::fs::write(home.join("probe-exit"), "1").expect("write exit code");
    let error = transport.run_turn("hello").await.expect_err("probe failed");
    std::assert_matches!(error, AntigravityError::UnsupportedCli { .. });
    let message = error.to_string();
    assert!(message.contains("--version failed"), "{message}");
    assert!(!home.join("ran-a-turn").exists());

    // Output that is not a version is refused without being repeated.
    std::fs::write(home.join("version"), "private words").expect("write version");
    std::fs::write(home.join("probe-exit"), "0").expect("write exit code");
    let error = transport.run_turn("hello").await.expect_err("no version");
    std::assert_matches!(error, AntigravityError::UnsupportedCli { .. });
    let message = error.to_string();
    assert!(
        message.contains("unrecognized --version output"),
        "{message}"
    );
    assert!(!message.contains("private words"), "{message}");
    assert!(!home.join("ran-a-turn").exists());

    // The same transport runs once the CLI has been updated.
    std::fs::write(
        home.join("version"),
        crate::version::MIN_ANTIGRAVITY.to_string(),
    )
    .expect("write version");
    let error = transport.run_turn("hello").await.expect_err("fake exits 1");
    std::assert_matches!(error, AntigravityError::InvocationFailed(_));

    // Only the real turn was given the bridge.
    let probe_bridge = std::fs::read_to_string(home.join("probe-bridge")).expect("probe ran");
    assert_eq!(probe_bridge, "");
    let turn_bridge = std::fs::read_to_string(home.join("ran-a-turn")).expect("turn ran");
    assert!(
        turn_bridge.contains("CHAOS_CLAMP_MCP_SOCKET="),
        "{turn_bridge}"
    );
    assert!(
        turn_bridge.contains("CHAOS_CLAMP_MCP_TOKEN="),
        "{turn_bridge}"
    );
}
