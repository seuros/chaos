//! Test-only helpers exposed for cross-crate integration tests.
//!
//! Production code should not depend on this module.
//! We prefer this to using a crate feature to avoid building multiple
//! permutations of the crate.

/// Fake JWTs and typed auth records for tests, never real credentials.
pub mod auth_fixtures;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use chaos_ipc::config_types::CollaborationModeMask;
use chaos_ipc::config_types::ModeKind;
use chaos_ipc::config_types::ReasoningSummary;
use chaos_ipc::config_types::Verbosity;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::openai_models::ApplyPatchToolType;
use chaos_ipc::openai_models::ConfigShellToolType;
use chaos_ipc::openai_models::InputModality;
use chaos_ipc::openai_models::ModelInfo;
use chaos_ipc::openai_models::ModelPreset;
use chaos_ipc::openai_models::ModelVisibility;
use chaos_ipc::openai_models::ModelsResponse;
use chaos_ipc::openai_models::ReasoningEffort;
use chaos_ipc::openai_models::ReasoningEffortPreset;
use chaos_ipc::openai_models::TruncationPolicyConfig;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::TurnCompleteEvent;
use chaos_ipc::protocol::TurnStartedEvent;
use chaos_ipc::protocol::UserMessageEvent;
use chaos_ipc::user_input::UserInput;
use std::sync::LazyLock;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::sleep;

use crate::AuthManager;
use crate::ChaosAuth;
use crate::ModelProviderInfo;
use crate::ProcessTable;
use crate::collaboration_modes as collaboration_mode_presets;
use crate::config::Config;
use crate::exec;
use crate::models_manager::manager::ModelsManager;
use crate::models_manager::manager::RefreshStrategy;
use crate::process_table;

static ENABLE_ALL_TOOL_GROUPS_FOR_TESTS: AtomicBool = AtomicBool::new(false);

/// Restrict an isolated integration fixture's mode policy before process startup.
pub fn set_mode_policy_for_test(
    config: &mut Config,
    active: &str,
    allowed: &[&str],
    switching_allowed: bool,
) {
    config.mode_policy_override = Some(crate::modes::ModePolicy {
        active_mode: active.to_string(),
        allowed_modes: allowed.iter().map(|mode| (*mode).to_string()).collect(),
        switching_allowed,
    });
}

/// Build a provider-agnostic [`ModelInfo`] with sensible defaults for testing.
pub fn test_model_info(slug: &str) -> ModelInfo {
    ModelInfo {
        slug: slug.to_string(),
        model_family: Default::default(),
        display_name: slug.to_string(),
        description: Some(format!("{slug} test model")),
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: vec![
            ReasoningEffortPreset {
                effort: ReasoningEffort::Low,
                description: "Low".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::Medium,
                description: "Medium".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::High,
                description: "High".to_string(),
            },
        ],
        shell_type: ConfigShellToolType::ShellCommand,
        visibility: ModelVisibility::List,
        supported_in_api: true,
        priority: 0,
        availability_nux: None,
        base_instructions: format!("You are a test coding assistant ({slug})."),
        model_messages: None,
        supports_reasoning_summaries: false,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: true,
        default_verbosity: Some(Verbosity::Low),
        apply_patch_tool_type: Some(ApplyPatchToolType::Freeform),
        web_search_tool_type: Default::default(),
        truncation_policy: TruncationPolicyConfig::tokens(10_000),
        supports_parallel_tool_calls: true,
        supports_image_detail_original: false,
        context_window: Some(272_000),
        auto_compact_token_limit: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
        input_modalities: vec![InputModality::Text, InputModality::Image],
        native_server_side_tools: vec![],
        used_fallback_model_metadata: false,
    }
}

/// Build a [`ModelsResponse`] with models for the given slugs, each with
/// incrementing priority.
pub fn test_models_response(slugs: &[&str]) -> ModelsResponse {
    ModelsResponse {
        models: slugs
            .iter()
            .enumerate()
            .map(|(i, slug)| {
                let mut m = test_model_info(slug);
                m.priority = i as i32;
                m
            })
            .collect(),
    }
}

