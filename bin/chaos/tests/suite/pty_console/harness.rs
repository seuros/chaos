use anyhow::{Context, Result, ensure};
use chaos_kern::config::set_project_trust_level;
use chaos_kern::user_settings::BootstrapConfig;
use chaos_pty::{ProcessHandle, SpawnedProcess, TerminalSize};
use chaos_test_fixtures::TEST_MODEL;
use core_test_support::streaming_sse::StreamingSseServer;
use std::collections::HashMap;
use std::num::NonZeroU16;
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(15);
const INITIAL_SIZE: TerminalSize = TerminalSize {
    rows: 38,
    cols: 100,
};
const OUTPUT_TAIL_BYTES: usize = 4 * 1024;

enum Launch {
    Direct,
    #[cfg(target_os = "freebsd")]
    Gulag(super::gulag::GulagLaunch),
}

#[derive(Clone, Default)]
struct TerminalSnapshot {
    screen: String,
    output_tail: String,
    cursor_hidden: bool,
    alternate_screen: bool,
    eof: bool,
    error: Option<String>,
}

impl TerminalSnapshot {
    fn diagnostic(&self) -> String {
        format!(
            "error: {:?}\nEOF: {}\nscreen:\n{}\nrecent terminal bytes:\n{}",
            self.error,
            self.eof,
            self.screen,
            self.output_tail.replace('\x1b', "<ESC>"),
        )
    }
}

struct TerminalCapture {
    parser: vt100::Parser,
    query_tail: [u8; 4],
    output_tail: Vec<u8>,
}

impl TerminalCapture {
    fn new() -> Self {
        Self {
            parser: vt100::Parser::new(
                NonZeroU16::new(INITIAL_SIZE.rows).unwrap_or(NonZeroU16::MIN),
                NonZeroU16::new(INITIAL_SIZE.cols).unwrap_or(NonZeroU16::MIN),
                0,
            ),
            query_tail: [0; 4],
            output_tail: Vec::new(),
        }
    }

    fn process(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut replies = Vec::new();
        for &byte in bytes {
            // Capture the cursor at each query, including when its escape
            // sequence crosses output reads. Never feed query replies to stdout.
            self.parser.process(&[byte]);
            self.query_tail.rotate_left(1);
            self.query_tail[3] = byte;
            if self.query_tail == *b"\x1b[6n" {
                let (row, col) = self.parser.screen().cursor_position();
                replies.push(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
            }
        }
        self.output_tail.extend_from_slice(bytes);
        let excess = self.output_tail.len().saturating_sub(OUTPUT_TAIL_BYTES);
        self.output_tail.drain(..excess);
        replies
    }

    fn snapshot(&self) -> TerminalSnapshot {
        let screen = self.parser.screen();
        TerminalSnapshot {
            screen: screen.contents(),
            output_tail: String::from_utf8_lossy(&self.output_tail).into_owned(),
            cursor_hidden: screen.hide_cursor(),
            alternate_screen: screen.alternate_screen(),
            ..Default::default()
        }
    }
}

type ResizeRequest = (TerminalSize, oneshot::Sender<()>);

/// Own every child and reader: failures cannot leave a console or daemon running.
pub(super) struct PtyConsole {
    session: ProcessHandle,
    capture: JoinHandle<()>,
    snapshots: watch::Receiver<TerminalSnapshot>,
    resize_tx: mpsc::Sender<ResizeRequest>,
    exit_rx: Option<oneshot::Receiver<i32>>,
    journal: Option<Child>,
    _root: std::sync::Arc<TempDir>,
    #[cfg(target_os = "freebsd")]
    invocation: (String, Vec<String>, HashMap<String, String>),
}

impl PtyConsole {
    pub(super) async fn start(server: &StreamingSseServer, prompt: Option<&str>) -> Result<Self> {
        Self::start_inner(server, prompt, Launch::Direct).await
    }

    #[cfg(target_os = "freebsd")]
    pub(super) async fn start_gulag(
        server: &StreamingSseServer,
        prompt: &str,
        launch: super::gulag::GulagLaunch,
    ) -> Result<Self> {
        Self::start_inner(server, Some(prompt), Launch::Gulag(launch)).await
    }

