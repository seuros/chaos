//! Operator Recall maintenance, outside any session.

use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Reindexed {
    pub documents: u64,
}

/// Verify or download the pinned model as an explicit operator action. Does
/// not mount runtime storage, initialize Recall, or grant session permissions.
pub async fn prefetch(home: &Path, offline: bool) -> anyhow::Result<PathBuf> {
    crate::recall::prefetch(home, offline)
        .await
        .map_err(anyhow::Error::msg)
}

/// Read the model cache and preparation status for a mounted storage home.
pub async fn status_json(home: &Path, storage_home: &Path) -> Result<String, String> {
    let runtime = crate::recall::for_session(home.to_path_buf(), storage_home);
    crate::recall::resource_json(home, runtime.as_deref()).await
}

/// Re-embed every memory indexed under another model with the cached one, so
/// Recall works again after chaos changes how it embeds.
pub async fn reindex(home: &Path) -> anyhow::Result<Reindexed> {
    let db = crate::user_settings::open(home).await?;
    let documents = crate::recall::reindex(home.to_path_buf(), db.chaos_home())
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(Reindexed { documents })
}
