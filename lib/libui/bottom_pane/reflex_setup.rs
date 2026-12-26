//! Reflex settings form.
use std::sync::Arc;

use chaos_ipc::ProcessId;
use chaos_kern::AuthManager;
use chaos_kern::config::{Config, ReflexBackendSettings, ReflexKind};
use chaos_kern::reflex::configuration;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::widgets::{Clear, Paragraph, Widget};

use super::CancellationEvent;
use super::bottom_pane_view::BottomPaneView;
use super::form_layout::FormLayout;
use super::single_line_input::SingleLineInput;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::render::renderable::Renderable;

const NAME: usize = 0;
const URL: usize = 1;
const MODEL: usize = 2;
const PATH: usize = 3;
const TIMEOUT: usize = 4;
const ACCOUNT: usize = 5;
const KEY: usize = 6;
const LABELS: [&str; 7] = [
    "Backend name",
    "Base URL",
    "Model (blank uses the backend default)",
    "Decisions path (Jev only; blank uses default)",
    "Timeout in milliseconds (blank uses default)",
    "Saved provider account (optional ID from /accounts)",
    "New API key (masked; blank keeps the existing credential)",
];

pub struct ReflexSetupForm {
    config: Arc<Config>,
    auth: Arc<AuthManager>,
    process_id: Option<ProcessId>,
    settings: ReflexBackendSettings,
    tx: AppEventSender,
    fields: [SingleLineInput; LABELS.len()],
    focused: usize,
    complete: bool,
    error: Option<String>,
}

impl ReflexSetupForm {
    pub fn new(
        config: Arc<Config>,
        auth: Arc<AuthManager>,
        process_id: Option<ProcessId>,
        name: String,
        settings: ReflexBackendSettings,
        tx: AppEventSender,
    ) -> Self {
        let values = [
            name,
            settings.base_url.clone().unwrap_or_default(),
            settings.model.clone().unwrap_or_default(),
            settings.path.clone().unwrap_or_default(),
            settings
                .timeout_ms
                .map(|value| value.to_string())
                .unwrap_or_default(),
            settings.auth_provider.clone().unwrap_or_default(),
            String::new(),
        ];
        let fields = values.map(SingleLineInput::from);
        Self {
            config,
            auth,
            process_id,
            settings,
            tx,
            fields,
            focused: 0,
            complete: false,
            error: None,
        }
    }

    fn visible_fields(&self) -> &'static [usize] {
        if self.settings.kind == ReflexKind::OpenAiDecisions {
            &[NAME, MODEL, TIMEOUT, KEY]
        } else {
            &[NAME, URL, MODEL, PATH, TIMEOUT, ACCOUNT, KEY]
        }
    }

    fn focused_field(&self) -> usize {
        self.visible_fields()[self.focused]
    }

    fn value(&self, field: usize) -> Option<String> {
        let value = self.fields[field].text().trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    fn submit(&mut self) {
        let Some(name) = self.value(NAME) else {
            self.error = Some("Backend name is required".into());
            self.focused = NAME;
            return;
        };
        let mut settings = self.settings.clone();
        settings.base_url = self.value(URL);
        settings.model = self.value(MODEL);
        settings.path = self.value(PATH);
        settings.timeout_ms = match self.value(TIMEOUT).map(|value| value.parse()).transpose() {
            Ok(timeout) => timeout,
            Err(_) => {
                self.error = Some("Timeout must be a positive integer".into());
                self.focused = self
                    .visible_fields()
                    .iter()
                    .position(|&f| f == TIMEOUT)
                    .unwrap_or(0);
                return;
            }
        };
        settings.auth_provider = self.value(ACCOUNT);
        if settings.auth_provider.is_some() {
            settings.api_key = None;
            settings.env_key = None;
        }
        if let Err(err) = configuration::validate(&self.config, &settings) {
            self.error = Some(err.to_string());
            return;
        }
        let key = self.value(KEY);
        if key.is_some() && settings.auth_provider.is_some() {
            self.error = Some("Clear the account field to use a new API key".into());
            return;
        }
        let config = self.config.clone();
        let auth = self.auth.clone();
        let tx = self.tx.clone();
        let process_id = self.process_id;
        tokio::spawn(async move {
            let result =
                configuration::save_backend(&config, &auth, &name, settings, key.as_deref())
                    .await
                    .map_err(|err| err.to_string());
            tx.send(AppEvent::ReflexSetupFinished {
                process_id,
                name,
                result,
            });
        });
        self.fields[KEY] = SingleLineInput::default();
        self.complete = true;
    }
}

impl BottomPaneView for ReflexSetupForm {
    fn handle_key_event(&mut self, event: KeyEvent) {
        if event.kind == KeyEventKind::Release {
            return;
        }
        match event.code {
            KeyCode::Esc => {
                self.on_ctrl_c();
            }
            KeyCode::BackTab => self.focused = self.focused.saturating_sub(1),
            KeyCode::Tab => self.focused = (self.focused + 1) % self.visible_fields().len(),
            KeyCode::Enter if event.modifiers == KeyModifiers::NONE => {
                if self.focused_field() == KEY {
                    self.submit();
                } else {
                    self.focused += 1;
                }
            }
            KeyCode::Enter => {}
            KeyCode::Char('j' | 'm') if event.modifiers == KeyModifiers::CONTROL => {}
            _ => {
                let field = self.focused_field();
                self.fields[field].input(event);
                self.error = None;
            }
        }
    }

    fn handle_paste(&mut self, pasted: String) -> bool {
        let field = self.focused_field();
        if self.fields[field].insert_str(pasted.trim()) {
            self.error = None;
        } else {
            self.error = Some("Paste a single-line value".into());
        }
        true
    }

    fn on_ctrl_c(&mut self) -> CancellationEvent {
        self.fields[KEY] = SingleLineInput::default();
        self.complete = true;
        CancellationEvent::Handled
    }

    fn is_complete(&self) -> bool {
        self.complete
    }
}

impl Renderable for ReflexSetupForm {
    fn desired_height(&self, _width: u16) -> u16 {
        5 + 2 * self.visible_fields().len() as u16
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        Clear.render(area, buf);
        let fields = self.visible_fields();
        let layout = FormLayout::new(area, fields.len(), self.focused, 3);
        let title = if self.settings.kind == ReflexKind::OpenAiDecisions {
            "OpenAI Decisions · separate API key · api.openai.com/v1/decisions"
        } else {
            "Reflex setup · database settings / local encrypted vault"
        };
        Paragraph::new(title.bold()).render(layout.title, buf);
        for (row, label_area, input_area) in layout.fields {
            let index = fields[row];
            let label = if row == self.focused {
                format!("> {}", LABELS[index]).cyan()
            } else {
                LABELS[index].to_string().dim()
            };
            Paragraph::new(label).render(label_area, buf);
            if index == KEY {
                let mask = if self.fields[KEY].text().is_empty() {
                    ""
                } else {
                    "••••••••"
                };
                Paragraph::new(mask).render(input_area, buf);
            } else {
                (&self.fields[index]).render(input_area, buf);
            }
        }
        if area.height >= 3 {
            Paragraph::new(vec![
                "Tab/Shift-Tab move · Enter advances/saves · Esc back"
                    .dim()
                    .into(),
                "New keys stay local; never sent to chat. Blank key preserves existing auth."
                    .dim()
                    .into(),
                self.error.as_deref().unwrap_or_default().red().into(),
            ])
            .render(layout.footer, buf);
        }
    }
}

#[cfg(test)]
mod tests;