    async fn start_inner(
        server: &StreamingSseServer,
        prompt: Option<&str>,
        launch: Launch,
    ) -> Result<Self> {
        // Short paths also fit Unix-socket limits when macOS gives TMPDIR a
        // long path. All settings, credentials, caches and scripts are isolated.
        let parent = std::path::Path::new("/tmp");
        #[cfg(target_os = "freebsd")]
        let parent = match &launch {
            Launch::Gulag(g) => g.service_parent.as_deref().unwrap_or(parent),
            Launch::Direct => parent,
        };
        let root = tempfile::Builder::new()
            .prefix("chaos-pty-")
            .tempdir_in(parent)?;
        let home = root.path().join("home");
        let work = root.path().join("work");
        std::fs::create_dir(&home)?;
        std::fs::create_dir(&work)?;
        let home = home.canonicalize()?;
        let work = work.canonicalize()?;
        std::fs::write(
            home.join("config.toml"),
            toml::to_string(&BootstrapConfig {
                storage_url: Some(format!("sqlite://{}", home.join("chaos.sqlite").display())),
                egress_url: None,
            })?,
        )?;
        set_project_trust_level(&home, &work, chaos_ipc::config_types::TrustLevel::Trusted)?;
        let catalog = home.join("models.json");
        std::fs::write(
            &catalog,
            serde_json::to_vec(&serde_json::json!({
                "models": [chaos_kern::test_support::test_model_info(TEST_MODEL)]
            }))?,
        )?;
        #[cfg(target_os = "freebsd")]
        if let Launch::Gulag(gulag) = &launch {
            std::fs::create_dir(work.join(".agents"))?;
            std::fs::write(work.join(".agents/gulag-readonly-canary"), "unchanged\n")?;
            if gulag.service_parent.is_none() {
                gulag.give_test_home_to_user(root.path())?;
            }
        }

        // Managed commands require Bash, which FreeBSD installs from ports.
        let path = if cfg!(target_os = "freebsd") {
            "/usr/bin:/bin:/usr/local/bin"
        } else {
            "/usr/bin:/bin"
        };
        let env = HashMap::from([
            ("HOME".into(), root.path().to_string_lossy().into_owned()),
            ("CHAOS_HOME".into(), home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".into(),
                root.path().join("config").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CACHE_HOME".into(),
                root.path().join("cache").to_string_lossy().into_owned(),
            ),
            (
                "TMPDIR".into(),
                if parent == std::path::Path::new("/tmp") {
                    root.path().to_string_lossy().into_owned()
                } else {
                    "/tmp".into()
                },
            ),
            ("SHELL".into(), "/bin/sh".into()),
            ("PATH".into(), path.into()),
            ("TERM".into(), "xterm-256color".into()),
            (
                "LANG".into(),
                chaos_sysinfo::locale::preferred_utf8_locale().into(),
            ),
        ]);
        let socket = home.join("run/journald.sock");
        let journal_path = match &launch {
            Launch::Direct => chaos_which::cargo_bin("chaos_journald")?,
            #[cfg(target_os = "freebsd")]
            Launch::Gulag(gulag) => gulag.journal.clone(),
        };
        let mut journal_command = Command::new(journal_path);
        #[cfg(target_os = "freebsd")]
        if let Launch::Gulag(gulag) = &launch
            && gulag.service_parent.is_none()
        {
            journal_command.uid(gulag.uid).gid(gulag.gid);
        }
        let mut journal = journal_command
            .env_clear()
            .envs(&env)
            .arg("--socket")
            .arg(&socket)
            .arg("--db")
            .arg(home.join("chaos.sqlite"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let client = chaos_journald::JournalRpcClient::new(socket);
        tokio::time::timeout(WAIT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(20));
            loop {
                poll.tick().await;
                if client.hello("pty-console-test").await.is_ok() {
                    return Ok::<_, anyhow::Error>(());
                }
                ensure!(
                    journal.try_wait()?.is_none(),
                    "journald exited before readiness"
                );
            }
        })
        .await
        .context("journald readiness timed out")??;

        let mut args = vec!["--no-alt-screen".to_string()];
        for setting in [
            "model_provider=\"pty-fixture\"".to_string(),
            format!("model={TEST_MODEL:?}"),
            format!(
                "model_providers.pty-fixture={{name=\"PTY Fixture\",base_url=\"{}/v1\",\
                 wire_api=\"responses\",supports_websockets=false,\
                 request_max_retries=0,stream_max_retries=0}}",
                server.uri()
            ),
            format!("model_catalog_json={:?}", catalog.to_string_lossy()),
            "cli_auth_credentials_store=\"ephemeral\"".to_string(),
            "analytics.enabled=false".to_string(),
            "machine_warnings.enabled=false".to_string(),
            "tui.animations=false".to_string(),
            "tui.notifications=false".to_string(),
        ] {
            args.extend(["-c".to_string(), setting]);
        }
        if let Some(prompt) = prompt {
            args.push(prompt.to_string());
        }
        // The FreeBSD smoke image moves the test and binaries off the build host.
        let program = chaos_which::cargo_bin("chaos")?
            .to_str()
            .context("console executable path is not UTF-8")?
            .to_owned();
        let (program, args) = match launch {
            Launch::Direct => (program, args),
            #[cfg(target_os = "freebsd")]
            Launch::Gulag(gulag) => gulag.console_command(&program, args, &env),
        };
        Self::spawn_console(program, args, env, root.into(), journal).await
    }

