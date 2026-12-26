use super::*;
use crate::ChaosAuth;
use crate::auth::AuthCredentialsStoreMode;
use crate::auth::login_with_provider_api_key;
use crate::config::ConfigBuilder;
use crate::model_provider_info::ProviderAuthCapabilities;
use crate::model_provider_info::ProviderAuthMethod;
use crate::model_provider_info::WireApi;
use chaos_ipc::openai_models::ModelsResponse;
use chaos_test_support::responses::mount_models_once;
use jiff::Timestamp;
use jiff::ToSpan;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::tempdir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

/// Build a manager whose model cache lives in its own backend under
/// `chaos_home`, so parallel tests never read each other's rows.
async fn manager_over_own_cache(
    chaos_home: PathBuf,
    auth_manager: Arc<AuthManager>,
    provider: ModelProviderInfo,
) -> ModelsManager {
    let config = chaos_vfs::MountConfig::sqlite_home(&chaos_home);
    if chaos_vfs::mounted(&config).is_none() {
        let backend = chaos_vfs::ChaosVfs::from_config(config.clone())
            .await
            .expect("open test cache backend");
        chaos_vfs::mount(config, backend);
    }
    ModelsManager::with_provider_for_tests(chaos_home, auth_manager, provider)
}

fn remote_model(slug: &str, display: &str, priority: i32) -> ModelInfo {
    remote_model_with_visibility(slug, display, priority, "list")
}

fn remote_model_with_visibility(
    slug: &str,
    display: &str,
    priority: i32,
    visibility: &str,
) -> ModelInfo {
    serde_json::from_value(json!({
        "slug": slug,
        "display_name": display,
        "description": format!("{display} desc"),
        "default_reasoning_level": "medium",
        "supported_reasoning_levels": [
            {"effort": "low", "description": "low"},
            {"effort": "medium", "description": "medium"}
        ],
        "shell_type": "shell_command",
        "input_modalities": ["text", "image"],
        "visibility": visibility,
        "minimal_client_version": [0, 1, 0],
        "supported_in_api": true,
        "priority": priority,
        "upgrade": null,
        "base_instructions": "base instructions",
        "supports_reasoning_summaries": false,
        "support_verbosity": false,
        "default_verbosity": null,
        "apply_patch_tool_type": null,
        "truncation_policy": {"mode": "bytes", "limit": 10_000},
        "supports_parallel_tool_calls": false,
        "supports_image_detail_original": false,
        "context_window": 272_000,
        "experimental_supported_tools": [],
    }))
    .expect("valid model")
}

fn assert_models_contain(actual: &[ModelInfo], expected: &[ModelInfo]) {
    for model in expected {
        assert!(
            actual.iter().any(|candidate| candidate.slug == model.slug),
            "expected model {} in cached list",
            model.slug
        );
    }
}

fn provider_for(base_url: String) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "OpenAI".into(),
        model_family: Default::default(),
        model_family_overrides: HashMap::new(),
        base_url: Some(base_url),
        env_key: None,
        env_key_instructions: None,
        experimental_bearer_token: None,
        wire_api: WireApi::Responses,
        query_params: None,
        http_headers: None,
        env_http_headers: None,
        request_max_retries: Some(0),
        stream_max_retries: Some(0),
        stream_idle_timeout_ms: Some(5_000),
        auth: ProviderAuthCapabilities::default(),
        supports_websockets: false,
        native_server_side_tools: vec![],
        egress: None,
    }
}

fn account_provider(name: &str, base_url: &str) -> ModelProviderInfo {
    ModelProviderInfo {
        name: name.to_string(),
        model_family: ModelFamily::new("shared-family"),
        base_url: Some(base_url.to_string()),
        auth: ProviderAuthCapabilities {
            methods: vec![
                ProviderAuthMethod::ChatgptAccount,
                ProviderAuthMethod::ApiKey,
            ],
        },
        ..provider_for(base_url.to_string())
    }
}

fn anthropic_provider_for(gateway: &MockServer) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "Anthropic".into(),
        egress: Some(
            chaos_client::Egress::parse(&format!("{}/egress/chaos", gateway.uri()))
                .expect("test gateway"),
        ),
        experimental_bearer_token: Some("test-bearer-token".into()),
        ..provider_for(crate::model_provider_info::ANTHROPIC_DEFAULT_BASE_URL.into())
    }
}

#[tokio::test]
async fn openai_api_key_discovers_and_caches_standard_model_list() {
    let home = tempdir().unwrap();
    let server = MockServer::start().await;
    let manager = manager_over_own_cache(
        home.path().to_path_buf(),
        AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("test-key")),
        account_provider("OpenAI", &format!("{}/v1", server.uri())),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer test-key",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"api-catalog\"")
                .set_body_json(json!({
                    "object": "list",
                    "data": [
                        {"id": "gpt-live-1.2", "object": "model", "created": 1797375733,
                         "owned_by": "system", "shutdown_date": null},
                        {"id": "gpt-6.3-astra", "object": "model"},
                        {"id": "text-embedding-3-small", "object": "model"}
                    ]
                })),
        )
        .expect(1)
        .mount(&server)
        .await;

    manager
        .refresh_models(RefreshStrategy::Online)
        .await
        .unwrap();
    let presets = manager.list_models(RefreshStrategy::Offline).await;
    assert_eq!(
        presets.iter().map(|p| p.model.as_str()).collect::<Vec<_>>(),
        ["gpt-live-1.2", "gpt-6.3-astra"]
    );
    let cached = manager
        .load_fresh_cache()
        .await
        .expect("cached API catalog");
    assert_eq!(cached.etag.as_deref(), Some("\"api-catalog\""));
    assert_eq!(cached.models[1].display_name, "gpt-6.3-astra");
    assert_eq!(cached.models[1].context_window, None);
    server.verify().await;
}

