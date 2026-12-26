use super::*;
use crate::config::Config;
use crate::config::ConfigBuilder;
use crate::test_support::EnvVarGuard;
use crate::token_data::KnownPlan as InternalKnownPlan;
use crate::token_data::PlanType as InternalPlanType;
use base64::Engine;
use chaos_ipc::account::PlanType as AccountPlanType;

use chaos_ipc::config_types::ForcedLoginMethod;
use jiff::Timestamp;
use pretty_assertions::assert_eq;
use tempfile::tempdir;

#[allow(clippy::duplicate_mod)]
#[path = "../test_support/auth_fixtures.rs"]
mod auth_test_fixtures;

use auth_test_fixtures::build_fake_jwt;
use auth_test_fixtures::openai_auth;
use auth_test_fixtures::parse_id_token;

mod accounts;

fn access_token_with_expiration(expiration: i64) -> String {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::json!({ "exp": expiration }).to_string());
    format!("{header}.{payload}.signature")
}

#[test]
fn unauthorized_recovery_supports_external_chatgpt_and_managed_xai_auth() {
    let chaos_home = tempdir().unwrap();
    let external_access_token = build_fake_jwt(None, None);
    login_with_chatgpt_auth_tokens(
        chaos_home.path(),
        &external_access_token,
        "workspace-123",
        Some("pro"),
    )
    .expect("external ChatGPT auth should persist");
    let external = load_auth(
        chaos_home.path(),
        false,
        AuthCredentialsStoreMode::Ephemeral,
    )
    .expect("external ChatGPT auth should load")
    .expect("external ChatGPT auth should exist");
    assert!(external.supports_unauthorized_recovery());

    let xai_home = tempdir().unwrap();
    login_with_xai_oauth_tokens(
        xai_home.path(),
        Some(&build_fake_jwt(None, None)),
        "xai-access",
        "xai-refresh",
        AuthCredentialsStoreMode::File,
    )
    .expect("xAI auth should persist");
    let xai = load_auth_for_provider(
        xai_home.path(),
        "xai",
        false,
        AuthCredentialsStoreMode::File,
    )
    .expect("xAI auth should load")
    .expect("xAI auth should exist");
    assert!(xai.supports_unauthorized_recovery());

    assert!(!ChaosAuth::from_api_key("api-key").supports_unauthorized_recovery());
}

