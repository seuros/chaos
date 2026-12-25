use super::*;
use crate::config::ConfigBuilder;
use crate::runtime_db;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

async fn test_history() -> (TempDir, Config, MessageHistory) {
    let chaos_home = TempDir::new().expect("create temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap test storage");
    let config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .fallback_cwd(Some(chaos_home.path().to_path_buf()))
        .build()
        .await
        .expect("load config");
    let runtime_db = runtime_db::init(&config)
        .await
        .expect("initialize runtime storage")
        .expect("initialize runtime db");
    let history =
        MessageHistory::for_session(Some(&runtime_db), &config, &config.cwd, ProcessId::new())
            .expect("session history");
    (chaos_home, config, history)
}

fn estimated_entry_bytes(history: &MessageHistory, text: &str) -> usize {
    let entry = HistoryEntry {
        conversation_id: history.conversation_id.to_string(),
        ts: 0,
        text: text.to_string(),
    };
    serde_json::to_string(&entry)
        .expect("serialize history entry")
        .len()
        + 1
}

#[tokio::test]
async fn lookup_is_project_local_across_sessions_and_subdirectories() -> anyhow::Result<()> {
    let (home, config, other) = test_history().await;
    let repo = home.path().join("repo");
    let nested = repo.join("src");
    std::fs::create_dir_all(repo.join(".git"))?;
    std::fs::create_dir(&nested)?;
    let session = |cwd: &Path| {
        MessageHistory::for_session(Some(&other.db), &config, cwd, ProcessId::new())
            .expect("session history")
    };

    let first = session(&repo);
    first.append_entry("first".into()).await?;
    let (log_id, count) = first.metadata().await;
    assert_eq!(count, 1);
    assert_eq!(other.metadata().await.1, 0);
    other.append_entry("unrelated".into()).await?;
    let second = session(&nested);
    second.append_entry("second".into()).await?;

    let reopened = session(&repo);
    assert_eq!(reopened.metadata().await, (log_id, 2));
    let newest = reopened.lookup(log_id, 1).await.expect("newest");
    assert_eq!(newest.text, "second");
    assert_eq!(newest.conversation_id, second.conversation_id.to_string());
    assert_eq!(
        reopened.lookup(log_id, 0).await.expect("oldest").text,
        "first"
    );
    assert_eq!(reopened.lookup(log_id, 2).await, None);

    let (other_id, count) = other.metadata().await;
    assert_eq!(count, 1);
    assert_ne!(other_id, log_id);
    assert_eq!(other.lookup(log_id, 0).await, None);
    assert_eq!(
        other.lookup(other_id, 0).await.expect("other").text,
        "unrelated"
    );
    Ok(())
}

#[tokio::test]
async fn markerless_directories_do_not_share_history_on_resume() -> anyhow::Result<()> {
    let (home, config, original) = test_history().await;
    original.append_entry("original".into()).await?;
    let other_dir = home.path().join("other");
    std::fs::create_dir(&other_dir)?;
    let resumed = MessageHistory::for_session(
        Some(&original.db),
        &config,
        &other_dir,
        original.conversation_id,
    )
    .expect("resumed history");
    assert_eq!(resumed.metadata().await.1, 0);
    resumed.append_entry("resumed".into()).await?;
    assert_eq!(original.metadata().await.1, 1);
    assert_eq!(resumed.lookup(0, 0).await.expect("resumed").text, "resumed");
    Ok(())
}

#[tokio::test]
async fn append_entry_trims_history_when_beyond_max_bytes() -> anyhow::Result<()> {
    let (_home, _config, mut history) = test_history().await;

    let entry_one = "a".repeat(200);
    let entry_two = "b".repeat(200);

    let first_entry_len = estimated_entry_bytes(&history, &entry_one);
    history.append_entry(entry_one).await?;
    history.settings.max_bytes = Some(first_entry_len + 10);
    history.append_entry(entry_two.clone()).await?;

    let (log_id, count) = history.metadata().await;
    assert_eq!(count, 1);
    let remaining = history
        .lookup(log_id, 0)
        .await
        .expect("fetch surviving history entry");
    assert_eq!(remaining.text, entry_two);
    Ok(())
}

#[tokio::test]
async fn append_entry_trims_history_to_soft_cap() -> anyhow::Result<()> {
    let (_home, _config, mut history) = test_history().await;

    let short_entry = "a".repeat(200);
    let long_entry = "b".repeat(400);

    let short_entry_len = estimated_entry_bytes(&history, &short_entry);
    let long_entry_len = estimated_entry_bytes(&history, &long_entry);
    history.append_entry(short_entry).await?;
    history.append_entry(long_entry.clone()).await?;
    history.settings.max_bytes = Some((2 * long_entry_len) + (short_entry_len / 2));
    history.append_entry(long_entry.clone()).await?;

    let (log_id, count) = history.metadata().await;
    assert_eq!(count, 1);
    let remaining = history
        .lookup(log_id, 0)
        .await
        .expect("fetch surviving history entry");
    assert_eq!(remaining.text, long_entry);
    Ok(())
}
