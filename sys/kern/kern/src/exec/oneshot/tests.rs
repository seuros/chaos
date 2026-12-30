use super::*;
use chaos_ipc::protocol::SandboxPolicy;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn direct_argv_preserves_argument_boundaries_and_shell_metacharacters() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let arguments = [
        "two words",
        "$HOME",
        "$(printf expanded)",
        "semi;colon",
        "'\"",
    ];
    let output = process_exec_tool_call(
        ExecParams {
            command: ["/usr/bin/printf", "%s\n"]
                .into_iter()
                .chain(arguments)
                .map(str::to_owned)
                .collect(),
            cwd: cwd.clone(),
            expiration: 2_000.into(),
            env: HashMap::new(),
            network: None,
            sandbox_permissions: SandboxPermissions::UseDefault,
            justification: None,
            arg0: None,
        },
        &VfsPolicy::from(&SandboxPolicy::RootAccess),
        SocketPolicy::Enabled,
        &cwd,
        Path::new("/alcatraz"),
        None,
    )
    .await?;

    assert_eq!(output.stdout.text, format!("{}\n", arguments.join("\n")));
    assert!(output.stderr.text.is_empty());
    assert_eq!(output.exit_code, 0);
    assert!(!output.timed_out);
    Ok(())
}

#[tokio::test]
async fn oneshot_preserves_environment_separate_streams_and_nonzero_exit() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let output = process_exec_tool_call(
        ExecParams {
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf '%s' \"$EXEC_TEST_VALUE\"; printf '%s' error-stream >&2; exit 7"
                    .to_string(),
            ],
            cwd: cwd.clone(),
            expiration: 2_000.into(),
            env: HashMap::from([("EXEC_TEST_VALUE".to_string(), "literal $value".to_string())]),
            network: None,
            sandbox_permissions: SandboxPermissions::UseDefault,
            justification: None,
            arg0: None,
        },
        &VfsPolicy::from(&SandboxPolicy::RootAccess),
        SocketPolicy::Enabled,
        &cwd,
        Path::new("/alcatraz"),
        None,
    )
    .await?;

    assert_eq!(output.stdout.text, "literal $value");
    assert_eq!(output.stderr.text, "error-stream");
    assert_eq!(output.exit_code, 7);
    assert!(!output.timed_out);
    Ok(())
}

fn make_exec_output(
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    aggregated: &str,
) -> ExecToolCallOutput {
    ExecToolCallOutput {
        exit_code,
        stdout: StreamOutput::new(stdout.to_string()),
        stderr: StreamOutput::new(stderr.to_string()),
        aggregated_output: StreamOutput::new(aggregated.to_string()),
        duration: Duration::from_millis(1),
        timed_out: false,
    }
}

#[test]
fn sandbox_detection_distinguishes_failures_from_unrelated_output() {
    let network_decision = concat!(
        r#"CHAOS_NETWORK_POLICY_DECISION {"decision":"ask","source":"decider","#,
        r#""protocol":"http","host":"google.com","port":80}"#
    );
    for (name, sandbox, output, expected) in [
        (
            "no keywords",
            SandboxType::LinuxSeccomp,
            make_exec_output(1, "", "", ""),
            false,
        ),
        (
            "stderr denial",
            SandboxType::LinuxSeccomp,
            make_exec_output(1, "", "Operation not permitted", ""),
            true,
        ),
        (
            "command not found",
            SandboxType::LinuxSeccomp,
            make_exec_output(127, "", "command not found", ""),
            false,
        ),
        (
            "no sandbox",
            SandboxType::None,
            make_exec_output(1, "", "Operation not permitted", ""),
            false,
        ),
        (
            "approved procctl-only command must not be retried",
            SandboxType::FreeBSDCapsicum,
            make_exec_output(1, "", "Permission denied", ""),
            false,
        ),
        (
            "GULAG still enforces filesystem restrictions",
            SandboxType::FreeBSDGulag,
            make_exec_output(1, "", "Read-only file system", ""),
            true,
        ),
        (
            "no sandbox with network decision",
            SandboxType::None,
            make_exec_output(
                0,
                "",
                "",
                concat!(
                    r#"CHAOS_NETWORK_POLICY_DECISION {"decision":"ask","reason":"not_allowed","#,
                    r#""source":"decider","protocol":"http","host":"google.com","port":80}"#
                ),
            ),
            false,
        ),
        (
            "aggregated denial",
            SandboxType::MacosSeatbelt,
            make_exec_output(
                101,
                "",
                "",
                "cargo failed: Read-only file system when writing target",
            ),
            true,
        ),
        (
            "successful command with network decision",
            SandboxType::LinuxSeccomp,
            make_exec_output(0, "", "", network_decision),
            false,
        ),
    ] {
        assert_eq!(
            is_likely_sandbox_denied(sandbox, &output),
            expected,
            "{name}"
        );
    }
}

