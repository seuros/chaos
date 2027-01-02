#![expect(clippy::expect_used)]

use chaos_which::CargoBinError;
use ctor::ctor;
use tempfile::TempDir;

use chaos_ipc::config_types::CollaborationMode;
use chaos_ipc::config_types::ModeKind;
use chaos_ipc::config_types::Personality;
use chaos_ipc::config_types::ServiceTier;
use chaos_ipc::config_types::Settings;
use chaos_ipc::openai_models::ReasoningEffort;
use chaos_ipc::permissions::SocketPolicy;
use chaos_ipc::permissions::VfsPolicy;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::user_input::UserInput;
use chaos_kern::Process;
use chaos_kern::config::Config;
use chaos_kern::config::ConfigBuilder;
use chaos_kern::config::ConfigOverrides;
use chaos_kern::config::types::McpServerConfig;
use chaos_kern::config::types::McpServerTransportConfig;
use chaos_kern::test_support::text_input;
use chaos_realpath::AbsolutePathBuf;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

pub mod apps_test_server;
pub mod context_snapshot;
pub mod process;
pub mod streaming_sse;
pub mod test_chaos;

pub use chaos_test_support::assert_regex_match;
pub use chaos_test_support::responses;
pub use chaos_test_support::test_absolute_path;
pub use chaos_test_support::test_path_buf;

/// Re-exports of the shared OAuth/JWT test fixtures so existing kernel test
/// modules keep importing them from `core_test_support` without caring where
/// the implementation lives.
pub mod auth_test_fixtures {
    pub use chaos_auth_test_fixtures::build_tokens;
    pub use chaos_auth_test_fixtures::make_jwt;
    pub use chaos_auth_test_fixtures::openai_auth;
    pub use chaos_auth_test_fixtures::openai_record;
}

#[ctor(unsafe)]
fn enable_deterministic_exec_process_ids_for_tests() {
    chaos_kern::test_support::set_process_table_test_mode(/*enabled*/ true);
    chaos_kern::test_support::set_all_tool_groups_enabled_for_tests(/*enabled*/ true);
    chaos_kern::test_support::set_deterministic_process_ids(/*enabled*/ true);
}

#[ctor(unsafe)]
fn configure_insta_workspace_root_for_snapshot_tests() {
    if std::env::var_os("INSTA_WORKSPACE_ROOT").is_some() {
        return;
    }

    let workspace_root = chaos_which::repo_root().ok().map(|root| root.join("chaos"));

    if let Some(workspace_root) = workspace_root
        && let Ok(workspace_root) = workspace_root.canonicalize()
    {
        // SAFETY: this ctor runs at process startup before test threads begin.
        unsafe {
            std::env::set_var("INSTA_WORKSPACE_ROOT", workspace_root);
        }
    }
}

pub fn test_tmp_path() -> AbsolutePathBuf {
    test_absolute_path("/tmp")
}

pub fn test_tmp_path_buf() -> PathBuf {
    test_tmp_path().into_path_buf()
}

/// Returns a default `Config` whose on-disk state is confined to the provided
/// temporary directory. Using a per-test directory keeps tests hermetic and
/// avoids clobbering a developer’s real `~/.chaos`.
pub async fn load_default_config_for_test(chaos_home: &TempDir) -> Config {
    chaos_kern::test_support::bootstrap_sqlite(chaos_home.path())
        .expect("test home should bootstrap SQLite storage");
    let mut config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .harness_overrides(default_test_overrides())
        .build()
        .await
        .expect("defaults for test should always succeed");
    // Model/protocol tests must not depend on the host's power, displays, or disks.
    // A timed-out spawn_blocking probe still delays Tokio runtime shutdown.
    // Dedicated machine-warning tests opt in explicitly.
    config.machine_warnings.enabled = false;
    config
}

#[cfg(target_os = "linux")]
fn default_test_overrides() -> ConfigOverrides {
    ConfigOverrides {
        alcatraz_exe: Some(
            chaos_which::cargo_bin("alcatraz").expect("should find alcatraz binary"),
        ),
        ..ConfigOverrides::default()
    }
}

#[cfg(target_os = "macos")]
fn default_test_overrides() -> ConfigOverrides {
    ConfigOverrides {
        alcatraz_exe: Some(
            chaos_which::cargo_bin("alcatraz").expect("should find alcatraz binary"),
        ),
        ..ConfigOverrides::default()
    }
}

