use super::*;
use std::process::{Command, Stdio};

const CHILD_MODE: &str = "CHAOS_TEST_PANIC_OUTPUT";

#[test]
fn diagnostics_and_panic_hook_survive_a_lost_terminal() {
    if std::env::var_os(CHILD_MODE).is_some() {
        install_panic_hook().expect("install production panic hook");
        write_stderr(format_args!("terminal cleanup diagnostic"));
        let panic = std::panic::catch_unwind(|| panic!("terminal panic regression"));
        assert!(panic.is_err(), "the hook must not swallow the panic");
        return;
    }

    // Hooks and stderr are process-global, and a double panic aborts: use a child.
    let run = |stderr: Stdio| {
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "terminal_output::tests::diagnostics_and_panic_hook_survive_a_lost_terminal",
                "--nocapture",
            ])
            .env(CHILD_MODE, "1")
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("spawn child")
            .wait_with_output()
            .expect("wait for child");
        assert!(output.status.success(), "child failed: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the child must run the regression: {output:?}"
        );
        output
    };

    let healthy = run(Stdio::piped());
    let stderr = String::from_utf8_lossy(&healthy.stderr);
    assert!(stderr.contains("terminal cleanup diagnostic"), "{stderr}");
    assert!(stderr.contains("terminal panic regression"), "{stderr}");

    let (reader, writer) = io::pipe().expect("pipe");
    drop(reader);
    run(writer.into());
}