#[tokio::test]
async fn read_capped_limits_retained_bytes() {
    let (mut writer, reader) = tokio::io::duplex(1024);
    let bytes = vec![b'a'; EXEC_OUTPUT_MAX_BYTES.saturating_add(128 * 1024)];
    tokio::spawn(async move {
        writer.write_all(&bytes).await.expect("write");
    });

    let out = read_capped(reader, None, false).await.expect("read");
    assert_eq!(out.text.len(), EXEC_OUTPUT_MAX_BYTES);
}

#[test]
fn aggregate_output_prefers_stderr_on_contention() {
    let stdout = StreamOutput {
        text: vec![b'a'; EXEC_OUTPUT_MAX_BYTES],
        truncated_after_lines: None,
    };
    let stderr = StreamOutput {
        text: vec![b'b'; EXEC_OUTPUT_MAX_BYTES],
        truncated_after_lines: None,
    };

    let aggregated = aggregate_output(&stdout, &stderr);
    let stdout_cap = EXEC_OUTPUT_MAX_BYTES / 3;
    let stderr_cap = EXEC_OUTPUT_MAX_BYTES.saturating_sub(stdout_cap);

    assert_eq!(aggregated.text.len(), EXEC_OUTPUT_MAX_BYTES);
    assert_eq!(aggregated.text[..stdout_cap], vec![b'a'; stdout_cap]);
    assert_eq!(aggregated.text[stdout_cap..], vec![b'b'; stderr_cap]);
}

#[test]
fn aggregate_output_fills_remaining_capacity_with_stderr() {
    let stdout_len = EXEC_OUTPUT_MAX_BYTES / 10;
    let stdout = StreamOutput {
        text: vec![b'a'; stdout_len],
        truncated_after_lines: None,
    };
    let stderr = StreamOutput {
        text: vec![b'b'; EXEC_OUTPUT_MAX_BYTES],
        truncated_after_lines: None,
    };

    let aggregated = aggregate_output(&stdout, &stderr);
    let stderr_cap = EXEC_OUTPUT_MAX_BYTES.saturating_sub(stdout_len);

    assert_eq!(aggregated.text.len(), EXEC_OUTPUT_MAX_BYTES);
    assert_eq!(aggregated.text[..stdout_len], vec![b'a'; stdout_len]);
    assert_eq!(aggregated.text[stdout_len..], vec![b'b'; stderr_cap]);
}

#[test]
fn aggregate_output_rebalances_when_stderr_is_small() {
    let stdout = StreamOutput {
        text: vec![b'a'; EXEC_OUTPUT_MAX_BYTES],
        truncated_after_lines: None,
    };
    let stderr = StreamOutput {
        text: vec![b'b'; 1],
        truncated_after_lines: None,
    };

    let aggregated = aggregate_output(&stdout, &stderr);
    let stdout_len = EXEC_OUTPUT_MAX_BYTES.saturating_sub(1);

    assert_eq!(aggregated.text.len(), EXEC_OUTPUT_MAX_BYTES);
    assert_eq!(aggregated.text[..stdout_len], vec![b'a'; stdout_len]);
    assert_eq!(aggregated.text[stdout_len..], vec![b'b'; 1]);
}