/// Build a test [`ModelInfo`] with custom display metadata and input modalities.
pub fn test_model_info_with_input_modalities(
    slug: &str,
    display_name: &str,
    description: &str,
    input_modalities: Vec<InputModality>,
) -> ModelInfo {
    let mut model = test_model_info(slug);
    model.display_name = display_name.to_string();
    model.description = Some(description.to_string());
    model.default_reasoning_level = Some(ReasoningEffort::Medium);
    model.supported_reasoning_levels = vec![ReasoningEffortPreset {
        effort: ReasoningEffort::Medium,
        description: ReasoningEffort::Medium.to_string(),
    }];
    model.input_modalities = input_modalities;
    model.priority = 1;
    model.base_instructions = "base instructions".to_string();
    model.supports_reasoning_summaries = false;
    model.default_reasoning_summary = ReasoningSummary::Auto;
    model.support_verbosity = false;
    model.default_verbosity = None;
    model.apply_patch_tool_type = None;
    model.truncation_policy = TruncationPolicyConfig::bytes(10_000);
    model.supports_parallel_tool_calls = false;
    model
}

/// Build a remote-catalog-style [`ModelInfo`] fixture with default truncation.
pub fn test_remote_model(slug: &str, visibility: ModelVisibility, priority: i32) -> ModelInfo {
    test_remote_model_with_policy(
        slug,
        visibility,
        priority,
        TruncationPolicyConfig::bytes(10_000),
    )
}

/// Build a remote-catalog-style [`ModelInfo`] fixture with custom truncation.
pub fn test_remote_model_with_policy(
    slug: &str,
    visibility: ModelVisibility,
    priority: i32,
    truncation_policy: TruncationPolicyConfig,
) -> ModelInfo {
    let mut model = test_model_info(slug);
    model.display_name = format!("{slug} display");
    model.description = Some(format!("{slug} description"));
    model.default_reasoning_level = Some(ReasoningEffort::Medium);
    model.supported_reasoning_levels = vec![ReasoningEffortPreset {
        effort: ReasoningEffort::Medium,
        description: ReasoningEffort::Medium.to_string(),
    }];
    model.visibility = visibility;
    model.priority = priority;
    model.base_instructions = "base instructions".to_string();
    model.supports_reasoning_summaries = false;
    model.default_reasoning_summary = ReasoningSummary::Auto;
    model.support_verbosity = false;
    model.default_verbosity = None;
    model.apply_patch_tool_type = None;
    model.truncation_policy = truncation_policy;
    model.supports_parallel_tool_calls = false;
    model
}

static TEST_MODEL_PRESETS: LazyLock<Vec<ModelPreset>> = LazyLock::new(|| {
    let response = test_models_response(&["shodan", "cortana"]);
    let mut presets: Vec<ModelPreset> = response.models.into_iter().map(Into::into).collect();
    ModelPreset::mark_default_by_picker_visibility(&mut presets);
    presets
});

pub fn set_process_table_test_mode(enabled: bool) {
    process_table::set_process_table_test_mode_for_tests(enabled);
}

pub fn set_all_tool_groups_enabled_for_tests(enabled: bool) {
    ENABLE_ALL_TOOL_GROUPS_FOR_TESTS.store(enabled, Ordering::Relaxed);
}

pub(crate) fn all_tool_groups_enabled_for_tests() -> bool {
    ENABLE_ALL_TOOL_GROUPS_FOR_TESTS.load(Ordering::Relaxed)
}

pub fn set_deterministic_process_ids(enabled: bool) {
    exec::set_deterministic_process_ids_for_tests(enabled);
}

pub fn auth_manager_from_auth(auth: ChaosAuth) -> Arc<AuthManager> {
    AuthManager::from_auth_for_testing(auth)
}

pub fn auth_manager_from_auth_with_home(auth: ChaosAuth, chaos_home: PathBuf) -> Arc<AuthManager> {
    AuthManager::from_auth_for_testing_with_home(auth, chaos_home)
}

