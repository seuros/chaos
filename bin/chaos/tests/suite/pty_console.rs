//! Real-console regressions: PTY input/output and a gated local provider, no account.

#[path = "pty_console/harness.rs"]
mod harness;

#[cfg(target_os = "freebsd")]
#[path = "pty_console/gulag.rs"]
mod gulag;

#[cfg(test)]
#[path = "pty_console/tests.rs"]
mod tests;