#[tokio::test]
async fn pinned_external_refresh_rotates_tokens_but_rejects_another_identity() {
    struct Refresher(ExternalAuthTokens);
    impl ExternalAuthRefresher for Refresher {
        fn refresh(
            &self,
            _: ExternalAuthRefreshContext,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::io::Result<ExternalAuthTokens>> + Send + '_>,
        > {
            Box::pin(async { Ok(self.0.clone()) })
        }
    }

    let home = tempdir().unwrap();
    let original = build_fake_jwt(Some("pro"), Some("workspace-original"));
    login_with_chatgpt_auth_tokens(home.path(), &original, "workspace-original", Some("pro"))
        .unwrap();
    let root = AuthManager::shared(
        home.path().into(),
        false,
        AuthCredentialsStoreMode::Ephemeral,
    );
    let pinned = root.pinned_for_providers(DEFAULT_AUTH_PROVIDER_ID, &[]);
    let subject = pinned
        .credential_subject_fingerprint_for_provider(DEFAULT_AUTH_PROVIDER_ID, "httpd-policy/v1");
    let rotated = build_fake_jwt(Some("plus"), Some("workspace-original"));
    for (account, succeeds) in [("workspace-original", true), ("workspace-other", false)] {
        pinned.set_external_auth_refresher(Arc::new(Refresher(ExternalAuthTokens {
            access_token: rotated.clone(),
            chatgpt_account_id: account.into(),
            chatgpt_plan_type: Some("plus".into()),
        })));
        assert_eq!(
            pinned.refresh_token_from_authority().await.is_ok(),
            succeeds
        );
        let cached = pinned.auth_cached().unwrap();
        assert_eq!(
            cached.get_account_id().as_deref(),
            Some("workspace-original")
        );
        assert_eq!(cached.get_token().unwrap(), rotated);
        assert_eq!(
            pinned.credential_subject_fingerprint_for_provider(
                DEFAULT_AUTH_PROVIDER_ID,
                "httpd-policy/v1"
            ),
            subject,
        );
        // A rejected refresh cannot change even the shared backing selection.
        root.reload();
        assert_eq!(
            root.auth_cached().unwrap().get_account_id().as_deref(),
            Some("workspace-original")
        );
    }
}

#[tokio::test]
async fn refresh_without_id_token() {
    let chaos_home = tempdir().unwrap();
    let fake_jwt = write_auth_file(
        AuthFileParams {
            openai_api_key: None,
            chatgpt_plan_type: Some("pro".to_string()),
            chatgpt_account_id: None,
        },
        chaos_home.path(),
    )
    .expect("failed to write auth file");

    let storage = create_auth_storage_at(
        chaos_home.path().to_path_buf(),
        AuthCredentialsStoreMode::File,
    );
    let updated = crate::auth::tokens::persist_tokens(
        &storage,
        DEFAULT_AUTH_PROVIDER_ID,
        "test-refresh-token",
        None,
        Some("new-access-token".to_string()),
        Some("new-refresh-token".to_string()),
    )
    .expect("update_tokens should succeed");

    let tokens = updated
        .provider_record(DEFAULT_AUTH_PROVIDER_ID)
        .and_then(|record| record.tokens)
        .expect("tokens should exist");
    assert_eq!(tokens.id_token.raw_jwt, fake_jwt);
    assert_eq!(tokens.access_token, "new-access-token");
    assert_eq!(tokens.refresh_token, "new-refresh-token");
}

#[tokio::test]
#[serial(refresh_token_url_override)]
async fn concurrent_refresh_single_flights_to_one_request() {
    skip_if_no_network!();

    use std::time::Duration;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let chaos_home = tempdir().unwrap();
    write_auth_file(
        AuthFileParams {
            openai_api_key: None,
            chatgpt_plan_type: Some("pro".to_string()),
            chatgpt_account_id: None,
        },
        chaos_home.path(),
    )
    .expect("failed to write auth file");

    let server = MockServer::start().await;
    let refreshed_jwt = build_fake_jwt(Some("pro"), None);
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(50))
                .set_body_json(serde_json::json!({
                    "id_token": refreshed_jwt,
                    "access_token": "refreshed-access-token",
                    "refresh_token": "refreshed-refresh-token",
                })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let _guard = EnvVarGuard::set(
        crate::auth::REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR,
        format!("{}/oauth/token", server.uri()),
    );

    let auth = super::load_auth(chaos_home.path(), false, AuthCredentialsStoreMode::File)
        .unwrap()
        .unwrap();
    let manager = crate::auth::tokens::AuthManager::from_auth_for_testing_with_home(
        auth,
        chaos_home.path().to_path_buf(),
    );

    let (first, second) = tokio::join!(
        manager.refresh_token_from_authority(),
        manager.refresh_token_from_authority()
    );
    first.expect("first refresh should succeed");
    second.expect("second refresh should succeed");

    server.verify().await;
}

#[tokio::test]
#[serial(xai_refresh_token_url_override)]
async fn provider_scoped_xai_auth_refreshes_and_preserves_identity() {
    skip_if_no_network!();

    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::body_string_contains;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let chaos_home = tempdir().unwrap();
    let identity_token = build_fake_jwt(None, None);
    login_with_xai_oauth_tokens(
        chaos_home.path(),
        Some(&identity_token),
        &access_token_with_expiration(0),
        "initial-xai-refresh",
        AuthCredentialsStoreMode::File,
    )
    .expect("xAI login should persist");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth2/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=initial-xai-refresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "refreshed-xai-access",
            "refresh_token": "refreshed-xai-refresh"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let _guard = EnvVarGuard::set(
        crate::auth::XAI_REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR,
        format!("{}/oauth2/token", server.uri()),
    );

    let manager = AuthManager::shared(
        chaos_home.path().to_path_buf(),
        false,
        AuthCredentialsStoreMode::File,
    );
    let auth = manager
        .fresh_auth_for_provider("xai")
        .await
        .expect("xAI auth should load");
    assert_eq!(auth.auth_mode(), AuthMode::Xai);
    let tokens = auth.get_token_data().expect("xAI tokens should exist");
    assert_eq!(tokens.id_token.raw_jwt, identity_token);
    assert_eq!(tokens.access_token, "refreshed-xai-access");
    assert_eq!(tokens.refresh_token, "refreshed-xai-refresh");

    server.verify().await;
}

async fn xai_refresh_attempts(status: u16, body: serde_json::Value) -> (usize, bool, bool) {
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;

    let chaos_home = tempdir().unwrap();
    let identity_token = build_fake_jwt(None, None);
    let login = |refresh_token: &str| {
        login_with_xai_oauth_tokens(
            chaos_home.path(),
            Some(&identity_token),
            &access_token_with_expiration(0),
            refresh_token,
            AuthCredentialsStoreMode::File,
        )
        .expect("xAI login should persist");
    };
    login("dead-refresh");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&server)
        .await;
    let _guard = EnvVarGuard::set(
        crate::auth::XAI_REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR,
        server.uri(),
    );

    let manager = AuthManager::shared(
        chaos_home.path().to_path_buf(),
        false,
        AuthCredentialsStoreMode::File,
    );
    for _ in 0..3 {
        manager.fresh_auth_for_provider("xai").await;
    }
    let attempts = server.received_requests().await.unwrap().len();
    let failed = manager.refresh_failure("xai").is_some();
    login("new-refresh");
    let failed_after_login = manager.refresh_failure("xai").is_some();
    (attempts, failed, failed_after_login)
}

