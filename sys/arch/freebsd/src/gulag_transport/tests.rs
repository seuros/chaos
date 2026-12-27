use super::*;
use std::collections::BTreeMap;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

fn request(script: &str) -> CommandRequest {
    CommandRequest {
        filesystem: chaos_ipc::protocol::VfsPolicy::default(),
        network: chaos_ipc::protocol::SocketPolicy::Restricted,
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        environment: BTreeMap::new(),
        cwd: "/".into(),
        policy_cwd: "/".into(),
    }
}

#[test]
fn abandoned_ready_reply_is_nonfatal() {
    for errno in [libc::EPIPE, libc::ECONNRESET] {
        assert!(reply_result(Err(io::Error::from_raw_os_error(errno))).is_ok());
    }
    let error = reply_result(Err(io::Error::from_raw_os_error(libc::EIO)))
        .expect_err("other transport failures must propagate");
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
}

#[test]
fn incompatible_probe_never_enters_command_setup() -> io::Result<()> {
    let (client, worker) = Channel::pair()?;
    let (reply, server) = Channel::pair()?;
    let req = request("exit 0");
    let probe = Probe {
        probe_version: VERSION + 1,
        build: crate::gulag_client::BUILD_ID.into(),
        filesystem: req.filesystem,
        network: req.network,
        cwd: req.cwd,
    };
    client.send(&serde_json::to_vec(&probe)?, &[server.as_fd()])?;
    serve_one_with(&worker, None, Duration::from_secs(1), |_, _| {
        panic!("probe reached command setup")
    })?;
    std::assert_matches!((PendingCommand { reply }).wait()?, Response::Error { message } if message.contains("probe version"));
    Ok(())
}

#[test]
fn wire_rejects_identity_fields_unknown_versions_and_mismatched_rights() {
    let bytes = serde_json::to_vec(&Request {
        version: VERSION,
        build: crate::gulag_client::BUILD_ID.into(),
        command: request("exit 0"),
    })
    .unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    json["uid"] = serde_json::json!(0);
    assert!(serde_json::from_value::<Request>(json).is_err());

    let current = crate::gulag_client::BUILD_ID;
    for (version, count, build) in [
        (VERSION + 1, 3, current),
        (VERSION, 3, "stale"),
        (VERSION, 2, current),
        (VERSION, 4, current),
    ] {
        let (client, worker) = Channel::pair().unwrap();
        let (reply, server_reply) = Channel::pair().unwrap();
        let file = std::fs::File::open("/dev/null").unwrap();
        let mut fds = vec![server_reply.as_fd()];
        fds.extend(std::iter::repeat_n(file.as_fd(), count));
        let bytes = serde_json::to_vec(&Request {
            build: build.into(),
            version,
            command: request("exit 0"),
        })
        .unwrap();
        client.send(&bytes, &fds).unwrap();
        assert!(
            serve_one_with(&worker, None, Duration::from_secs(1), |_, _| {
                panic!("invalid request reached command setup")
            })
            .unwrap()
        );
        let response = PendingCommand { reply }.wait().unwrap();
        std::assert_matches!(response, Response::Error { .. });
    }
}

#[test]
fn request_specific_replies_cannot_be_read_by_another_client() {
    let (first, first_server) = Channel::pair().unwrap();
    let (second, second_server) = Channel::pair().unwrap();
    Response::Exited {
        code: Some(12),
        signal: None,
    }
    .send(&second_server)
    .unwrap();
    Response::Exited {
        code: Some(7),
        signal: None,
    }
    .send(&first_server)
    .unwrap();
    assert_eq!(
        PendingCommand { reply: first }.wait().unwrap(),
        Response::Exited {
            code: Some(7),
            signal: None
        }
    );
    assert_eq!(
        PendingCommand { reply: second }.wait().unwrap(),
        Response::Exited {
            code: Some(12),
            signal: None
        }
    );
}

#[test]
fn abandoning_request_is_cancellation_without_touching_shared_dispatcher() {
    let (client, worker) = Channel::pair().unwrap();
    assert!(!cancelled(&worker, None, 0).unwrap());
    drop(PendingCommand { reply: client });
    assert!(cancelled(&worker, None, 0).unwrap());
}

