use std::path::Path;

use serde::Serialize;

use super::{RecallRuntime, assets, cache_root, preparation::Status};

#[derive(Serialize)]
struct RecallStatus {
    model: &'static str,
    revision: &'static str,
    cache: &'static str,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Inspect status without preparing Recall, opening PostgreSQL, or downloading.
pub(crate) async fn resource_json(
    home: &Path,
    runtime: Option<&RecallRuntime>,
) -> Result<String, String> {
    let cache = assets::cache_status(cache_root(home)).await?;
    let (state, error) = match runtime.map(|runtime| runtime.preparation.status()) {
        None => (
            "unavailable",
            Some("Recall requires a PostgreSQL VFS mount with pgvector".into()),
        ),
        Some(Status::Idle) => ("idle", None),
        Some(Status::Preparing(error)) => ("preparing", error),
        Some(Status::Failed(error)) => ("failed", Some(error)),
        Some(Status::Ready) => ("ready", None),
    };
    serde_json::to_string(&RecallStatus {
        model: assets::MODEL,
        revision: assets::REVISION,
        cache,
        state,
        error,
    })
    .map_err(|error| format!("serialize Recall status: {error}"))
}
