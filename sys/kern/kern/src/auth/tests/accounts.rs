use super::*;
use crate::OPENAI_PROVIDER_ID;
use pretty_assertions::assert_eq;

const STORE: AuthCredentialsStoreMode = AuthCredentialsStoreMode::File;

fn chat_login(home: &Path, workspace: &str, member: &str, refresh: &str) {
    let id_token = auth_test_fixtures::id_token_from_payload(serde_json::json!({
        "https://api.openai.com/auth": {
            "chatgpt_account_id": workspace,
            "chatgpt_user_id": member,
        },
    }));
    save_provider_login(
        home,
        OPENAI_PROVIDER_ID,
        None,
        ProviderAuthRecord {
            auth_mode: Some(ApiAuthMode::Chatgpt),
            credential_subject: None,
            api_key: None,
            last_refresh: Some(Timestamp::now()),
            tokens: Some(TokenData {
                id_token,
                account_id: Some(workspace.into()),
                access_token: "test-access".into(),
                refresh_token: refresh.into(),
            }),
        },
        STORE,
    )
    .unwrap();
}

#[test]
fn returning_chatgpt_member_keeps_other_members_workspaces_keys_and_providers() {
    let home = tempdir().unwrap();
    let home = home.path();
    login_with_provider_api_key(home, "moonshotai", "sk-meteredtest", STORE).unwrap();
    chat_login(home, "workspace", "first", "old");
    let initial = load_auth_dot_json(home, STORE).unwrap().unwrap();
    for key in ["sk-proj-one-test", "sk-proj-two-test", "sk-proj-one-test"] {
        login_with_api_key(home, key, STORE).unwrap();
    }
    chat_login(home, "workspace", "second", "second");
    chat_login(home, "another", "first", "another");
    chat_login(home, "workspace", "first", "renewed");
    let saved = load_auth_dot_json(home, STORE).unwrap().unwrap();
    assert_eq!(
        saved.providers["moonshotai"],
        initial.providers["moonshotai"]
    );
    assert_eq!(
        saved.providers[OPENAI_PROVIDER_ID].credential_subject,
        initial.providers[OPENAI_PROVIDER_ID].credential_subject
    );
    assert_eq!(
        saved.providers[OPENAI_PROVIDER_ID]
            .tokens
            .as_ref()
            .unwrap()
            .refresh_token,
        "renewed"
    );
    let accounts = saved.provider_accounts(OPENAI_PROVIDER_ID);
    assert_eq!(
        accounts
            .iter()
            .map(|a| a.label.as_str())
            .collect::<Vec<_>>(),
        ["default", "api-key", "api-key-2", "chatgpt", "chatgpt-2"]
    );
    assert!(accounts[0].active);
    assert_eq!(accounts[0].mode, ApiAuthMode::Chatgpt);
    assert_eq!(accounts[1].mode, ApiAuthMode::ApiKey);
    assert!(
        switch_provider_account_checked(
            home,
            OPENAI_PROVIDER_ID,
            "chatgpt-2",
            STORE,
            None,
            Some("workspace")
        )
        .is_err()
    );
    assert!(
        switch_provider_account_checked(
            home,
            OPENAI_PROVIDER_ID,
            "api-key",
            STORE,
            Some(ForcedLoginMethod::Chatgpt),
            None
        )
        .is_err()
    );
    assert_eq!(
        list_provider_accounts(home, OPENAI_PROVIDER_ID, STORE).unwrap(),
        accounts
    );
}

#[test]
fn late_refresh_only_rotates_the_original_login_and_cannot_resurrect_it() {
    let home = tempdir().unwrap();
    let home = home.path();
    chat_login(home, "workspace", "member", "original");
    login_with_api_key(home, "sk-proj-active-test", STORE).unwrap();
    let storage = create_auth_storage_at(home.to_path_buf(), STORE);
    let refresh = || {
        crate::auth::tokens::persist_tokens(
            &storage,
            OPENAI_PROVIDER_ID,
            "original",
            None,
            Some("new-access".into()),
            Some("rotated".into()),
        )
    };
    let saved = refresh().unwrap();
    assert_eq!(
        saved.providers[OPENAI_PROVIDER_ID].api_key.as_deref(),
        Some("sk-proj-active-test")
    );
    assert!(saved.providers[OPENAI_PROVIDER_ID].tokens.is_none());
    assert_eq!(
        saved.standby[OPENAI_PROVIDER_ID]["default"]
            .tokens
            .as_ref()
            .unwrap()
            .refresh_token,
        "rotated"
    );
    assert!(refresh().is_err());
    assert_eq!(load_auth_dot_json(home, STORE).unwrap().unwrap(), saved);
}

#[tokio::test]
#[serial(refresh_token_url_override)]
async fn spent_refresh_does_not_log_out_other_accounts_or_switch_to_billed_key() {
    skip_if_no_network!();
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let home = tempdir().unwrap();
    let home = home.path();
    chat_login(home, "workspace", "member", "spent");
    login_with_provider_api_key(home, "moonshotai", "sk-meteredtest", STORE).unwrap();
    login_with_provider_api_key_account(
        home,
        OPENAI_PROVIDER_ID,
        Some("work"),
        "sk-proj-work-test",
        STORE,
    )
    .unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(serde_json::json!({"error": {"code": "refresh_token_reused"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let _guard = EnvVarGuard::set(
        crate::auth::REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR,
        server.uri(),
    );
    let manager = AuthManager::new(home.to_owned(), false, STORE);
    let error = manager.refresh_token_from_authority().await.unwrap_err();
    assert_eq!(
        error.failed_reason(),
        Some(crate::error::RefreshTokenFailedReason::Exhausted)
    );
    let saved = load_auth_dot_json(home, STORE).unwrap().unwrap();
    assert_eq!(saved.provider_accounts(OPENAI_PROVIDER_ID).len(), 2);
    assert_eq!(
        saved.providers[OPENAI_PROVIDER_ID].resolved_mode(),
        ApiAuthMode::Chatgpt
    );
    assert!(saved.providers.contains_key("moonshotai"));
}