#[tokio::test]
async fn compatible_catalog_routes_official_xai_alias_through_xai_adapter() {
    let home = tempdir().unwrap();
    let gateway = MockServer::start().await;
    let provider = ModelProviderInfo {
        name: "My Grok alias".into(),
        egress: Some(
            chaos_client::Egress::parse(&format!("{}/egress/chaos", gateway.uri())).unwrap(),
        ),
        experimental_bearer_token: Some("test-bearer-token".into()),
        ..provider_for("https://cli-chat-proxy.grok.com/v1".into())
    };
    let manager = manager_over_own_cache(
        home.path().to_path_buf(),
        AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("test-key")),
        provider,
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/egress/chaos/v1/models"))
        .and(wiremock::matchers::header(
            "x-lsd-upstream",
            "https://cli-chat-proxy.grok.com",
        ))
        .and(wiremock::matchers::header(
            "x-xai-token-auth",
            "xai-grok-cli",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "grok-4.7"}]
        })))
        .expect(1)
        .mount(&gateway)
        .await;
    let catalog = manager.fetch_catalog().await.unwrap();
    let FetchedCatalog::Live { models, .. } = catalog else {
        panic!("expected live Grok catalog");
    };
    assert_eq!(models[0].slug, "grok-4.7");
    assert!(
        models[0]
            .input_modalities
            .contains(&chaos_ipc::openai_models::InputModality::Image)
    );
    gateway.verify().await;
}

#[tokio::test]
#[serial_test::serial(xai_refresh_token_url_override)]
async fn rejected_account_fails_catalog_without_retrying() {
    let home = tempdir().unwrap();
    let server = MockServer::start().await;
    crate::auth::login_with_xai_oauth_tokens(
        home.path(),
        None,
        "e30.eyJleHAiOjB9.sig",
        "dead-refresh",
        AuthCredentialsStoreMode::File,
    )
    .unwrap();
    Mock::given(method("POST"))
        .and(path("/oauth2/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid_grant",
            "error_description": "Invalid or unknown refresh token"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .expect(0)
        .mount(&server)
        .await;
    let _guard = crate::test_support::EnvVarGuard::set(
        crate::auth::XAI_REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR,
        format!("{}/oauth2/token", server.uri()),
    );
    let auth = AuthManager::shared(
        home.path().to_path_buf(),
        false,
        AuthCredentialsStoreMode::File,
    )
    .for_provider("xai");
    let provider = ModelProviderInfo {
        name: "xAI".into(),
        ..provider_for(server.uri())
    };
    let manager = manager_over_own_cache(home.path().to_path_buf(), auth, provider).await;

    for _ in 0..2 {
        let error = manager.fetch_and_update_models().await.unwrap_err();
        assert!(matches!(error, ChaosErr::RefreshTokenFailed(_)), "{error}");
    }
    server.verify().await;
}

#[tokio::test]
async fn refresh_models_forces_network_and_propagates_failure() {
    for automatic in [true, false] {
        let home = tempdir().unwrap();
        let server = MockServer::start().await;
        let provider = provider_for(server.uri());
        let manager = manager_over_own_cache(
            home.path().to_path_buf(),
            AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("test-key")),
            provider.clone(),
        )
        .await;
        let manager = manager.with_automatic_catalog_refresh(automatic);
        let providers = HashMap::from([(manager.provider_id().to_string(), provider)]);
        for slug in ["old-model", "new-model"] {
            let mock = mount_models_once(
                &server,
                ModelsResponse {
                    models: vec![remote_model(slug, slug, 0)],
                },
            )
            .await;
            let output = crate::builtin_mcp_resources::refresh_models_json(
                &manager,
                &providers,
                manager.provider_id(),
            )
            .await
            .expect("force refresh");
            let output: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert_eq!(output["provider"], manager.provider_id());
            assert_eq!(output["models"][0]["id"], slug);
            assert_eq!(manager.try_list_models().unwrap()[0].model, slug);
            assert_eq!(mock.requests().len(), 1, "must bypass fresh cache");
            server.reset().await;
        }
        let cached = manager.cache_manager.load_all().await.unwrap();
        assert!(
            cached
                .iter()
                .any(|entry| entry.models.iter().any(|model| model.slug == "new-model"))
        );

        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let error = crate::builtin_mcp_resources::refresh_models_json(
            &manager,
            &providers,
            manager.provider_id(),
        )
        .await
        .unwrap_err();
        assert!(error.contains("failed to refresh models"));
        assert_eq!(manager.try_list_models().unwrap()[0].model, "new-model");

        server.reset().await;
        let requested = Arc::new(tokio::sync::Notify::new());
        let notify_requested = requested.clone();
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(move |_: &wiremock::Request| {
                notify_requested.notify_one();
                ResponseTemplate::new(200)
                    .set_body_json(ModelsResponse {
                        models: vec![remote_model("cancelled", "Cancelled", 0)],
                    })
                    .set_delay(Duration::from_millis(250))
            })
            .expect(1)
            .mount(&server)
            .await;
        let mut refresh = Box::pin(manager.refresh_models(RefreshStrategy::Online));
        tokio::select! {
            biased;
            result = tokio::time::timeout(Duration::from_secs(5), requested.notified()) => {
                result.expect("catalog fetch started");
            }
            result = &mut refresh => {
                panic!("delayed fetch completed before cancellation: {result:?}")
            }
        }
        drop(refresh);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(manager.try_list_models().unwrap()[0].model, "new-model");
        assert!(
            manager
                .cache_manager
                .load_all()
                .await
                .unwrap()
                .iter()
                .flat_map(|entry| &entry.models)
                .all(|model| model.slug != "cancelled")
        );
        server.verify().await;

        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ModelsResponse {
                models: vec![remote_model("concurrent", "Concurrent", 0)],
            }))
            .expect(2)
            .mount(&server)
            .await;
        let (first, second) = tokio::join!(
            manager.refresh_models(RefreshStrategy::Online),
            manager.refresh_models(RefreshStrategy::Online),
        );
        first.expect("first concurrent refresh");
        second.expect("second concurrent refresh");
        server.verify().await;
        assert_eq!(manager.try_list_models().unwrap()[0].model, "concurrent");
    }
}

