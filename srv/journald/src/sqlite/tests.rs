use chaos_test_fixtures::TEST_MODEL;
use std::time::Duration;

use chaos_ipc::ProcessId;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::CompactedItem;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::SessionSource;
use serde_json::json;
use tempfile::tempdir;

use super::SqliteJournalStore;
use crate::error::JournalError;
use crate::model::AppendBatchInput;
use crate::model::CreateProcessInput;
use crate::model::InitializeProcessInput;
use crate::model::JournalEntry;
use crate::store::JournalStore;

mod archive;

async fn resume_fixture(count: usize) -> (tempfile::TempDir, SqliteJournalStore, ProcessId) {
    let temp = tempdir().expect("tempdir");
    let store = SqliteJournalStore::open(&temp.path().join("resume.sqlite"))
        .await
        .expect("open");
    let process_id = ProcessId::new();
    let now = jiff::Timestamp::now();
    store
        .initialize_process(InitializeProcessInput {
            create: CreateProcessInput {
                process_id,
                parent: None,
                source: SessionSource::Cli,
                cwd: temp.path().to_owned(),
                created_at: now,
                title: None,
                model_provider: Some("openai".into()),
                cli_version: None,
            },
            owner_id: "owner".into(),
            ttl_ms: 30_000,
            items: (0..count)
                .map(|n| JournalEntry {
                    seq: n as i64,
                    recorded_at: now,
                    item: message("user", &n.to_string()),
                })
                .collect(),
        })
        .await
        .expect("initialize");
    (temp, store, process_id)
}

#[tokio::test]
#[ignore = "manual 50k journal loading measurement"]
async fn measure_resume_50k() {
    let (_temp, store, id) = resume_fixture(50_000).await;
    for mode in ["warm", "rebuild", "warm after rebuild"] {
        if mode == "rebuild" {
            sqlx::query("DELETE FROM journal_resume_pages")
                .execute(store.pool())
                .await
                .expect("clear");
        }
        let start = std::time::Instant::now();
        let loaded = store.load_journal(&id).await.expect("load");
        eprintln!("{mode}: {:?}", start.elapsed());
        assert_eq!(loaded.items.len(), 50_000);
        assert_eq!(loaded.next_seq, 50_000);
    }
}

#[tokio::test]
async fn resume_repairs_corrupt_prefix_and_preserves_tail() {
    let count = crate::resume::PAGE * 2 + 1;
    let (_temp, store, process_id) = resume_fixture(count).await;
    let pages = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM journal_resume_pages")
        .fetch_one(store.pool())
        .await
        .expect("pages");
    assert_eq!(pages, 2);
    let expected: Vec<_> = (0..count).map(|n| n.to_string()).collect();
    for statement in [
        "UPDATE journal_resume_pages SET body = x'00' WHERE first_seq > 0",
        "DELETE FROM journal_resume_pages WHERE first_seq = 0",
        "DROP TABLE journal_resume_pages",
    ] {
        sqlx::query(statement)
            .execute(store.pool())
            .await
            .expect("damage cache");
        let journal = store.load_journal(&process_id).await.expect("resume");
        assert_eq!(journal.next_seq, count as i64);
        assert_eq!(message_texts(&journal.items), expected);
        if !statement.starts_with("DROP") {
            let pages = sqlx::query_as(
                "SELECT first_seq, end_seq, body FROM journal_resume_pages ORDER BY first_seq",
            )
            .fetch_all(store.pool())
            .await
            .expect("repaired");
            let prefix = crate::resume::prefix(process_id.to_string(), pages).await;
            assert_eq!(message_texts(&prefix), expected[..count - 1]);
        }
    }
}

fn message(role: &str, text: &str) -> RolloutItem {
    let content = match role {
        "assistant" => vec![ContentItem::OutputText {
            text: text.to_string(),
        }],
        _ => vec![ContentItem::InputText {
            text: text.to_string(),
        }],
    };
    RolloutItem::ResponseItem(ResponseItem::Message {
        id: None,
        role: role.to_string(),
        content,
        end_turn: None,
        phase: None,
    })
}