#[cfg(target_os = "freebsd")]
fn default_test_overrides() -> ConfigOverrides {
    ConfigOverrides {
        alcatraz_exe: Some(
            chaos_which::cargo_bin("alcatraz").expect("should find alcatraz binary"),
        ),
        ..ConfigOverrides::default()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
fn default_test_overrides() -> ConfigOverrides {
    ConfigOverrides::default()
}

/// Builds an SSE stream body from a JSON fixture.
///
/// The fixture must contain an array of objects where each object represents a
/// single SSE event with at least a `type` field matching the `event:` value.
/// Additional fields become the JSON payload for the `data:` line. An object
/// with only a `type` field results in an event with no `data:` section. This
/// makes it trivial to extend the fixtures as OpenAI adds new event kinds or
/// fields.
pub fn load_sse_fixture(path: impl AsRef<std::path::Path>) -> String {
    let events: Vec<serde_json::Value> =
        serde_json::from_reader(std::fs::File::open(path).expect("read fixture"))
            .expect("parse JSON fixture");
    sse_fixture_body(events)
}

pub fn load_sse_fixture_with_id_from_str(raw: &str, id: &str) -> String {
    let replaced = raw.replace("__ID__", id);
    let events: Vec<serde_json::Value> =
        serde_json::from_str(&replaced).expect("parse JSON fixture");
    sse_fixture_body(events)
}

fn sse_fixture_body(events: Vec<serde_json::Value>) -> String {
    events
        .into_iter()
        .map(|e| {
            let kind = e
                .get("type")
                .and_then(|v| v.as_str())
                .expect("fixture event missing type");
            if e.as_object().map(|o| o.len() == 1).unwrap_or(false) {
                format!("event: {kind}\n\n")
            } else {
                format!("event: {kind}\ndata: {e}\n\n")
            }
        })
        .collect()
}

pub async fn wait_for_event<F>(chaos: &Process, predicate: F) -> chaos_ipc::protocol::EventMsg
where
    F: FnMut(&chaos_ipc::protocol::EventMsg) -> bool,
{
    use tokio::time::Duration;
    wait_for_event_with_timeout(chaos, predicate, Duration::from_secs(1)).await
}

pub async fn wait_for_event_match<T, F>(chaos: &Process, matcher: F) -> T
where
    F: Fn(&chaos_ipc::protocol::EventMsg) -> Option<T>,
{
    let ev = wait_for_event(chaos, |ev| matcher(ev).is_some()).await;
    matcher(&ev).unwrap()
}

pub async fn wait_for_exec_command_begin(
    chaos: &Process,
    call_id: &str,
) -> chaos_ipc::protocol::ExecCommandBeginEvent {
    wait_for_event_match(chaos, |msg| match msg {
        chaos_ipc::protocol::EventMsg::ExecCommandBegin(event) if event.call_id == call_id => {
            Some(event.clone())
        }
        _ => None,
    })
    .await
}

pub async fn wait_for_exec_command_end(
    chaos: &Process,
    call_id: &str,
) -> chaos_ipc::protocol::ExecCommandEndEvent {
    wait_for_event_match(chaos, |msg| match msg {
        chaos_ipc::protocol::EventMsg::ExecCommandEnd(event) if event.call_id == call_id => {
            Some(event.clone())
        }
        _ => None,
    })
    .await
}

pub fn mcp_server_config(
    transport: McpServerTransportConfig,
    startup_timeout: Duration,
) -> McpServerConfig {
    McpServerConfig {
        transport,
        enabled: true,
        required: false,
        disabled_reason: None,
        startup_timeout_sec: Some(startup_timeout),
        tool_timeout_sec: None,
        enabled_tools: None,
        disabled_tools: None,
        scopes: None,
        oauth_resource: None,
        r#type: None,
        oauth: None,
    }
}

pub fn stdio_mcp_server_config(
    command: String,
    env: Option<HashMap<String, String>>,
    env_vars: Vec<String>,
) -> McpServerConfig {
    mcp_server_config(
        McpServerTransportConfig::Stdio {
            command,
            args: Vec::new(),
            env,
            env_vars,
            cwd: None,
        },
        Duration::from_secs(10),
    )
}

pub fn insert_mcp_server(config: &mut Config, server_name: &str, server: McpServerConfig) {
    let mut servers = config.mcp_servers.get().clone();
    servers.insert(server_name.to_string(), server);
    config
        .mcp_servers
        .set(servers)
        .expect("test mcp servers should accept any configuration");
}

pub async fn wait_for_completion(chaos: &Process) {
    wait_for_event(chaos, |event| {
        matches!(event, chaos_ipc::protocol::EventMsg::TurnComplete(_))
    })
    .await;
}

pub async fn submit_text_turn(chaos: &Process, text: &str) -> chaos_kern::error::Result<String> {
    chaos
        .submit(chaos.user_turn(text_input(text), None).await)
        .await
}

pub fn user_turn(
    items: Vec<UserInput>,
    cwd: impl Into<PathBuf>,
    sandbox_policy: &SandboxPolicy,
    model: String,
) -> Op {
    user_turn_with_context(
        items,
        cwd,
        ApprovalPolicy::Headless,
        sandbox_policy,
        model,
        /*service_tier*/ None,
        /*collaboration_mode*/ None,
    )
}

pub fn user_turn_in_mode(
    items: Vec<UserInput>,
    cwd: impl Into<PathBuf>,
    model: String,
    mode: ModeKind,
) -> Op {
    let collaboration_mode = CollaborationMode {
        mode,
        settings: Settings {
            model: model.clone(),
            reasoning_effort: None,
            developer_instructions: None,
        },
    };
    user_turn_with_context(
        items,
        cwd,
        ApprovalPolicy::Headless,
        &SandboxPolicy::RootAccess,
        model,
        /*service_tier*/ None,
        Some(collaboration_mode),
    )
}

pub fn override_model(
    model: &str,
    effort: Option<ReasoningEffort>,
    personality: Option<Personality>,
) -> Op {
    Op::OverrideTurnContext {
        cwd: None,
        approval_policy: None,
        approvals_reviewer: None,
        sandbox_policy: None,

        model: Some(model.to_string()),
        effort: effort.map(Some),
        summary: None,
        service_tier: None,
        collaboration_mode: None,
        personality,
    }
}

pub(crate) fn user_turn_with_context(
    items: Vec<UserInput>,
    cwd: impl Into<PathBuf>,
    approval_policy: ApprovalPolicy,
    sandbox_policy: &SandboxPolicy,
    model: String,
    service_tier: Option<Option<ServiceTier>>,
    collaboration_mode: Option<CollaborationMode>,
) -> Op {
    let cwd = cwd.into();
    Op::UserTurn {
        items,
        final_output_json_schema: None,
        vfs_policy: VfsPolicy::from_sandbox_policy(sandbox_policy, &cwd),
        socket_policy: SocketPolicy::from(sandbox_policy),
        cwd,
        approval_policy,
        model,
        effort: None,
        summary: None,
        service_tier,
        collaboration_mode,
        personality: None,
    }
}

pub async fn wait_for_event_with_timeout<F>(
    chaos: &Process,
    mut predicate: F,
    wait_time: tokio::time::Duration,
) -> chaos_ipc::protocol::EventMsg
where
    F: FnMut(&chaos_ipc::protocol::EventMsg) -> bool,
{
    use tokio::time::Duration;
    use tokio::time::timeout;
    loop {
        // Allow a bit more time to accommodate async startup work (e.g. config IO, tool discovery)
        let ev = timeout(wait_time.max(Duration::from_secs(10)), chaos.next_event())
            .await
            .expect("timeout waiting for event")
            .expect("stream ended unexpectedly");
        if predicate(&ev.msg) {
            return ev.msg;
        }
    }
}

pub fn sandbox_env_var() -> &'static str {
    chaos_kern::spawn::CHAOS_SANDBOX_ENV_VAR
}

pub fn sandbox_network_env_var() -> &'static str {
    chaos_kern::spawn::CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR
}

