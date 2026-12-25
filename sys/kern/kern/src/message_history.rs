//! Project-scoped prompt history for the TUI composer.

use std::path::Path;

use crate::config::Config;
use crate::config::types::History;
use crate::config::types::HistoryPersistence;
use crate::config_loader::{find_project_root_sync, project_root_markers_from_stack};
use crate::runtime_db::RuntimeDbHandle;
use crate::runtime_db::normalize_cwd_for_runtime_db;

use chaos_ipc::ProcessId;
use chaos_ipc::message_history::HistoryEntry;
use tracing::warn;

/// Resolve the scope once: the startup count, every offset and every write
/// must refer to the same project even if its markers change during a session.
#[derive(Clone)]
pub(crate) struct MessageHistory {
    db: RuntimeDbHandle,
    project_path: String,
    conversation_id: ProcessId,
    settings: History,
}

impl MessageHistory {
    pub(crate) fn for_session(
        db: Option<&RuntimeDbHandle>,
        config: &Config,
        cwd: &Path,
        conversation_id: ProcessId,
    ) -> Option<Self> {
        let db = db?;
        let cwd = normalize_cwd_for_runtime_db(cwd);
        let markers = project_root_markers_from_stack(&config.config_layer_stack);
        let root = find_project_root_sync(&cwd, &markers);
        // Never collapse distinct non-UTF-8 paths into the same lossy key.
        let Ok(project_path) = root.into_os_string().into_string() else {
            warn!("persistent prompt history unavailable for a non-UTF-8 project path");
            return None;
        };
        Some(Self {
            db: db.clone(),
            project_path,
            conversation_id,
            settings: config.history.clone(),
        })
    }

    pub(crate) async fn append_entry(&self, text: String) -> anyhow::Result<()> {
        if self.settings.persistence == HistoryPersistence::None {
            return Ok(());
        }
        let entry = HistoryEntry {
            conversation_id: self.conversation_id.to_string(),
            ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
            text,
        };
        self.db
            .append_message_history_entry(&self.project_path, &entry, self.settings.max_bytes)
            .await
    }

    pub(crate) async fn metadata(&self) -> (u64, usize) {
        match self.db.message_history_metadata(&self.project_path).await {
            Ok(metadata) => metadata,
            Err(err) => {
                warn!("failed to read message history metadata: {err}");
                (0, 0)
            }
        }
    }

    pub(crate) async fn lookup(&self, log_id: u64, offset: usize) -> Option<HistoryEntry> {
        match self
            .db
            .get_message_history_entry(&self.project_path, log_id, offset)
            .await
        {
            Ok(entry) => entry,
            Err(err) => {
                warn!("failed to read message history entry: {err}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests;