#[tokio::test]
async fn refresh_models_rebinds_credentials_without_switching_provider() {
    for automatic in [true, false] {
        let home = tempdir().unwrap();
        let server = MockServer::start().await;
        login_with_provider_api_key(
            home.path(),
            "chosen",
            "chosen-secret",
            AuthCredentialsStoreMode::File,
        )
        .unwrap();
        let auth = AuthManager::shared(
            home.path().to_path_buf(),
            false,
            AuthCredentialsStoreMode::File,
        );
        let manager = manager_over_own_cache(
            home.path().to_path_buf(),
            auth,
            provider_for("http://127.0.0.1:1".to_string()),
        )
        .await;
        let manager = manager.with_automatic_catalog_refresh(automatic);
        let original_id = manager.provider_id().to_string();
        let mut chosen = provider_for(server.uri());
        chosen.auth.methods = vec![
            ProviderAuthMethod::ChatgptAccount,
            ProviderAuthMethod::ApiKey,
        ];
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer chosen-secret",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(ModelsResponse {
                models: vec![remote_model("chosen-model", "Chosen", 0)],
            }))
            .expect(1)
            .mount(&server)
            .await;
        let providers = HashMap::from([("chosen".to_string(), chosen)]);
        let output =
            crate::builtin_mcp_resources::refresh_models_json(&manager, &providers, "chosen")
                .await
                .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["provider"], "chosen");
        assert_eq!(output["models"][0]["id"], "chosen-model");
        assert_eq!(manager.provider_id(), original_id);
        assert!(manager.try_list_models().unwrap().is_empty());
        let groups = manager
            .list_models_by_provider(&providers, &original_id)
            .await;
        assert_eq!(groups[0].models[0].model, "chosen-model");
        assert!(!groups[0].active);
    }
}

#[tokio::test]
async fn refresh_models_rejects_unknown_providers_and_custom_catalogs() {
    let home = tempdir().unwrap();
    let manager = ModelsManager::new(
        home.path().to_path_buf(),
        AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("test-key")),
        Some(ModelsResponse { models: vec![] }),
        CollaborationModesConfig::default(),
    );
    let providers = HashMap::from([(
        manager.provider_id().to_string(),
        manager.provider().clone(),
    )]);
    let error = crate::builtin_mcp_resources::refresh_models_json(&manager, &providers, "unknown")
        .await
        .unwrap_err();
    assert!(error.contains("unknown model provider"));
    let error = crate::builtin_mcp_resources::refresh_models_json(
        &manager,
        &providers,
        manager.provider_id(),
    )
    .await
    .unwrap_err();
    assert!(error.contains("custom model catalog"));
}

#[tokio::test]
async fn get_model_info_tracks_fallback_usage() {
    let chaos_home = tempdir().expect("temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap");
    let config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .build()
        .await
        .expect("load default test config");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let test_catalog = ModelsResponse {
        models: vec![remote_model("test-model", "Test Model", 1)],
    };
    let manager = ModelsManager::new(
        chaos_home.path().to_path_buf(),
        auth_manager,
        Some(test_catalog),
        CollaborationModesConfig::default(),
    );
    let known_slug = "test-model".to_string();

    let known = manager.get_model_info(known_slug.as_str(), &config).await;
    assert!(!known.used_fallback_model_metadata);
    assert_eq!(known.slug, known_slug);

    let unknown = manager
        .get_model_info("model-that-does-not-exist", &config)
        .await;
    assert!(unknown.used_fallback_model_metadata);
    assert_eq!(unknown.slug, "model-that-does-not-exist");
    assert_eq!(unknown.context_window, None);

    // A window a transport reported for the unknown slug under this provider
    // binding fills the gap on the next lookup, with the catalog's 80%
    // auto-compaction default, while the metadata is still marked as fallback.
    let observation = ContextWindowObservation::new(
        manager.context_window_binding(&config, "model-that-does-not-exist"),
        1_000_000,
    )
    .expect("valid observation");
    manager.record_observed_context_window(&observation).await;
    let observed = manager
        .get_model_info("model-that-does-not-exist", &config)
        .await;
    assert!(observed.used_fallback_model_metadata);
    assert_eq!(observed.context_window, Some(1_000_000));
    assert_eq!(observed.auto_compact_token_limit, Some(800_000));

    // An observation recorded under another provider binding is never applied
    // to this one, even for the same slug.
    let mut foreign_binding = manager.context_window_binding(&config, "second-unknown-model");
    foreign_binding.provider = "another-provider".to_string();
    let foreign_observation =
        ContextWindowObservation::new(foreign_binding, 1_000_000).expect("valid observation");
    manager
        .record_observed_context_window(&foreign_observation)
        .await;
    let foreign = manager
        .get_model_info("second-unknown-model", &config)
        .await;
    assert!(foreign.used_fallback_model_metadata);
    assert_eq!(foreign.context_window, None);
}

#[tokio::test]
async fn observed_context_windows_do_not_cross_endpoint_rebinds() {
    let chaos_home = tempdir().expect("temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap");
    let mut config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .build()
        .await
        .expect("config");
    let manager = ModelsManager::new(
        chaos_home.path().to_path_buf(),
        AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key")),
        None,
        CollaborationModesConfig::default(),
    );
    config.model_provider_id = manager.provider_id().to_string();
    config.model_provider = manager.provider().clone();
    let observation = ContextWindowObservation::new(
        manager.context_window_binding(&config, "unknown-model"),
        1_000_000,
    )
    .expect("observation");
    manager.record_observed_context_window(&observation).await;

    let mut other = manager.provider().clone();
    other.base_url = Some("https://other.example/v1".to_string());
    let rebound = manager
        .rebound_to(manager.provider_id(), other)
        .expect("rebind");
    assert_eq!(rebound.observed_context_window("unknown-model").await, None);

    let original = rebound
        .rebound_to(manager.provider_id(), manager.provider().clone())
        .expect("rebind back");
    assert_eq!(
        original.observed_context_window("unknown-model").await,
        Some(1_000_000)
    );
}