    async fn spawn_console(
        program: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        root: std::sync::Arc<TempDir>,
        journal: Child,
    ) -> Result<Self> {
        let work = root.path().join("work");
        let SpawnedProcess {
            session,
            mut stdout_rx,
            stderr_rx: _,
            exit_rx,
        } = chaos_pty::spawn_pty_process(&program, &args, &work, &env, &None, INITIAL_SIZE).await?;
        let writer = session.writer_sender();
        let (snapshot_tx, snapshots) = watch::channel(TerminalSnapshot::default());
        let (resize_tx, mut resize_rx) = mpsc::channel::<ResizeRequest>(16);
        let capture = tokio::spawn(async move {
            let mut terminal = TerminalCapture::new();
            loop {
                tokio::select! {
                    bytes = stdout_rx.recv() => {
                        let Some(bytes) = bytes else {
                            let mut snapshot = terminal.snapshot();
                            snapshot.eof = true;
                            snapshot_tx.send_replace(snapshot);
                            break;
                        };
                        for reply in terminal.process(&bytes) {
                            if writer.send(reply).await.is_err() {
                                let mut snapshot = terminal.snapshot();
                                snapshot.error = Some("PTY input closed during reply".into());
                                snapshot_tx.send_replace(snapshot);
                                return;
                            }
                        }
                        snapshot_tx.send_replace(terminal.snapshot());
                    }
                    resize = resize_rx.recv() => {
                        let Some((size, ack)) = resize else { break };
                        terminal.parser.set_size(
                            NonZeroU16::new(size.rows).unwrap_or(NonZeroU16::MIN),
                            NonZeroU16::new(size.cols).unwrap_or(NonZeroU16::MIN),
                        );
                        let _ = ack.send(());
                    }
                }
            }
        });
        let mut console = Self {
            session,
            capture,
            snapshots,
            resize_tx,
            exit_rx: Some(exit_rx),
            journal: Some(journal),
            #[cfg(target_os = "freebsd")]
            invocation: (program, args, env),
            _root: root,
        };
        console.wait_screen(TEST_MODEL).await?;
        Ok(console)
    }

    async fn send(&self, bytes: Vec<u8>) -> Result<()> {
        self.session
            .writer_sender()
            .send(bytes)
            .await
            .context("write PTY input")
    }

    pub(super) async fn paste(&self, text: &str) -> Result<()> {
        self.send(format!("\x1b[200~{text}\x1b[201~").into_bytes())
            .await
    }

    pub(super) async fn type_text(&self, text: &str) -> Result<()> {
        self.send(text.as_bytes().to_vec()).await
    }

    pub(super) async fn enter(&self) -> Result<()> {
        self.send(b"\r".to_vec()).await
    }

    pub(super) async fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        ensure!(rows > 0 && cols > 0, "terminal size must be non-zero");
        let size = TerminalSize { rows, cols };
        let (ack_tx, ack_rx) = oneshot::channel();
        self.resize_tx
            .send((size, ack_tx))
            .await
            .context("resize terminal emulator")?;
        ack_rx
            .await
            .context("terminal emulator stopped before resize")?;
        self.session.resize(size)
    }

