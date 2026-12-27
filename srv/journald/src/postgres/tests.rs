use chaos_ipc::ProcessId;
use chaos_ipc::protocol::CompactedItem;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::SessionSource;

use crate::AppendBatchInput;
use crate::CreateProcessInput;
use crate::InitializeProcessInput;
use crate::JournalClient;
use crate::JournalEntry;

const TEST_DATABASE_URL_ENV: &str = "TEST_DATABASE_URL";

mod archive;

fn postgres_test_url() -> Option<String> {
    std::env::var(TEST_DATABASE_URL_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn compacted(message: &str) -> RolloutItem {
    RolloutItem::Compacted(CompactedItem {
        message: message.to_string(),
        replacement_history: Vec::new(),
    })
}

#[tokio::test]
async fn postgres_client_supports_complete_journal_lifecycle() {
    let Some(database_url) = postgres_test_url() else {
        eprintln!("skipping PostgreSQL journal validation; {TEST_DATABASE_URL_ENV} is not set");
        return;
    };
    let pool = chaos_proc::open_runtime_db_postgres_url(&database_url)
        .await
        .expect("open PostgreSQL runtime database");
    let client = JournalClient::postgres_pool(pool.clone());
    std::assert_matches!(&client, JournalClient::Postgres(_));

    let process_id = ProcessId::new();
    let first_item = compacted("first");
    let initialized = client
        .initialize_process(InitializeProcessInput {
            create: CreateProcessInput {
                process_id,
                parent: None,
                source: SessionSource::Cli,
                cwd: std::env::temp_dir().join(process_id.to_string()),
                created_at: jiff::Timestamp::now(),
                title: Some("PostgreSQL journal lifecycle".to_string()),
                model_provider: Some("openai".to_string()),
                cli_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            },
            owner_id: "postgres-owner-initial".to_string(),
            ttl_ms: 30_000,
            items: vec![JournalEntry {
                seq: 0,
                recorded_at: jiff::Timestamp::now(),
                item: first_item.clone(),
            }],
        })
        .await
        .expect("initialize PostgreSQL journal");
    assert_eq!(initialized.next_seq, 1);

    let loaded = client
        .load_journal(process_id)
        .await
        .expect("load initialized PostgreSQL journal");
    assert_eq!(loaded.next_seq, 1);
    assert_eq!(loaded.items.len(), 1);
    assert_eq!(
        serde_json::to_value(&loaded.items[0].item).expect("serialize loaded item"),
        serde_json::to_value(&first_item).expect("serialize first item")
    );

    client
        .release_lease(
            process_id,
            initialized.lease.owner_id,
            initialized.lease.lease_token,
        )
        .await
        .expect("release initial PostgreSQL lease");
    let resumed_owner = "postgres-owner-resumed".to_string();
    let resumed_lease = client
        .acquire_lease(process_id, resumed_owner.clone(), 30_000)
        .await
        .expect("acquire resumed PostgreSQL lease");
    let second_item = compacted("second");
    client
        .append_batch(AppendBatchInput {
            process_id,
            owner_id: resumed_owner.clone(),
            lease_token: resumed_lease.lease_token.clone(),
            expected_next_seq: loaded.next_seq,
            items: vec![JournalEntry {
                seq: loaded.next_seq,
                recorded_at: jiff::Timestamp::now(),
                item: second_item.clone(),
            }],
        })
        .await
        .expect("append resumed PostgreSQL journal");

    let loaded = client
        .load_journal(process_id)
        .await
        .expect("load appended PostgreSQL journal");
    assert_eq!(loaded.next_seq, 2);
    assert_eq!(loaded.items.len(), 2);
    assert_eq!(
        serde_json::to_value(&loaded.items[1].item).expect("serialize loaded item"),
        serde_json::to_value(&second_item).expect("serialize second item")
    );

    for (first, pending) in [(0, 0), (2, 0), (0, 1), (3, 1)] {
        let window = client
            .writer_window(process_id, first, pending)
            .await
            .expect("cursor");
        assert_eq!(window.next_seq, 2);
        assert!(window.items.is_empty());
    }
    let tail = client
        .writer_window(process_id, 1, 1)
        .await
        .expect("pending entry");
    assert_eq!(tail.next_seq, 2);
    assert_eq!(tail.items.len(), 1);
    assert_eq!(tail.items[0].seq, 1);

    let end = 257;
    client
        .append_batch(AppendBatchInput {
            process_id,
            owner_id: resumed_owner.clone(),
            lease_token: resumed_lease.lease_token.clone(),
            expected_next_seq: 2,
            items: (2..end)
                .map(|seq| JournalEntry {
                    seq,
                    recorded_at: jiff::Timestamp::now(),
                    item: if seq == 40 || seq == 43 {
                        RolloutItem::ResponseItem(
                            serde_json::from_value(serde_json::json!({
                                "type": "function_call",
                                "call_id": seq.to_string(),
                                "name": if seq == 40 { "enable_tools" } else { "disable_tools" },
                                "arguments": r#"{"groups":["web"]}"#,
                            }))
                            .expect("control call"),
                        )
                    } else if seq == 41 || seq == 44 {
                        RolloutItem::ResponseItem(
                            serde_json::from_value(serde_json::json!({
                                "type": "function_call_output",
                                "call_id": (seq - 1).to_string(),
                                "output": serde_json::json!({
                                    "changed_groups": ["web"],
                                    "unchanged_groups": [],
                                    "tools_added": [],
                                    "tools_removed": [],
                                }).to_string(),
                            }))
                            .expect("control acknowledgement"),
                        )
                    } else if seq == 42 {
                        RolloutItem::ResponseItem(
                            chaos_ipc::models::ResponseItem::FunctionCallOutput {
                                call_id: "old-call".into(),
                                tool_name: None,
                                output: chaos_ipc::models::FunctionCallOutputPayload::from_text(
                                    "old result".into(),
                                ),
                            },
                        )
                    } else {
                        compacted(&seq.to_string())
                    },
                })
                .collect(),
        })
        .await
        .expect("append through checkpoint");
    let cold = client.load_resume(process_id).await.expect("cold load");
    let checkpoint: i64 =
        sqlx::query_scalar("SELECT end_seq FROM journal_resume_state WHERE process_id=$1")
            .bind(process_id.to_string())
            .fetch_one(&pool)
            .await
            .expect("read PostgreSQL resume state");
    assert_eq!(checkpoint, end - 1);
    let warm = client.load_resume(process_id).await.expect("warm load");
    assert_eq!(warm.next_seq, end);
    assert_eq!(warm.items.len() as i64, end - 1);
    assert!(!warm.items.iter().any(|entry| entry.seq == 42));
    let split: Vec<i64> =
        sqlx::query_scalar("SELECT seq FROM journal_resume_delta($1,41,45) ORDER BY seq")
            .bind(process_id.to_string())
            .fetch_all(&pool)
            .await
            .expect("control acknowledgement across delta boundary");
    assert_eq!(split, [41, 43, 44]);
    assert_eq!(
        client
            .load_journal(process_id)
            .await
            .expect("canonical")
            .items[42]
            .seq,
        42
    );
    assert_eq!(
        serde_json::to_value(&cold.items).expect("serialize cold"),
        serde_json::to_value(&warm.items).expect("serialize warm")
    );

    let previous_default = client
        .get_default_process()
        .await
        .expect("read prior default process");
    client
        .set_default_process(process_id)
        .await
        .expect("set PostgreSQL default process");
    assert_eq!(
        client
            .get_default_process()
            .await
            .expect("read PostgreSQL default process"),
        Some(process_id)
    );
    match previous_default {
        Some(previous) => client
            .set_default_process(previous)
            .await
            .expect("restore prior default process"),
        None => {
            sqlx::query("DELETE FROM settings WHERE key = 'default_session_id'")
                .execute(&pool)
                .await
                .expect("clear test default process");
        }
    }

    client
        .release_lease(process_id, resumed_owner, resumed_lease.lease_token)
        .await
        .expect("release resumed PostgreSQL lease");
}

#[test]
fn jsonb_payloads_replace_nul_in_strings_and_keys() {
    let value = serde_json::json!({
        "output": "exit\u{0}code",
        "nested": [{"key\u{0}": "\u{0}"}, 7, null],
    });
    assert_eq!(
        super::jsonb_safe(value),
        serde_json::json!({
            "output": "exit\u{FFFD}code",
            "nested": [{"key\u{FFFD}": "\u{FFFD}"}, 7, null],
        })
    );
}

#[tokio::test]
async fn postgres_append_batch_accepts_nul_in_payloads() {
    let Some(database_url) = postgres_test_url() else {
        eprintln!("skipping PostgreSQL NUL payload validation; {TEST_DATABASE_URL_ENV} is not set");
        return;
    };
    let pool = chaos_proc::open_runtime_db_postgres_url(&database_url)
        .await
        .expect("open PostgreSQL runtime database");
    let client = JournalClient::postgres_pool(pool);

    let process_id = ProcessId::new();
    let owner_id = "postgres-owner-nul".to_string();
    let initialized = client
        .initialize_process(InitializeProcessInput {
            create: CreateProcessInput {
                process_id,
                parent: None,
                source: SessionSource::Cli,
                cwd: std::env::temp_dir().join(process_id.to_string()),
                created_at: jiff::Timestamp::now(),
                title: Some("PostgreSQL NUL payload".to_string()),
                model_provider: Some("openai".to_string()),
                cli_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            },
            owner_id: owner_id.clone(),
            ttl_ms: 30_000,
            items: vec![JournalEntry {
                seq: 0,
                recorded_at: jiff::Timestamp::now(),
                item: compacted("first"),
            }],
        })
        .await
        .expect("initialize PostgreSQL journal");
    client
        .append_batch(AppendBatchInput {
            process_id,
            owner_id: owner_id.clone(),
            lease_token: initialized.lease.lease_token.clone(),
            expected_next_seq: initialized.next_seq,
            items: vec![JournalEntry {
                seq: initialized.next_seq,
                recorded_at: jiff::Timestamp::now(),
                item: compacted("exit\u{0}code"),
            }],
        })
        .await
        .expect("append NUL payload to PostgreSQL journal");

    let loaded = client
        .load_journal(process_id)
        .await
        .expect("load PostgreSQL journal");
    assert_eq!(
        serde_json::to_value(&loaded.items[1].item).expect("serialize loaded item"),
        serde_json::to_value(compacted("exit\u{FFFD}code")).expect("serialize expected item")
    );

    client
        .release_lease(process_id, owner_id, initialized.lease.lease_token)
        .await
        .expect("release PostgreSQL lease");
}