#[tokio::test]
#[serial(xai_refresh_token_url_override)]
async fn rejected_refresh_token_is_not_replayed_until_the_next_login() {
    skip_if_no_network!();

    let body = serde_json::json!({
        "error": "invalid_grant",
        "error_description": "Invalid or unknown refresh token"
    });
    assert_eq!(xai_refresh_attempts(400, body).await, (1, true, false));
}

#[tokio::test]
#[serial(xai_refresh_token_url_override)]
async fn unrecognized_refresh_rejection_is_retried() {
    skip_if_no_network!();

    let body = serde_json::json!({ "message": "blocked" });
    assert_eq!(xai_refresh_attempts(403, body).await, (3, false, false));
}

#[test]
fn login_with_api_key_overwrites_existing_auth_json() {
    let dir = tempdir().unwrap();
    let stale_auth = openai_auth(
        ApiAuthMode::Chatgpt,
        Some("sk-old"),
        Some(TokenData {
            id_token: parse_id_token(&build_fake_jwt(Some("pro"), None)),
            access_token: "stale-access".to_string(),
            refresh_token: "stale-refresh".to_string(),
            account_id: Some("stale-acc".to_string()),
        }),
        Some(Timestamp::now()),
    );
    super::save_auth(dir.path(), &stale_auth, AuthCredentialsStoreMode::File).unwrap();

    super::login_with_api_key(dir.path(), "sk-new", AuthCredentialsStoreMode::File)
        .expect("login_with_api_key should succeed");

    let auth = super::load_auth(dir.path(), false, AuthCredentialsStoreMode::File)
        .expect("auth load should succeed")
        .expect("auth should exist");
    assert_eq!(auth.auth_mode(), AuthMode::ApiKey);
    assert_eq!(auth.api_key(), Some("sk-new"));
    assert!(
        auth.get_token_data().is_err(),
        "provider tokens should be cleared"
    );
}

#[test]
fn missing_auth_json_returns_none() {
    let dir = tempdir().unwrap();
    let auth = ChaosAuth::from_auth_storage(dir.path(), AuthCredentialsStoreMode::File)
        .expect("call should succeed");
    assert_eq!(auth, None);
}