    pub(super) async fn resize_and_wait(&mut self, rows: u16, cols: u16) -> Result<()> {
        self.resize(rows, cols).await?;
        // The top bar clears its last column on every draw. A width not used
        // earlier in this session proves the console rendered the final size,
        // rather than merely acknowledging an ioctl in this test process.
        let marker = format!("\x1b[1;{cols}H");
        self.wait_for(&format!("console redraw at {cols} columns"), |state| {
            state.output_tail.contains(&marker)
        })
        .await
    }

    pub(super) async fn wait_screen(&mut self, needle: &str) -> Result<()> {
        self.wait_for(&format!("screen containing {needle:?}"), |state| {
            state.screen.contains(needle)
        })
        .await
    }

    #[cfg(target_os = "freebsd")]
    pub(super) fn verify_gulag_canary(&self, writable: bool) -> Result<()> {
        let work = self._root.path().join("work");
        if writable {
            ensure!(std::fs::read_to_string(work.join("result"))? == "edited");
        } else {
            ensure!(!work.join("result").exists());
        }
        ensure!(
            std::fs::read_to_string(work.join(".agents/gulag-readonly-canary"))? == "unchanged\n",
            "read-only tool changed the host canary"
        );
        Ok(())
    }

    async fn wait_for(
        &mut self,
        description: &str,
        predicate: impl Fn(&TerminalSnapshot) -> bool,
    ) -> Result<()> {
        let outcome = tokio::time::timeout(
            WAIT,
            self.snapshots
                .wait_for(|state| predicate(state) || state.eof || state.error.is_some()),
        )
        .await;
        let visible = matches!(&outcome, Ok(Ok(state)) if predicate(state));
        drop(outcome);
        ensure!(
            visible,
            "waiting for {description} failed:\n{}",
            self.snapshots.borrow().diagnostic()
        );
        Ok(())
    }

    #[cfg(target_os = "freebsd")]
    pub(super) async fn resume_service(&mut self) -> Result<()> {
        self.exit_console().await?;
        let (program, mut args, env) = self.invocation.clone();
        ensure!(args.pop().as_deref() == Some("GULAG_UI_PROMPT"));
        args.extend(["resume".into(), "--last".into()]);
        let journal = self.journal.take().context("missing journal")?;
        *self = Self::spawn_console(program, args, env, self._root.clone(), journal).await?;
        self.wait_screen("GULAG_UI_REPLY_OK").await
    }

    async fn exit_console(&mut self) -> Result<()> {
        self.send(vec![4]).await?; // Ctrl+D, with an empty composer.
        let exit_rx = self.exit_rx.take().context("console already shut down")?;
        let exit = tokio::time::timeout(WAIT, exit_rx).await;
        ensure!(
            matches!(exit, Ok(Ok(0))),
            "console did not exit cleanly: {exit:?}\n{}",
            self.snapshots.borrow().diagnostic()
        );
        let state = tokio::time::timeout(WAIT, self.snapshots.wait_for(|state| state.eof))
            .await
            .context("console exited but PTY output did not close")??;
        ensure!(
            !state.cursor_hidden,
            "console left the terminal cursor hidden"
        );
        ensure!(
            !state.alternate_screen,
            "console left the alternate screen active"
        );
        ensure!(
            state.output_tail.contains("\x1b[?2004l"),
            "console did not disable bracketed paste on exit"
        );
        drop(state);
        Ok(())
    }

    pub(super) async fn shutdown(&mut self) -> Result<()> {
        self.exit_console().await?;
        let mut journal = self.journal.take().context("missing journal")?;
        if journal.try_wait()?.is_none() {
            journal.kill().await?;
        }
        journal.wait().await?;
        Ok(())
    }
}

impl Drop for PtyConsole {
    fn drop(&mut self) {
        self.session.request_terminate();
        self.capture.abort();
        // ProcessHandle and kill_on_drop reap/stop only the children we own.
    }
}

#[cfg(test)]
#[path = "harness/tests.rs"]
mod tests;
