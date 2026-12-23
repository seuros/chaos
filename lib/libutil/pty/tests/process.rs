//! Real-process coverage for the public PTY and pipe APIs.

use std::collections::HashMap;
use std::path::Path;

use pretty_assertions::assert_eq;

use chaos_pty::combine_output_receivers;
use chaos_pty::pipe::spawn_process_no_stdin_with_inherited_fds;
use chaos_pty::pty::spawn_process_with_inherited_fds;
use chaos_pty::spawn_pipe_process;
use chaos_pty::spawn_pipe_process_no_stdin;
use chaos_pty::spawn_pty_process;
use chaos_pty::SpawnedProcess;
use chaos_pty::TerminalSize;

fn fixture_executable() -> anyhow::Result<String> {
    Ok(chaos_test_process::executable()?
        .to_string_lossy()
        .into_owned())
}

fn setsid_available() -> bool {
    std::process::Command::new("setsid")
        .arg("true")
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn shell_command(program: &str) -> (String, Vec<String>) {
    (
        "/bin/sh".to_string(),
        vec!["-c".to_string(), program.to_string()],
    )
}

fn split_stdout_stderr_command() -> String {
    "printf 'split-out\\n'; printf 'split-err\\n' >&2".to_string()
}

fn set_cloexec_for_test(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let result = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

async fn collect_split_output(mut output_rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    let mut collected = Vec::new();
    while let Some(chunk) = output_rx.recv().await {
        collected.extend_from_slice(&chunk);
    }
    collected
}

fn combine_spawned_output(
    spawned: SpawnedProcess,
) -> (
    chaos_pty::ProcessHandle,
    tokio::sync::broadcast::Receiver<Vec<u8>>,
    tokio::sync::oneshot::Receiver<i32>,
) {
    assert!(spawned.session.pid().is_some_and(|pid| pid > 0));
    let SpawnedProcess {
        session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;
    (
        session,
        combine_output_receivers(stdout_rx, stderr_rx),
        exit_rx,
    )
}

async fn collect_output_until_exit(
    mut output_rx: tokio::sync::broadcast::Receiver<Vec<u8>>,
    exit_rx: tokio::sync::oneshot::Receiver<i32>,
    timeout_ms: u64,
) -> anyhow::Result<(Vec<u8>, i32)> {
    // Exit and output EOF are independent signals: the reader can deliver its
    // last bytes after the child exits. Wait for both, not for a quiet period.
    // The timeout only bounds a broken process/reader; it never signals success.
    tokio::time::timeout(tokio::time::Duration::from_millis(timeout_ms), async {
        let output = async {
            let mut collected = Vec::new();
            loop {
                match output_rx.recv().await {
                    Ok(chunk) => collected.extend_from_slice(&chunk),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Ok::<_, anyhow::Error>(collected);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        };
        tokio::try_join!(output, async { exit_rx.await.map_err(anyhow::Error::from) })
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for process exit and output EOF"))?
}

async fn wait_for_output_contains(
    output_rx: &mut tokio::sync::broadcast::Receiver<Vec<u8>>,
    needle: &str,
    timeout_ms: u64,
) -> anyhow::Result<Vec<u8>> {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);

    while tokio::time::Instant::now() < deadline {
        let now = tokio::time::Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        match tokio::time::timeout(remaining, output_rx.recv()).await {
            Ok(Ok(chunk)) => {
                collected.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&collected).contains(needle) {
                    return Ok(collected);
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                anyhow::bail!(
                    "PTY output closed while waiting for {needle:?}: {:?}",
                    String::from_utf8_lossy(&collected)
                );
            }
            Err(_) => break,
        }
    }

    anyhow::bail!(
        "timed out waiting for {needle:?} in PTY output: {:?}",
        String::from_utf8_lossy(&collected)
    );
}

fn process_exists(pid: i32) -> anyhow::Result<bool> {
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        return Ok(true);
    }

    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(err.into()),
    }
}

async fn wait_for_marker_pid(
    output_rx: &mut tokio::sync::broadcast::Receiver<Vec<u8>>,
    marker: &str,
    timeout_ms: u64,
) -> anyhow::Result<i32> {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            anyhow::bail!(
                "timed out waiting for marker {marker:?} in PTY output: {:?}",
                String::from_utf8_lossy(&collected)
            );
        }

        let remaining = deadline.saturating_duration_since(now);
        let chunk = tokio::time::timeout(remaining, output_rx.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timeout waiting for PTY output"))??;
        collected.extend_from_slice(&chunk);

        let text = String::from_utf8_lossy(&collected);
        let mut offset = 0;
        while let Some(pos) = text[offset..].find(marker) {
            let marker_start = offset + pos;
            let suffix = &text[marker_start + marker.len()..];
            let digits_len = suffix
                .chars()
                .take_while(char::is_ascii_digit)
                .map(char::len_utf8)
                .sum::<usize>();
            if digits_len == 0 {
                offset = marker_start + marker.len();
                continue;
            }

            let pid_str = &suffix[..digits_len];
            let trailing = &suffix[digits_len..];
            if trailing.is_empty() {
                break;
            }
            return Ok(pid_str.parse()?);
        }
    }
}

async fn wait_for_process_exit(pid: i32, timeout_ms: u64) -> anyhow::Result<bool> {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    loop {
        if !process_exists(pid)? {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_repl_emits_output_and_exits() -> anyhow::Result<()> {
    let fixture = fixture_executable()?;

    let ready_marker = "__chaos_pty_ready__";
    let args = vec![
        "--interactive".to_string(),
        "--eval".to_string(),
        format!("print('{ready_marker}')"),
    ];
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawned = spawn_pty_process(
        &fixture,
        &args,
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
    )
    .await?;
    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let newline = "\n";
    let startup_timeout_ms = 5_000;
    let mut output =
        wait_for_output_contains(&mut output_rx, ready_marker, startup_timeout_ms).await?;
    writer
        .send(format!("print('hello from pty'){newline}").into_bytes())
        .await?;
    writer.send(format!("exit(){newline}").into_bytes()).await?;

    let timeout_ms = 5_000;
    let (remaining_output, code) =
        collect_output_until_exit(output_rx, exit_rx, timeout_ms).await?;
    output.extend_from_slice(&remaining_output);
    let text = String::from_utf8_lossy(&output);

    assert!(
        text.contains("hello from pty"),
        "expected fixture output in PTY: {text:?}"
    );
    assert_eq!(code, 0, "expected fixture to exit cleanly");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_process_round_trips_stdin() -> anyhow::Result<()> {
    let (program, args) = (
        fixture_executable()?,
        vec!["--eval".to_string(), "print(io.read('*l'))".to_string()],
    );
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawned = spawn_pipe_process(&program, &args, Path::new("."), &env_map, &None).await?;
    let (session, output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let newline = "\n";
    writer
        .send(format!("roundtrip{newline}").into_bytes())
        .await?;
    drop(writer);
    session.close_stdin();

    let (output, code) = collect_output_until_exit(output_rx, exit_rx, 5_000).await?;
    let text = String::from_utf8_lossy(&output);

    assert!(
        text.contains("roundtrip"),
        "expected pipe process to echo stdin: {text:?}"
    );
    assert_eq!(code, 0, "expected fixture to exit cleanly");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_process_detaches_from_parent_session() -> anyhow::Result<()> {
    let parent_sid = unsafe { libc::getsid(0) };
    if parent_sid == -1 {
        anyhow::bail!("failed to read parent session id");
    }

    let env_map: HashMap<String, String> = std::env::vars().collect();
    // Keep the child alive until the parent has inspected its session ID.
    let script = "printf '__sid_pid:%s\\n' \"$$\"; IFS= read -r _line";
    let (program, args) = shell_command(script);
    let spawned = spawn_pipe_process(&program, &args, Path::new("."), &env_map, &None).await?;

    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let child_pid = wait_for_marker_pid(&mut output_rx, "__sid_pid:", 5_000).await?;

    let child_sid = unsafe { libc::getsid(child_pid) };
    if child_sid == -1 {
        anyhow::bail!("failed to read child session id");
    }

    assert_eq!(child_sid, child_pid, "expected child to be session leader");
    assert_ne!(
        child_sid, parent_sid,
        "expected child to be detached from parent session"
    );

    session.writer_sender().send(b"done\n".to_vec()).await?;
    let (_, exit_code) = collect_output_until_exit(output_rx, exit_rx, 5_000).await?;
    assert_eq!(
        exit_code, 0,
        "expected detached pipe process to exit cleanly"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_and_pty_share_interface() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();

    let (pipe_program, pipe_args) = shell_command("echo pipe_ok");
    let (pty_program, pty_args) = shell_command("echo pty_ok");

    let pipe =
        spawn_pipe_process(&pipe_program, &pipe_args, Path::new("."), &env_map, &None).await?;
    let pty = spawn_pty_process(
        &pty_program,
        &pty_args,
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
    )
    .await?;
    let (_pipe_session, pipe_output_rx, pipe_exit_rx) = combine_spawned_output(pipe);
    let (_pty_session, pty_output_rx, pty_exit_rx) = combine_spawned_output(pty);

    let timeout_ms = 3_000;
    let (pipe_out, pipe_code) =
        collect_output_until_exit(pipe_output_rx, pipe_exit_rx, timeout_ms).await?;
    let (pty_out, pty_code) =
        collect_output_until_exit(pty_output_rx, pty_exit_rx, timeout_ms).await?;

    assert_eq!(pipe_code, 0);
    assert_eq!(pty_code, 0);
    assert!(
        String::from_utf8_lossy(&pipe_out).contains("pipe_ok"),
        "pipe output mismatch: {pipe_out:?}"
    );
    assert!(
        String::from_utf8_lossy(&pty_out).contains("pty_ok"),
        "pty output mismatch: {pty_out:?}"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_drains_stderr_without_stdout_activity() -> anyhow::Result<()> {
    let fixture = fixture_executable()?;
    let script = "local chunk = string.rep('E', 65536); \
                  for _ = 1, 64 do io.stderr:write(chunk); io.stderr:flush() end";
    let args = vec!["--eval".to_string(), script.to_string()];
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawned = spawn_pipe_process(&fixture, &args, Path::new("."), &env_map, &None).await?;
    let SpawnedProcess {
        session: _session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;
    let (stdout, stderr, code) =
        tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
            tokio::join!(
                collect_split_output(stdout_rx),
                collect_split_output(stderr_rx),
                exit_rx
            )
        })
        .await?;

    assert_eq!(code?, 0, "expected fixture to exit cleanly");
    assert!(stdout.is_empty(), "child only writes stderr");
    assert_eq!(stderr, vec![b'E'; 64 * 65_536]);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_process_can_expose_split_stdout_and_stderr() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let (program, args) = shell_command(&split_stdout_stderr_command());
    let spawned =
        spawn_pipe_process_no_stdin(&program, &args, Path::new("."), &env_map, &None).await?;
    let SpawnedProcess {
        session: _session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;

    let timeout = tokio::time::Duration::from_millis(2_000);
    let stdout_task = tokio::spawn(async move { collect_split_output(stdout_rx).await });
    let stderr_task = tokio::spawn(async move { collect_split_output(stderr_rx).await });
    let code = tokio::time::timeout(timeout, exit_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for split process exit"))?
        .unwrap_or(-1);
    let stdout = tokio::time::timeout(timeout, stdout_task)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting to drain split stdout"))??;
    let stderr = tokio::time::timeout(timeout, stderr_task)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting to drain split stderr"))??;

    let expected_stdout = b"split-out\n".to_vec();
    let expected_stderr = b"split-err\n".to_vec();

    assert_eq!(stdout, expected_stdout);
    assert_eq!(stderr, expected_stderr);
    assert_eq!(code, 0);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_terminate_aborts_detached_readers() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    if !setsid_available() {
        eprintln!("setsid not available; skipping pipe_terminate_aborts_detached_readers");
        return Ok(());
    }

    // Keep the detached child blocked on a pipe owned by this test. Dropping
    // the writer releases it even if startup or an assertion fails.
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let release_writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    set_cloexec_for_test(read_end.as_raw_fd())?;
    set_cloexec_for_test(release_writer.as_raw_fd())?;

    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert("CONTROL_FD".to_string(), read_end.as_raw_fd().to_string());
    let script = "setsid sh -c 'echo __detached_ready__; IFS= read -r _line <&\"$CONTROL_FD\"' &";
    let (program, args) = shell_command(script);
    let spawned = spawn_process_no_stdin_with_inherited_fds(
        &program,
        &args,
        Path::new("."),
        &env_map,
        &None,
        &[read_end.as_raw_fd()],
    )
    .await?;
    drop(read_end);
    let (session, mut output_rx, _exit_rx) = combine_spawned_output(spawned);

    wait_for_output_contains(&mut output_rx, "__detached_ready__\n", 5_000).await?;
    // terminate() must close the readers even while this unrelated session
    // keeps stdout/stderr open.
    let mut post_rx = output_rx.resubscribe();
    session.terminate();
    assert_eq!(
        tokio::time::timeout(tokio::time::Duration::from_secs(5), post_rx.recv()).await?,
        Err(tokio::sync::broadcast::error::RecvError::Closed),
        "termination must close detached readers, not merely leave them quiet"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_terminate_kills_background_children_in_same_process_group() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let marker = "__codex_bg_pid:";
    let script = format!("sleep 1000 & bg=$!; echo {marker}$bg; wait");
    let (program, args) = shell_command(&script);
    let spawned = spawn_pty_process(
        &program,
        &args,
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
    )
    .await?;
    let (session, mut output_rx, _exit_rx) = combine_spawned_output(spawned);

    let bg_pid = match wait_for_marker_pid(&mut output_rx, marker, 2_000).await {
        Ok(pid) => pid,
        Err(err) => {
            session.terminate();
            return Err(err);
        }
    };
    assert!(
        process_exists(bg_pid)?,
        "expected background child pid {bg_pid} to exist before terminate"
    );

    session.terminate();

    let exited = wait_for_process_exit(bg_pid, 3_000).await?;
    if !exited {
        let _ = unsafe { libc::kill(bg_pid, libc::SIGKILL) };
    }

    assert!(
        exited,
        "background child pid {bg_pid} survived PTY terminate()"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_arg0_renames_the_program_instead_of_replacing_it() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let (program, args) = shell_command("printf __arg0_ok__");
    let spawned = spawn_pty_process(
        &program,
        &args,
        Path::new("."),
        &env_map,
        &Some("chaos-arg0-not-on-path".to_string()),
        TerminalSize::default(),
    )
    .await?;
    let (_session, output_rx, exit_rx) = combine_spawned_output(spawned);
    let (output, code) = collect_output_until_exit(output_rx, exit_rx, 5_000).await?;

    assert_eq!(code, 0);
    assert!(
        String::from_utf8_lossy(&output).contains("__arg0_ok__"),
        "{}",
        String::from_utf8_lossy(&output)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_spawn_can_preserve_inherited_fds() -> anyhow::Result<()> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let mut read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    set_cloexec_for_test(write_end.as_raw_fd())?;

    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert(
        "PRESERVED_FD".to_string(),
        write_end.as_raw_fd().to_string(),
    );

    // Exercise the inherited descriptor itself; /dev/fd needs an optional
    // fdescfs mount on FreeBSD and shell redirections may only support fd 0..9.
    let fixture = fixture_executable()?;
    let script = "fixture.write_fd(assert(tonumber(os.getenv('PRESERVED_FD'))), '__preserved__')";
    let spawned = spawn_process_with_inherited_fds(
        &fixture,
        &["--eval".to_string(), script.to_string()],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        &[write_end.as_raw_fd()],
    )
    .await?;

    drop(write_end);

    let (_session, output_rx, exit_rx) = combine_spawned_output(spawned);
    let (output, code) = collect_output_until_exit(output_rx, exit_rx, 2_000).await?;
    assert_eq!(
        code,
        0,
        "expected preserved-fd PTY child to exit cleanly: {}",
        String::from_utf8_lossy(&output)
    );

    let mut pipe_output = String::new();
    read_end.read_to_string(&mut pipe_output)?;
    assert_eq!(pipe_output, "__preserved__");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_preserving_inherited_fds_keeps_repl_running() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let fixture = fixture_executable()?;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let preserved_fd = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert(
        "PRESERVED_FD".to_string(),
        preserved_fd.as_raw_fd().to_string(),
    );

    let spawned = spawn_process_with_inherited_fds(
        &fixture,
        &["--interactive".to_string()],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        &[preserved_fd.as_raw_fd()],
    )
    .await?;
    drop(read_end);
    drop(preserved_fd);

    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let newline = "\n";
    let mut output = wait_for_output_contains(&mut output_rx, "> ", 5_000).await?;
    let marker = "__codex_preserved_pid:";
    writer
        .send(format!("print('{marker}' .. fixture.pid()){newline}").into_bytes())
        .await?;

    let fixture_pid = match wait_for_marker_pid(&mut output_rx, marker, 2_000).await {
        Ok(pid) => pid,
        Err(err) => {
            session.terminate();
            return Err(err);
        }
    };
    assert!(
        process_exists(fixture_pid)?,
        "expected fixture pid {fixture_pid} to stay alive after prompt output"
    );

    writer.send(format!("exit(){newline}").into_bytes()).await?;
    let (remaining_output, code) = collect_output_until_exit(output_rx, exit_rx, 5_000).await?;
    output.extend_from_slice(&remaining_output);

    assert_eq!(code, 0, "expected fixture to exit cleanly");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_spawn_with_inherited_fds_reports_exec_failures() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawn_result = spawn_process_with_inherited_fds(
        "/definitely/missing/command",
        &[],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        &[write_end.as_raw_fd()],
    )
    .await;

    drop(read_end);
    drop(write_end);

    let err = match spawn_result {
        Ok(spawned) => {
            spawned.session.terminate();
            anyhow::bail!("missing executable unexpectedly spawned");
        }
        Err(err) => err,
    };
    let err_text = err.to_string();
    assert!(
        err_text.contains("No such file")
            || err_text.contains("not found")
            || err_text.contains("os error 2"),
        "expected spawn error for missing executable, got: {err_text}",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_spawn_with_inherited_fds_supports_resize() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let env_map: HashMap<String, String> = std::env::vars().collect();
    let script = "stty -echo; printf 'start:%s\\n' \"$(stty size)\"; \
                  IFS= read _line; printf 'after:%s\\n' \"$(stty size)\"";
    let spawned = spawn_process_with_inherited_fds(
        "/bin/sh",
        &["-c".to_string(), script.to_string()],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize {
            rows: 31,
            cols: 101,
        },
        &[write_end.as_raw_fd()],
    )
    .await?;

    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let mut output = wait_for_output_contains(&mut output_rx, "start:31 101\r\n", 5_000).await?;

    session.resize(TerminalSize {
        rows: 45,
        cols: 132,
    })?;
    writer.send(b"go\n".to_vec()).await?;
    session.close_stdin();

    let (remaining_output, code) = collect_output_until_exit(output_rx, exit_rx, 5_000).await?;
    output.extend_from_slice(&remaining_output);
    let text = String::from_utf8_lossy(&output);
    let normalized = text.replace("\r\n", "\n");

    assert!(
        normalized.contains("after:45 132\n"),
        "expected resized PTY dimensions in output: {text:?}"
    );
    assert_eq!(code, 0, "expected shell to exit cleanly after resize");

    drop(read_end);
    drop(write_end);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_spawn_no_stdin_can_preserve_inherited_fds() -> anyhow::Result<()> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let mut read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    set_cloexec_for_test(write_end.as_raw_fd())?;

    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert(
        "PRESERVED_FD".to_string(),
        write_end.as_raw_fd().to_string(),
    );

    let fixture = fixture_executable()?;
    let script =
        "fixture.write_fd(assert(tonumber(os.getenv('PRESERVED_FD'))), '__pipe_preserved__')";
    let spawned = spawn_process_no_stdin_with_inherited_fds(
        &fixture,
        &["--eval".to_string(), script.to_string()],
        Path::new("."),
        &env_map,
        &None,
        &[write_end.as_raw_fd()],
    )
    .await?;

    drop(write_end);

    let (_session, output_rx, exit_rx) = combine_spawned_output(spawned);
    let (output, code) = collect_output_until_exit(output_rx, exit_rx, 2_000).await?;
    assert_eq!(
        code,
        0,
        "expected preserved-fd pipe child to exit cleanly: {}",
        String::from_utf8_lossy(&output)
    );

    let mut pipe_output = String::new();
    read_end.read_to_string(&mut pipe_output)?;
    assert_eq!(pipe_output, "__pipe_preserved__");

    Ok(())
}