#[tokio::test]
async fn get_model_info_uses_custom_catalog() {
    let chaos_home = tempdir().expect("temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap");
    let config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .build()
        .await
        .expect("load default test config");
    let mut overlay = remote_model("serpent-overlay", "Overlay", 0);
    overlay.supports_image_detail_original = true;

    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let manager = ModelsManager::new(
        chaos_home.path().to_path_buf(),
        auth_manager,
        Some(ModelsResponse {
            models: vec![overlay],
        }),
        CollaborationModesConfig::default(),
    );

    let model_info = manager
        .get_model_info("serpent-overlay-experiment", &config)
        .await;

    assert_eq!(model_info.slug, "serpent-overlay-experiment");
    assert_eq!(model_info.display_name, "Overlay");
    assert_eq!(model_info.context_window, Some(272_000));
    assert!(model_info.supports_image_detail_original);
    assert!(!model_info.supports_parallel_tool_calls);
    assert!(!model_info.used_fallback_model_metadata);
}

#[tokio::test]
async fn get_model_info_matches_namespaced_suffix() {
    let chaos_home = tempdir().expect("temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap");
    let config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .build()
        .await
        .expect("load default test config");
    let mut remote = remote_model("sherlock-image", "Image", 0);
    remote.supports_image_detail_original = true;
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let manager = ModelsManager::new(
        chaos_home.path().to_path_buf(),
        auth_manager,
        Some(ModelsResponse {
            models: vec![remote],
        }),
        CollaborationModesConfig::default(),
    );
    let namespaced_model = "custom/sherlock-image".to_string();

    let model_info = manager.get_model_info(&namespaced_model, &config).await;

    assert_eq!(model_info.slug, namespaced_model);
    assert!(model_info.supports_image_detail_original);
    assert!(!model_info.used_fallback_model_metadata);
}

#[tokio::test]
async fn get_model_info_rejects_multi_segment_namespace_suffix_matching() {
    let chaos_home = tempdir().expect("temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap");
    let config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .build()
        .await
        .expect("load default test config");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let test_catalog = ModelsResponse {
        models: vec![remote_model("test-model", "Test Model", 1)],
    };
    let manager = ModelsManager::new(
        chaos_home.path().to_path_buf(),
        auth_manager,
        Some(test_catalog),
        CollaborationModesConfig::default(),
    );
    let known_slug = "test-model".to_string();
    let namespaced_model = format!("ns1/ns2/{known_slug}");

    let model_info = manager.get_model_info(&namespaced_model, &config).await;

    assert_eq!(model_info.slug, namespaced_model);
    assert!(model_info.used_fallback_model_metadata);
}

#[tokio::test]
async fn refresh_available_models_sorts_by_priority() {
    let server = MockServer::start().await;
    let remote_models = vec![
        remote_model("priority-low", "Low", 1),
        remote_model("priority-high", "High", 0),
    ];
    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: remote_models.clone(),
        },
    )
    .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(ChaosAuth::create_dummy_chatgpt_auth_for_testing());
    let provider = provider_for(server.uri());
    let manager =
        manager_over_own_cache(chaos_home.path().to_path_buf(), auth_manager, provider).await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("refresh succeeds");
    let cached_remote = manager.get_remote_models().await;
    assert_models_contain(&cached_remote, &remote_models);

    let available = manager.list_models(RefreshStrategy::OnlineIfUncached).await;
    let high_idx = available
        .iter()
        .position(|model| model.model == "priority-high")
        .expect("priority-high should be listed");
    let low_idx = available
        .iter()
        .position(|model| model.model == "priority-low")
        .expect("priority-low should be listed");
    assert!(
        high_idx < low_idx,
        "higher priority should be listed before lower priority"
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "expected a single /models request"
    );
}

#[tokio::test]
async fn refresh_available_models_uses_cache_when_fresh() {
    let server = MockServer::start().await;
    let remote_models = vec![remote_model("cached", "Cached", 5)];
    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: remote_models.clone(),
        },
    )
    .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(ChaosAuth::create_dummy_chatgpt_auth_for_testing());
    let provider = provider_for(server.uri());
    let manager =
        manager_over_own_cache(chaos_home.path().to_path_buf(), auth_manager, provider).await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("first refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &remote_models);

    // Second call should read from cache and avoid the network.
    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("cached refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &remote_models);
    assert_eq!(
        models_mock.requests().len(),
        1,
        "cache hit should avoid a second /models request"
    );
}

#[tokio::test]
async fn refresh_available_models_refetches_when_cache_stale() {
    let server = MockServer::start().await;
    let initial_models = vec![remote_model("stale", "Stale", 1)];
    let initial_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: initial_models.clone(),
        },
    )
    .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(ChaosAuth::create_dummy_chatgpt_auth_for_testing());
    let provider = provider_for(server.uri());
    let manager =
        manager_over_own_cache(chaos_home.path().to_path_buf(), auth_manager, provider).await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("initial refresh succeeds");

    // Rewrite cache with an old timestamp so it is treated as stale.
    manager
        .cache_manager
        .manipulate_cache_for_test(&manager.cache_scope(), |fetched_at| {
            *fetched_at = Timestamp::now().checked_sub(1.hours()).unwrap();
        })
        .await
        .expect("cache manipulation succeeds");

    let updated_models = vec![remote_model("fresh", "Fresh", 9)];
    server.reset().await;
    let refreshed_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: updated_models.clone(),
        },
    )
    .await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("second refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &updated_models);
    assert_eq!(
        initial_mock.requests().len(),
        1,
        "initial refresh should only hit /models once"
    );
    assert_eq!(
        refreshed_mock.requests().len(),
        1,
        "stale cache refresh should fetch /models once"
    );
}

