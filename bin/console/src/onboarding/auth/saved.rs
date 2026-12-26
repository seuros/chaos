//! The account switcher holds display metadata only. Selecting a row rechecks
//! the stored login and the current policy before changing the active account.

use super::{AccountProvider, AccountsWidget, SignInState, numbered_item_lines, push_error_line};
use chaos_ipc::api::AuthMode;
use chaos_kern::auth::{
    ProviderAccountSummary, list_saved_accounts, switch_provider_account_checked,
};
use crossterm::event::KeyCode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::prelude::Widget;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

#[derive(Clone)]
struct SavedAccount {
    provider: usize,
    account: ProviderAccountSummary,
    current: bool,
}

#[derive(Clone, Default)]
pub(super) struct AccountPicker {
    rows: Vec<SavedAccount>,
    // The last position is always the pinned "Add account" action.
    selected: usize,
}

impl AccountPicker {
    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

impl AccountProvider {
    fn supports_saved_login(&self, mode: AuthMode) -> bool {
        match mode {
            AuthMode::ApiKey => self.supports_api_key,
            AuthMode::Chatgpt => self.supports_chatgpt_account,
            AuthMode::Xai => self.supports_xai_account,
            AuthMode::ChatgptAuthTokens => false,
        }
    }
}

impl AccountsWidget {
    pub(super) fn load_saved_accounts(&mut self, current_provider: &str) {
        let Ok(mut saved) =
            list_saved_accounts(&self.chaos_home, self.cli_auth_credentials_store_mode)
        else {
            self.set_error(Some(
                "Could not load saved accounts. Check your credential store.".into(),
            ));
            return;
        };
        // Show the current provider's group first without reordering the
        // separate provider menu used when adding accounts.
        let mut rows = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            let Some(accounts) = saved.remove(&provider.id) else {
                continue;
            };
            for account in accounts {
                if provider.supports_saved_login(account.mode) {
                    rows.push(SavedAccount {
                        provider: index,
                        current: provider.id == current_provider && account.active,
                        account,
                    });
                }
            }
        }
        rows.sort_by_key(|row| self.providers[row.provider].id != current_provider);
        self.accounts = AccountPicker { rows, selected: 0 };
        if !self.accounts.is_empty() {
            self.transition_to(SignInState::PickAccount);
        }
    }

    pub(super) fn handle_account_key(&mut self, key: KeyCode) {
        let picker = &mut self.accounts;
        let add = picker.rows.len();
        let index = match key {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = (picker.selected + add) % (add + 1);
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1) % (add + 1);
                None
            }
            KeyCode::Char('a' | '+') => Some(add),
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if index >= add {
                    return;
                }
                Some(index)
            }
            KeyCode::Enter => Some(picker.selected),
            _ => return,
        };
        self.set_error(None);
        match index {
            Some(i) if i == add => self.transition_to(SignInState::PickProvider),
            Some(i) if i < add => {
                self.accounts.selected = i;
                self.select_saved_account(&self.accounts.rows[i]);
            }
            _ => {}
        }
        self.request_frame.schedule_frame();
    }

    fn select_saved_account(&self, row: &SavedAccount) {
        let provider = &self.providers[row.provider];
        match switch_provider_account_checked(
            &self.chaos_home,
            &provider.id,
            &row.account.label,
            self.cli_auth_credentials_store_mode,
            self.forced_login_method,
            self.forced_chatgpt_workspace_id.as_deref(),
        ) {
            Ok(true) => {
                self.set_selected_provider(provider);
                self.auth_manager.reload();
                let state = if row.account.mode == AuthMode::ApiKey {
                    SignInState::ApiKeyConfigured(provider.clone())
                } else {
                    SignInState::ChatGptSuccess
                };
                self.transition_to(state);
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                self.set_error(Some(
                    "Check the required login method, workspace and credential store access."
                        .into(),
                ));
            }
            Ok(false) | Err(_) => {
                self.set_error(Some("Could not switch account. Reopen /account.".into()))
            }
        }
    }

    pub(super) fn render_pick_account(&self, area: Rect, buf: &mut Buffer) {
        let AccountPicker { rows, selected } = &self.accounts;
        let error = self.error_message();
        let reserved = if error.is_some() { 8 } else { 6 };
        let visible = usize::from(area.height.saturating_sub(reserved) / 2).max(1);
        let start = selected
            .saturating_sub(visible / 2)
            .min(rows.len().saturating_sub(visible));
        let end = (start + visible).min(rows.len());
        let mut header = vec!["  Saved accounts".bold()];
        if rows.len() > visible {
            header.push(format!("   {}–{end} of {}", start + 1, rows.len()).dim());
        }
        let mut lines = vec![Line::from(header), Line::default()];
        for (i, row) in rows.iter().enumerate().take(end).skip(start) {
            let provider = &self.providers[row.provider];
            let method = match row.account.mode {
                AuthMode::ApiKey => "API key",
                AuthMode::Xai => "xAI account",
                AuthMode::Chatgpt | AuthMode::ChatgptAuthTokens => "ChatGPT",
            };
            let marker = if row.current { " (current)" } else { "" };
            lines.extend(numbered_item_lines(
                i,
                *selected == i,
                &format!("{} · {}", provider.display_name, row.account.label),
                &format!("{method}{marker} · {}", provider.id),
            ));
        }
        lines.push(Line::default());
        let add = if *selected == rows.len() {
            "> + Add account".fg(crate::theme::accent_color())
        } else {
            "  + Add account".into()
        };
        lines.push(Line::from(add));
        lines.push(Line::default());
        lines.push(
            "  ↑/↓ choose · Enter select · a add · Esc close"
                .dim()
                .into(),
        );
        push_error_line(&mut lines, error);
        Paragraph::new(lines).render(area, buf);
    }
}
