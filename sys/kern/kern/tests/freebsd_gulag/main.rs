//! Explicit live fixture, not an automatically privileged test.
//! Build with `cargo test -p chaos-kern --test freebsd_gulag --no-run`.
//! Invoke through the production GULAG launcher as a non-root user:
//! `alcatraz --gulag-launch --user USER -- ABS_FIXTURE --run-live ABS_HELPER`.
//! Requires an already-loaded ABI-1 module. Never loads one or invokes sudo.

#[cfg(target_os = "freebsd")]
mod cases;

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // This executable has no automatically runnable tests. Cargo/nextest use
    // libtest's --list protocol for discovery, so stdout must remain empty.
    // Handle discovery before platform checks or any live capability setup.
    if args.iter().any(|arg| arg == "--list") {
        return Ok(());
    }
    run(args)
}

#[cfg(target_os = "freebsd")]
fn run(args: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    use anyhow::ensure;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    if args.first().is_some_and(|arg| arg == "--interrupt-service") {
        use chaos_ipc::protocol::{SandboxPolicy, SocketPolicy, VfsPolicy};
        use std::os::unix::process::CommandExt;
        ensure!(args.len() == 3 && std::env::var_os(alcatraz::gulag_client::CONTROL_ENV).is_none());
        // SAFETY: geteuid has no memory requirements.
        ensure!(unsafe { libc::geteuid() } != 0);
        let cwd = PathBuf::from(&args[2]).canonicalize()?;
        let vfs =
            VfsPolicy::from_sandbox_policy(&SandboxPolicy::new_workspace_write_policy(), &cwd);
        let error = std::process::Command::new(&args[1])
            .current_dir(&cwd)
            .arg("--sandbox-policy-cwd")
            .arg(&cwd)
            .arg("--file-system-sandbox-policy")
            .arg(serde_json::to_string(&vfs)?)
            .arg("--network-sandbox-policy")
            .arg(serde_json::to_string(&SocketPolicy::Restricted)?)
            .args([
                "--",
                "/bin/sh",
                "-c",
                r#"set -e
                test "$(/sbin/sysctl -n security.jail.jailed)" = 1
                /bin/sleep 60 &
                echo "$$ $!" >> started
                if [ -e terminate-worker ]; then kill -KILL "$$"; fi
                wait
                echo unexpected > completed"#,
            ])
            .exec();
        return Err(error.into());
    }
    if args.first().is_some_and(|arg| arg == "--run-service") {
        ensure!(args.len() == 3 && std::env::var_os(alcatraz::gulag_client::CONTROL_ENV).is_none());
        // SAFETY: single-threaded disposable guest fixture; drop all privilege
        // before constructing the runtime, loading config or executing any tool.
        let groups = [1501, 1502];
        ensure!(unsafe {
            libc::setgroups(2, groups.as_ptr()) == 0
                && libc::setresgid(1501, 1501, 1501) == 0
                && libc::setresuid(1501, 1501, 1501) == 0
        });
    } else if args.first().is_none_or(|arg| arg != "--run-live") {
        println!("freebsd_gulag: skipped (requires explicit --run-live and GULAG bootstrap)");
        return Ok(());
    }
    ensure!(
        matches!(args.len(), 2 | 3),
        "expected --run-live ABS_HELPER [WORKSPACE_PARENT]"
    );
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "fixture must run as non-root"
    );
    let helper = PathBuf::from(&args[1]);
    ensure!(helper.is_absolute() && helper.is_file(), "invalid helper");
    // SAFETY: this custom test main runs before any runtime/worker threads or
    // subprocesses. The production launcher uniquely transfers the capability.
    unsafe { alcatraz::gulag_client::initialize()? };
    let home = Arc::new(
        tempfile::Builder::new()
            .prefix("chaos-gulag-home-")
            .tempdir_in("/tmp")?,
    );
    // SAFETY: still before runtime threads. Config-only overrides do not
    // isolate journald's process-wide discovery of the user's real daemon.
    unsafe { std::env::set_var("CHAOS_HOME", home.path()) };
    chaos_kern::test_support::bootstrap_sqlite(home.path())?;
    // The fixture can still run if another subscriber is already installed.
    let _ = chaos_snitch::tracing::subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::io::stderr)
        .try_init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        if let Some(parent) = args.get(2) {
            return tokio::time::timeout(
                Duration::from_secs(60),
                cases::workspace(
                    &helper,
                    std::path::Path::new(parent),
                    args[0] == "--run-service",
                ),
            )
            .await?;
        }
        tokio::time::timeout(Duration::from_secs(60), cases::run(&helper, home.clone())).await?
    })
}

#[cfg(not(target_os = "freebsd"))]
fn run(_args: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    println!("freebsd_gulag: skipped (FreeBSD only)");
    Ok(())
}