#[tokio::test]
async fn refresh_available_models_refetches_when_version_mismatch() {
    let server = MockServer::start().await;
    let initial_models = vec![remote_model("old", "Old", 1)];
    let initial_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: initial_models.clone(),
        },
    )
    .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(ChaosAuth::create_dummy_chatgpt_auth_for_testing());
    let provider = provider_for(server.uri());
    let manager =
        manager_over_own_cache(chaos_home.path().to_path_buf(), auth_manager, provider).await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("initial refresh succeeds");

    manager
        .cache_manager
        .mutate_cache_for_test(&manager.cache_scope(), |cache| {
            let client_version = crate::models_manager::client_version_to_whole();
            cache.client_version = Some(format!("{client_version}-mismatch"));
        })
        .await
        .expect("cache mutation succeeds");

    let updated_models = vec![remote_model("new", "New", 2)];
    server.reset().await;
    let refreshed_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: updated_models.clone(),
        },
    )
    .await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("second refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &updated_models);
    assert_eq!(
        initial_mock.requests().len(),
        1,
        "initial refresh should only hit /models once"
    );
    assert_eq!(
        refreshed_mock.requests().len(),
        1,
        "version mismatch should fetch /models once"
    );
}

#[tokio::test]
async fn refresh_available_models_refetches_when_provider_scope_changes() {
    let server_a = MockServer::start().await;
    let server_b = MockServer::start().await;
    let initial_models = vec![remote_model("from-a", "From A", 1)];
    let updated_models = vec![remote_model("from-b", "From B", 2)];
    let initial_mock = mount_models_once(
        &server_a,
        ModelsResponse {
            models: initial_models.clone(),
        },
    )
    .await;
    let refreshed_mock = mount_models_once(
        &server_b,
        ModelsResponse {
            models: updated_models.clone(),
        },
    )
    .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(ChaosAuth::create_dummy_chatgpt_auth_for_testing());
    let manager_a = manager_over_own_cache(
        chaos_home.path().to_path_buf(),
        auth_manager.clone(),
        provider_for(server_a.uri()),
    )
    .await;

    manager_a
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("initial refresh succeeds");
    assert_models_contain(&manager_a.get_remote_models().await, &initial_models);

    let manager_b = manager_over_own_cache(
        chaos_home.path().to_path_buf(),
        auth_manager,
        provider_for(server_b.uri()),
    )
    .await;

    manager_b
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("provider-scoped refresh succeeds");

    assert_models_contain(&manager_b.get_remote_models().await, &updated_models);
    assert_eq!(initial_mock.requests().len(), 1);
    assert_eq!(
        refreshed_mock.requests().len(),
        1,
        "provider scope mismatch should force a fresh /models fetch"
    );
}

#[tokio::test]
async fn refresh_available_models_uses_cache_for_anthropic_provider() {
    let server = MockServer::start().await;
    let response_body = json!({
        "data": [{
            "type": "model",
            "id": "claude-cache-test",
            "display_name": "Claude Cache Test",
            "created_at": "2026-01-01T00:00:00Z",
            "max_input_tokens": 200000,
            "max_tokens": 8192,
            "capabilities": {
                "thinking": { "supported": true },
                "image_input": { "supported": true },
                "structured_outputs": { "supported": true },
                "effort": { "supported": true }
            }
        }],
        "has_more": false,
        "first_id": "claude-cache-test",
        "last_id": "claude-cache-test"
    });
    Mock::given(method("GET"))
        .and(path("/egress/chaos/v1/models"))
        .and(wiremock::matchers::header(
            "x-lsd-upstream",
            "https://api.anthropic.com",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
        .expect(1)
        .mount(&server)
        .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let manager = manager_over_own_cache(
        chaos_home.path().to_path_buf(),
        auth_manager,
        anthropic_provider_for(&server),
    )
    .await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("initial anthropic refresh succeeds");
    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("cached anthropic refresh succeeds");

    let models = manager.get_remote_models().await;
    assert!(
        models.iter().any(|model| model.slug == "claude-cache-test"),
        "expected discovered anthropic model to be cached"
    );
}

#[tokio::test]
async fn anthropic_discovery_failure_preserves_the_existing_catalog() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/egress/chaos/v1/models"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "type": "error",
            "error": {"type": "not_found_error", "message": "catalog unavailable"}
        })))
        .mount(&server)
        .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let manager = manager_over_own_cache(
        chaos_home.path().to_path_buf(),
        auth_manager,
        anthropic_provider_for(&server),
    )
    .await;
    let cached_models = vec![remote_model("claude-cached", "Claude Cached", 0)];
    manager
        .apply_live_catalog(cached_models.clone(), None)
        .await;

    let error = manager
        .refresh_available_models(RefreshStrategy::Online)
        .await
        .expect_err("the official API failure must be reported");
    assert!(error.to_string().contains("404"), "{error}");

    assert_eq!(manager.get_remote_models().await, cached_models);
    let rebound = manager
        .rebound_to(manager.provider_id(), anthropic_provider_for(&server))
        .expect("rebind to the same provider");
    rebound
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("reuse the persisted catalog");
    assert_eq!(rebound.get_remote_models().await, cached_models);
}

#[tokio::test]
async fn refresh_available_models_drops_removed_remote_models() {
    let server = MockServer::start().await;
    let initial_models = vec![remote_model("remote-old", "Remote Old", 1)];
    let initial_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: initial_models,
        },
    )
    .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(ChaosAuth::create_dummy_chatgpt_auth_for_testing());
    let provider = provider_for(server.uri());
    let mut manager =
        manager_over_own_cache(chaos_home.path().to_path_buf(), auth_manager, provider).await;
    manager.cache_manager.set_ttl(Duration::ZERO);

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("initial refresh succeeds");

    server.reset().await;
    let refreshed_models = vec![remote_model("remote-new", "Remote New", 1)];
    let refreshed_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: refreshed_models,
        },
    )
    .await;

    manager
        .refresh_available_models(RefreshStrategy::OnlineIfUncached)
        .await
        .expect("second refresh succeeds");

    let available = manager
        .try_list_models()
        .expect("models should be available");
    assert!(
        available.iter().any(|preset| preset.model == "remote-new"),
        "new remote model should be listed"
    );
    assert!(
        !available.iter().any(|preset| preset.model == "remote-old"),
        "removed remote model should not be listed"
    );
    assert_eq!(
        initial_mock.requests().len(),
        1,
        "initial refresh should only hit /models once"
    );
    assert_eq!(
        refreshed_mock.requests().len(),
        1,
        "second refresh should only hit /models once"
    );
}