pub fn format_with_current_shell(command: &str) -> Vec<String> {
    chaos_kern::shell::default_user_shell().derive_exec_args(command, /*use_login_shell*/ true)
}

pub fn format_with_current_shell_display(command: &str) -> String {
    let args = format_with_current_shell(command);
    shlex::try_join(args.iter().map(String::as_str)).expect("serialize current shell command")
}

pub fn format_with_current_shell_non_login(command: &str) -> Vec<String> {
    chaos_kern::shell::default_user_shell()
        .derive_exec_args(command, /*use_login_shell*/ false)
}

pub fn format_with_current_shell_display_non_login(command: &str) -> String {
    let args = format_with_current_shell_non_login(command);
    shlex::try_join(args.iter().map(String::as_str))
        .expect("serialize current shell command without login")
}

pub fn stdio_server_bin() -> Result<String, CargoBinError> {
    chaos_which::cargo_bin("test_stdio_server").map(|p| p.to_string_lossy().to_string())
}

pub mod fs_wait {
    use anyhow::Result;
    use anyhow::anyhow;
    use notify::RecursiveMode;
    use notify::Watcher;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;
    use std::time::Instant;
    use tokio::task;
    use walkdir::WalkDir;

    pub async fn wait_for_path_exists(
        path: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Result<PathBuf> {
        let path = path.into();
        task::spawn_blocking(move || wait_for_path_exists_blocking(path, timeout)).await?
    }

    pub async fn wait_for_matching_file(
        root: impl Into<PathBuf>,
        timeout: Duration,
        predicate: impl FnMut(&Path) -> bool + Send + 'static,
    ) -> Result<PathBuf> {
        let root = root.into();
        task::spawn_blocking(move || {
            let mut predicate = predicate;
            blocking_find_matching_file(root, timeout, &mut predicate)
        })
        .await?
    }

    fn wait_for_path_exists_blocking(path: PathBuf, timeout: Duration) -> Result<PathBuf> {
        if path.exists() {
            return Ok(path);
        }

        let watch_root = nearest_existing_ancestor(&path);
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })?;
        watcher.watch(&watch_root, RecursiveMode::Recursive)?;

