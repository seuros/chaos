use crate::api_bridge::auth_provider_from_auth;
use crate::api_bridge::map_api_error;
use crate::auth::AuthManager;
use crate::auth::AuthMode;
use crate::auth::ChaosAuth;
use crate::collaboration_modes::CollaborationModesConfig;
use crate::collaboration_modes::builtin_collaboration_mode_presets;
use crate::config::Config;
use crate::error::ChaosErr;
use crate::error::Result as CoreResult;
use crate::model_provider_info::ModelProviderInfo;
use crate::models_manager::model_info;
use crate::models_manager::observations::ContextWindowObservation;
use crate::models_manager::observations::ContextWindows;
use crate::models_manager::observations::ModelBinding;
use crate::response_debug_context::extract_response_debug_context;
use crate::response_debug_context::telemetry_transport_error_message;
use crate::util::FeedbackRequestTags;
use crate::util::emit_feedback_request_tags;
use chaos_ipc::config_types::CollaborationModeMask;
use chaos_ipc::openai_models::ModelFamily;
use chaos_ipc::openai_models::ModelInfo;
use chaos_ipc::openai_models::ModelPreset;
use chaos_ipc::openai_models::ModelsResponse;
use chaos_ipc::protocol::ModelContextWindowScope;
use chaos_model_catalog::ModelsCache;
use chaos_model_catalog::ModelsCacheManager;
use chaos_model_catalog::ModelsCacheScope;
use chaos_parrot::ModelsClient;
use chaos_parrot::RamaTransport;
use chaos_parrot::RequestTelemetry;
use chaos_parrot::TransportError;
use chaos_parrot::endpoint::models::ModelCatalog;
use chaos_snitch::TelemetryAuthMode;
use chrono_machines::Exponential;
use chrono_machines::Retry;
use jiff::Timestamp;
use rama::http::{HeaderMap, StatusCode};
use std::collections::HashMap;
use std::num::NonZeroU8;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::sync::TryLockError;
use tokio::time::timeout;
use tracing::error;
use tracing::info;
use tracing::instrument;
use tracing::warn;

const DEFAULT_MODEL_CACHE_TTL: Duration = Duration::from_secs(300);
const MODELS_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);
const MODELS_ENDPOINT: &str = "/models";
const CATALOG_RETRY: Exponential =
    match Exponential::new(Duration::from_millis(100), 2.0, Duration::from_secs(5), 1.0) {
        Some(shape) => shape,
        None => panic!("model catalog retry shape is invalid"),
    };

/// Models available from a single configured provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderModels {
    /// Key into the configured `model_providers` map, as accepted by the
    /// `model_provider` config override.
    pub provider_id: String,
    /// Friendly provider name.
    pub provider_name: String,
    pub wire_api: String,
    /// Whether this is the provider the current session is bound to.
    pub active: bool,
    /// When the cached catalog was fetched, absent when nothing is cached.
    pub fetched_at: Option<Timestamp>,
    pub models: Vec<ModelPreset>,
}

/// Convert a cached catalog into presets, priority order preserved.
///
/// Deliberately skips `ModelPreset::filter_by_auth`: that filter encodes
/// OpenAI's ChatGPT-versus-API distinction and says nothing useful about a
/// third-party provider's catalog.
fn build_presets(mut models: Vec<ModelInfo>) -> Vec<ModelPreset> {
    models.sort_by_key(|model| model.priority);
    let mut presets: Vec<ModelPreset> = models.into_iter().map(Into::into).collect();
    ModelPreset::mark_default_by_picker_visibility(&mut presets);
    presets
}

enum FetchedCatalog {
    Live {
        models: Vec<ModelInfo>,
        etag: Option<String>,
    },
    Unsupported,
}

impl FetchedCatalog {
    fn from_abi(models: &[chaos_abi::AbiModelInfo], etag: Option<String>) -> Self {
        Self::Live {
            models: models.iter().map(model_info::model_info_from_abi).collect(),
            etag,
        }
    }
}

#[derive(Clone)]
struct ModelsRequestTelemetry {
    auth_mode: Option<String>,
    auth_header_attached: bool,
    auth_header_name: Option<&'static str>,
}