#[tokio::test]
async fn refresh_available_models_fetches_regardless_of_auth_mode() {
    // Chaos fetches models from any provider regardless of auth mode.
    // No more ChatGPT auth gate — the adapter is the source of truth.
    let server = MockServer::start().await;
    let dynamic_slug = "dynamic-model-for-all-auth";
    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model(dynamic_slug, "Any Auth", 1)],
        },
    )
    .await;

    let chaos_home = tempdir().expect("temp dir");
    let auth_manager = Arc::new(AuthManager::new(
        chaos_home.path().to_path_buf(),
        false,
        AuthCredentialsStoreMode::File,
    ));
    let provider = provider_for(server.uri());
    let manager =
        manager_over_own_cache(chaos_home.path().to_path_buf(), auth_manager, provider).await;

    manager
        .refresh_available_models(RefreshStrategy::Online)
        .await
        .expect("refresh should fetch from provider");
    let cached_remote = manager.get_remote_models().await;
    assert!(
        cached_remote
            .iter()
            .any(|candidate| candidate.slug == dynamic_slug),
        "models should be fetched regardless of auth mode"
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "provider should be queried for models"
    );
}

#[test]
fn build_available_models_picks_default_after_hiding_hidden_models() {
    let chaos_home = tempdir().expect("temp dir");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let provider = provider_for("http://example.test".to_string());
    let manager = ModelsManager::with_provider_for_tests(
        chaos_home.path().to_path_buf(),
        auth_manager,
        provider,
    );

    let hidden_model = remote_model_with_visibility("hidden", "Hidden", 0, "hide");
    let visible_model = remote_model_with_visibility("visible", "Visible", 1, "list");

    let expected_hidden = ModelPreset::from(hidden_model.clone());
    let mut expected_visible = ModelPreset::from(visible_model.clone());
    expected_visible.is_default = true;

    let available = manager.build_available_models(vec![hidden_model, visible_model]);

    assert_eq!(available, vec![expected_hidden, expected_visible]);
}

/// A manager rebound to another provider resolves models from that provider,
/// not from the one it was constructed with. This is what keeps a process that
/// picked a non-default provider from inheriting a model name the provider it
/// chose has never heard of.
#[tokio::test]
async fn rebound_manager_resolves_models_from_the_new_provider() {
    let chaos_home = tempdir().expect("temp dir");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));

    let default_server = MockServer::start().await;
    mount_models_once(
        &default_server,
        ModelsResponse {
            models: vec![remote_model("default-provider-model", "Default", 1)],
        },
    )
    .await;
    let chosen_server = MockServer::start().await;
    mount_models_once(
        &chosen_server,
        ModelsResponse {
            models: vec![remote_model("chosen-provider-model", "Chosen", 1)],
        },
    )
    .await;

    let manager = manager_over_own_cache(
        chaos_home.path().to_path_buf(),
        auth_manager,
        provider_for(default_server.uri()),
    )
    .await;

    assert_eq!(
        manager
            .get_default_model(&None, RefreshStrategy::OnlineIfUncached)
            .await,
        "default-provider-model"
    );

    let rebound = manager
        .rebound_to("chosen", provider_for(chosen_server.uri()))
        .expect("a catalog fetched from the network can be rebound");

    assert_eq!(
        rebound
            .get_default_model(&None, RefreshStrategy::OnlineIfUncached)
            .await,
        "chosen-provider-model"
    );
    assert_eq!(
        manager
            .get_default_model(&None, RefreshStrategy::OnlineIfUncached)
            .await,
        "default-provider-model",
        "rebinding hands back a new manager and leaves the original pointed where it was"
    );
}

/// A caller-supplied catalog is authoritative and describes no particular
/// provider, so there is nothing to rebind.
#[tokio::test]
async fn custom_catalog_refuses_to_rebind() {
    let chaos_home = tempdir().expect("temp dir");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let manager = ModelsManager::new(
        chaos_home.path().to_path_buf(),
        auth_manager,
        Some(ModelsResponse {
            models: vec![remote_model("supplied", "Supplied", 1)],
        }),
        CollaborationModesConfig::default(),
    );

    assert!(
        manager
            .rebound_to("chosen", provider_for("http://127.0.0.1:1/v1".to_string()))
            .is_none()
    );
}