        let deadline = Instant::now() + timeout;
        loop {
            if path.exists() {
                return Ok(path.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            match rx.recv_timeout(remaining) {
                Ok(Ok(_event)) => {
                    if path.exists() {
                        return Ok(path.clone());
                    }
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        if path.exists() {
            Ok(path)
        } else {
            Err(anyhow!("timed out waiting for {path:?}"))
        }
    }

    fn blocking_find_matching_file(
        root: PathBuf,
        timeout: Duration,
        predicate: &mut impl FnMut(&Path) -> bool,
    ) -> Result<PathBuf> {
        let root = wait_for_path_exists_blocking(root, timeout)?;

        if let Some(found) = scan_for_match(&root, predicate) {
            return Ok(found);
        }

        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })?;
        watcher.watch(&root, RecursiveMode::Recursive)?;

        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(Ok(_event)) => {
                    if let Some(found) = scan_for_match(&root, predicate) {
                        return Ok(found);
                    }
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        if let Some(found) = scan_for_match(&root, predicate) {
            Ok(found)
        } else {
            Err(anyhow!("timed out waiting for matching file in {root:?}"))
        }
    }

    fn scan_for_match(root: &Path, predicate: &mut impl FnMut(&Path) -> bool) -> Option<PathBuf> {
        for entry in WalkDir::new(root).into_iter().filter_map(Result::ok) {
            let path = entry.path();
            if !entry.file_type().is_file() {
                continue;
            }
            if predicate(path) {
                return Some(path.to_path_buf());
            }
        }
        None
    }

    fn nearest_existing_ancestor(path: &Path) -> PathBuf {
        let mut current = path;
        loop {
            if current.exists() {
                return current.to_path_buf();
            }
            match current.parent() {
                Some(parent) => current = parent,
                None => return PathBuf::from("."),
            }
        }
    }
}

/// Whether the OS sandbox helper can actually enforce restricted policies on
/// this platform. On FreeBSD, alcatraz-freebsd applies procctl hardening only
/// and fails closed for any restricted policy; jail/ipfw confinement is still
/// TODO. Flip this (or probe at runtime) once FreeBSD enforcement lands.
pub fn sandbox_enforcement_available() -> bool {
    !cfg!(target_os = "freebsd")
}

/// Skip tests that require OS sandbox enforcement on platforms where the
/// sandbox helper fails closed because enforcement is not implemented yet.
#[macro_export]
macro_rules! skip_if_sandbox_unenforceable {
    () => {{
        if !$crate::sandbox_enforcement_available() {
            eprintln!("Skipping test: OS sandbox enforcement is not implemented on FreeBSD yet.");
            return;
        }
    }};
    ($return_value:expr $(,)?) => {{
        if !$crate::sandbox_enforcement_available() {
            eprintln!("Skipping test: OS sandbox enforcement is not implemented on FreeBSD yet.");
            return $return_value;
        }
    }};
}

#[macro_export]
macro_rules! skip_if_sandbox {
    () => {{
        if ::std::env::var($crate::sandbox_env_var())
            == ::core::result::Result::Ok("seatbelt".to_string())
        {
            eprintln!(
                "{} is set to 'seatbelt', skipping test.",
                $crate::sandbox_env_var()
            );
            return;
        }
    }};
    ($return_value:expr $(,)?) => {{
        if ::std::env::var($crate::sandbox_env_var())
            == ::core::result::Result::Ok("seatbelt".to_string())
        {
            eprintln!(
                "{} is set to 'seatbelt', skipping test.",
                $crate::sandbox_env_var()
            );
            return $return_value;
        }
    }};
}

#[macro_export]
macro_rules! skip_if_no_network {
    () => {{
        if ::std::env::var($crate::sandbox_network_env_var()).is_ok() {
            println!(
                "Skipping test because it cannot execute when network is disabled in a Chaos sandbox."
            );
            return;
        }
    }};
    ($return_value:expr $(,)?) => {{
        if ::std::env::var($crate::sandbox_network_env_var()).is_ok() {
            println!(
                "Skipping test because it cannot execute when network is disabled in a Chaos sandbox."
            );
            return $return_value;
        }
    }};
}

/// Seed the test home's user settings from a TOML document.
pub async fn seed_settings(chaos_home: &TempDir, toml: &str) {
    chaos_kern::test_support::seed_user_settings_toml(chaos_home.path(), toml)
        .await
        .expect("test settings should seed");
}
