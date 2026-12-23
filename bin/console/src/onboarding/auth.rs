#![allow(clippy::unwrap_used)]

use chaos_ipc::product::OS_NAME;
use chaos_kern::AuthManager;
use chaos_kern::ModelProviderInfo;
use chaos_kern::ProviderAuthMethod;
use chaos_kern::auth::AuthCredentialsStoreMode;
use chaos_kern::auth::CLIENT_ID;
use chaos_kern::auth::login_with_provider_api_key;
use chaos_kern::auth::read_openai_api_key_from_env;
use chaos_pam::DeviceCode;
use chaos_pam::LoginFlowCancel;
use chaos_pam::LoginFlowHandle;
use chaos_pam::LoginFlowMode;
use chaos_pam::LoginFlowUpdate;
use chaos_pam::ServerOptions;
use chaos_pam::XaiDeviceCode;
use chaos_pam::XaiDeviceCodeOptions;
use chaos_pam::complete_xai_device_code_login;
use chaos_pam::request_xai_device_code;
use chaos_pam::spawn_login_flow;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
use ratatui::prelude::Widget;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Block;
use ratatui::widgets::BorderType;
use ratatui::widgets::Borders;
use ratatui::widgets::Paragraph;
use ratatui::widgets::WidgetRef;
use ratatui::widgets::Wrap;

use chaos_ipc::config_types::ForcedLoginMethod;
use chaos_kern::auth::AuthMode;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::task::AbortHandle;

use crate::onboarding::onboarding_screen::KeyboardHandler;
use crate::onboarding::onboarding_screen::StepStateProvider;
use crate::shimmer::shimmer_spans;
use crate::tui::FrameRequester;

/// Marks buffer cells that have cyan+underlined style as an OSC 8 hyperlink.
///
/// Terminal emulators recognise the OSC 8 escape sequence and treat the entire
/// marked region as a single clickable link, regardless of row wrapping.  This
/// is necessary because ratatui's cell-based rendering emits `MoveTo` at every
/// row boundary, which breaks normal terminal URL detection for long URLs that
/// wrap across multiple rows.
pub(crate) fn mark_url_hyperlink(buf: &mut Buffer, area: Rect, url: &str) {
    // Sanitize: strip any characters that could break out of the OSC 8
    // sequence (ESC or BEL) to prevent terminal escape injection from a
    // malformed or compromised upstream URL.
    let safe_url: String = url
        .chars()
        .filter(|&c| c != '\x1B' && c != '\x07')
        .collect();
    if safe_url.is_empty() {
        return;
    }

    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            // Only mark cells that carry the URL's distinctive style.
            // Use theme::accent_color() so this keeps working when the palette
            // maps "cyan" to a non-standard color (e.g. LightGreen on the
            // green phosphor theme).
            if cell.fg != crate::theme::accent_color()
                || !cell.modifier.contains(Modifier::UNDERLINED)
            {
                continue;
            }
            let sym = cell.symbol().to_string();
            if sym.trim().is_empty() {
                continue;
            }
            cell.set_symbol(&format!("\x1B]8;;{safe_url}\x07{sym}\x1B]8;;\x07"));
        }
    }
}
use std::path::PathBuf;

use super::onboarding_screen::StepState;

mod headless_chatgpt_login;
mod lifecycle;
use lifecycle::SignIn;

#[derive(Clone)]
pub(crate) enum SignInState {
    PickProvider,
    PickMode,
    ChatGptContinueInBrowser(ContinueInBrowserState),
    ChatGptDeviceCode(ContinueWithDeviceCodeState),
    XaiDeviceCode(XaiDeviceCodeLoginState),
    ChatGptSuccessMessage,
    ChatGptSuccess,
    ApiKeyEntry(ApiKeyInputState),
    ApiKeyConfigured(AccountProvider),
}

/// Renders one numbered picker entry: a title line and an indented description,
/// styled according to whether the entry is highlighted.
fn numbered_item_lines(
    idx: usize,
    selected: bool,
    title: &str,
    description: &str,
) -> Vec<Line<'static>> {
    let title_line = if selected {
        Line::from(vec![
            format!("> {}. ", idx + 1).cyan().dim(),
            title.to_string().cyan(),
        ])
    } else {
        format!("  {}. {title}", idx + 1).into()
    };
    let description_line = if selected {
        Line::from(format!("     {description}"))
            .fg(crate::theme::accent_color())
            .add_modifier(Modifier::DIM)
    } else {
        Line::from(format!("     {description}"))
            .style(Style::default().add_modifier(Modifier::DIM))
    };
    vec![title_line, description_line]
}