#[tokio::test]
async fn two_provider_account_bindings_use_their_own_cached_catalog_and_subject() {
    let chaos_home = tempdir().expect("temp dir");
    login_with_provider_api_key(
        chaos_home.path(),
        "account-a",
        "secret-a",
        AuthCredentialsStoreMode::File,
    )
    .expect("store account a");
    login_with_provider_api_key(
        chaos_home.path(),
        "account-b",
        "secret-b",
        AuthCredentialsStoreMode::File,
    )
    .expect("store account b");
    let root_auth = AuthManager::shared(
        chaos_home.path().to_path_buf(),
        false,
        AuthCredentialsStoreMode::File,
    );
    let provider_a = account_provider("Provider A", "https://a.example.test/v1");
    let provider_b = ModelProviderInfo {
        auth: ProviderAuthCapabilities {
            methods: vec![ProviderAuthMethod::ApiKey],
        },
        ..account_provider("Provider B", "https://b.example.test/v1")
    };
    let manager = manager_over_own_cache(
        chaos_home.path().to_path_buf(),
        root_auth.for_provider("account-a"),
        provider_a.clone(),
    )
    .await;
    manager
        .cache_manager
        .persist_cache(
            &[remote_model("model-a", "Model A", 1)],
            None,
            crate::models_manager::client_version_to_whole(),
            manager.cache_scope(),
        )
        .await;
    let rebound_b = manager
        .rebound_to("account-b", provider_b.clone())
        .expect("default catalog manager can rebind");
    rebound_b
        .cache_manager
        .persist_cache(
            &[remote_model("model-b", "Model B", 1)],
            None,
            crate::models_manager::client_version_to_whole(),
            rebound_b.cache_scope(),
        )
        .await;

    let models_a = manager
        .usable_cached_models_for_provider("account-a", &provider_a)
        .await
        .expect("account a cached catalog");
    let models_b = manager
        .usable_cached_models_for_provider("account-b", &provider_b)
        .await
        .expect("account b cached catalog");
    let providers = HashMap::from([
        ("account-a".to_string(), provider_a),
        ("account-b".to_string(), provider_b.clone()),
        ("missing-account".to_string(), provider_b.clone()),
    ]);
    let groups = manager
        .list_models_by_provider(&providers, "account-a")
        .await;
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].provider_id, "account-a");
    assert_eq!(groups[1].provider_id, "account-b");
    assert_eq!(groups[1].models, models_b);
    assert!(!manager.provider_is_usable("missing-account", &provider_b));
    let subject_a = root_auth
        .credential_subject_fingerprint_for_provider(
            "account-a",
            crate::review_provenance::REVIEW_ACCOUNT_SUBJECT_DOMAIN,
        )
        .expect("account a subject");
    let subject_b = root_auth
        .credential_subject_fingerprint_for_provider(
            "account-b",
            crate::review_provenance::REVIEW_ACCOUNT_SUBJECT_DOMAIN,
        )
        .expect("account b subject");

    assert_eq!(manager.provider_id(), "account-a");
    assert_eq!(rebound_b.provider_id(), "account-b");
    assert_eq!(
        models_a
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["model-a"]
    );
    assert_eq!(
        models_b
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["model-b"]
    );
    assert_ne!(subject_a, subject_b);
    assert!(!subject_a.as_str().contains("secret-a"));
    assert!(!subject_b.as_str().contains("secret-b"));
}

#[tokio::test]
async fn provider_usability_requires_a_supported_stored_auth_mode() {
    use ProviderAuthMethod::{ApiKey, ChatgptAccount, XaiAccount};

    let chaos_home = tempdir().expect("temp dir");
    for (auth, supported_method) in [
        (ChaosAuth::from_api_key("test-stored-key"), ApiKey),
        (
            ChaosAuth::create_dummy_chatgpt_auth_for_testing(),
            ChatgptAccount,
        ),
    ] {
        let manager = ModelsManager::new(
            chaos_home.path().to_path_buf(),
            AuthManager::from_auth_for_testing(auth),
            None,
            CollaborationModesConfig::default(),
        );
        for method in [ApiKey, ChatgptAccount, XaiAccount] {
            let provider = ModelProviderInfo {
                auth: ProviderAuthCapabilities {
                    methods: vec![method],
                },
                ..provider_for("https://auth.example.test/v1".to_string())
            };
            assert_eq!(
                manager.provider_is_usable(manager.provider_id(), &provider),
                method == supported_method,
                "stored {supported_method:?} credentials with {method:?} support"
            );
        }
    }
}

#[tokio::test]
async fn provider_bound_cached_lookup_fails_when_custom_manager_cannot_rebind() {
    let chaos_home = tempdir().expect("temp dir");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let manager = ModelsManager::new(
        chaos_home.path().to_path_buf(),
        auth_manager,
        Some(ModelsResponse {
            models: vec![remote_model("supplied", "Supplied", 1)],
        }),
        CollaborationModesConfig::default(),
    );
    let mut target = provider_for("http://127.0.0.1:1/v1".to_string());
    target.experimental_bearer_token = Some("configured-but-never-sent".to_string());

    let error = manager
        .usable_cached_models_for_provider("chosen", &target)
        .await
        .expect_err("custom catalog must fail closed instead of falling back");
    assert!(error.to_string().contains("cannot be rebound"));
}

#[tokio::test]
async fn families_use_catalog_then_exact_model_then_provider_fallback() {
    let chaos_home = tempdir().expect("temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap");
    let auth_manager = AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("Test API Key"));
    let mut explicit = remote_model("explicit", "Explicit", 2);
    explicit.model_family = ModelFamily::new("catalog-family");
    let catalog = vec![
        remote_model("mapped", "Mapped", 1),
        explicit,
        remote_model("other", "Other", 3),
        remote_model("namespace/mapped", "Namespaced", 4),
    ];
    let provider = ModelProviderInfo {
        model_family: ModelFamily::new("provider-family"),
        model_family_overrides: HashMap::from([
            ("mapped".into(), ModelFamily::new("mapped-family")),
            ("explicit".into(), ModelFamily::new("must-not-override")),
        ]),
        ..provider_for("https://family.example.test/v1".to_string())
    };
    let mut config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .build()
        .await
        .expect("test config");
    config.model_provider = provider.clone();
    let manager = ModelsManager::new_with_provider_binding(
        chaos_home.path().to_path_buf(),
        auth_manager,
        Some(ModelsResponse {
            models: catalog.clone(),
        }),
        CollaborationModesConfig::default(),
        "family-provider".to_string(),
        provider,
    );

    let models = manager.list_models(RefreshStrategy::Offline).await;
    for (raw, expected) in catalog.into_iter().zip([
        "mapped-family",
        "catalog-family",
        "provider-family",
        "provider-family",
    ]) {
        let preset = models.iter().find(|m| m.model == raw.slug).unwrap();
        let effective = model_info::with_config_overrides(raw, &config);
        assert_eq!(preset.model_family.as_str(), expected);
        assert_eq!(effective.model_family.as_str(), expected);
    }
}

