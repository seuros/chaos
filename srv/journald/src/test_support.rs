use std::path::PathBuf;

use chaos_ipc::ProcessId;
use chaos_ipc::protocol::SessionSource;
use tempfile::TempDir;

use crate::CreateProcessInput;
use crate::SqliteJournalStore;

pub(crate) fn cli_process(
    process_id: ProcessId,
    cwd: PathBuf,
    created_at: jiff::Timestamp,
    title: &str,
) -> CreateProcessInput {
    CreateProcessInput {
        process_id,
        parent: None,
        source: SessionSource::Cli,
        cwd,
        created_at,
        title: Some(title.to_string()),
        model_provider: Some("openai".to_string()),
        cli_version: Some("47.0.0".to_string()),
    }
}

pub(crate) fn bare_cli_process(
    process_id: ProcessId,
    cwd: PathBuf,
    created_at: jiff::Timestamp,
) -> CreateProcessInput {
    CreateProcessInput {
        process_id,
        parent: None,
        source: SessionSource::Cli,
        cwd,
        created_at,
        title: None,
        model_provider: None,
        cli_version: None,
    }
}

pub(crate) async fn sqlite_store() -> (TempDir, SqliteJournalStore) {
    let home = tempfile::tempdir().unwrap();
    let store = SqliteJournalStore::open(&home.path().join("journal.sqlite"))
        .await
        .unwrap();
    (home, store)
}

pub(crate) async fn postgres_store(what: &str) -> Option<crate::PostgresJournalStore> {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping PostgreSQL {what} validation; TEST_DATABASE_URL is not set");
        return None;
    };
    let pool = chaos_proc::open_runtime_db_postgres_url(&url)
        .await
        .unwrap();
    Some(crate::PostgresJournalStore::new(pool))
}
