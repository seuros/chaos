use super::*;
use chaos_kern::auth::{
    ProviderAccountSummary, ProviderAuthRecord, disconnect_provider_account_label,
    list_provider_accounts, login_with_provider_api_key_account, save_provider_login,
};
use chaos_kern::token_data::{TokenData, parse_chatgpt_jwt_claims};
use pretty_assertions::assert_eq;
use std::assert_matches;

const STORE: AuthCredentialsStoreMode = AuthCredentialsStoreMode::File;

fn render(widget: &AccountsWidget, height: u16) -> String {
    let area = Rect::new(0, 0, 70, height);
    let mut buf = Buffer::empty(area);
    widget.render_ref(area, &mut buf);
    buffer_to_text(&buf, area)
}

fn saved_openai_accounts() -> TempDir {
    let home = TempDir::new().unwrap();
    for key in ["sk-proj-first-test", "sk-proj-second-test"] {
        login_with_provider_api_key(home.path(), OPENAI_PROVIDER_ID, key, STORE).unwrap();
    }
    home
}

fn openai_accounts(home: &TempDir) -> Vec<ProviderAccountSummary> {
    list_provider_accounts(home.path(), OPENAI_PROVIDER_ID, STORE).unwrap()
}

fn account_picker(home: &TempDir) -> AccountsWidget {
    widget_at(home, &built_in_model_providers(), OPENAI_PROVIDER_ID, None)
}

#[test]
fn saved_openai_accounts_can_be_selected_without_another_login() {
    let home = saved_openai_accounts();
    let mut widget = account_picker(&home);
    assert_matches!(widget.sign_in_state(), SignInState::PickAccount);
    assert!(widget.should_close_on_escape());
    let text = render(&widget, 16);
    assert!(text.contains("> 1. OpenAI · api-key"), "{text}");
    assert!(text.contains("2. OpenAI · default"));
    assert!(text.contains("API key (current) · openai"));
    assert!(text.contains("+ Add account"));
    assert!(!text.contains("sk-proj-"));
    widget.handle_key_event(KeyCode::Down.into());
    assert!(widget.completion().is_none());
    widget.handle_key_event(KeyCode::Enter.into());
    assert_matches!(widget.sign_in_state(), SignInState::ApiKeyConfigured(_));
    assert_eq!(
        widget
            .auth_manager
            .auth_for_provider(OPENAI_PROVIDER_ID)
            .unwrap()
            .api_key(),
        Some("sk-proj-first-test")
    );
    let accounts = openai_accounts(&home);
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0].label, "default");
    let reopened = account_picker(&home);
    assert!(render(&reopened, 16).contains("> 1. OpenAI · default"));
}

#[test]
fn current_provider_first_and_shortcut_uses_the_row_provider() {
    let home = saved_openai_accounts();
    login_with_provider_api_key(home.path(), "moonshotai", "sk-meteredtest", STORE).unwrap();
    let moonshot = widget_at(&home, &built_in_model_providers(), "moonshotai", None);
    let text = render(&moonshot, 16);
    assert!(text.contains("> 1. Moonshot AI · default"), "{text}");
    assert!(text.contains("API key (current) · moonshotai"), "{text}");

    let mut widget = account_picker(&home);
    let text = render(&widget, 16);
    assert!(text.contains("3. Moonshot AI · default"), "{text}");
    assert_eq!(text.matches("(current)").count(), 1);
    widget.handle_key_event(KeyCode::Char('3').into());
    assert_eq!(
        widget.completion(),
        Some(AccountsCompletion::ConnectedProvider {
            provider_id: "moonshotai".into()
        })
    );
    assert_eq!(openai_accounts(&home)[0].label, "api-key");
}