#[test]
fn stdio_directories_and_invalid_exit_status_are_refused() {
    let directory = std::fs::File::open("/").unwrap();
    assert!(validate_stdio(&[directory.as_fd(); 3]).is_err());
    let (reply, worker) = Channel::pair().unwrap();
    Response::Exited {
        code: Some(0),
        signal: Some(9),
    }
    .send(&worker)
    .unwrap();
    assert!(PendingCommand { reply }.wait().is_err());
}

// The root test execs a fresh process running only this fixture as UID65534.
// No allocations, library runtime or test code run between fork and exec.
#[test]
#[ignore = "internal subprocess fixture for explicit root-only transport tests"]
fn transport_client_fixture() {
    let fd = std::env::var("CHAOS_GULAG_TEST_FD")
        .expect("internal fixture requires its parent-created transport capability");
    assert_eq!(unsafe { libc::geteuid() }, FIXTURE_ID);
    let fd: RawFd = fd.parse().unwrap();
    let channel = Channel::from_owned(unsafe { OwnedFd::from_raw_fd(fd) }).unwrap();
    let stdio = unsafe {
        [
            BorrowedFd::borrow_raw(0),
            BorrowedFd::borrow_raw(1),
            BorrowedFd::borrow_raw(2),
        ]
    };
    let script = std::env::var("CHAOS_GULAG_TEST_SCRIPT").unwrap();
    let pending = submit(&channel, request(&script), stdio).unwrap();
    if std::env::var_os("CHAOS_GULAG_TEST_CANCEL").is_some() {
        let ready: RawFd = std::env::var("CHAOS_GULAG_TEST_READY_FD")
            .unwrap()
            .parse()
            .unwrap();
        let ready = Channel::from_owned(unsafe { OwnedFd::from_raw_fd(ready) }).unwrap();
        assert_eq!(ready.receive().unwrap().unwrap().bytes, b"running");
        pending.cancel().unwrap();
    } else {
        assert_eq!(
            pending.wait().unwrap(),
            Response::Exited {
                code: Some(23),
                signal: None
            }
        );
    }
}

fn launch_client(endpoint: &Channel, ready: Option<&Channel>) -> std::process::Child {
    let fd = endpoint.as_fd().as_raw_fd();
    let ready_fd = ready.map(|channel| channel.as_fd().as_raw_fd());
    let cancel = ready.is_some();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "gulag_transport::tests::transport_client_fixture",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env("CHAOS_GULAG_TEST_FD", fd.to_string())
        .env(
            "CHAOS_GULAG_TEST_SCRIPT",
            if cancel {
                "exec /bin/sleep 60"
            } else {
                "printf 'transport-output\\n'; test ! -e /dev/zfs; exit 23"
            },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if cancel {
        command.env("CHAOS_GULAG_TEST_CANCEL", "1");
        command.env("CHAOS_GULAG_TEST_READY_FD", ready_fd.unwrap().to_string());
    }
    spawn_fixture(command, fd, ready_fd)
}

const FIXTURE_ID: u32 = 65534;

fn fixture_identity() -> CommandIdentity {
    CommandIdentity::new(FIXTURE_ID, FIXTURE_ID, vec![FIXTURE_ID]).expect("fixture identity")
}

fn spawn_fixture(mut command: Command, fd: RawFd, ready_fd: Option<RawFd>) -> std::process::Child {
    let group = FIXTURE_ID;
    // SAFETY: only scalar IDs and open descriptors cross the fork. The hook
    // uses raw syscalls without allocating or taking locks before exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setgroups(1, std::ptr::addr_of!(group)) != 0
                || libc::setresgid(group, group, group) != 0
                || libc::setresuid(group, group, group) != 0
                || libc::fcntl(fd, libc::F_SETFD, 0) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = ready_fd
                && libc::fcntl(fd, libc::F_SETFD, 0) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().expect("spawn unprivileged fixture")
}

#[test]
#[ignore = "explicit root-only private transport/jail/stdio test; no custom MAC module"]
fn native_transport_drops_identity_executes_and_preserves_output_and_status() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let (client, worker) = Channel::pair().unwrap();
    let child = launch_client(&client, None);
    drop(client);
    let identity = fixture_identity();
    assert!(
        serve_one_with(&worker, None, Duration::from_secs(5), |request, stdio| {
            CommandSession::start_transport_test(request, &identity, Path::new("/tmp"), stdio)
        })
        .unwrap()
    );
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("transport-output\n"));
}