impl RequestTelemetry for ModelsRequestTelemetry {
    fn on_request(
        &self,
        attempt: u64,
        status: Option<StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    ) {
        let success = status.is_some_and(|code| code.is_success()) && error.is_none();
        let error_message = error.map(telemetry_transport_error_message);
        let response_debug = error
            .map(extract_response_debug_context)
            .unwrap_or_default();
        let status = status.map(|status| status.as_u16());
        tracing::event!(
            target: "chaos_snitch.log_only",
            tracing::Level::INFO,
            event.name = "chaos.api_request",
            duration_ms = %duration.as_millis(),
            http.response.status_code = status,
            success = success,
            error.message = error_message.as_deref(),
            attempt = attempt,
            endpoint = MODELS_ENDPOINT,
            auth.header_attached = self.auth_header_attached,
            auth.header_name = self.auth_header_name,
            auth.request_id = response_debug.request_id.as_deref(),
            auth.cf_ray = response_debug.cf_ray.as_deref(),
            auth.error = response_debug.auth_error.as_deref(),
            auth.error_code = response_debug.auth_error_code.as_deref(),
            auth.mode = self.auth_mode.as_deref(),
        );
        tracing::event!(
            target: "chaos_snitch.trace_safe",
            tracing::Level::INFO,
            event.name = "chaos.api_request",
            duration_ms = %duration.as_millis(),
            http.response.status_code = status,
            success = success,
            error.message = error_message.as_deref(),
            attempt = attempt,
            endpoint = MODELS_ENDPOINT,
            auth.header_attached = self.auth_header_attached,
            auth.header_name = self.auth_header_name,
            auth.request_id = response_debug.request_id.as_deref(),
            auth.cf_ray = response_debug.cf_ray.as_deref(),
            auth.error = response_debug.auth_error.as_deref(),
            auth.error_code = response_debug.auth_error_code.as_deref(),
            auth.mode = self.auth_mode.as_deref(),
        );
        emit_feedback_request_tags(&FeedbackRequestTags {
            endpoint: MODELS_ENDPOINT,
            auth_header_attached: self.auth_header_attached,
            auth_header_name: self.auth_header_name,
            auth_mode: self.auth_mode.as_deref(),
            auth_retry_after_unauthorized: None,
            auth_recovery_mode: None,
            auth_recovery_phase: None,
            auth_connection_reused: None,
            auth_request_id: response_debug.request_id.as_deref(),
            auth_cf_ray: response_debug.cf_ray.as_deref(),
            auth_error: response_debug.auth_error.as_deref(),
            auth_error_code: response_debug.auth_error_code.as_deref(),
            auth_recovery_followup_success: None,
            auth_recovery_followup_status: None,
        });
    }
}

pub use chaos_model_catalog::RefreshStrategy;

/// How the manager's base catalog is sourced for the lifetime of the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogMode {
    /// Start from an empty catalog and populate via cache/network refresh.
    Default,
    /// Use a caller-provided catalog as authoritative and do not mutate it via refresh.
    Custom,
}

/// Coordinates remote model discovery plus cached metadata on disk.
#[derive(Debug, Clone)]
pub struct ModelsManager {
    remote_models: Arc<RwLock<Vec<ModelInfo>>>,
    pub(super) picker_catalog: Arc<RwLock<super::catalog::ModelPickerCatalog>>,
    /// Context windows transports reported for slugs the catalog does not
    /// describe (clamp models), keyed by provider binding and requested slug.
    /// The map is shared across provider rebinds for the lifetime of the
    /// session, but each manager only reads entries for its own binding.
    observed_context_windows: Arc<RwLock<ContextWindows>>,
    catalog_mode: CatalogMode,
    automatic_catalog_refresh: bool,
    collaboration_modes_config: CollaborationModesConfig,
    auth_manager: Arc<AuthManager>,
    etag: Arc<RwLock<Option<String>>>,
    cache_manager: ModelsCacheManager,
    provider_id: String,
    provider: ModelProviderInfo,
}

impl ModelsManager {
    pub fn from_config(
        config: &Config,
        auth: Arc<AuthManager>,
        modes: CollaborationModesConfig,
    ) -> Self {
        Self::new_with_provider_binding(
            config.chaos_home.clone(),
            auth,
            config.model_catalog.clone(),
            modes,
            config.model_provider_id.clone(),
            config.model_provider.clone(),
        )
        .with_automatic_catalog_refresh(!config.clamp)
    }

    pub(crate) fn for_request(&self, config: &Config) -> Self {
        let mut target = Self::from_config(
            config,
            self.auth_manager.clone(),
            self.collaboration_modes_config,
        );
        target.observed_context_windows = self.observed_context_windows.clone();
        target
    }

    /// Construct a manager scoped to the provided `AuthManager`.
    ///
    /// Uses `chaos_home` to store cached model metadata and initializes with bundled catalog
    /// When `model_catalog` is provided, it becomes the authoritative remote model list and
    /// background refreshes from `/models` are disabled.
    pub fn new(
        chaos_home: PathBuf,
        auth_manager: Arc<AuthManager>,
        model_catalog: Option<ModelsResponse>,
        collaboration_modes_config: CollaborationModesConfig,
    ) -> Self {
        Self::new_with_provider(
            chaos_home,
            auth_manager,
            model_catalog,
            collaboration_modes_config,
            ModelProviderInfo::create_openai_provider(/*base_url*/ None),
        )
    }

    /// Construct a manager with an explicit provider used for remote model refreshes.
    pub fn new_with_provider(
        chaos_home: PathBuf,
        auth_manager: Arc<AuthManager>,
        model_catalog: Option<ModelsResponse>,
        collaboration_modes_config: CollaborationModesConfig,
        provider: ModelProviderInfo,
    ) -> Self {
        let provider_id = auth_manager.provider_id().to_string();
        Self::new_with_provider_binding(
            chaos_home,
            auth_manager,
            model_catalog,
            collaboration_modes_config,
            provider_id,
            provider,
        )
    }