#[tokio::test]
#[serial(codex_api_key)]
async fn pro_account_with_no_api_key_uses_chatgpt_auth() {
    let chaos_home = tempdir().unwrap();
    let fake_jwt = write_auth_file(
        AuthFileParams {
            openai_api_key: None,
            chatgpt_plan_type: Some("pro".to_string()),
            chatgpt_account_id: None,
        },
        chaos_home.path(),
    )
    .expect("failed to write auth file");

    let auth = super::load_auth(chaos_home.path(), false, AuthCredentialsStoreMode::File)
        .unwrap()
        .unwrap();
    assert_eq!(None, auth.api_key());
    assert_eq!(AuthMode::Chatgpt, auth.auth_mode());
    assert_eq!(auth.get_chatgpt_user_id().as_deref(), Some("user-12345"));

    let auth_dot_json = auth
        .get_current_auth_json()
        .expect("AuthDotJson should exist");
    let provider_record = auth_dot_json
        .provider_record(DEFAULT_AUTH_PROVIDER_ID)
        .expect("openai provider record should exist");
    assert_eq!(provider_record.auth_mode, Some(ApiAuthMode::Chatgpt));
    assert_eq!(provider_record.api_key, None);
    assert!(provider_record.last_refresh.is_some());
    let tokens = provider_record.tokens.expect("chatgpt tokens should exist");
    assert_eq!(tokens.id_token.raw_jwt, fake_jwt);
    assert_eq!(tokens.id_token.email.as_deref(), Some("user@example.com"));
    assert_eq!(
        tokens.id_token.chatgpt_plan_type,
        Some(InternalPlanType::Known(InternalKnownPlan::Pro))
    );
    assert_eq!(
        tokens.id_token.chatgpt_user_id.as_deref(),
        Some("user-12345")
    );
    assert_eq!(tokens.access_token, "test-access-token");
    assert_eq!(tokens.refresh_token, "test-refresh-token");
}

#[tokio::test]
#[serial(codex_api_key)]
async fn loads_api_key_from_auth_json() {
    let dir = tempdir().unwrap();
    let auth = openai_auth(ApiAuthMode::ApiKey, Some("sk-test-key"), None, None);
    super::save_auth(dir.path(), &auth, AuthCredentialsStoreMode::File).unwrap();

    let auth = super::load_auth(dir.path(), false, AuthCredentialsStoreMode::File)
        .unwrap()
        .unwrap();
    assert_eq!(auth.auth_mode(), AuthMode::ApiKey);
    assert_eq!(auth.api_key(), Some("sk-test-key"));

    assert!(auth.get_token_data().is_err());
}

struct AuthFileParams {
    openai_api_key: Option<String>,
    chatgpt_plan_type: Option<String>,
    chatgpt_account_id: Option<String>,
}

fn write_auth_file(params: AuthFileParams, chaos_home: &Path) -> std::io::Result<String> {
    let fake_jwt = build_fake_jwt(
        params.chatgpt_plan_type.as_deref(),
        params.chatgpt_account_id.as_deref(),
    );
    let auth_mode = if params.openai_api_key.is_some() {
        ApiAuthMode::ApiKey
    } else {
        ApiAuthMode::Chatgpt
    };

    let auth = openai_auth(
        auth_mode,
        params.openai_api_key.as_deref(),
        Some(TokenData {
            id_token: parse_id_token(&fake_jwt),
            access_token: "test-access-token".to_string(),
            refresh_token: "test-refresh-token".to_string(),
            account_id: None,
        }),
        Some(Timestamp::now()),
    );
    super::save_auth(chaos_home, &auth, AuthCredentialsStoreMode::File)?;
    Ok(fake_jwt)
}

async fn build_config(
    chaos_home: &Path,
    forced_login_method: Option<ForcedLoginMethod>,
    forced_chatgpt_workspace_id: Option<String>,
) -> Config {
    crate::test_support::bootstrap_sqlite(chaos_home).expect("bootstrap test storage");
    let mut config = ConfigBuilder::default()
        .chaos_home(chaos_home.to_path_buf())
        .build()
        .await
        .expect("config should load");
    config.forced_login_method = forced_login_method;
    config.forced_chatgpt_workspace_id = forced_chatgpt_workspace_id;
    config
}

