use super::super::ChatWidget;
use crate::app_event::AppEvent;
use crate::bottom_pane::{
    BottomPaneView, ListSelectionView, ReflexSetupForm, SelectionItem, SelectionViewParams,
};
use chaos_ipc::ProcessId;
use chaos_kern::config::{ReflexBackendSettings, ReflexKind};
use chaos_kern::reflex::configuration;
use chaos_kern::reflex::diagnostics;
use std::sync::Arc;

impl ChatWidget {
    pub fn reflex_enabled_saved(&mut self, enabled: bool) {
        self.config.reflex_enabled = enabled;
        let status = if enabled { "on" } else { "off" };
        self.add_info_message(
            format!("Reflex {status}. Changes apply from the next turn."),
            Some(
                "Saved backends and credentials are preserved. \
                 Normal approvals and sandbox rules still apply."
                    .into(),
            ),
        );
        self.request_redraw();
    }

    pub(crate) fn test_reflex(&mut self) {
        let config = self.config.clone();
        let auth = self.auth_manager.clone();
        let tx = self.app_event_tx.clone();
        let process_id = self.process_id;
        self.add_info_message(
            "Testing reflex with a synthetic read-only action…".into(),
            Some("No chat history or file contents are sent. No tool is executed.".into()),
        );
        tokio::spawn(async move {
            let result = diagnostics::test(&config, Some(&auth))
                .await
                .map_err(|err| format!("{err:#}"));
            tx.send(AppEvent::ReflexTestFinished { process_id, result });
        });
    }

    pub fn reflex_test_finished(
        &mut self,
        process_id: Option<ProcessId>,
        result: Result<diagnostics::TestReport, String>,
    ) {
        if process_id != self.process_id {
            return;
        }
        match result {
            Ok(report) => self.add_info_message(report.to_string(), None),
            Err(err) => self.add_error_message(err),
        }
        self.request_redraw();
    }

    pub(crate) fn open_reflex_popup(&mut self) {
        self.app_event_tx.send(AppEvent::OpenReflexPopup);
    }

    pub fn reflex_picker_view(&self) -> Box<dyn BottomPaneView> {
        let active = chaos_kern::reflex::action_risk_settings(&self.config).map(|(name, _)| name);
        let existing = self
            .config
            .reflex
            .iter()
            .map(|(name, settings)| (format!("Edit {name}"), name.clone(), settings.clone()));
        let presets = configuration::presets()
            .into_iter()
            .map(|(name, settings)| {
                let mut unused_name = name.to_string();
                let mut suffix = 2;
                while self.config.reflex.contains_key(&unused_name) {
                    unused_name = format!("{name}-{suffix}");
                    suffix += 1;
                }
                (format!("Add {name}"), unused_name, settings)
            });
        let items = existing
            .chain(presets)
            .map(|(label, name, settings)| SelectionItem {
                name: label,
                description: Some(format!("{:?} · {}", settings.kind, settings.model())),
                actions: vec![Box::new(move |tx| {
                    tx.send(AppEvent::OpenReflexSetup {
                        name: name.clone(),
                        settings: settings.clone(),
                    })
                })],
                dismiss_on_select: false,
                ..Default::default()
            })
            .chain(self.config.reflex.iter().filter_map(|(name, settings)| {
                if !settings.kind.supports_decisions() || active == Some(name.as_str()) {
                    return None;
                }
                let name = name.clone();
                Some(SelectionItem {
                    name: format!("Use {name}"),
                    description: Some(
                        "Send action checks and goal evidence to this backend".into(),
                    ),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::SelectReflexBackend(name.clone()))
                    })],
                    ..Default::default()
                })
            }))
            .collect();
        Box::new(ListSelectionView::new(
            SelectionViewParams {
                title: Some(format!(
                    "Reflex backends · active: {}",
                    active.unwrap_or("none")
                )),
                subtitle: Some(
                    "Settings in the database · keys in the local encrypted vault".into(),
                ),
                footer_note: Some(
                    if self.config.reflex_enabled {
                        "Checks on · sends conversation and tool arguments · \
                         /reflex off disables checks."
                    } else {
                        "Checks off · /reflex on enables automatic action-risk checks."
                    }
                    .into(),
                ),
                footer_hint: Some("↑/↓ choose · Enter configure · Esc close".into()),
                items,
                ..Default::default()
            },
            self.app_event_tx.clone(),
        ))
    }

    pub fn reflex_setup_view(
        &self,
        name: String,
        mut settings: ReflexBackendSettings,
    ) -> Box<dyn BottomPaneView> {
        if settings.kind != ReflexKind::OpenAiDecisions
            && settings.api_key.is_none()
            && settings.auth_provider.is_none()
            && settings.env_key.is_none()
        {
            let mut accounts: Vec<_> = self
                .config
                .model_providers
                .keys()
                .filter(|id| {
                    let mut candidate = settings.clone();
                    candidate.auth_provider = Some((*id).clone());
                    configuration::validate(&self.config, &candidate).is_ok()
                        && self
                            .auth_manager
                            .auth_for_provider(id)
                            .is_some_and(|auth| auth.api_key().is_some())
                })
                .cloned()
                .collect();
            if accounts.len() == 1 {
                settings.auth_provider = accounts.pop();
            }
        }
        Box::new(ReflexSetupForm::new(
            Arc::new(self.config.clone()),
            self.auth_manager.clone(),
            self.process_id,
            name,
            settings,
            self.app_event_tx.clone(),
        ))
    }

    pub fn reflex_backend_saved(&mut self, name: String, settings: ReflexBackendSettings) {
        self.config.reflex.insert(name, settings);
        self.request_redraw();
    }

    pub fn reflex_backend_selected(&mut self, name: String) {
        self.config.reflex_backend = Some(name);
        self.request_redraw();
    }
}