    /// Construct a manager with an explicit configured provider binding.
    pub fn new_with_provider_binding(
        chaos_home: PathBuf,
        auth_manager: Arc<AuthManager>,
        model_catalog: Option<ModelsResponse>,
        collaboration_modes_config: CollaborationModesConfig,
        provider_id: String,
        provider: ModelProviderInfo,
    ) -> Self {
        let auth_manager = auth_manager.for_provider(&provider_id);
        let cache_manager = ModelsCacheManager::new(chaos_home, DEFAULT_MODEL_CACHE_TTL);
        let catalog_mode = if model_catalog.is_some() {
            CatalogMode::Custom
        } else {
            CatalogMode::Default
        };
        // Start with the provided catalog, or an empty list. The adapter
        // fetch populates this on first successful refresh. No bundled
        // fallback — the OS is provider-agnostic and does not ship a
        // hardcoded model catalog.
        let remote_models = model_catalog
            .map(|catalog| catalog.models)
            .unwrap_or_default();
        Self {
            remote_models: Arc::new(RwLock::new(remote_models)),
            picker_catalog: Arc::default(),
            observed_context_windows: Arc::default(),
            catalog_mode,
            automatic_catalog_refresh: true,
            collaboration_modes_config,
            auth_manager,
            etag: Arc::new(RwLock::new(None)),
            cache_manager,
            provider_id,
            provider,
        }
    }

    /// Bridge-backed inference authenticates in its CLI, not in the native API
    /// adapter. Automatic discovery uses the normal fresh cache without requiring
    /// a second login; explicit Online refresh still uses native credentials.
    pub(crate) fn with_automatic_catalog_refresh(mut self, enabled: bool) -> Self {
        self.automatic_catalog_refresh = enabled;
        self
    }