pub fn process_table_with_models_provider(
    auth: ChaosAuth,
    provider: ModelProviderInfo,
) -> ProcessTable {
    ProcessTable::with_models_provider_for_tests(auth, provider)
}

pub fn process_table_with_models_provider_and_home(
    auth: ChaosAuth,
    provider: ModelProviderInfo,
    chaos_home: PathBuf,
) -> ProcessTable {
    ProcessTable::with_models_provider_and_home_for_tests(auth, provider, chaos_home)
}

pub fn models_manager_with_provider(
    chaos_home: PathBuf,
    auth_manager: Arc<AuthManager>,
    provider: ModelProviderInfo,
) -> ModelsManager {
    ModelsManager::with_provider_for_tests(chaos_home, auth_manager, provider)
}

pub fn get_model_offline(model: Option<&str>) -> String {
    ModelsManager::get_model_offline_for_tests(model)
}

pub fn construct_model_info_offline(model: &str, config: &Config) -> ModelInfo {
    ModelsManager::construct_model_info_offline_for_tests(model, config)
}

pub fn all_model_presets() -> &'static Vec<ModelPreset> {
    &TEST_MODEL_PRESETS
}

pub fn builtin_collaboration_mode_presets() -> Vec<CollaborationModeMask> {
    collaboration_mode_presets::builtin_collaboration_mode_presets(
        collaboration_mode_presets::CollaborationModesConfig::default(),
    )
}

/// Wait for a remote model to appear in the online catalog and return its preset.
pub async fn wait_for_model_available(manager: &Arc<ModelsManager>, slug: &str) -> ModelPreset {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut forced_online_refresh = false;
    loop {
        if let Some(model) = find_model(manager, slug, RefreshStrategy::OnlineIfUncached).await {
            return model;
        }
        if !forced_online_refresh {
            if let Some(model) = find_model(manager, slug, RefreshStrategy::Online).await {
                return model;
            }
            forced_online_refresh = true;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for the remote model {slug} to appear");
        }
        sleep(Duration::from_millis(25)).await;
    }
}

async fn find_model(
    manager: &ModelsManager,
    slug: &str,
    strategy: RefreshStrategy,
) -> Option<ModelPreset> {
    let models = manager.list_models(strategy).await;
    models.iter().find(|model| model.model == slug).cloned()
}

/// RAII guard that sets an environment variable and restores it on drop.
///
/// Use sparingly -- env vars are process-global state. Tests that use this
/// should run serially (e.g. via `#[serial]`).
pub struct EnvVarGuard {
    key: &'static str,
    original: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    /// Set `key` to `value`, saving the previous value (if any) for restoration.
    pub fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let original = std::env::var_os(key);
        // SAFETY: callers are expected to run under `#[serial]` so no
        // concurrent env mutation occurs.
        unsafe {
            std::env::set_var(key, value.as_ref());
        }
        Self { key, original }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: same serial-test guarantee as `set`.
        unsafe {
            match self.original.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

/// Build a simple user [`ResponseItem::Message`] with a single `InputText` content item.
pub fn user_msg(text: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        end_turn: None,
        phase: None,
    }
}

/// Build a simple assistant [`ResponseItem::Message`] with a single `OutputText` content item.
pub fn assistant_msg(text: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: text.to_string(),
        }],
        end_turn: None,
        phase: None,
    }
}

/// Build a user input holding a single text item.
pub fn text_input(text: &str) -> Vec<UserInput> {
    vec![UserInput::Text {
        text: text.to_string(),
        text_elements: Vec::new(),
    }]
}

/// Build a journal `TurnStarted` item for `turn_id` with the given context window.
pub fn turn_started(turn_id: impl Into<String>, model_context_window: i64) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
        turn_id: turn_id.into(),
        model_context_window: Some(model_context_window),
        collaboration_mode_kind: ModeKind::Default,
    }))
}