#[test]
fn add_and_escape_keep_saved_logins_out_of_the_new_login_menu() {
    let home = saved_openai_accounts();
    let mut widget = widget_at(&home, &openai_providers(), OPENAI_PROVIDER_ID, None);
    widget.handle_key_event(KeyCode::Up.into());
    assert!(render(&widget, 12).contains("> + Add account"));
    widget.handle_key_event(KeyCode::Enter.into());
    assert_matches!(widget.sign_in_state(), SignInState::PickProvider);
    assert!(!widget.should_close_on_escape());
    widget.handle_key_event(KeyCode::Enter.into());
    assert_eq!(
        widget.displayed_sign_in_options(),
        [
            SignInOption::ChatGpt,
            SignInOption::DeviceCode,
            SignInOption::ApiKey
        ]
    );
    widget.handle_key_event(KeyCode::Esc.into());
    widget.handle_key_event(KeyCode::Esc.into());
    assert_matches!(widget.sign_in_state(), SignInState::PickAccount);
    assert!(widget.should_close_on_escape());
    assert!(widget.completion().is_none());
    assert_eq!(openai_accounts(&home)[0].label, "api-key");
}

#[test]
fn chatgpt_switch_respects_policy_and_never_displays_tokens() {
    let home = saved_openai_accounts();
    let providers = built_in_model_providers();
    let forced = Some(ForcedLoginMethod::Chatgpt);
    let empty = widget_at(&home, &providers, OPENAI_PROVIDER_ID, forced);
    assert_matches!(empty.sign_in_state(), SignInState::PickProvider);
    assert!(empty.should_close_on_escape());
    assert!(!render(&empty, 16).contains("API key"));
    save_provider_login(
        home.path(),
        OPENAI_PROVIDER_ID,
        Some("personal"),
        ProviderAuthRecord {
            auth_mode: Some(chaos_ipc::api::AuthMode::Chatgpt),
            credential_subject: None,
            api_key: None,
            tokens: Some(TokenData {
                id_token: parse_chatgpt_jwt_claims("test.e30.test").unwrap(),
                access_token: "test-access".into(),
                refresh_token: "test-refresh".into(),
                account_id: None,
            }),
            last_refresh: Some(jiff::Timestamp::now()),
        },
        STORE,
    )
    .unwrap();
    let mut widget = widget_at(&home, &providers, OPENAI_PROVIDER_ID, forced);
    let text = render(&widget, 16);
    assert!(text.contains("ChatGPT · openai"));
    assert!(!text.contains("API key"));
    assert!(!text.contains("test-"));
    widget.forced_chatgpt_workspace_id = Some("restricted".into());
    widget.handle_key_event(KeyCode::Enter.into());
    assert!(widget.completion().is_none());
    assert!(render(&widget, 16).contains("workspace"));
    widget.forced_chatgpt_workspace_id = None;
    widget.handle_key_event(KeyCode::Enter.into());
    assert_matches!(widget.sign_in_state(), SignInState::ChatGptSuccess);
    assert_eq!(
        widget.completion(),
        Some(AccountsCompletion::ConnectedProvider {
            provider_id: OPENAI_PROVIDER_ID.into()
        })
    );
    assert_eq!(openai_accounts(&home)[0].label, "personal");
}

#[test]
fn scrolling_keeps_the_selection_and_add_action_visible_and_rechecks_a_removed_row() {
    let home = TempDir::new().unwrap();
    for i in 0..12 {
        login_with_provider_api_key_account(
            home.path(),
            OPENAI_PROVIDER_ID,
            Some(&format!("work-{i:02}")),
            &format!("sk-proj-test-{i}"),
            STORE,
        )
        .unwrap();
    }
    let mut widget = account_picker(&home);
    for _ in 0..11 {
        widget.handle_key_event(KeyCode::Char('j').into());
    }
    let text = render(&widget, 10);
    assert!(text.contains("> 12. OpenAI · work-11"), "{text}");
    assert!(text.contains("+ Add account"));
    assert!(
        disconnect_provider_account_label(home.path(), OPENAI_PROVIDER_ID, "work-11", STORE)
            .unwrap()
    );
    widget.handle_key_event(KeyCode::Enter.into());
    assert!(widget.completion().is_none());
    assert!(render(&widget, 10).contains("Could not switch"));
    assert_eq!(openai_accounts(&home)[0].label, "work-00");
}