fn message_texts(items: &[JournalEntry]) -> Vec<String> {
    items
        .iter()
        .filter_map(|entry| match &entry.item {
            RolloutItem::ResponseItem(ResponseItem::Message { content, .. }) => {
                content.iter().find_map(|content| match content {
                    ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                        Some(text.clone())
                    }
                    _ => None,
                })
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn create_process_and_round_trip_journal() {
    let temp_dir = tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let db_path = temp_dir.path().join("journal.sqlite");
    let store = SqliteJournalStore::open(&db_path)
        .await
        .unwrap_or_else(|err| panic!("open: {err}"));

    let process_id = ProcessId::new();
    let created_at = jiff::Timestamp::now();
    let process = store
        .create_process(CreateProcessInput {
            process_id,
            parent: None,
            source: SessionSource::Cli,
            cwd: temp_dir.path().to_path_buf(),
            created_at,
            title: Some("test journal".to_string()),
            model_provider: Some("openai".to_string()),
            cli_version: Some("47.0.0".to_string()),
        })
        .await
        .unwrap_or_else(|err| panic!("create_process: {err}"));

    assert_eq!(process.process_id, process_id);
    assert_eq!(process.title, "test journal");

    let lease = store
        .acquire_lease(&process_id, &"owner-1".to_string(), Duration::from_secs(30))
        .await
        .unwrap_or_else(|err| panic!("acquire_lease: {err}"));

    let first_item = RolloutItem::Compacted(CompactedItem {
        message: "hello".to_string(),
        replacement_history: Vec::new(),
    });
    let append = store
        .append_batch(AppendBatchInput {
            process_id,
            owner_id: "owner-1".to_string(),
            lease_token: lease.lease_token.clone(),
            expected_next_seq: 0,
            items: vec![JournalEntry {
                seq: 0,
                recorded_at: jiff::Timestamp::now(),
                item: first_item.clone(),
            }],
        })
        .await
        .unwrap_or_else(|err| panic!("append_batch: {err}"));

    assert_eq!(append.next_seq, 1);

    let loaded = store
        .load_journal(&process_id)
        .await
        .unwrap_or_else(|err| panic!("load_journal: {err}"));
    assert_eq!(loaded.process_id, process_id);
    assert_eq!(loaded.next_seq, 1);
    assert_eq!(loaded.items.len(), 1);
    assert_eq!(loaded.items[0].seq, 0);
    let loaded_item_json = serde_json::to_string(&loaded.items[0].item)
        .unwrap_or_else(|err| panic!("serialize loaded item: {err}"));
    let first_item_json =
        serde_json::to_string(&first_item).unwrap_or_else(|err| panic!("serialize item: {err}"));
    assert_eq!(loaded_item_json, first_item_json);
}

#[tokio::test]
async fn process_metadata_uses_latest_turn_context_cwd() {
    let temp_dir = tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let db_path = temp_dir.path().join("journal.sqlite");
    let initial_cwd = temp_dir.path().join("initial");
    let latest_cwd = temp_dir.path().join("latest");
    let store = SqliteJournalStore::open(&db_path)
        .await
        .unwrap_or_else(|err| panic!("open: {err}"));
    let process_id = ProcessId::new();

    store
        .create_process(CreateProcessInput {
            process_id,
            parent: None,
            source: SessionSource::Cli,
            cwd: initial_cwd,
            created_at: jiff::Timestamp::now(),
            title: Some("cwd metadata".to_string()),
            model_provider: Some("openai".to_string()),
            cli_version: Some("47.1.0".to_string()),
        })
        .await
        .unwrap_or_else(|err| panic!("create_process: {err}"));
    let lease = store
        .acquire_lease(
            &process_id,
            &"cwd-owner".to_string(),
            Duration::from_secs(30),
        )
        .await
        .unwrap_or_else(|err| panic!("acquire_lease: {err}"));
    let turn_context: RolloutItem = serde_json::from_value(json!({
        "type": "turn_context",
        "payload": {
            "cwd": latest_cwd,
            "approval_policy": "headless",
            "vfs_policy": { "kind": "unrestricted" },
            "socket_policy": "restricted",
            "model": TEST_MODEL,
            "model_provider": "openai",
            "summary": "auto"
        }
    }))
    .unwrap_or_else(|err| panic!("turn context: {err}"));

    store
        .append_batch(AppendBatchInput {
            process_id,
            owner_id: "cwd-owner".to_string(),
            lease_token: lease.lease_token,
            expected_next_seq: 0,
            items: vec![JournalEntry {
                seq: 0,
                recorded_at: jiff::Timestamp::now(),
                item: turn_context,
            }],
        })
        .await
        .unwrap_or_else(|err| panic!("append_batch: {err}"));

    let process = store
        .get_process(&process_id)
        .await
        .unwrap_or_else(|err| panic!("get_process: {err}"))
        .expect("process row missing");
    assert_eq!(process.cwd, latest_cwd);

    let listed = store
        .list_processes(Some(false))
        .await
        .unwrap_or_else(|err| panic!("list_processes: {err}"));
    let listed_process = listed
        .into_iter()
        .find(|process| process.process_id == process_id)
        .expect("listed process missing");
    assert_eq!(listed_process.cwd, latest_cwd);
}

#[tokio::test]
async fn initialized_journal_can_be_reopened_and_appended_after_resume() {
    let temp_dir = tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let db_path = temp_dir.path().join("journal.sqlite");
    let process_id = ProcessId::new();
    let created_at = jiff::Timestamp::now();

    {
        let store = SqliteJournalStore::open(&db_path)
            .await
            .unwrap_or_else(|err| panic!("open initial store: {err}"));
        let result = store
            .initialize_process(InitializeProcessInput {
                create: CreateProcessInput {
                    process_id,
                    parent: None,
                    source: SessionSource::Cli,
                    cwd: temp_dir.path().to_path_buf(),
                    created_at,
                    title: Some("resume append regression".to_string()),
                    model_provider: Some("openai".to_string()),
                    cli_version: Some("47.0.0".to_string()),
                },
                owner_id: "owner-initial".to_string(),
                ttl_ms: 30_000,
                items: vec![JournalEntry {
                    seq: 0,
                    recorded_at: jiff::Timestamp::now(),
                    item: message("user", "before resume"),
                }],
            })
            .await
            .unwrap_or_else(|err| panic!("initialize_process: {err}"));
        store
            .release_lease(
                &process_id,
                &result.lease.owner_id,
                &result.lease.lease_token,
            )
            .await
            .unwrap_or_else(|err| panic!("release initial lease: {err}"));
    }

    {
        let store = SqliteJournalStore::open(&db_path)
            .await
            .unwrap_or_else(|err| panic!("reopen for resume append: {err}"));
        let loaded_before = store
            .load_journal(&process_id)
            .await
            .unwrap_or_else(|err| panic!("load before resume append: {err}"));
        assert_eq!(loaded_before.next_seq, 1);
        assert_eq!(message_texts(&loaded_before.items), vec!["before resume"]);

        let lease = store
            .acquire_lease(
                &process_id,
                &"owner-resumed".to_string(),
                Duration::from_secs(30),
            )
            .await
            .unwrap_or_else(|err| panic!("acquire resumed lease: {err}"));
        store
            .append_batch(AppendBatchInput {
                process_id,
                owner_id: "owner-resumed".to_string(),
                lease_token: lease.lease_token,
                expected_next_seq: loaded_before.next_seq,
                items: vec![JournalEntry {
                    seq: loaded_before.next_seq,
                    recorded_at: jiff::Timestamp::now(),
                    item: message("assistant", "after resume"),
                }],
            })
            .await
            .unwrap_or_else(|err| panic!("append resumed item: {err}"));
    }

    let reopened = SqliteJournalStore::open(&db_path)
        .await
        .unwrap_or_else(|err| panic!("final reopen: {err}"));
    let loaded_after = reopened
        .load_journal(&process_id)
        .await
        .unwrap_or_else(|err| panic!("load after resume append: {err}"));
    assert_eq!(loaded_after.next_seq, 2);
    assert_eq!(
        message_texts(&loaded_after.items),
        vec!["before resume", "after resume"]
    );
}

#[tokio::test]
async fn rejects_append_with_wrong_expected_next_seq() {
    let temp_dir = tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let db_path = temp_dir.path().join("journal.sqlite");
    let store = SqliteJournalStore::open(&db_path)
        .await
        .unwrap_or_else(|err| panic!("open: {err}"));
    let process_id = ProcessId::new();
    store
        .create_process(CreateProcessInput {
            process_id,
            parent: None,
            source: SessionSource::Cli,
            cwd: temp_dir.path().to_path_buf(),
            created_at: jiff::Timestamp::now(),
            title: None,
            model_provider: None,
            cli_version: None,
        })
        .await
        .unwrap_or_else(|err| panic!("create_process: {err}"));
    let lease = store
        .acquire_lease(&process_id, &"owner-1".to_string(), Duration::from_secs(30))
        .await
        .unwrap_or_else(|err| panic!("acquire_lease: {err}"));

    let err = match store
        .append_batch(AppendBatchInput {
            process_id,
            owner_id: "owner-1".to_string(),
            lease_token: lease.lease_token,
            expected_next_seq: 5,
            items: vec![JournalEntry {
                seq: 5,
                recorded_at: jiff::Timestamp::now(),
                item: RolloutItem::Compacted(CompactedItem {
                    message: "bad seq".to_string(),
                    replacement_history: Vec::new(),
                }),
            }],
        })
        .await
    {
        Ok(_) => panic!("append_batch unexpectedly succeeded"),
        Err(err) => err,
    };

    match err {
        crate::error::JournalError::SequenceConflict { .. } => {}
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn initialize_process_atomically_creates_row_lease_and_entries() {
    let temp_dir = tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let db_path = temp_dir.path().join("journal.sqlite");
    let store = SqliteJournalStore::open(&db_path)
        .await
        .unwrap_or_else(|err| panic!("open: {err}"));

    let process_id = ProcessId::new();
    let created_at = jiff::Timestamp::now();
    let recorded_at = jiff::Timestamp::now();
    let item = RolloutItem::Compacted(CompactedItem {
        message: "first-batch".to_string(),
        replacement_history: Vec::new(),
    });

    let result = store
        .initialize_process(InitializeProcessInput {
            create: CreateProcessInput {
                process_id,
                parent: None,
                source: SessionSource::Cli,
                cwd: temp_dir.path().to_path_buf(),
                created_at,
                title: Some("init-test".to_string()),
                model_provider: Some("openai".to_string()),
                cli_version: Some("47.0.0".to_string()),
            },
            owner_id: "owner-init".to_string(),
            ttl_ms: 30_000,
            items: vec![JournalEntry {
                seq: 0,
                recorded_at,
                item: item.clone(),
            }],
        })
        .await
        .unwrap_or_else(|err| panic!("initialize_process: {err}"));

    assert_eq!(result.process.process_id, process_id);
    assert_eq!(result.process.title, "init-test");
    assert_eq!(result.next_seq, 1);
    assert_eq!(result.lease.owner_id, "owner-init");
    assert!(!result.lease.lease_token.is_empty());

    // Process row visible.
    let stored = store
        .get_process(&process_id)
        .await
        .unwrap_or_else(|err| panic!("get_process: {err}"))
        .expect("process row missing");
    assert_eq!(stored.process_id, process_id);

    // First batch durably persisted at seq 0.
    let loaded = store
        .load_journal(&process_id)
        .await
        .unwrap_or_else(|err| panic!("load_journal: {err}"));
    assert_eq!(loaded.items.len(), 1);
    assert_eq!(loaded.items[0].seq, 0);
    assert_eq!(loaded.next_seq, 1);

    // The returned lease must be usable for a follow-on append at seq 1.
    store
        .append_batch(AppendBatchInput {
            process_id,
            owner_id: result.lease.owner_id.clone(),
            lease_token: result.lease.lease_token.clone(),
            expected_next_seq: 1,
            items: vec![JournalEntry {
                seq: 1,
                recorded_at: jiff::Timestamp::now(),
                item: RolloutItem::Compacted(CompactedItem {
                    message: "second".to_string(),
                    replacement_history: Vec::new(),
                }),
            }],
        })
        .await
        .unwrap_or_else(|err| panic!("follow-on append_batch: {err}"));

    // Calling initialize again with the same process id must surface AlreadyExists.
    let dup_err = store
        .initialize_process(InitializeProcessInput {
            create: CreateProcessInput {
                process_id,
                parent: None,
                source: SessionSource::Cli,
                cwd: temp_dir.path().to_path_buf(),
                created_at,
                title: None,
                model_provider: None,
                cli_version: None,
            },
            owner_id: "owner-init".to_string(),
            ttl_ms: 30_000,
            items: vec![JournalEntry {
                seq: 0,
                recorded_at,
                item: item.clone(),
            }],
        })
        .await
        .expect_err("duplicate initialize_process should fail");
    match dup_err {
        crate::error::JournalError::ProcessAlreadyExists(returned) => {
            assert_eq!(returned, process_id);
        }
        other => panic!("expected ProcessAlreadyExists, got {other}"),
    }

    // Empty initial batch must be rejected (would otherwise create the very orphan row
    // this op exists to prevent).
    let empty_err = store
        .initialize_process(InitializeProcessInput {
            create: CreateProcessInput {
                process_id: ProcessId::new(),
                parent: None,
                source: SessionSource::Cli,
                cwd: temp_dir.path().to_path_buf(),
                created_at,
                title: None,
                model_provider: None,
                cli_version: None,
            },
            owner_id: "owner-init".to_string(),
            ttl_ms: 30_000,
            items: Vec::new(),
        })
        .await
        .expect_err("empty-batch initialize_process should fail");
    std::assert_matches!(empty_err, crate::error::JournalError::InvalidRequest(_));
}

#[tokio::test]
async fn stale_owner_cannot_heartbeat_or_release_a_reacquired_lease() {
    let temp_dir = tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let db_path = temp_dir.path().join("journal.sqlite");
    let store = SqliteJournalStore::open(&db_path)
        .await
        .unwrap_or_else(|err| panic!("open: {err}"));

    let process_id = ProcessId::new();
    store
        .create_process(CreateProcessInput {
            process_id,
            parent: None,
            source: SessionSource::Cli,
            cwd: temp_dir.path().to_path_buf(),
            created_at: jiff::Timestamp::now(),
            title: Some("lease race".to_string()),
            model_provider: Some("openai".to_string()),
            cli_version: Some("47.0.0".to_string()),
        })
        .await
        .unwrap_or_else(|err| panic!("create_process: {err}"));

    let old_owner = "owner-old".to_string();
    let old = store
        .acquire_lease(&process_id, &old_owner, Duration::from_secs(30))
        .await
        .unwrap_or_else(|err| panic!("acquire old lease: {err}"));
    // Releasing lets a second owner take over; the old owner keeps its token.
    store
        .release_lease(&process_id, &old_owner, &old.lease_token)
        .await
        .unwrap_or_else(|err| panic!("release old lease: {err}"));
    let new_owner = "owner-new".to_string();
    let new = store
        .acquire_lease(&process_id, &new_owner, Duration::from_secs(30))
        .await
        .unwrap_or_else(|err| panic!("acquire new lease: {err}"));

    let heartbeat = store
        .heartbeat_lease(
            &process_id,
            &old_owner,
            &old.lease_token,
            Duration::from_secs(60),
        )
        .await;
    assert!(
        matches!(heartbeat, Err(JournalError::InvalidLease { .. })),
        "stale heartbeat must be rejected: {heartbeat:?}"
    );
    let release = store
        .release_lease(&process_id, &old_owner, &old.lease_token)
        .await;
    assert!(
        matches!(release, Err(JournalError::InvalidLease { .. })),
        "stale release must be rejected: {release:?}"
    );

    // The new owner's lease is untouched: it still heartbeats and releases.
    let extended = store
        .heartbeat_lease(
            &process_id,
            &new_owner,
            &new.lease_token,
            Duration::from_secs(60),
        )
        .await
        .unwrap_or_else(|err| panic!("new owner heartbeat: {err}"));
    assert_eq!(extended.owner_id, new_owner);
    assert!(extended.expires_at >= new.expires_at);
    store
        .release_lease(&process_id, &new_owner, &new.lease_token)
        .await
        .unwrap_or_else(|err| panic!("new owner release: {err}"));
}