    /// Configured provider id this manager is bound to.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub(crate) fn provider_auth(&self) -> &Arc<AuthManager> {
        &self.auth_manager
    }

    /// The provider this manager refreshes and resolves models from.
    pub fn provider(&self) -> &ModelProviderInfo {
        &self.provider
    }

    /// A manager pointed at another provider, sharing this one's cache store.
    /// Credentials are re-resolved for the target id — the catalog endpoint and
    /// the token that opens it belong to the same provider, and pairing one
    /// with the other's token just earns a 401.
    ///
    /// Returns `None` when the catalog was supplied by the caller: that list is
    /// authoritative and says nothing about a provider it was not written for.
    pub fn rebound_to(&self, provider_id: &str, provider: ModelProviderInfo) -> Option<Self> {
        if self.catalog_mode == CatalogMode::Custom {
            return None;
        }
        let mut rebound = Self::new_with_provider_binding(
            self.cache_manager.home().to_path_buf(),
            self.auth_manager.for_provider(provider_id),
            None,
            self.collaboration_modes_config,
            provider_id.to_string(),
            provider,
        )
        .with_automatic_catalog_refresh(self.automatic_catalog_refresh);
        rebound.observed_context_windows = Arc::clone(&self.observed_context_windows);
        Some(rebound)
    }

    /// Whether this manager has the exact configured provider/account binding.
    pub fn is_bound_to(&self, provider_id: &str, provider: &ModelProviderInfo) -> bool {
        self.provider_id == provider_id && &self.provider == provider
    }

    /// Resolve models only from a usable cached catalog for an exact provider
    /// binding. This never falls back to the current manager or contacts the
    /// target provider.
    pub(crate) async fn usable_cached_models_for_provider(
        &self,
        provider_id: &str,
        provider: &ModelProviderInfo,
    ) -> CoreResult<Vec<ModelPreset>> {
        if !self.provider_is_usable(provider_id, provider) {
            return Err(ChaosErr::InvalidRequest(format!(
                "model provider `{provider_id}` has no usable configured credentials"
            )));
        }
        let rebound;
        let target = if self.is_bound_to(provider_id, provider) {
            self
        } else {
            rebound = self
                .rebound_to(provider_id, provider.clone())
                .ok_or_else(|| {
                    ChaosErr::InvalidRequest(format!(
                        "model catalog cannot be rebound from `{}` to `{provider_id}`",
                        self.provider_id
                    ))
                })?;
            &rebound
        };

        target.refresh_models(RefreshStrategy::Offline).await?;
        let models = target.build_available_models(target.get_remote_models().await);
        if models.is_empty() {
            return Err(ChaosErr::InvalidRequest(format!(
                "model provider `{provider_id}` has no usable cached catalog"
            )));
        }
        Ok(models)
    }

    /// List all available models, refreshing according to the specified strategy.
    ///
    /// Returns model presets sorted by priority and filtered by auth mode and visibility.
    #[instrument(
        level = "info",
        skip(self),
        fields(refresh_strategy = %refresh_strategy)
    )]
    pub async fn list_models(&self, refresh_strategy: RefreshStrategy) -> Vec<ModelPreset> {
        if let Err(err) = self.refresh_available_models(refresh_strategy).await {
            error!("failed to refresh available models: {err}");
        }
        let remote_models = self.get_remote_models().await;
        self.build_available_models(remote_models)
    }

    /// List models for every configured provider the user can actually reach.
    ///
    /// Reads exclusively from the persisted catalog cache — no provider is
    /// contacted, so a provider that has never been used in a session appears
    /// with an empty model list rather than blocking the call. Providers with
    /// no resolvable credentials are omitted entirely.
    ///
    /// `active_provider_id` is the configured id the session is running on;
    /// entries are keyed by id throughout, so several entries may name the same
    /// vendor while holding separate credentials.
    pub async fn list_models_by_provider(
        &self,
        providers: &HashMap<String, ModelProviderInfo>,
        active_provider_id: &str,
    ) -> Vec<ProviderModels> {
        let cached = self.cache_manager.load_all().await.unwrap_or_else(|err| {
            error!("failed to load cached model catalogs: {err}");
            Vec::new()
        });

        let mut groups: Vec<ProviderModels> = Vec::new();
        for (provider_id, provider) in providers {
            // Compare ids, not vendor names: two entries can point at the same
            // vendor with different credentials — that is how a second account
            // is configured — and only one of them is the one in use.
            //
            // The session is already running on the active provider, so it is
            // usable by construction even when its credentials live somewhere
            // this check cannot see.
            let active = provider_id == active_provider_id;
            if !active && !self.provider_is_usable(provider_id, provider) {
                continue;
            }
            // Match the endpoint this provider would actually be called on, not
            // just its name: account sign-in and an API key route to different
            // hosts that serve different catalogs, and offering models from the
            // endpoint the caller cannot reach is worse than offering none.
            let bound = self.is_bound_to(provider_id, provider);
            let auth_mode = if bound {
                self.auth_manager.auth_mode()
            } else {
                self.auth_manager
                    .auth_for_provider(provider_id)
                    .map(|auth| auth.auth_mode())
            };
            let base_url = provider.effective_base_url(auth_mode);
            let cache = cached.iter().find(|entry| {
                entry.scope.as_ref().is_some_and(|scope| {
                    scope.provider_name == provider.name
                        && scope.wire_api == provider.wire_api.to_string()
                        && scope.base_url == base_url
                })
            });

            // The active provider's in-memory list is authoritative and already
            // auth-filtered; everything else is reconstructed from its cache
            // row. A host that has never fetched — mcpd, say — holds an empty
            // in-memory list, so fall back to the cache rather than claiming
            // the active provider serves nothing.
            let mut models = if bound {
                self.build_available_models(self.get_remote_models().await)
            } else {
                Vec::new()
            };
            if models.is_empty() && !(bound && self.catalog_mode == CatalogMode::Custom) {
                models = cache
                    .map(|cache| {
                        build_presets(Self::with_provider_model_family(
                            cache.models.clone(),
                            provider_id,
                            provider,
                        ))
                    })
                    .unwrap_or_default();
            }

            groups.push(ProviderModels {
                provider_id: provider_id.clone(),
                provider_name: provider.name.clone(),
                wire_api: provider.wire_api.to_string(),
                active,
                fetched_at: cache.map(|cache| cache.fetched_at),
                models,
            });
        }

        groups.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| a.provider_id.cmp(&b.provider_id))
        });
        groups
    }

    /// Load the exact cached binding, including stale metadata explicitly shown
    /// by the offline picker. Never borrow another endpoint's catalog.
    pub(crate) async fn load_cached_catalog(&self) {
        match self.cache_manager.load_all().await {
            Ok(catalogs) => {
                let scope = self.cache_scope();
                if let Some(cache) = catalogs
                    .into_iter()
                    .find(|cache| cache.scope.as_ref() == Some(&scope))
                {
                    self.apply_cache_entry(cache).await;
                }
            }
            Err(error) => error!("failed to load selected model catalog: {error}"),
        }
    }

    /// Whether credentials for `provider` resolve without prompting the user.
    ///
    /// Stored credentials are looked up per provider rather than through the
    /// session's active auth mode, so signing into one provider does not hide
    /// the others. Stored API keys do not require subscription-login support.
    pub(super) fn provider_is_usable(
        &self,
        provider_id: &str,
        provider: &ModelProviderInfo,
    ) -> bool {
        if !provider.requires_managed_auth() {
            return true;
        }
        if provider.experimental_bearer_token.is_some() {
            return true;
        }
        if matches!(provider.api_key(), Ok(Some(_))) {
            return true;
        }
        self.auth_manager
            .auth_for_provider(provider_id)
            .is_some_and(|auth| match auth.auth_mode() {
                AuthMode::ApiKey => provider.supports_api_key_auth(),
                AuthMode::Chatgpt => provider.supports_chatgpt_account_auth(),
                AuthMode::Xai => provider.supports_xai_account_auth(),
            })
    }

    /// The mode settings the front end started with. A session's own mode
    /// registry must be loaded with these, not with the defaults.
    pub(crate) fn collaboration_modes_config(&self) -> CollaborationModesConfig {
        self.collaboration_modes_config
    }

    /// List collaboration mode presets.
    ///
    /// Returns a static set of presets seeded with the configured model.
    pub fn list_collaboration_modes(&self) -> Vec<CollaborationModeMask> {
        self.list_collaboration_modes_for_config(self.collaboration_modes_config)
    }

    pub fn list_collaboration_modes_for_config(
        &self,
        collaboration_modes_config: CollaborationModesConfig,
    ) -> Vec<CollaborationModeMask> {
        builtin_collaboration_mode_presets(collaboration_modes_config)
    }

    /// Attempt to list models without blocking, using the current cached state.
    ///
    /// Returns an error if the internal lock cannot be acquired.
    pub fn try_list_models(&self) -> Result<Vec<ModelPreset>, TryLockError> {
        let remote_models = self.try_get_remote_models()?;
        Ok(self.build_available_models(remote_models))
    }

    /// Read metadata for a UI identity without confusing equal slugs on
    /// different accounts. Falls back only to this manager's own binding.
    pub fn try_selected_model(&self, id: &str, provider_id: &str) -> Option<ModelPreset> {
        let selection = super::catalog::ModelSelection::resolve(id, provider_id)?;
        if let Some(preset) = self
            .picker_catalog
            .try_read()
            .ok()
            .and_then(|catalog| catalog.find(id, provider_id).cloned())
        {
            return Some(preset);
        }
        if selection.provider_id != self.provider_id {
            return None;
        }
        let mut preset = self
            .try_list_models()
            .ok()?
            .into_iter()
            .find(|preset| preset.model == selection.model)?;
        // Metadata lookups may become selections (e.g. the rate-limit picker).
        // Keep their identities identical to the full picker catalog.
        preset.id = selection.id();
        Some(preset)
    }

    /// Refresh the active model catalog according to the specified strategy.
    pub async fn refresh_models(&self, refresh_strategy: RefreshStrategy) -> CoreResult<()> {
        self.refresh_available_models(refresh_strategy).await
    }

    /// Force discovery for an exact provider/account binding without switching
    /// the session. Unlike `list_models`, discovery errors reach the caller.
    pub async fn refresh_provider_models(
        &self,
        provider_id: &str,
        provider: &ModelProviderInfo,
    ) -> CoreResult<Vec<ModelPreset>> {
        let rebound = self
            .rebound_to(provider_id, provider.clone())
            .ok_or_else(|| {
                ChaosErr::InvalidRequest(
                    "cannot refresh an authoritative custom model catalog".to_string(),
                )
            })?;
        let target = if self.is_bound_to(provider_id, provider) {
            self
        } else {
            &rebound
        };
        target.refresh_models(RefreshStrategy::Online).await?;
        Ok(target.build_available_models(target.get_remote_models().await))
    }

    // todo(aibrahim): should be visible to core only and sent on session_configured event
    /// Get the model identifier to use, refreshing according to the specified strategy.
    ///
    /// If `model` is provided, returns it directly. Otherwise selects the default based on
    /// auth mode and available models.
    #[instrument(
        level = "info",
        skip(self, model),
        fields(
            model.provided = model.is_some(),
            refresh_strategy = %refresh_strategy
        )
    )]
    pub async fn get_default_model(
        &self,
        model: &Option<String>,
        refresh_strategy: RefreshStrategy,
    ) -> String {
        if let Some(model) = model.as_ref() {
            return model.to_string();
        }
        if let Err(err) = self.refresh_available_models(refresh_strategy).await {
            error!("failed to refresh available models: {err}");
        }
        let remote_models = self.get_remote_models().await;
        let available = self.build_available_models(remote_models);
        available
            .iter()
            .find(|model| model.is_default)
            .or_else(|| available.first())
            .map(|model| model.model.clone())
            .unwrap_or_default()
    }

    // todo(aibrahim): look if we can tighten it to pub(crate)
    /// Look up model metadata, applying remote overrides and config adjustments.
    ///
    /// For Anthropic providers, triggers an on-demand refresh so that models
    /// fetched from the adapter are available for lookup.
    #[instrument(level = "info", skip(self, config), fields(model = model))]
    pub async fn get_model_info(&self, model: &str, config: &Config) -> ModelInfo {
        if crate::model_provider_info::is_anthropic_wire(self.provider.base_url.as_deref())
            && let Err(err) = self
                .refresh_available_models(RefreshStrategy::OnlineIfUncached)
                .await
        {
            error!("failed to refresh Anthropic models: {err}");
        }
        let remote_models = self.get_remote_models().await;
        let observed_context_window = self.observed_context_window(model).await;
        Self::construct_model_info_from_candidates(
            model,
            &remote_models,
            observed_context_window,
            config,
        )
    }

    /// Use the turn's binding, which may differ from this manager's binding.
    pub(crate) fn context_window_binding(&self, config: &Config, model: &str) -> ModelBinding {
        let auth = self.auth_manager.for_provider(&config.model_provider_id);
        ModelBinding {
            provider: config.model_provider_id.clone(),
            model: model.to_string(),
            scope: ModelContextWindowScope {
                wire_api: config.model_provider.wire_api.to_string(),
                base_url: config.model_provider.effective_base_url(auth.auth_mode()),
            },
        }
    }

    /// Live updates and replay both apply validated, endpoint-scoped observations.
    pub(crate) async fn record_observed_context_window(
        &self,
        observation: &ContextWindowObservation,
    ) {
        self.observed_context_windows
            .write()
            .await
            .record(observation);
    }

    async fn observed_context_window(&self, model: &str) -> Option<i64> {
        let scope = self.cache_scope();
        let binding = ModelBinding {
            provider: self.provider_id.clone(),
            model: model.to_string(),
            scope: ModelContextWindowScope {
                wire_api: scope.wire_api,
                base_url: scope.base_url,
            },
        };
        self.observed_context_windows.read().await.window(&binding)
    }

    fn find_model_by_longest_prefix(model: &str, candidates: &[ModelInfo]) -> Option<ModelInfo> {
        let mut best: Option<ModelInfo> = None;
        for candidate in candidates {
            if !model.starts_with(&candidate.slug) {
                continue;
            }
            let is_better_match = if let Some(current) = best.as_ref() {
                candidate.slug.len() > current.slug.len()
            } else {
                true
            };
            if is_better_match {
                best = Some(candidate.clone());
            }
        }
        best
    }

    /// Retry metadata lookup for a single namespaced slug like `namespace/model-name`.
    ///
    /// This only strips one leading namespace segment and only when the namespace is ASCII
    /// alphanumeric/underscore (`\\w+`) to avoid broadly matching arbitrary aliases.
    fn find_model_by_namespaced_suffix(model: &str, candidates: &[ModelInfo]) -> Option<ModelInfo> {
        let (namespace, suffix) = model.split_once('/')?;
        if suffix.contains('/') {
            return None;
        }
        if !namespace
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return None;
        }
        Self::find_model_by_longest_prefix(suffix, candidates)
    }

    fn construct_model_info_from_candidates(
        model: &str,
        candidates: &[ModelInfo],
        observed_context_window: Option<i64>,
        config: &Config,
    ) -> ModelInfo {
        // First use the normal longest-prefix match. If that misses, allow a narrowly scoped
        // retry for namespaced slugs like `custom/gpt-5.3-codex`.
        let remote = Self::find_model_by_longest_prefix(model, candidates)
            .or_else(|| Self::find_model_by_namespaced_suffix(model, candidates));
        let model_info = if let Some(remote) = remote {
            // Capability aliases do not establish family identity.
            let model_family = if remote.slug == model {
                remote.model_family.clone()
            } else {
                ModelFamily::default()
            };
            ModelInfo {
                slug: model.to_string(),
                model_family,
                used_fallback_model_metadata: false,
                ..remote
            }
        } else {
            // No catalog entry for this slug — build a minimal descriptor from
            // the slug itself. Mark as fallback so callers can detect the gap.
            ModelInfo {
                used_fallback_model_metadata: true,
                ..model_info::model_info_from_abi(&chaos_abi::AbiModelInfo {
                    id: model.to_string(),
                    model_family: ModelFamily::default(),
                    display_name: model.to_string(),
                    description: None,
                    max_input_tokens: None,
                    max_output_tokens: None,
                    supports_thinking: false,
                    supports_images: true,
                    supports_structured_output: false,
                    reasoning_efforts: Vec::new(),
                    native_server_side_tools: Vec::new(),
                })
            }
        };
        let model_info =
            model_info::with_observed_context_window(model_info, observed_context_window);
        model_info::with_config_overrides(model_info, config)
    }

    /// Refresh models if the provided ETag differs from the cached ETag.
    ///
    /// Uses `Online` strategy to fetch latest models when ETags differ.
    pub(crate) async fn refresh_if_new_etag(&self, etag: String) {
        if !self.automatic_catalog_refresh {
            return;
        }
        let current_etag = self.get_etag().await;
        if current_etag.clone().is_some() && current_etag.as_deref() == Some(etag.as_str()) {
            if let Err(err) = self
                .cache_manager
                .renew_cache_ttl(&self.cache_scope())
                .await
            {
                error!("failed to renew cache TTL: {err}");
            }
            return;
        }
        if let Err(err) = self.refresh_available_models(RefreshStrategy::Online).await {
            error!("failed to refresh available models: {err}");
        }
    }

    /// Refresh available models according to the specified strategy.
    ///
    /// No bundled JSON fallback. If the DB is empty, we fetch from the
    /// provider. The adapter is the source of truth, the DB is the cache.
    async fn refresh_available_models(&self, refresh_strategy: RefreshStrategy) -> CoreResult<()> {
        // don't override the custom model catalog if one was provided by the user
        if matches!(self.catalog_mode, CatalogMode::Custom) {
            return Ok(());
        }

        let refresh_strategy = match refresh_strategy {
            RefreshStrategy::OnlineIfUncached if !self.automatic_catalog_refresh => {
                RefreshStrategy::Offline
            }
            strategy => strategy,
        };

        super::discovery::refresh(self.clone(), refresh_strategy).await
    }

    pub(super) async fn fetch_and_update_models(&self) -> CoreResult<bool> {
        let _timer =
            chaos_snitch::start_global_timer("chaos.remote_models.fetch_update.duration_ms", &[]);

        let mut retry = Retry::new(CATALOG_RETRY.into(), NonZeroU8::new(3));
        let result = loop {
            match self.fetch_catalog().await {
                ok @ Ok(_) => break ok,
                Err(err) if !err.is_retryable() => break Err(err),
                Err(err) => match retry.failed(chaos_ipc::backoff::draw()) {
                    Ok(delay) => {
                        warn!(
                            attempt = retry.failures(),
                            ?delay,
                            "model catalog fetch failed, retrying: {err}"
                        );
                        tokio::time::sleep(delay).await;
                    }
                    Err(_) => break Err(err),
                },
            }
        };

        match result {
            Ok(FetchedCatalog::Live { models, etag }) => {
                self.apply_live_catalog(models, etag).await;
                Ok(true)
            }
            Ok(FetchedCatalog::Unsupported) => {
                self.apply_unsupported_catalog().await;
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    async fn catalog_auth(&self) -> CoreResult<Option<ChaosAuth>> {
        let auth = self.auth_manager.auth().await;
        match self
            .auth_manager
            .refresh_failure(self.auth_manager.provider_id())
        {
            Some(failed) => Err(ChaosErr::RefreshTokenFailed(failed)),
            None => Ok(auth),
        }
    }

    async fn fetch_catalog(&self) -> CoreResult<FetchedCatalog> {
        // Anthropic models come from its native API.
        if crate::model_provider_info::is_anthropic_wire(self.provider.base_url.as_deref()) {
            return self.fetch_catalog_via_adapter().await;
        }
        // OpenAI accounts can receive either catalog shape, including behind
        // a custom base URL. ModelsClient distinguishes them on the wire.
        if self.provider.is_openai() {
            return self.fetch_catalog_via_models_client().await;
        }
        // All other OpenAI-compatible providers (xAI, DeepSeek, custom deployments, etc.)
        // speak the standard GET /models wire format. Use the adapter, cache in the DB.
        self.fetch_catalog_via_openai_adapter().await
    }

    async fn fetch_catalog_via_models_client(&self) -> CoreResult<FetchedCatalog> {
        let auth = self.catalog_auth().await?;
        let auth_mode = auth.as_ref().map(ChaosAuth::auth_mode);
        let api_provider = self.provider.to_api_provider(auth_mode)?;
        let api_auth = auth_provider_from_auth(auth.clone(), &self.provider)?;
        let transport = RamaTransport::default_client_with_egress(api_provider.egress.clone());
        let request_telemetry: Arc<dyn RequestTelemetry> = Arc::new(ModelsRequestTelemetry {
            auth_mode: auth_mode.map(|mode| TelemetryAuthMode::from(mode).to_string()),
            auth_header_attached: api_auth.auth_header_attached(),
            auth_header_name: api_auth.auth_header_name(),
        });
        let client = ModelsClient::new(transport, api_provider, api_auth)
            .with_telemetry(Some(request_telemetry));

        let client_version = crate::models_manager::client_version_to_whole();
        let (catalog, etag) = timeout(
            MODELS_REFRESH_TIMEOUT,
            client.list_models(&client_version, HeaderMap::new()),
        )
        .await
        .map_err(|_| ChaosErr::Timeout)?
        .map_err(map_api_error)?;

        Ok(match catalog {
            ModelCatalog::Rich(models) => FetchedCatalog::Live { models, etag },
            ModelCatalog::Standard(models) => FetchedCatalog::from_abi(&models, etag),
        })
    }

    /// Fetch models via the Anthropic adapter.
    async fn fetch_catalog_via_adapter(&self) -> CoreResult<FetchedCatalog> {
        use chaos_abi::ListModelsError;
        use chaos_abi::ModelAdapter;
        use chaos_parrot::anthropic::AnthropicAdapter;

        let auth_mode = self.catalog_auth().await?;
        let auth_mode_ref = auth_mode.as_ref().map(ChaosAuth::auth_mode);
        let api_provider = self.provider.to_api_provider(auth_mode_ref)?;

        let adapter_auth = crate::api_bridge::anthropic_auth(auth_mode.as_ref(), &self.provider)?;

        let sniffer =
            chaos_libration::registry::sniffer_for("anthropic_messages", &api_provider.base_url);
        let adapter = AnthropicAdapter::new(api_provider, adapter_auth, None).with_sniffer(sniffer);

        let abi_models = timeout(MODELS_REFRESH_TIMEOUT, adapter.list_models())
            .await
            .map_err(|_| ChaosErr::Timeout)?;

        match abi_models {
            Ok(models) => {
                info!(count = models.len(), "fetched models via Anthropic adapter");
                Ok(FetchedCatalog::from_abi(&models, None))
            }
            Err(ListModelsError::Unsupported) => Err(ChaosErr::Stream(
                "Anthropic model discovery is unavailable".into(),
                None,
            )),
            Err(ListModelsError::Failed { message }) => {
                error!("Anthropic model listing failed: {message}");
                Err(ChaosErr::Stream(message, None))
            }
        }
    }

    /// Fetch models via the OpenAI-compat adapter for third-party providers.
    ///
    /// Hits `GET {base_url}/models`, parses the standard OpenAI list format
    /// (`{ data: [{ id, ... }] }`), converts each entry to `AbiModelInfo`,
    /// then to `ModelInfo` via `model_info_from_abi`. The result is written
    /// to the in-memory catalog and persisted to the SQLite cache.
    async fn fetch_catalog_via_openai_adapter(&self) -> CoreResult<FetchedCatalog> {
        use chaos_abi::ListModelsError;
        use chaos_abi::ModelAdapter;
        use chaos_parrot::openai::OpenAiAdapter;

        let auth = self.catalog_auth().await?;
        let auth_mode = auth.as_ref().map(ChaosAuth::auth_mode);
        let api_provider = self.provider.to_api_provider(auth_mode)?;

        let auth_provider = auth_provider_from_auth(auth, &self.provider)?;
        let representer = if self.provider.is_openai() {
            chaos_parrot::SessionRepresenter::openai()
        } else {
            chaos_parrot::SessionRepresenter::for_compatible_endpoint(&api_provider.base_url)
        };
        let transport =
            chaos_parrot::RamaTransport::default_client_with_egress(api_provider.egress.clone());
        let adapter: Box<dyn ModelAdapter> = if self.provider_id == "xai"
            || chaos_parrot::xai::is_xai_endpoint(&api_provider.base_url)
        {
            Box::new(chaos_parrot::xai::XaiAdapter::new(
                transport,
                api_provider,
                auth_provider,
                None,
                representer,
            ))
        } else {
            Box::new(OpenAiAdapter::new(
                transport,
                api_provider,
                auth_provider,
                None,
                representer,
            ))
        };

        let abi_models = timeout(MODELS_REFRESH_TIMEOUT, adapter.list_models())
            .await
            .map_err(|_| ChaosErr::Timeout)?;

        match abi_models {
            Ok(models) => {
                info!(
                    count = models.len(),
                    provider = self.provider.name,
                    "fetched models via OpenAI-compat adapter"
                );
                Ok(FetchedCatalog::from_abi(&models, None))
            }
            Err(ListModelsError::Unsupported) => Ok(FetchedCatalog::Unsupported),
            Err(ListModelsError::Failed { message }) => {
                error!(
                    provider = self.provider.name,
                    "OpenAI-compat model listing failed: {message}"
                );
                Err(ChaosErr::Stream(message, None))
            }
        }
    }

    async fn get_etag(&self) -> Option<String> {
        self.etag.read().await.clone()
    }

    async fn apply_live_catalog(&self, models: Vec<ModelInfo>, etag: Option<String>) {
        let client_version = crate::models_manager::client_version_to_whole();
        self.apply_remote_models(models.clone()).await;
        *self.etag.write().await = etag.clone();
        // Never cache configured families.
        self.cache_manager
            .persist_cache(&models, etag, client_version, self.cache_scope())
            .await;
    }

    async fn apply_unsupported_catalog(&self) {
        let empty_models: Vec<ModelInfo> = Vec::new();
        let client_version = crate::models_manager::client_version_to_whole();
        info!("provider does not support model listing, caching empty provider catalog");
        self.apply_remote_models(empty_models.clone()).await;
        *self.etag.write().await = None;
        self.cache_manager
            .persist_cache(&empty_models, None, client_version, self.cache_scope())
            .await;
    }

    /// Replace the active catalog with the models fetched from the provider.
    ///
    /// No bundled fallback is merged — the provider's response is authoritative.
    async fn apply_remote_models(&self, models: Vec<ModelInfo>) {
        *self.remote_models.write().await = models;
    }

    pub(super) async fn apply_cache_entry(&self, cache: ModelsCache) {
        let ModelsCache { models, etag, .. } = cache;
        *self.etag.write().await = etag.clone();
        self.apply_remote_models(models.clone()).await;
        info!(
            models_count = models.len(),
            etag = ?etag,
            "models cache: cache entry applied"
        );
    }

    /// Attempt to satisfy the refresh from the cache when it matches the provider and TTL.
    pub(super) async fn load_fresh_cache(&self) -> Option<ModelsCache> {
        let _timer =
            chaos_snitch::start_global_timer("chaos.remote_models.load_cache.duration_ms", &[]);
        let client_version = crate::models_manager::client_version_to_whole();
        info!(client_version, "models cache: evaluating cache eligibility");
        let cache = match self
            .cache_manager
            .load_fresh(&client_version, &self.cache_scope())
            .await
        {
            Some(cache) => cache,
            None => {
                info!("models cache: no usable cache entry");
                return None;
            }
        };
        Some(cache)
    }

    fn cache_scope(&self) -> ModelsCacheScope {
        ModelsCacheScope {
            provider_name: self.provider.name.clone(),
            wire_api: self.provider.wire_api.to_string(),
            base_url: self
                .provider
                .effective_base_url(self.auth_manager.auth_mode()),
        }
    }

    fn with_provider_model_family(
        mut models: Vec<ModelInfo>,
        provider_id: &str,
        provider: &ModelProviderInfo,
    ) -> Vec<ModelInfo> {
        for model in &mut models {
            model.model_family =
                provider.family_for_model(provider_id, &model.slug, &model.model_family);
        }
        models
    }

    /// Build picker-ready presets from the active catalog snapshot.
    fn build_available_models(&self, mut remote_models: Vec<ModelInfo>) -> Vec<ModelPreset> {
        remote_models.sort_by_key(|a| a.priority);
        let remote_models =
            Self::with_provider_model_family(remote_models, &self.provider_id, &self.provider);

        let presets: Vec<ModelPreset> = remote_models.into_iter().map(Into::into).collect();
        self.filter_available_presets(presets)
    }

    pub(super) fn filter_available_presets(&self, presets: Vec<ModelPreset>) -> Vec<ModelPreset> {
        let chatgpt_mode = matches!(self.auth_manager.auth_mode(), Some(AuthMode::Chatgpt));
        let mut presets = ModelPreset::filter_by_auth(presets, chatgpt_mode);

        ModelPreset::mark_default_by_picker_visibility(&mut presets);

        presets
    }

    async fn get_remote_models(&self) -> Vec<ModelInfo> {
        self.remote_models.read().await.clone()
    }

    fn try_get_remote_models(&self) -> Result<Vec<ModelInfo>, TryLockError> {
        Ok(self.remote_models.try_read()?.clone())
    }

    /// Construct a manager with a specific provider for testing.
    pub(crate) fn with_provider_for_tests(
        chaos_home: PathBuf,
        auth_manager: Arc<AuthManager>,
        provider: ModelProviderInfo,
    ) -> Self {
        Self::new_with_provider(
            chaos_home,
            auth_manager,
            /*model_catalog*/ None,
            CollaborationModesConfig::default(),
            provider,
        )
    }

    /// Get model identifier without consulting remote state or cache.
    pub(crate) fn get_model_offline_for_tests(model: Option<&str>) -> String {
        model
            .map(String::from)
            .unwrap_or_else(|| "gpt-5.4-codex".to_string())
    }

    /// Build `ModelInfo` without consulting remote state or cache.
    pub(crate) fn construct_model_info_offline_for_tests(
        model: &str,
        config: &Config,
    ) -> ModelInfo {
        let candidates: &[ModelInfo] = if let Some(model_catalog) = config.model_catalog.as_ref() {
            &model_catalog.models
        } else {
            &[]
        };
        Self::construct_model_info_from_candidates(
            model, candidates, /*observed_context_window*/ None, config,
        )
    }
}

#[cfg(test)]
mod tests;