#[test]
fn aggregate_output_keeps_stdout_then_stderr_when_under_cap() {
    let stdout = StreamOutput {
        text: vec![b'a'; 4],
        truncated_after_lines: None,
    };
    let stderr = StreamOutput {
        text: vec![b'b'; 3],
        truncated_after_lines: None,
    };

    let aggregated = aggregate_output(&stdout, &stderr);
    let mut expected = Vec::new();
    expected.extend_from_slice(&stdout.text);
    expected.extend_from_slice(&stderr.text);

    assert_eq!(aggregated.text, expected);
    assert_eq!(aggregated.truncated_after_lines, None);
}

#[test]
fn process_exec_tool_call_uses_platform_sandbox_for_network_only_restrictions() {
    let expected = crate::get_platform_sandbox();

    assert_eq!(
        select_process_exec_tool_sandbox_type(
            &VfsPolicy::unrestricted(),
            SocketPolicy::Restricted,
            false,
        ),
        expected
    );
}

#[test]
fn sandbox_detection_flags_sigsys_exit_code() {
    let exit_code = EXIT_CODE_SIGNAL_BASE + libc::SIGSYS;
    let output = make_exec_output(exit_code, "", "", "");
    assert!(is_likely_sandbox_denied(SandboxType::LinuxSeccomp, &output));
}

#[tokio::test]
async fn kill_child_process_group_kills_grandchildren_on_timeout() -> Result<()> {
    // On Linux/macOS, /bin/bash is typically present; on FreeBSD/OpenBSD,
    // prefer /bin/sh to avoid NotFound errors.
    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    let command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "sleep 60 & echo $!; sleep 60".to_string(),
    ];
    #[cfg(all(unix, not(any(target_os = "freebsd", target_os = "openbsd"))))]
    let command = vec![
        "/bin/bash".to_string(),
        "-c".to_string(),
        "sleep 60 & echo $!; sleep 60".to_string(),
    ];
    let env: HashMap<String, String> = std::env::vars().collect();
    let params = ExecParams {
        command,
        cwd: std::env::current_dir()?,
        expiration: 500.into(),
        env,
        network: None,
        sandbox_permissions: SandboxPermissions::UseDefault,
        justification: None,
        arg0: None,
    };

    let output = exec(
        params,
        SandboxType::None,
        SocketPolicy::Restricted,
        None,
        None,
        &mut super::super::sandbox_diagnostics::SandboxDiagnostics::start(SandboxType::None),
    )
    .await?;
    assert!(output.timed_out);

    let stdout = output.stdout.from_utf8_lossy().text;
    let pid_line = stdout.lines().next().unwrap_or("").trim();
    let pid: i32 = pid_line.parse().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Failed to parse pid from stdout '{pid_line}': {error}"),
        )
    })?;

    let mut killed = false;
    for _ in 0..20 {
        // Use kill(pid, 0) to check if the process is alive.
        if unsafe { libc::kill(pid, 0) } == -1
            && let Some(libc::ESRCH) = std::io::Error::last_os_error().raw_os_error()
        {
            killed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(killed, "grandchild process with pid {pid} is still alive");
    Ok(())
}

#[tokio::test]
async fn process_exec_tool_call_respects_cancellation_token() -> Result<()> {
    let command = long_running_command();
    let cwd = std::env::current_dir()?;
    let env: HashMap<String, String> = std::env::vars().collect();
    let cancel_token = CancellationToken::new();
    let cancel_tx = cancel_token.clone();
    let params = ExecParams {
        command,
        cwd: cwd.clone(),
        expiration: ExecExpiration::Cancellation(cancel_token),
        env,
        network: None,
        sandbox_permissions: SandboxPermissions::UseDefault,
        justification: None,
        arg0: None,
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        cancel_tx.cancel();
    });
    let result = process_exec_tool_call(
        params,
        &VfsPolicy::from(&SandboxPolicy::RootAccess),
        SocketPolicy::Enabled,
        cwd.as_path(),
        Path::new("/alcatraz"),
        None,
    )
    .await;
    let output = match result {
        Err(ChaosErr::Sandbox(SandboxErr::Timeout { output })) => output,
        other => panic!("expected timeout error, got {other:?}"),
    };
    assert!(output.timed_out);
    assert_eq!(output.exit_code, EXEC_TIMEOUT_EXIT_CODE);
    Ok(())
}

fn long_running_command() -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "sleep 30".to_string(),
    ]
}
