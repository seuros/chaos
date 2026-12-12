//! `ModelClient` session-state management: construction, clamp toggling, and
//! provider client state.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;

use chaos_ipc::protocol::SessionSource;
use rama::http::HeaderMap as ApiHeaderMap;
use rama::http::HeaderValue;
use tracing::warn;

use crate::auth::ChaosAuth;
use crate::client::auth_breaker;
use crate::config::ClampBackend;
use crate::config::ClampSettings;
use crate::error::ChaosErr;
use crate::error::Result;
use crate::model_provider_info::ModelProviderInfo;
use crate::protocol::SubAgentSource;

use super::{CurrentClientSetup, ModelClient, ModelClientSession, ModelClientState};

impl ModelClient {
    /// Creates a new session-scoped `ModelClient`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        auth_manager: Option<Arc<crate::AuthManager>>,
        conversation_id: chaos_ipc::ProcessId,
        provider_id: String,
        provider: ModelProviderInfo,
        session_source: SessionSource,
        approval_policy: chaos_ipc::protocol::ApprovalPolicy,
        model_verbosity: Option<chaos_ipc::config_types::Verbosity>,
        enable_request_compression: bool,
        beta_features_header: Option<String>,
        initial_clamped: bool,
        clamp_settings: ClampSettings,
    ) -> Self {
        let representer = if provider.is_openai() {
            chaos_parrot::SessionRepresenter::openai()
        } else {
            chaos_parrot::SessionRepresenter::for_compatible_endpoint(
                provider.base_url.as_deref().unwrap_or_default(),
            )
        };
        let auth_breaker = auth_breaker::AuthBreaker::new(&provider_id);
        let responses_websocket = (*crate::flags::CHAOS_OPENAI_WEBSOCKET
            && provider.supports_websockets
            && provider.egress.is_none()
            && matches!(
                provider.wire_api,
                crate::WireApi::Auto | crate::WireApi::Responses
            )
            && !crate::model_provider_info::is_anthropic_wire(provider.base_url.as_deref()))
        .then(|| Arc::new(chaos_parrot::openai::ResponsesWebSocket::default()));
        let claude_resume = super::native_resume::NativeResume::new(
            clamp_settings
                .claude_resume_dir
                .as_ref()
                .map(|directory| directory.join(format!("{conversation_id}.json"))),
        );
        let antigravity_resume = super::native_resume::NativeResume::new(
            clamp_settings
                .antigravity
                .conversation_dir()
                .map(|directory| directory.join(format!("{conversation_id}.json"))),
        );
        Self {
            provider_clients: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            state: Arc::new(ModelClientState {
                pending_submissions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                admission_epoch: Arc::new(std::sync::Mutex::new(None)),
                invocation_sink: Arc::new(std::sync::Mutex::new(None)),
                auth_manager,
                conversation_id,
                provider_id,
                provider,
                session_source,
                approval_policy,
                model_verbosity,
                enable_request_compression,
                beta_features_header,
                resolved_wire: std::sync::OnceLock::new(),
                responses_websocket,
                clamped: std::sync::atomic::AtomicBool::new(initial_clamped),
                clamp_worker: tokio::sync::Mutex::new(None),
                clamp_pending: std::sync::atomic::AtomicBool::new(false),
                clamp_settings: std::sync::Mutex::new(clamp_settings),
                clamp_transport: tokio::sync::Mutex::new(None),
                claude_resume,
                antigravity_transport: tokio::sync::Mutex::new(None),
                antigravity_resume,
                antigravity_egress: tokio::sync::Mutex::new(None),
                clamp_wiretap: tokio::sync::Mutex::new(None),
                clamp_mcp_bridge: tokio::sync::Mutex::new(None),
                session: std::sync::Mutex::new(Weak::new()),
                representer,
                auth_breaker,
            }),
        }
    }

    /// Reuse a transport for this account without sharing its auth breaker,
    /// websocket routing, or wire detection with any other provider. Admission
    /// and invocation accounting continue to belong to the owning session.
    pub(crate) fn for_provider(
        &self,
        provider_id: &str,
        provider: &ModelProviderInfo,
    ) -> Result<Self> {
        if self.is_clamped()
            || (self.state.provider_id == provider_id && &self.state.provider == provider)
        {
            return Ok(self.clone());
        }
        let mut clients = self
            .provider_clients
            .lock()
            .map_err(|_| ChaosErr::Fatal("provider client registry is unavailable".into()))?;
        if let Some(state) = clients.get(provider_id)
            && &state.provider == provider
        {
            return Ok(Self {
                state: state.clone(),
                provider_clients: self.provider_clients.clone(),
            });
        }
        let settings = self
            .state
            .clamp_settings
            .lock()
            .map_err(|_| ChaosErr::Fatal("clamp settings are unavailable".into()))?
            .clone();
        let mut client = Self::new(
            self.state
                .auth_manager
                .as_ref()
                .map(|auth| auth.for_provider(provider_id)),
            self.state.conversation_id,
            provider_id.to_string(),
            provider.clone(),
            self.state.session_source.clone(),
            self.state.approval_policy,
            self.state.model_verbosity,
            self.state.enable_request_compression,
            self.state.beta_features_header.clone(),
            false,
            settings,
        );
        let state = Arc::get_mut(&mut client.state)
            .ok_or_else(|| ChaosErr::Fatal("new provider client is already shared".into()))?;
        state.pending_submissions = self.state.pending_submissions.clone();
        state.admission_epoch = self.state.admission_epoch.clone();
        state.invocation_sink = self.state.invocation_sink.clone();
        *state
            .session
            .lock()
            .map_err(|_| ChaosErr::Fatal("session binding is unavailable".into()))? = self
            .state
            .session
            .lock()
            .map_err(|_| ChaosErr::Fatal("session binding is unavailable".into()))?
            .clone();
        clients.insert(provider_id.to_string(), client.state.clone());
        client.provider_clients = self.provider_clients.clone();
        Ok(client)
    }

    /// Force the auth breaker closed after credentials change (e.g. a login),
    /// so the next turn probes the fresh auth state rather than waiting out the
    /// open-circuit backoff window.
    pub(crate) fn reset_auth_breaker(&self) {
        self.state.auth_breaker.reset();
        if let Ok(clients) = self.provider_clients.lock() {
            for client in clients.values() {
                client.auth_breaker.reset();
            }
        }
    }

    pub(crate) fn bind_session(&self, session: &Arc<crate::chaos::Session>) {
        *self
            .state
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(session);
        self.prewarm_responses_socket();
    }

    fn prewarm_responses_socket(&self) {
        if self.has_invocation_sink().unwrap_or(true) {
            return;
        }
        let Some(websocket) = &self.state.responses_websocket else {
            return;
        };
        if self.state.clamped.load(Ordering::Relaxed)
            || crate::flags::CHAOS_RS_SSE_FIXTURE.is_some()
        {
            return;
        }
        // Resolve only cached credentials. Speculation must never rotate a
        // managed token or gate first-frame/session startup on network I/O.
        let auth = self
            .state
            .auth_manager
            .as_ref()
            .and_then(|manager| manager.auth_for_provider(&self.state.provider_id));
        let Ok(provider) = self
            .state
            .provider
            .to_api_provider(auth.as_ref().map(ChaosAuth::auth_mode))
        else {
            return;
        };
        let Ok(api_auth) = crate::api_bridge::auth_provider_from_auth(auth, &self.state.provider)
        else {
            return;
        };
        let mut headers = crate::default_client::default_headers();
        headers.extend(super::streaming::build_responses_headers(
            self.state.beta_features_header.as_deref(),
            None,
            None,
        ));
        let options = chaos_parrot::ResponsesOptions {
            conversation_id: Some(self.state.conversation_id.to_string()),
            session_source: Some(self.state.session_source.clone()),
            extra_headers: headers,
            ..Default::default()
        };
        if self.state.provider_id == "xai" || chaos_parrot::xai::is_xai_endpoint(&provider.base_url)
        {
            chaos_parrot::xai::XaiAdapter::new(
                chaos_parrot::RamaTransport::default_client(),
                provider,
                api_auth,
                None,
                self.state.representer.clone(),
            )
            .with_options(options)
            .with_websocket(websocket.clone())
            .prewarm();
        } else {
            chaos_parrot::openai::OpenAiAdapter::new(
                chaos_parrot::RamaTransport::default_client(),
                provider,
                api_auth,
                None,
                self.state.representer.clone(),
            )
            .with_options(options)
            .with_websocket(websocket.clone())
            .prewarm();
        }
    }

    pub(super) async fn ensure_clamp_mcp_bridge(
        &self,
    ) -> std::result::Result<(PathBuf, String), String> {
        if let Some(existing) = self
            .state
            .clamp_mcp_bridge
            .lock()
            .await
            .as_ref()
            .map(|bridge| {
                (
                    bridge.socket_path().to_path_buf(),
                    bridge.token().to_string(),
                )
            })
        {
            return Ok(existing);
        }

        let session = self
            .state
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let bridge = crate::clamp_bridge::ClampSessionBridge::spawn(session)
            .await
            .map_err(|err| format!("failed to start clamp MCP bridge: {err}"))?;
        let output = (
            bridge.socket_path().to_path_buf(),
            bridge.token().to_string(),
        );
        let mut guard = self.state.clamp_mcp_bridge.lock().await;
        if guard.is_none() {
            *guard = Some(bridge);
        }
        Ok(output)
    }

    /// Creates a fresh turn-scoped streaming session.
    pub fn new_session(&self) -> ModelClientSession {
        ModelClientSession {
            client: self.clone(),
            turn_state: Arc::new(std::sync::OnceLock::new()),
            continuation: chaos_abi::ContinuationSlot::default(),
            sample_token_limit: None,
        }
    }

    /// Stateless HTTP sampling on this client's provider/auth/accounting path.
    /// Clamped CLI transports are refused at dispatch, not silently replaced.
    pub(crate) fn new_text_sampling_session(
        &self,
        max_tokens: std::num::NonZeroU32,
    ) -> ModelClientSession {
        let mut session = self.new_session();
        session.sample_token_limit = Some(max_tokens);
        session
    }

    pub fn clamp_backend(&self) -> ClampBackend {
        self.state
            .clamp_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .backend
    }

    /// Toggle clamped mode, releasing the old transport when changing backends.
    pub async fn set_clamped(&self, clamped: bool, backend: Option<ClampBackend>) {
        let previous_backend = self.clamp_backend();
        let backend = backend.unwrap_or(previous_backend);
        let was_clamped = self.state.clamped.swap(clamped, Ordering::Relaxed);
        if was_clamped && (!clamped || backend != previous_backend) {
            let transport = {
                let mut guard = self.state.clamp_transport.lock().await;
                guard.take()
            };
            self.state.antigravity_transport.lock().await.take();
            if let Some(egress) = self.state.antigravity_egress.lock().await.take() {
                egress.shutdown();
            }
            self.state.clear_antigravity_conversation();
            if let Err(error) = self.state.claude_resume.clear() {
                warn!("failed to clear Claude resume checkpoint: {error}");
            }
            let bridge = {
                let mut guard = self.state.clamp_mcp_bridge.lock().await;
                guard.take()
            };
            if let Some(wiretap) = self.state.clamp_wiretap.lock().await.take() {
                wiretap.shutdown();
            }
            if let Some(transport) = transport
                && let Err(err) = transport.shutdown().await
            {
                warn!("failed to shut down clamped transport: {err}");
            }
            if let Some(bridge) = bridge
                && let Err(err) = bridge.shutdown().await
            {
                warn!("failed to shut down clamp MCP bridge: {err}");
            }
        }
        self.state
            .clamp_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .backend = backend;
    }

    /// The resolved subscription URL and credentials are checked again at send time.
    pub(crate) fn supports_local_audio_route(&self) -> bool {
        if self.is_clamped() {
            return self.clamp_backend() == ClampBackend::Antigravity;
        }
        let provider = &self.state.provider;
        self.state.provider_id == "openai"
            && provider.is_openai()
            && provider.egress.is_none()
            && matches!(
                provider.wire_api,
                crate::WireApi::Auto | crate::WireApi::Responses
            )
            && provider.base_url.as_deref().is_none_or(|url| {
                url.trim_end_matches('/') == chaos_services::openai::CHATGPT_BACKEND_BASE
            })
    }

    /// Whether the client is in clamped mode.
    pub fn is_clamped(&self) -> bool {
        self.state.clamped.load(Ordering::Relaxed)
    }

    /// Drop the current clamped Claude Code subprocess so the next clamped turn starts fresh.
    ///
    /// This is needed after session-history rewrites (for example process rollback): Chaos updates
    /// its own in-memory history, but the persistent Claude Code subprocess also has an internal
    /// transcript. Resetting the subprocess makes the next turn send a full prompt reconstructed
    /// from Chaos history instead of appending to stale clamp-side history.
    pub async fn reset_clamped_transport(&self) {
        if let Some(websocket) = &self.state.responses_websocket {
            websocket.reset().await;
        }
        let transport = {
            let mut guard = self.state.clamp_transport.lock().await;
            guard.take()
        };
        self.state.antigravity_transport.lock().await.take();
        if let Some(egress) = self.state.antigravity_egress.lock().await.take() {
            egress.shutdown();
        }
        self.state.clear_antigravity_conversation();
        if let Err(error) = self.state.claude_resume.clear() {
            warn!("failed to clear Claude resume checkpoint: {error}");
        }
        if let Some(wiretap) = self.state.clamp_wiretap.lock().await.take() {
            wiretap.shutdown();
        }
        if let Some(transport) = transport
            && let Err(err) = transport.shutdown().await
        {
            warn!("failed to shut down clamped transport during reset: {err}");
        }
    }

    /// Get info about the clamped Claude Code subprocess (if running).
    pub async fn clamp_info(&self) -> Option<chaos_clamp::ClampInfo> {
        let guard = self.state.clamp_transport.lock().await;
        guard.as_ref().and_then(chaos_clamp::ClampTransport::info)
    }

    /// Switch the model on the clamped Claude Code subprocess.
    pub async fn set_clamp_model(&self, model: &str) -> std::result::Result<(), String> {
        // Antigravity starts one process per turn and reads the model from that turn.
        if self.clamp_backend() == ClampBackend::Antigravity {
            return Ok(());
        }
        let mut guard = self.state.clamp_transport.lock().await;
        if let Some(transport) = guard.as_mut() {
            transport
                .set_model(model)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            // The first turn will initialize the transport with the selected model.
            Ok(())
        }
    }

    /// Return a direct staging handle for the currently armed Antigravity
    /// tool-image slot on this session's active egress proxy, if any.
    pub(crate) async fn active_antigravity_tool_image_staging_handle(
        &self,
    ) -> std::result::Result<Option<chaos_clamp::AntigravityToolImageStagingHandle>, String> {
        if !self.is_clamped() || self.clamp_backend() != ClampBackend::Antigravity {
            return Ok(None);
        }
        let guard = self.state.antigravity_egress.lock().await;
        let Some(egress) = guard.as_ref() else {
            return Ok(None);
        };
        egress
            .active_antigravity_tool_image_staging_handle()
            .map_err(|error| error.to_string())
    }

    #[cfg(test)]
    pub(crate) async fn replace_antigravity_egress_for_test(
        &self,
        proxy: Option<chaos_clamp::EgressProxy>,
    ) -> Option<chaos_clamp::EgressProxy> {
        let mut guard = self.state.antigravity_egress.lock().await;
        std::mem::replace(&mut *guard, proxy)
    }

    /// Get the initialization response from the clamped subprocess.
    pub async fn clamp_init_response(&self) -> Option<serde_json::Value> {
        let guard = self.state.clamp_transport.lock().await;
        guard.as_ref().and_then(|t| t.init_response().cloned())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn build_subagent_headers(&self) -> ApiHeaderMap {
        let mut extra_headers = crate::default_client::default_headers();
        if let SessionSource::SubAgent(sub) = &self.state.session_source {
            let subagent = match sub {
                SubAgentSource::Review => "review".to_string(),
                SubAgentSource::Compact => "compact".to_string(),
                SubAgentSource::MemoryConsolidation => "memory_consolidation".to_string(),
                SubAgentSource::ProcessSpawn { .. } => "collab_spawn".to_string(),
                SubAgentSource::Other(label) => label.clone(),
            };
            if let Ok(val) = HeaderValue::from_str(&subagent) {
                extra_headers.insert("x-openai-subagent", val);
            }
        }
        extra_headers
    }

    pub(super) async fn current_client_setup(&self) -> Result<CurrentClientSetup> {
        let auth = if self.state.provider.is_self_authenticated() {
            None
        } else {
            match self.state.auth_manager.as_ref() {
                Some(manager)
                    if self.state.provider_id == crate::auth::DEFAULT_AUTH_PROVIDER_ID =>
                {
                    manager.auth().await
                }
                Some(manager) => {
                    manager
                        .fresh_auth_for_provider(&self.state.provider_id)
                        .await
                }
                None => None,
            }
        };
        let mut api_provider = self
            .state
            .provider
            .to_api_provider(auth.as_ref().map(ChaosAuth::auth_mode))?;
        if self.has_invocation_sink()? {
            // A durable invocation authorizes one dispatch, not an opaque set of
            // transport retries. Outer sampling retries obtain their own record.
            api_provider.retry.max_attempts = 1;
            api_provider.retry.retry_429 = false;
            api_provider.retry.retry_5xx = false;
            api_provider.retry.retry_transport = false;
        }
        let api_auth =
            crate::api_bridge::auth_provider_from_auth(auth.clone(), &self.state.provider)?;
        Ok(CurrentClientSetup {
            auth,
            api_provider,
            api_auth,
        })
    }

    /// Gate a turn on the per-provider auth circuit breaker before any request
    /// is built. When the breaker is open within its backoff window this
    /// rejects immediately without resolving auth; otherwise it probes the live
    /// credential state via [`current_client_setup`] (the authoritative check,
    /// covering cached logins, env keys, and bearer tokens). A
    /// missing-credentials result surfaces `ProviderAuthMissing`, which the
    /// client turns into a login prompt; transient failures (e.g. a token
    /// refresh hiccup) are not a signal about login state and leave the
    /// breaker untouched.
    pub(super) async fn auth_preflight(&self) -> Result<()> {
        self.state
            .auth_breaker
            .probe(
                || async { self.current_client_setup().await.map(drop) },
                || crate::api_bridge::provider_auth_missing(&self.state.provider),
            )
            .await
    }
}

impl ModelClientState {
    /// Drops the persisted provider conversation, so the next clamped turn
    /// starts a fresh Antigravity conversation instead of resuming a stale one.
    pub(super) fn clear_antigravity_conversation(&self) {
        if let Err(error) = self.antigravity_resume.clear() {
            warn!("failed to clear Antigravity checkpoint: {error}");
        }
    }
}