#[test]
#[ignore = "explicit root-only private transport cancellation test; no custom MAC module"]
fn native_transport_client_cancellation_never_leaves_a_running_jail() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let (client, worker) = Channel::pair().unwrap();
    let (ready_client, ready_worker) = Channel::pair().unwrap();
    let child = launch_client(&client, Some(&ready_client));
    drop(client);
    drop(ready_client);
    let identity = fixture_identity();
    assert!(
        serve_one_with(&worker, None, Duration::from_secs(5), |request, stdio| {
            let session =
                CommandSession::start_transport_test(request, &identity, Path::new("/tmp"), stdio)?;
            ready_worker.send(b"running", &[])?;
            Ok(session)
        })
        .unwrap()
    );
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "explicit root-only rebuilt Alcatraz RPC test; set CHAOS_FREEBSD_TEST_HELPER"]
fn native_rebuilt_helper_executes_remote_readonly_and_preserves_signal_status() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let helper = std::env::var_os("CHAOS_FREEBSD_TEST_HELPER")
        .expect("set CHAOS_FREEBSD_TEST_HELPER to freshly built absolute helper path");
    for (script, code, signal) in [
        (
            "test -z \"$CHAOS_GULAG_CONTROL_FD\" && printf 'real-helper\\n'; exit 37",
            Some(37),
            None,
        ),
        ("kill -TERM $$", None, Some(libc::SIGTERM)),
    ] {
        let (client, worker) = Channel::pair().unwrap();
        let fd = client.as_fd().as_raw_fd();
        let mut command = Command::new(&helper);
        command
            .arg0("alcatraz")
            .env_clear()
            .env(crate::gulag_client::CONTROL_ENV, fd.to_string())
            .env("PATH", "/bin:/usr/bin:/sbin:/usr/sbin")
            .args(["--sandbox-policy-cwd", "/", "--file-system-sandbox-policy"])
            .arg(serde_json::to_string(&chaos_ipc::protocol::VfsPolicy::default()).unwrap())
            .arg("--network-sandbox-policy")
            .arg(serde_json::to_string(&chaos_ipc::protocol::SocketPolicy::Restricted).unwrap())
            .args(["--", "/bin/sh", "-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = spawn_fixture(command, fd, None);
        drop(client);
        let identity = fixture_identity();
        assert!(
            serve_one_with(&worker, None, Duration::from_secs(5), |request, stdio| {
                CommandSession::start_transport_test(request, &identity, Path::new("/tmp"), stdio)
            })
            .unwrap()
        );
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            code,
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.signal(), signal);
        if code.is_some() {
            assert_eq!(output.stdout, b"real-helper\n");
        }
    }
}

#[test]
#[ignore = "explicit root-only early harness bootstrap test; set CHAOS_FREEBSD_TEST_HARNESS_PROBE and HELPER"]
fn native_harness_bootstrap_capture_and_helper_only_inheritance() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let probe = std::env::var_os("CHAOS_FREEBSD_TEST_HARNESS_PROBE")
        .expect("build the gulag_harness_probe example");
    let helper = std::env::var_os("CHAOS_FREEBSD_TEST_HELPER").expect("build the Alcatraz helper");
    let (client, worker) = Channel::pair().unwrap();
    let fd = client.as_fd().as_raw_fd();
    let mut command = Command::new(probe);
    command
        .arg(helper)
        .env_clear()
        .env(crate::gulag_client::CONTROL_ENV, fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = spawn_fixture(command, fd, None);
    drop(client);
    let identity = fixture_identity();
    assert!(
        serve_one_with(&worker, None, Duration::from_secs(5), |request, stdio| {
            CommandSession::start_transport_test(request, &identity, Path::new("/tmp"), stdio)
        })
        .unwrap()
    );
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"harness-probe\n");
}