#[tokio::test]
async fn family_identity_does_not_follow_prefix_or_namespace_fallback() {
    let home = tempdir().unwrap();
    crate::test_support::bootstrap_sqlite(home.path()).expect("bootstrap");
    let mut config = ConfigBuilder::default()
        .chaos_home(home.path().to_path_buf())
        .build()
        .await
        .unwrap();
    config.model_provider = ModelProviderInfo {
        model_family_overrides: HashMap::from([
            ("mapped".into(), ModelFamily::new("base-family")),
            ("ns/mapped".into(), ModelFamily::new("namespace-family")),
            ("mapped-v2".into(), ModelFamily::new("version-family")),
        ]),
        ..provider_for("https://gateway.example.test/v1".into())
    };
    for catalog_family in ["unknown", "catalog-family"] {
        let mut raw = remote_model("mapped", "Mapped", 1);
        raw.model_family = ModelFamily::new(catalog_family);
        let manager = ModelsManager::new_with_provider(
            home.path().to_path_buf(),
            AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("test-key")),
            Some(ModelsResponse { models: vec![raw] }),
            CollaborationModesConfig::default(),
            config.model_provider.clone(),
        );
        for (requested, expected) in [
            ("ns/mapped", "namespace-family"),
            ("mapped-v2", "version-family"),
            ("other/mapped", "unknown"),
            ("mapped-other", "unknown"),
        ] {
            let info = manager.get_model_info(requested, &config).await;
            assert!(!info.used_fallback_model_metadata);
            assert_eq!(info.model_family.as_str(), expected);
        }
    }
}

#[tokio::test]
async fn configured_families_do_not_leak_through_shared_catalog_cache() {
    let home = tempdir().unwrap();
    let provider = ModelProviderInfo {
        model_family: ModelFamily::new("original-default"),
        model_family_overrides: HashMap::from([("mapped".into(), ModelFamily::new("original"))]),
        ..provider_for("https://gateway.example.test/v1".into())
    };
    let manager = manager_over_own_cache(
        home.path().to_path_buf(),
        AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("test-key")),
        provider.clone(),
    )
    .await;
    let raw = vec![
        remote_model("mapped", "Mapped", 1),
        remote_model("unmapped", "Unmapped", 2),
    ];
    manager.apply_live_catalog(raw.clone(), None).await;
    let cache = manager.cache_manager.load_all().await.unwrap();
    assert_eq!(cache[0].models, raw);

    for family in [Some("replacement"), None] {
        let target = ModelProviderInfo {
            model_family: ModelFamily::default(),
            model_family_overrides: family
                .map(|value| ("mapped".into(), ModelFamily::new(value)))
                .into_iter()
                .collect(),
            ..provider.clone()
        };
        let models = manager
            .usable_cached_models_for_provider("other-binding", &target)
            .await
            .unwrap();
        assert_eq!(models[0].model_family.as_str(), family.unwrap_or("unknown"));
        assert!(models[1].model_family.is_unknown());
        let groups = manager
            .list_models_by_provider(
                &HashMap::from([("other-binding".into(), target)]),
                manager.provider_id(),
            )
            .await;
        assert_eq!(groups[0].models, models);
    }
}

#[tokio::test]
async fn cli_automatic_discovery_uses_only_fresh_cache() {
    let home = tempdir().unwrap();
    crate::test_support::bootstrap_sqlite(home.path()).expect("bootstrap");
    let config = ConfigBuilder::default()
        .chaos_home(home.path().to_path_buf())
        .build()
        .await
        .unwrap();
    for (name, url) in [
        ("Anthropic", "https://api.anthropic.com"),
        (
            "Gemini",
            "https://generativelanguage.googleapis.com/v1beta/openai",
        ),
    ] {
        let provider = ModelProviderInfo {
            name: name.into(),
            env_key: Some("CHAOS_TEST_ABSENT_CLI_DISCOVERY_KEY".into()),
            ..provider_for(url.into())
        };
        let manager = manager_over_own_cache(
            home.path().to_path_buf(),
            AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("unused")),
            provider.clone(),
        )
        .await
        .with_automatic_catalog_refresh(false);
        // Cold cache: no native credentials are requested.
        manager
            .refresh_models(RefreshStrategy::OnlineIfUncached)
            .await
            .unwrap();
        assert!(manager.get_remote_models().await.is_empty());
        manager.refresh_if_new_etag("native-etag".into()).await;
        assert!(manager.get_remote_models().await.is_empty());
        let model = remote_model("cli-model", "CLI model", 0);
        manager
            .cache_manager
            .persist_cache(
                &[model],
                None,
                crate::models_manager::client_version_to_whole(),
                manager.cache_scope(),
            )
            .await;
        // Rebinding constructs a fresh manager: this proves disk-cache loading,
        // not merely retention of an apply_live_catalog in-memory value.
        let fresh = manager
            .rebound_to(manager.provider_id(), provider.clone())
            .unwrap();
        assert!(!fresh.automatic_catalog_refresh);
        assert_eq!(
            fresh.list_models(RefreshStrategy::OnlineIfUncached).await[0].model,
            "cli-model"
        );
        assert!(
            !fresh
                .get_model_info("cli-model", &config)
                .await
                .used_fallback_model_metadata
        );
        fresh
            .cache_manager
            .manipulate_cache_for_test(&fresh.cache_scope(), |at| {
                *at = Timestamp::now().checked_sub(1.hours()).unwrap();
            })
            .await
            .unwrap();
        let stale = fresh
            .rebound_to(fresh.provider_id(), provider.clone())
            .unwrap();
        stale
            .refresh_models(RefreshStrategy::OnlineIfUncached)
            .await
            .unwrap();
        assert!(stale.get_remote_models().await.is_empty());
        assert!(
            stale
                .get_model_info("cli-model", &config)
                .await
                .used_fallback_model_metadata
        );
        // Explicit refresh is never silently converted to a cache hit.
        assert!(
            stale
                .refresh_provider_models(stale.provider_id(), &provider)
                .await
                .is_err()
        );
    }
}