fn push_error_line(lines: &mut Vec<Line<'static>>, error: Option<String>) {
    if let Some(error) = error {
        lines.push("".into());
        lines.push(error.red().into());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AccountsCompletion {
    ConnectedProvider { provider_id: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignInOption {
    ChatGpt,
    DeviceCode,
    XaiAccount,
    ApiKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccountProvider {
    id: String,
    display_name: String,
    env_key: Option<String>,
    env_key_instructions: Option<String>,
    supports_chatgpt_account: bool,
    supports_xai_account: bool,
    supports_api_key: bool,
}

const API_KEY_DISABLED_MESSAGE: &str = "API key connection is disabled.";

#[derive(Clone, Default)]
pub(crate) struct ApiKeyInputState {
    provider: Option<AccountProvider>,
    value: String,
    prepopulated_from_env: bool,
}

#[derive(Clone)]
/// Used to manage the lifecycle of the spawned browser sign-in flow and ensure it gets cleaned up.
pub(crate) struct ContinueInBrowserState {
    auth_url: String,
    cancel: Option<LoginFlowCancel>,
}

#[derive(Clone)]
pub(crate) struct ContinueWithDeviceCodeState {
    device_code: Option<DeviceCode>,
    cancel: Option<LoginFlowCancel>,
}

#[derive(Clone)]
pub(crate) struct XaiDeviceCodeLoginState {
    pub(super) device_code: Option<XaiDeviceCode>,
    cancel: Option<XaiLoginCancel>,
}

#[derive(Clone)]
struct XaiLoginCancel {
    cancelled: Arc<AtomicBool>,
    abort: AbortHandle,
}

impl XaiLoginCancel {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.abort.abort();
    }
}

impl KeyboardHandler for AccountsWidget {
    fn handle_key_event(&mut self, key_event: KeyEvent) {
        if self.handle_api_key_entry_key_event(&key_event) {
            return;
        }

        match key_event.code {
            KeyCode::Up | KeyCode::Char('k') => {
                let sign_in_state = self.sign_in_state();
                if matches!(sign_in_state, SignInState::PickProvider) {
                    self.move_provider_highlight(-1);
                } else {
                    self.move_highlight(/*delta*/ -1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let sign_in_state = self.sign_in_state();
                if matches!(sign_in_state, SignInState::PickProvider) {
                    self.move_provider_highlight(1);
                } else {
                    self.move_highlight(/*delta*/ 1);
                }
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if matches!(self.sign_in_state(), SignInState::PickProvider) {
                    self.select_provider_by_index(index);
                } else {
                    self.select_option_by_index(index);
                }
            }
            KeyCode::Enter => {
                let sign_in_state = self.sign_in_state();
                match sign_in_state {
                    SignInState::PickProvider => {
                        self.open_selected_provider();
                    }
                    SignInState::PickMode => {
                        self.handle_sign_in_option(self.highlighted_mode);
                    }
                    SignInState::ChatGptSuccessMessage => {
                        self.sign_in_state
                            .write()
                            .unwrap()
                            .transition(SignInState::ChatGptSuccess);
                    }
                    _ => {}
                }
            }
            KeyCode::Esc => {
                tracing::info!("Esc pressed");
                let mut sign_in_state = self.sign_in_state.write().unwrap();
                match sign_in_state.snapshot() {
                    SignInState::ChatGptContinueInBrowser(_)
                    | SignInState::ChatGptDeviceCode(_)
                    | SignInState::XaiDeviceCode(_)
                    | SignInState::ApiKeyEntry(_) => {
                        self.login_generation.fetch_add(1, Ordering::SeqCst);
                        sign_in_state.transition(self.back_destination_for_selected_provider());
                        drop(sign_in_state);
                        self.request_frame.schedule_frame();
                    }
                    SignInState::PickMode => {
                        sign_in_state.transition(SignInState::PickProvider);
                        drop(sign_in_state);
                        self.request_frame.schedule_frame();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn handle_paste(&mut self, pasted: String) {
        let _ = self.handle_api_key_entry_paste(pasted);
    }
}

#[derive(Clone)]
pub(crate) struct AccountsWidget {
    pub request_frame: FrameRequester,
    pub highlighted_provider: usize,
    pub highlighted_mode: SignInOption,
    pub error: Arc<RwLock<Option<String>>>,
    pub sign_in_state: Arc<RwLock<SignIn>>,
    login_generation: Arc<AtomicU64>,
    pub chaos_home: PathBuf,
    pub cli_auth_credentials_store_mode: AuthCredentialsStoreMode,
    pub auth_manager: Arc<AuthManager>,
    pub forced_chatgpt_workspace_id: Option<String>,
    pub animations_enabled: bool,
    pub providers: Vec<AccountProvider>,
    pub selected_provider_id: Arc<RwLock<Option<String>>>,
}

impl AccountsWidget {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        request_frame: FrameRequester,
        chaos_home: PathBuf,
        cli_auth_credentials_store_mode: AuthCredentialsStoreMode,
        auth_manager: Arc<AuthManager>,
        model_providers: &std::collections::HashMap<String, ModelProviderInfo>,
        forced_chatgpt_workspace_id: Option<String>,
        forced_login_method: Option<ForcedLoginMethod>,
        animations_enabled: bool,
    ) -> Self {
        let providers = Self::build_connectable_providers(model_providers, forced_login_method);
        Self {
            request_frame,
            highlighted_provider: 0,
            highlighted_mode: SignInOption::ChatGpt,
            error: Arc::new(RwLock::new(None)),
            sign_in_state: Arc::new(RwLock::new(SignIn::default())),
            login_generation: Arc::new(AtomicU64::new(0)),
            chaos_home,
            cli_auth_credentials_store_mode,
            auth_manager,
            forced_chatgpt_workspace_id,
            animations_enabled,
            providers,
            selected_provider_id: Arc::new(RwLock::new(None)),
        }
    }

    pub(crate) fn sign_in_state(&self) -> SignInState {
        self.sign_in_state.read().unwrap().snapshot()
    }

    pub(crate) fn completion(&self) -> Option<AccountsCompletion> {
        match self.sign_in_state() {
            SignInState::ChatGptSuccess => {
                self.selected_provider()
                    .map(|provider| AccountsCompletion::ConnectedProvider {
                        provider_id: provider.id,
                    })
            }
            SignInState::ApiKeyConfigured(provider) => {
                Some(AccountsCompletion::ConnectedProvider {
                    provider_id: provider.id,
                })
            }
            _ => None,
        }
    }

    pub(crate) fn should_close_on_escape(&self) -> bool {
        matches!(
            self.sign_in_state(),
            SignInState::PickProvider
                | SignInState::ChatGptSuccess
                | SignInState::ApiKeyConfigured(_)
        )
    }

    fn back_destination_for_selected_provider(&self) -> SignInState {
        let option_count = self
            .selected_provider()
            .map(|provider| self.provider_sign_in_options(&provider).len())
            .unwrap_or_default();
        if option_count <= 1 {
            SignInState::PickProvider
        } else {
            SignInState::PickMode
        }
    }

    fn set_error(&self, error: Option<String>) {
        *self.error.write().unwrap() = error;
    }

    fn error_message(&self) -> Option<String> {
        self.error.read().unwrap().clone()
    }

    fn build_connectable_providers(
        model_providers: &std::collections::HashMap<String, ModelProviderInfo>,
        forced_login_method: Option<ForcedLoginMethod>,
    ) -> Vec<AccountProvider> {
        let mut providers = model_providers
            .iter()
            .filter_map(|(id, provider)| {
                let supports_chatgpt_account = provider
                    .supports_auth_method(ProviderAuthMethod::ChatgptAccount)
                    && !matches!(forced_login_method, Some(ForcedLoginMethod::Api));
                let supports_xai_account = provider
                    .supports_auth_method(ProviderAuthMethod::XaiAccount)
                    && !matches!(forced_login_method, Some(ForcedLoginMethod::Api));
                let supports_api_key = provider.supports_auth_method(ProviderAuthMethod::ApiKey)
                    && !matches!(forced_login_method, Some(ForcedLoginMethod::Chatgpt));
                if !supports_chatgpt_account && !supports_xai_account && !supports_api_key {
                    return None;
                }
                Some(AccountProvider {
                    id: id.clone(),
                    display_name: provider.name.clone(),
                    env_key: provider.env_key.clone(),
                    env_key_instructions: provider.env_key_instructions.clone(),
                    supports_chatgpt_account,
                    supports_xai_account,
                    supports_api_key,
                })
            })
            .collect::<Vec<_>>();
        providers.sort_by(|a, b| a.display_name.cmp(&b.display_name));
        providers
    }

    fn selected_provider(&self) -> Option<AccountProvider> {
        let selected = self.selected_provider_id.read().unwrap().clone();
        if let Some(selected) = selected {
            return self.providers.iter().find(|p| p.id == selected).cloned();
        }
        self.providers.get(self.highlighted_provider).cloned()
    }

    fn set_selected_provider(&self, provider: &AccountProvider) {
        *self.selected_provider_id.write().unwrap() = Some(provider.id.clone());
    }

    fn is_api_login_allowed(&self) -> bool {
        self.selected_provider()
            .map(|provider| provider.supports_api_key)
            .unwrap_or(false)
    }

    fn is_chatgpt_login_allowed(&self) -> bool {
        self.selected_provider()
            .map(|provider| provider.supports_chatgpt_account)
            .unwrap_or(false)
    }

    fn is_xai_login_allowed(&self) -> bool {
        self.selected_provider()
            .map(|provider| provider.supports_xai_account)
            .unwrap_or(false)
    }

    fn provider_sign_in_options(&self, provider: &AccountProvider) -> Vec<SignInOption> {
        let mut options = Vec::new();
        if provider.supports_chatgpt_account {
            options.push(SignInOption::ChatGpt);
            options.push(SignInOption::DeviceCode);
        }
        if provider.supports_xai_account {
            options.push(SignInOption::XaiAccount);
        }
        if provider.supports_api_key {
            options.push(SignInOption::ApiKey);
        }
        options
    }

    fn displayed_sign_in_options(&self) -> Vec<SignInOption> {
        self.selected_provider()
            .map(|provider| self.provider_sign_in_options(&provider))
            .unwrap_or_default()
    }

    fn selectable_sign_in_options(&self) -> Vec<SignInOption> {
        self.displayed_sign_in_options()
    }

    fn move_highlight(&mut self, delta: isize) {
        let options = self.selectable_sign_in_options();
        if options.is_empty() {
            return;
        }

        let current_index = options
            .iter()
            .position(|option| *option == self.highlighted_mode)
            .unwrap_or(0);
        let next_index =
            (current_index as isize + delta).rem_euclid(options.len() as isize) as usize;
        let next_option = options[next_index];
        if self.highlighted_mode != next_option {
            self.highlighted_mode = next_option;
            self.request_frame.schedule_frame();
        }
    }

    fn move_provider_highlight(&mut self, delta: isize) {
        if self.providers.is_empty() {
            return;
        }
        let len = self.providers.len() as isize;
        self.highlighted_provider =
            (self.highlighted_provider as isize + delta).rem_euclid(len) as usize;
        self.request_frame.schedule_frame();
    }

    fn select_provider_by_index(&mut self, index: usize) {
        if let Some(provider) = self.providers.get(index).cloned() {
            self.highlighted_provider = index;
            self.open_provider(provider);
        }
    }

    fn open_selected_provider(&mut self) {
        self.select_provider_by_index(self.highlighted_provider);
    }

    fn open_provider(&mut self, provider: AccountProvider) {
        self.set_selected_provider(&provider);
        let options = self.provider_sign_in_options(&provider);
        if options.len() == 1 {
            self.highlighted_mode = options[0];
            self.handle_sign_in_option(options[0]);
            return;
        }
        self.highlighted_mode = options.first().copied().unwrap_or(SignInOption::ApiKey);
        self.sign_in_state
            .write()
            .unwrap()
            .transition(SignInState::PickMode);
        self.set_error(None);
        self.request_frame.schedule_frame();
    }

    fn select_option_by_index(&mut self, index: usize) {
        let options = self.displayed_sign_in_options();
        if let Some(option) = options.get(index).copied() {
            self.highlighted_mode = option;
            self.handle_sign_in_option(option);
        }
    }

    fn handle_sign_in_option(&mut self, option: SignInOption) {
        match option {
            SignInOption::ChatGpt => {
                if self.is_chatgpt_login_allowed() {
                    self.start_chatgpt_account_connection();
                }
            }
            SignInOption::DeviceCode => {
                if self.is_chatgpt_login_allowed() {
                    self.start_device_code_connection();
                }
            }
            SignInOption::XaiAccount => {
                if self.is_xai_login_allowed() {
                    self.start_xai_account_connection();
                }
            }
            SignInOption::ApiKey => {
                if self.is_api_login_allowed() {
                    self.start_api_key_entry();
                } else {
                    self.disallow_api_login();
                }
            }
        }
    }

    fn disallow_api_login(&mut self) {
        self.highlighted_mode = self
            .displayed_sign_in_options()
            .into_iter()
            .find(|option| *option != SignInOption::ApiKey)
            .unwrap_or(SignInOption::ChatGpt);
        self.set_error(Some(API_KEY_DISABLED_MESSAGE.to_string()));
        self.sign_in_state
            .write()
            .unwrap()
            .transition(SignInState::PickMode);
        self.request_frame.schedule_frame();
    }

    fn render_pick_provider(&self, area: Rect, buf: &mut Buffer) {
        let error = self.error_message();
        let error_lines = usize::from(error.is_some()) * 2;
        let base_reserved_lines = 4 + error_lines;
        let mut max_visible_providers =
            (area.height.saturating_sub(base_reserved_lines as u16) as usize / 3).max(1);
        let show_window_hint = self.providers.len() > max_visible_providers;
        if show_window_hint {
            max_visible_providers =
                (area.height.saturating_sub((base_reserved_lines + 1) as u16) as usize / 3).max(1);
        }

        let max_start = self.providers.len().saturating_sub(max_visible_providers);
        let mut start = self
            .highlighted_provider
            .saturating_sub(max_visible_providers.saturating_sub(1) / 2);
        start = start.min(max_start);
        let end = (start + max_visible_providers).min(self.providers.len());

        let mut lines: Vec<Line> = vec![
            Line::from(vec![
                "  ".into(),
                "Choose a provider account to connect".into(),
            ]),
            "".into(),
        ];
        for (idx, provider) in self
            .providers
            .iter()
            .enumerate()
            .skip(start)
            .take(end.saturating_sub(start))
        {
            let selected = self.highlighted_provider == idx;
            let title = format!(
                "{} {}",
                provider.display_name,
                if provider.id == "openai" {
                    "(ChatGPT or API key)"
                } else {
                    ""
                }
            )
            .trim()
            .to_string();
            let description = match (
                provider.supports_chatgpt_account,
                provider.supports_xai_account,
                provider.supports_api_key,
            ) {
                (true, _, true) => "ChatGPT account or API key",
                (true, _, false) => "ChatGPT account",
                (false, true, true) => "xAI account or API key",
                (false, true, false) => "xAI account",
                _ => "API key",
            };
            lines.extend(numbered_item_lines(idx, selected, &title, description));
            lines.push("".into());
        }
        if show_window_hint {
            lines.push(
                format!(
                    "  Showing {}-{} of {} providers",
                    start + 1,
                    end,
                    self.providers.len()
                )
                .dim()
                .into(),
            );
        }
        lines.push("  Use ↑/↓ (or j/k) to choose".dim().into());
        lines.push(
            "  Press Enter to continue, or 1–9 for a shortcut"
                .dim()
                .into(),
        );
        push_error_line(&mut lines, error);

        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }

    fn render_pick_mode(&self, area: Rect, buf: &mut Buffer) {
        let provider = self.selected_provider();
        let provider_label = provider
            .as_ref()
            .map(|provider| provider.display_name.as_str())
            .unwrap_or("provider");
        let mut lines: Vec<Line> = vec![
            Line::from(vec![
                "  ".into(),
                format!("Choose how to connect {provider_label}").into(),
            ]),
            Line::from(vec![
                "  ".into(),
                "Account connections are provider-specific.".into(),
            ]),
            "".into(),
        ];

        let create_mode_item = |idx: usize,
                                selected_mode: SignInOption,
                                text: &str,
                                description: &str|
         -> Vec<Line<'static>> {
            numbered_item_lines(
                idx,
                self.highlighted_mode == selected_mode,
                text,
                description,
            )
        };

        let chatgpt_description = if !self.is_chatgpt_login_allowed() {
            "ChatGPT account connection is unavailable"
        } else {
            "Usage included with Plus, Pro, Business, and Enterprise plans"
        };
        let device_code_description = "Sign in from another device with a one-time code";

        for (idx, option) in self.displayed_sign_in_options().into_iter().enumerate() {
            match option {
                SignInOption::ChatGpt => {
                    lines.extend(create_mode_item(
                        idx,
                        option,
                        "Connect ChatGPT account",
                        chatgpt_description,
                    ));
                }
                SignInOption::DeviceCode => {
                    lines.extend(create_mode_item(
                        idx,
                        option,
                        "Connect with Device Code",
                        device_code_description,
                    ));
                }
                SignInOption::XaiAccount => {
                    let label = provider
                        .as_ref()
                        .map(|provider| format!("Connect {} account", provider.display_name))
                        .unwrap_or_else(|| "Connect xAI account".to_string());
                    let description = if self.is_xai_login_allowed() {
                        "Usage included with your X or xAI subscription"
                    } else {
                        "xAI account connection is unavailable"
                    };
                    lines.extend(create_mode_item(idx, option, &label, description));
                }
                SignInOption::ApiKey => {
                    let provider_api_key_label = provider
                        .as_ref()
                        .map(|provider| format!("Provide {} API key", provider.display_name))
                        .unwrap_or_else(|| "Provide API key".to_string());
                    lines.extend(create_mode_item(
                        idx,
                        option,
                        &provider_api_key_label,
                        "Pay for what you use",
                    ));
                }
            }
            lines.push("".into());
        }

        lines.push("  Use ↑/↓ (or j/k) to choose".dim().into());
        lines.push("  Press Enter to continue".dim().into());
        lines.push("  Press Esc to go back".dim().into());
        push_error_line(&mut lines, self.error_message());

        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }

    fn render_continue_in_browser(&self, area: Rect, buf: &mut Buffer) {
        let mut spans = vec!["  ".into()];
        if self.animations_enabled {
            // Schedule a follow-up frame to keep the shimmer animation going.
            self.request_frame
                .schedule_frame_in(std::time::Duration::from_millis(100));
            spans.extend(shimmer_spans("Finish signing in via your browser"));
        } else {
            spans.push("Finish signing in via your browser".into());
        }
        let mut lines = vec![spans.into(), "".into()];

        let sign_in_state = self.sign_in_state();
        let auth_url = if let SignInState::ChatGptContinueInBrowser(state) = &sign_in_state
            && !state.auth_url.is_empty()
        {
            lines.push("  If the link doesn't open automatically, open the following link to authenticate:".into());
            lines.push("".into());
            lines.push(Line::from(vec![
                "  ".into(),
                state.auth_url.as_str().cyan().underlined(),
            ]));
            lines.push("".into());
            lines.push(Line::from(vec![
                "  On a remote or headless machine? Press Esc and choose ".into(),
                "Sign in with Device Code".cyan(),
                ".".into(),
            ]));
            lines.push("".into());
            Some(state.auth_url.clone())
        } else {
            None
        };

        lines.push("  Press Esc to cancel".dim().into());
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area, buf);

        // Wrap cyan+underlined URL cells with OSC 8 so the terminal treats
        // the entire region as a single clickable hyperlink.
        if let Some(url) = &auth_url {
            mark_url_hyperlink(buf, area, url);
        }
    }

    fn render_chatgpt_success_message(&self, area: Rect, buf: &mut Buffer) {
        let lines = vec![
            "✓ Authenticated".fg(crate::theme::success_color()).into(),
            "".into(),
            "  Before you proceed:".into(),
            "".into(),
            "  Tools:        none destructive by default.".into(),
            "  Permissions:  none granted by default.".into(),
            "  Mistakes:     yours, not the model's.".into(),
            "".into(),
            "  Every tool the model sees, you mounted.".dim().into(),
            "  Every action it takes, you permitted.".dim().into(),
            "  The harness warns. It does not intervene.".dim().into(),
            "".into(),
            "  Press Enter to continue"
                .fg(crate::theme::accent_color())
                .into(),
        ];

        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }

    fn render_chatgpt_success(&self, area: Rect, buf: &mut Buffer) {
        let account_label = match self.selected_provider() {
            Some(provider)
                if provider.supports_xai_account && !provider.supports_chatgpt_account =>
            {
                format!("your {} account", provider.display_name)
            }
            _ => "your ChatGPT account".to_string(),
        };
        let lines = vec![
            format!("✓ Signed in with {account_label}")
                .fg(crate::theme::success_color())
                .into(),
        ];

        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }

    fn render_api_key_configured(&self, area: Rect, buf: &mut Buffer, provider: &AccountProvider) {
        let lines = vec![
            format!("✓ {} API key configured", provider.display_name)
                .fg(crate::theme::success_color())
                .into(),
            "".into(),
            format!(
                "  {OS_NAME} will use your stored {} credentials for this provider.",
                provider.display_name
            )
            .into(),
        ];

        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }

    fn render_api_key_entry(&self, area: Rect, buf: &mut Buffer, state: &ApiKeyInputState) {
        let provider_name = state
            .provider
            .as_ref()
            .map(|provider| provider.display_name.as_str())
            .unwrap_or("provider");
        let mut intro_lines: Vec<Line> = vec![
            Line::from(vec![
                "> ".into(),
                format!("Use your own {provider_name} API key").bold(),
            ]),
            "".into(),
            "  Paste or type your API key below. It will be stored locally in auth.json.".into(),
            "".into(),
        ];
        if let Some(instructions) = state
            .provider
            .as_ref()
            .and_then(|provider| provider.env_key_instructions.as_deref())
        {
            intro_lines.push(format!("  {instructions}").into());
            intro_lines.push("".into());
        }
        if state.prepopulated_from_env {
            if let Some(provider) = state.provider.as_ref()
                && let Some(env_key) = provider.env_key.as_deref()
            {
                intro_lines.push(format!("  Detected {env_key} environment variable.").into());
            }
            intro_lines.push(
                "  Paste a different key if you prefer to use another account."
                    .dim()
                    .into(),
            );
            intro_lines.push("".into());
        }
        let intro = Paragraph::new(intro_lines).wrap(Wrap { trim: false });
        let mut footer_lines: Vec<Line> = vec![
            "  Press Enter to save".dim().into(),
            "  Press Esc to go back".dim().into(),
        ];
        push_error_line(&mut footer_lines, self.error_message());
        let footer = Paragraph::new(footer_lines).wrap(Wrap { trim: false });
        let footer_height = footer
            .line_count(area.width)
            .min(usize::from(area.height.saturating_sub(3))) as u16;
        let intro_height = intro
            .line_count(area.width)
            .min(usize::from(area.height.saturating_sub(3 + footer_height)))
            as u16;
        let [intro_area, input_area, footer_area] = Layout::vertical([
            Constraint::Length(intro_height),
            Constraint::Length(3),
            Constraint::Min(footer_height),
        ])
        .areas(area);
        intro.render(intro_area, buf);

        let content_line: Line = if state.value.is_empty() {
            vec!["Paste or type your API key".dim()].into()
        } else {
            Line::from(state.value.clone())
        };
        Paragraph::new(content_line)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .title(format!("{provider_name} API key"))
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(crate::theme::accent_color())),
            )
            .render(input_area, buf);

        footer.render(footer_area, buf);
    }

    fn handle_api_key_entry_key_event(&mut self, key_event: &KeyEvent) -> bool {
        let mut should_save: Option<String> = None;
        let mut should_request_frame = false;
        let api_key_escape_destination = self.back_destination_for_selected_provider();

        {
            let mut guard = self.sign_in_state.write().unwrap();
            if let Some(state) = guard.key_mut() {
                match key_event.code {
                    KeyCode::Esc => {
                        guard.transition(api_key_escape_destination);
                        self.set_error(None);
                        should_request_frame = true;
                    }
                    KeyCode::Enter => {
                        let trimmed = state.value.trim().to_string();
                        if trimmed.is_empty() {
                            self.set_error(Some("API key cannot be empty".to_string()));
                            should_request_frame = true;
                        } else {
                            should_save = Some(trimmed);
                        }
                    }
                    KeyCode::Backspace => {
                        if state.prepopulated_from_env {
                            state.value.clear();
                            state.prepopulated_from_env = false;
                        } else {
                            state.value.pop();
                        }
                        self.set_error(None);
                        should_request_frame = true;
                    }
                    KeyCode::Char(c)
                        if key_event.kind == KeyEventKind::Press
                            && !key_event.modifiers.contains(KeyModifiers::SUPER)
                            && !key_event.modifiers.contains(KeyModifiers::CONTROL)
                            && !key_event.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        if state.prepopulated_from_env {
                            state.value.clear();
                            state.prepopulated_from_env = false;
                        }
                        state.value.push(c);
                        self.set_error(None);
                        should_request_frame = true;
                    }
                    _ => {}
                }
                // handled; let guard drop before potential save
            } else {
                return false;
            }
        }

        if let Some(api_key) = should_save {
            self.save_api_key(api_key);
        } else if should_request_frame {
            self.request_frame.schedule_frame();
        }
        true
    }

    fn handle_api_key_entry_paste(&mut self, pasted: String) -> bool {
        let trimmed = pasted.trim();
        if trimmed.is_empty() {
            return false;
        }

        let mut guard = self.sign_in_state.write().unwrap();
        if let Some(state) = guard.key_mut() {
            if state.prepopulated_from_env {
                state.value = trimmed.to_string();
                state.prepopulated_from_env = false;
            } else {
                state.value.push_str(trimmed);
            }
            self.set_error(None);
        } else {
            return false;
        }

        drop(guard);
        self.request_frame.schedule_frame();
        true
    }

    /// Returns the provider the API-key flow should act on, or `None` after
    /// steering the UI back to whichever picker the user still owes an answer.
    fn provider_for_api_key_flow(&mut self) -> Option<AccountProvider> {
        if !self.is_api_login_allowed() {
            self.disallow_api_login();
            return None;
        }
        let provider = self.selected_provider();
        if provider.is_none() {
            self.set_error(Some("Choose a provider first.".to_string()));
            self.sign_in_state
                .write()
                .unwrap()
                .transition(SignInState::PickProvider);
            self.request_frame.schedule_frame();
        }
        provider
    }

    fn start_api_key_entry(&mut self) {
        self.begin_login_attempt();
        let Some(provider) = self.provider_for_api_key_flow() else {
            return;
        };
        self.set_error(None);
        let prefill_from_env = provider
            .env_key
            .as_deref()
            .and_then(|env_key| std::env::var(env_key).ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                (provider.id == "openai")
                    .then(read_openai_api_key_from_env)
                    .flatten()
            });
        let mut guard = self.sign_in_state.write().unwrap();
        match guard.key_mut() {
            Some(state) => {
                state.provider = Some(provider);
                if state.value.is_empty() {
                    if let Some(prefill) = prefill_from_env {
                        state.value = prefill;
                        state.prepopulated_from_env = true;
                    } else {
                        state.prepopulated_from_env = false;
                    }
                }
            }
            None => {
                guard.transition(SignInState::ApiKeyEntry(ApiKeyInputState {
                    provider: Some(provider),
                    value: prefill_from_env.clone().unwrap_or_default(),
                    prepopulated_from_env: prefill_from_env.is_some(),
                }));
            }
        }
        drop(guard);
        self.request_frame.schedule_frame();
    }

    fn save_api_key(&mut self, api_key: String) {
        let Some(provider) = self.provider_for_api_key_flow() else {
            return;
        };
        match login_with_provider_api_key(
            &self.chaos_home,
            &provider.id,
            &api_key,
            self.cli_auth_credentials_store_mode,
        ) {
            Ok(()) => {
                self.set_error(None);
                self.auth_manager.reload();
                self.sign_in_state
                    .write()
                    .unwrap()
                    .transition(SignInState::ApiKeyConfigured(provider));
            }
            Err(err) => {
                self.set_error(Some(format!("Failed to save API key: {err}")));
                let mut guard = self.sign_in_state.write().unwrap();
                if let Some(existing) = guard.key_mut() {
                    existing.provider = Some(provider.clone());
                    if existing.value.is_empty() {
                        existing.value.push_str(&api_key);
                    }
                    existing.prepopulated_from_env = false;
                } else {
                    guard.transition(SignInState::ApiKeyEntry(ApiKeyInputState {
                        provider: Some(provider),
                        value: api_key,
                        prepopulated_from_env: false,
                    }));
                }
            }
        }

        self.request_frame.schedule_frame();
    }

    fn handle_existing_chatgpt_connection(&mut self) -> bool {
        self.handle_existing_account_connection(AuthMode::Chatgpt)
    }

    fn handle_existing_account_connection(&mut self, auth_mode: AuthMode) -> bool {
        let Some(selected_provider_id) = self.selected_provider().map(|provider| provider.id)
        else {
            return false;
        };
        if self
            .auth_manager
            .auth_for_provider(&selected_provider_id)
            .as_ref()
            .is_some_and(|auth| auth.auth_mode() == auth_mode)
            && self
                .auth_manager
                .refresh_failure(&selected_provider_id)
                .is_none()
        {
            self.sign_in_state
                .write()
                .unwrap()
                .transition(SignInState::ChatGptSuccess);
            self.request_frame.schedule_frame();
            true
        } else {
            false
        }
    }

    fn chatgpt_server_options(&self) -> ServerOptions {
        ServerOptions::new(
            self.chaos_home.clone(),
            CLIENT_ID.to_string(),
            self.forced_chatgpt_workspace_id.clone(),
            self.cli_auth_credentials_store_mode,
        )
    }

    /// Kicks off the ChatGPT account flow and keeps the UI state consistent with the attempt.
    fn start_chatgpt_account_connection(&mut self) {
        self.begin_login_attempt();
        // If we're already connected with ChatGPT, don't start a new flow –
        // just proceed to the success message flow.
        if self.handle_existing_chatgpt_connection() {
            return;
        }

        self.set_error(None);
        let handle = spawn_login_flow(self.chatgpt_server_options(), LoginFlowMode::Browser);
        let cancel = handle.cancel_handle();
        self.sign_in_state
            .write()
            .unwrap()
            .transition(SignInState::ChatGptContinueInBrowser(
                ContinueInBrowserState {
                    auth_url: String::new(),
                    cancel: Some(cancel),
                },
            ));
        self.request_frame.schedule_frame();
        self.consume_chatgpt_account_flow(handle);
    }

    fn start_device_code_connection(&mut self) {
        self.begin_login_attempt();
        if self.handle_existing_chatgpt_connection() {
            return;
        }

        self.set_error(None);
        let mut opts = self.chatgpt_server_options();
        opts.open_browser = false;
        let handle = spawn_login_flow(
            opts,
            LoginFlowMode::DeviceCode {
                allow_browser_fallback: true,
            },
        );
        let cancel = handle.cancel_handle();
        self.sign_in_state
            .write()
            .unwrap()
            .transition(SignInState::ChatGptDeviceCode(
                ContinueWithDeviceCodeState {
                    device_code: None,
                    cancel: Some(cancel),
                },
            ));
        self.request_frame.schedule_frame();
        self.consume_chatgpt_account_flow(handle);
    }

    fn start_xai_account_connection(&mut self) {
        self.begin_login_attempt();
        if self.handle_existing_account_connection(AuthMode::Xai) {
            return;
        }

        self.set_error(None);
        self.sign_in_state
            .write()
            .unwrap()
            .transition(SignInState::XaiDeviceCode(XaiDeviceCodeLoginState {
                device_code: None,
                cancel: None,
            }));
        self.request_frame.schedule_frame();

        let opts = XaiDeviceCodeOptions::new(
            self.chaos_home.clone(),
            self.cli_auth_credentials_store_mode,
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let sign_in_state = Arc::downgrade(&self.sign_in_state);
        let error = self.error.clone();
        let request_frame = self.request_frame.clone();
        let auth_manager = self.auth_manager.clone();
        let fallback_state = self.back_destination_for_selected_provider();
        let task_cancelled = cancelled.clone();
        let generation = self.login_generation.load(Ordering::SeqCst);
        let login_generation = self.login_generation.clone();

        let join = tokio::spawn(async move {
            let is_cancelled = || {
                task_cancelled.load(Ordering::SeqCst)
                    || login_generation.load(Ordering::SeqCst) != generation
            };
            let fail = |message: String| {
                let Some(sign_in_state) = sign_in_state.upgrade() else {
                    return;
                };
                let mut state = sign_in_state.write().unwrap();
                if is_cancelled() {
                    return;
                }
                *error.write().unwrap() = Some(message);
                state.transition(fallback_state.clone());
                request_frame.schedule_frame();
            };

            let device_code = match request_xai_device_code(&opts).await {
                Ok(device_code) => device_code,
                Err(err) => {
                    fail(format!("Failed to start xAI device authorization: {err}"));
                    return;
                }
            };

            {
                // A cancelled login has already moved the state elsewhere.
                let Some(sign_in_state) = sign_in_state.upgrade() else {
                    return;
                };
                let mut guard = sign_in_state.write().unwrap();
                if is_cancelled() {
                    return;
                }
                let Some(state) = guard.xai_mut() else {
                    return;
                };
                state.device_code = Some(device_code.clone());
            }
            request_frame.schedule_frame();

            match complete_xai_device_code_login(opts, device_code).await {
                Ok(()) => {
                    let Some(sign_in_state) = sign_in_state.upgrade() else {
                        return;
                    };
                    let mut state = sign_in_state.write().unwrap();
                    if is_cancelled() {
                        return;
                    }
                    *error.write().unwrap() = None;
                    auth_manager.reload();
                    state.transition(SignInState::ChatGptSuccessMessage);
                    request_frame.schedule_frame();
                }
                Err(err) => fail(format!("Failed to connect xAI account: {err}")),
            }
        });

        let cancel = XaiLoginCancel {
            cancelled,
            abort: join.abort_handle(),
        };
        if let Some(state) = self.sign_in_state.write().unwrap().xai_mut() {
            state.cancel = Some(cancel);
        }
    }

    fn consume_chatgpt_account_flow(&mut self, mut handle: LoginFlowHandle) {
        let sign_in_state = Arc::downgrade(&self.sign_in_state);
        let error = self.error.clone();
        let request_frame = self.request_frame.clone();
        let auth_manager = self.auth_manager.clone();
        let fallback_state = self.back_destination_for_selected_provider();
        let generation = self.login_generation.load(Ordering::SeqCst);
        let login_generation = self.login_generation.clone();

        tokio::spawn(async move {
            let cancel = handle.cancel_handle();
            while let Some(update) = handle.recv().await {
                let Some(sign_in_state) = sign_in_state.upgrade() else {
                    break;
                };
                let mut state = sign_in_state.write().unwrap();
                if login_generation.load(Ordering::SeqCst) != generation {
                    break;
                }
                match update {
                    LoginFlowUpdate::DeviceCodePending => {
                        *error.write().unwrap() = None;
                        state.transition(SignInState::ChatGptDeviceCode(
                            ContinueWithDeviceCodeState {
                                device_code: None,
                                cancel: Some(cancel.clone()),
                            },
                        ));
                    }
                    LoginFlowUpdate::DeviceCodeUnsupported => {}
                    LoginFlowUpdate::BrowserOpened { auth_url, .. } => {
                        *error.write().unwrap() = None;
                        state.transition(SignInState::ChatGptContinueInBrowser(
                            ContinueInBrowserState {
                                auth_url,
                                cancel: Some(cancel.clone()),
                            },
                        ));
                    }
                    LoginFlowUpdate::DeviceCodeReady { device_code } => {
                        *error.write().unwrap() = None;
                        state.transition(SignInState::ChatGptDeviceCode(
                            ContinueWithDeviceCodeState {
                                device_code: Some(device_code),
                                cancel: Some(cancel.clone()),
                            },
                        ));
                    }
                    LoginFlowUpdate::Succeeded { .. } => {
                        *error.write().unwrap() = None;
                        auth_manager.reload();
                        state.transition(SignInState::ChatGptSuccessMessage);
                    }
                    LoginFlowUpdate::Failed { message } => {
                        *error.write().unwrap() = Some(message);
                        state.transition(fallback_state.clone());
                    }
                    LoginFlowUpdate::Cancelled => {
                        *error.write().unwrap() = None;
                        state.transition(fallback_state.clone());
                    }
                }
                request_frame.schedule_frame();
            }
        });
    }
}

impl AccountsWidget {
    /// Fence old async updates under the same lock used to publish UI transitions.
    fn begin_login_attempt(&self) {
        let state = self.sign_in_state.write().unwrap();
        state.cancel_pending_login();
        self.login_generation.fetch_add(1, Ordering::SeqCst);
    }
}

impl StepStateProvider for AccountsWidget {
    fn get_step_state(&self) -> StepState {
        let sign_in_state = self.sign_in_state();
        match &sign_in_state {
            SignInState::PickProvider
            | SignInState::PickMode
            | SignInState::ApiKeyEntry(_)
            | SignInState::ChatGptContinueInBrowser(_)
            | SignInState::ChatGptDeviceCode(_)
            | SignInState::XaiDeviceCode(_)
            | SignInState::ChatGptSuccessMessage => StepState::InProgress,
            SignInState::ChatGptSuccess | SignInState::ApiKeyConfigured(_) => StepState::Complete,
        }
    }
}

impl WidgetRef for AccountsWidget {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        let sign_in_state = self.sign_in_state();
        match &sign_in_state {
            SignInState::PickProvider => {
                self.render_pick_provider(area, buf);
            }
            SignInState::PickMode => {
                self.render_pick_mode(area, buf);
            }
            SignInState::ChatGptContinueInBrowser(_) => {
                self.render_continue_in_browser(area, buf);
            }
            SignInState::ChatGptDeviceCode(state) => {
                headless_chatgpt_login::render_device_code_login(self, area, buf, state);
            }
            SignInState::XaiDeviceCode(state) => {
                headless_chatgpt_login::render_xai_device_code_login(self, area, buf, state);
            }
            SignInState::ChatGptSuccessMessage => {
                self.render_chatgpt_success_message(area, buf);
            }
            SignInState::ChatGptSuccess => {
                self.render_chatgpt_success(area, buf);
            }
            SignInState::ApiKeyEntry(state) => {
                self.render_api_key_entry(area, buf, state);
            }
            SignInState::ApiKeyConfigured(provider) => {
                self.render_api_key_configured(area, buf, provider);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
