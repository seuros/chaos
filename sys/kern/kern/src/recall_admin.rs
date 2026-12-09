//! Operator Recall maintenance, outside any session.

use std::path::Path;

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Reindexed {
    pub documents: u64,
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