/// Build a journal `UserMessage` event item holding only `message`.
pub fn user_message_event(message: &str) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
        message: message.to_string(),
        images: None,
        local_images: Vec::new(),
        text_elements: Vec::new(),
    }))
}

/// Build a journal `TurnComplete` item for `turn_id` with no agent message.
pub fn turn_complete(turn_id: impl Into<String>) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
        turn_id: turn_id.into(),
        last_agent_message: None,
    }))
}

/// Point a test home at a SQLite database inside it, unless storage is already
/// configured. Storage is never chosen silently, so every test home needs this.
/// Journals are served in-process, so tests never launch journald.
pub fn bootstrap_sqlite(home: &Path) -> anyhow::Result<()> {
    crate::rollout::recorder::use_in_process_sqlite_journal();
    if crate::user_settings::BootstrapConfig::read(home)?.has_storage_url() {
        return Ok(());
    }
    let url = format!("sqlite://{}", home.join("chaos.sqlite").display());
    crate::user_settings::set_bootstrap(home, "storage_url", &url)
}

/// Two SQLite test homes: the first mounted as the process root, the second as another home.
pub async fn mounted_root_and_other_home() -> (tempfile::TempDir, tempfile::TempDir) {
    let root_home = tempfile::tempdir().unwrap();
    let other_home = tempfile::tempdir().unwrap();
    for home in [&root_home, &other_home] {
        bootstrap_sqlite(home.path()).unwrap();
    }
    let url = |home: &tempfile::TempDir| {
        format!("sqlite://{}", home.path().join("chaos.sqlite").display())
    };
    crate::runtime_db::mount_root_for(&url(&root_home), root_home.path())
        .await
        .unwrap();
    crate::runtime_db::mount_vfs_for(&url(&other_home), other_home.path())
        .await
        .unwrap();
    (root_home, other_home)
}

/// Replace the test home's user settings document with `settings`.
pub async fn seed_user_settings(home: &Path, settings: toml::Value) -> anyhow::Result<()> {
    bootstrap_sqlite(home)?;
    crate::user_settings::install_persistence();
    crate::user_settings::validate(&settings, home)?;
    let runtime = crate::user_settings::open(home).await?;
    let revision = runtime.settings_snapshot().await?.revision;
    runtime
        .commit_settings(revision, &serde_json::to_value(settings)?, None)
        .await?;
    Ok(())
}

/// Parse `toml` and seed it as the test home's user settings.
pub async fn seed_user_settings_toml(home: &Path, toml: &str) -> anyhow::Result<()> {
    seed_user_settings(home, toml::from_str(toml)?).await
}

/// Store an agent role document in the test home's database. `format` is
/// `toml` or `md`; the role name comes from the document.
pub async fn seed_agent_role(home: &Path, format: &str, source: &str) -> anyhow::Result<String> {
    bootstrap_sqlite(home)?;
    let label = PathBuf::from(format!("role.{format}"));
    let parsed = chaos_sysctl::agent_roles::parse_agent_role_file_contents(
        source, &label, home, /*require_developer_instructions*/ true,
    )?;
    let runtime = crate::user_settings::open(home).await?;
    let revision = runtime
        .get_agent_role(&parsed.role_name)
        .await?
        .map(|record| record.revision)
        .unwrap_or(0);
    runtime
        .put_agent_role(&parsed.role_name, format, source, None, revision)
        .await?;
    Ok(parsed.role_name)
}

/// Store a restrictions-only rule document in the test home's database.
pub async fn seed_user_rule(home: &Path, name: &str, source: &str) -> anyhow::Result<()> {
    bootstrap_sqlite(home)?;
    crate::user_settings::rules::put_user_rule(home, name, source).await
}

/// Store a user document (mode, prompt, theme, script) in the test home.
pub async fn seed_document(
    home: &Path,
    kind: crate::user_documents::DocumentKind,
    name: &str,
    source: &str,
) -> anyhow::Result<i64> {
    bootstrap_sqlite(home)?;
    crate::user_documents::import(home, kind, name, source).await
}