#[tokio::test]
async fn enforce_login_restrictions_logs_out_for_method_mismatch() {
    let chaos_home = tempdir().unwrap();
    login_with_api_key(chaos_home.path(), "sk-test", AuthCredentialsStoreMode::File)
        .expect("seed api key");

    let config = build_config(chaos_home.path(), Some(ForcedLoginMethod::Chatgpt), None).await;

    let err =
        super::enforce_login_restrictions(&config).expect_err("expected method mismatch to error");
    assert!(err.to_string().contains("ChatGPT login is required"));
    assert!(
        !chaos_home.path().join("auth.json").exists(),
        "auth.json should be removed on mismatch"
    );
}

#[tokio::test]
#[serial(codex_api_key)]
async fn enforce_login_restrictions_logs_out_for_workspace_mismatch() {
    let chaos_home = tempdir().unwrap();
    let _jwt = write_auth_file(
        AuthFileParams {
            openai_api_key: None,
            chatgpt_plan_type: Some("pro".to_string()),
            chatgpt_account_id: Some("org_another_org".to_string()),
        },
        chaos_home.path(),
    )
    .expect("failed to write auth file");

    let config = build_config(chaos_home.path(), None, Some("org_mine".to_string())).await;

    let err = super::enforce_login_restrictions(&config)
        .expect_err("expected workspace mismatch to error");
    assert!(err.to_string().contains("workspace org_mine"));
    assert!(
        !chaos_home.path().join("auth.json").exists(),
        "auth.json should be removed on mismatch"
    );
}

#[tokio::test]
#[serial(codex_api_key)]
async fn enforce_login_restrictions_allows_matching_workspace() {
    let chaos_home = tempdir().unwrap();
    let _jwt = write_auth_file(
        AuthFileParams {
            openai_api_key: None,
            chatgpt_plan_type: Some("pro".to_string()),
            chatgpt_account_id: Some("org_mine".to_string()),
        },
        chaos_home.path(),
    )
    .expect("failed to write auth file");

    let config = build_config(chaos_home.path(), None, Some("org_mine".to_string())).await;

    super::enforce_login_restrictions(&config).expect("matching workspace should succeed");
    assert!(
        chaos_home.path().join("auth.json").exists(),
        "auth.json should remain when restrictions pass"
    );
}

#[tokio::test]
async fn enforce_login_restrictions_allows_api_key_with_only_a_workspace_restriction() {
    let chaos_home = tempdir().unwrap();
    login_with_api_key(chaos_home.path(), "sk-test", AuthCredentialsStoreMode::File)
        .expect("seed api key");

    let config = build_config(chaos_home.path(), None, Some("org_mine".to_string())).await;

    super::enforce_login_restrictions(&config).expect("matching workspace should succeed");
    assert!(
        chaos_home.path().join("auth.json").exists(),
        "auth.json should remain when restrictions pass"
    );
}

#[tokio::test]
#[serial(codex_api_key)]
async fn enforce_login_restrictions_blocks_env_api_key_when_chatgpt_required() {
    let _guard = EnvVarGuard::set(CHAOS_API_KEY_ENV_VAR, "sk-env");
    let chaos_home = tempdir().unwrap();

    let config = build_config(chaos_home.path(), Some(ForcedLoginMethod::Chatgpt), None).await;

    let err = super::enforce_login_restrictions(&config)
        .expect_err("environment API key should not satisfy forced ChatGPT login");
    assert!(
        err.to_string()
            .contains("ChatGPT login is required, but an API key is currently being used.")
    );
}

#[test]
fn plan_type_maps_known_unknown_and_missing_values() {
    for (plan, expected) in [
        (Some("pro"), AccountPlanType::Pro),
        (Some("mystery-tier"), AccountPlanType::Unknown),
        (None, AccountPlanType::Unknown),
    ] {
        let chaos_home = tempdir().unwrap();
        let _jwt = write_auth_file(
            AuthFileParams {
                openai_api_key: None,
                chatgpt_plan_type: plan.map(str::to_string),
                chatgpt_account_id: None,
            },
            chaos_home.path(),
        )
        .expect("failed to write auth file");

        let auth = super::load_auth(chaos_home.path(), false, AuthCredentialsStoreMode::File)
            .expect("load auth")
            .expect("auth available");
        pretty_assertions::assert_eq!(auth.account_plan_type(), Some(expected), "{plan:?}");
    }
}
