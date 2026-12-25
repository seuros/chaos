use chaos_ipc::ProcessId;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::RolloutItem;
use pretty_assertions::assert_eq;
use sqlx::Row;
use uuid::Uuid;

#[tokio::test]
async fn sqlite_message_history_upgrade_keeps_only_attributable_prompts_in_recall()
-> anyhow::Result<()> {
    use super::STATE_MIGRATOR;
    use sqlx::migrate::Migrator;
    use std::borrow::Cow;

    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await?;
    let previous = STATE_MIGRATOR
        .migrations
        .partition_point(|m| m.version < 43);
    Migrator {
        migrations: Cow::Borrowed(&STATE_MIGRATOR.migrations[..previous]),
        ..Migrator::DEFAULT
    }
    .run(&pool)
    .await?;
    sqlx::raw_sql(
        r#"
        INSERT INTO processes (id, source, source_json, cwd, created_at, updated_at)
        VALUES ('a', 'cli', '"cli"', '/work/app', 1, 2),
               ('b', 'cli', '"cli"', '/work/app-two', 1, 2);
        INSERT INTO message_history (conversation_id, ts, text, estimated_bytes)
        VALUES ('a', 1, 'first', 5), ('b', 2, 'other', 5),
               ('missing', 3, 'unknown', 7), ('a', 4, 'last', 4);
        "#,
    )
    .execute(&pool)
    .await?;
    STATE_MIGRATOR.run(&pool).await?;

    let db = crate::StateRuntime::from_sqlite_pool(Default::default(), "test".into(), pool);
    let (log_id, count) = db.message_history_metadata("/work/app").await?;
    assert_eq!(count, 2);
    let last = db.get_message_history_entry("/work/app", log_id, 1).await?;
    assert_eq!(last.map(|entry| entry.text).as_deref(), Some("last"));
    assert_eq!(db.message_history_metadata("/work/app-two").await?.1, 1);
    let unknown: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM message_history WHERE project_path IS NULL")
            .fetch_one(db.pool())
            .await?;
    assert_eq!(unknown, 1);
    Ok(())
}

#[tokio::test]
async fn sqlite_preview_backfill_repairs_legacy_blank_metadata() {
    let chaos_home =
        std::env::temp_dir().join(format!("chaos-preview-backfill-{}", Uuid::now_v7()));
    let runtime = crate::StateRuntime::init(chaos_home.clone(), "test-provider".to_string())
        .await
        .expect("runtime db should initialize");
    let process_id =
        ProcessId::from_string("00000000-0000-0000-0000-000000000512").expect("valid process id");

    sqlx::query(
        r#"
INSERT INTO processes (
    id,
    source,
    source_json,
    model_provider,
    cwd,
    created_at,
    updated_at,
    title,
    first_user_message
) VALUES (?, 'cli', '"cli"', 'test-provider', '/tmp/project', 1, 2, '', '')
            "#,
    )
    .bind(process_id.to_string())
    .execute(runtime.pool())
    .await
    .expect("legacy process row should insert");

    let context_item = RolloutItem::ResponseItem(ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: concat!(
                "<environment_context>\n",
                "  <cwd>/old/project</cwd>\n",
                "</environment_context>\n",
                "<environment_context>\n",
                "  <shell>zsh</shell>\n",
                "</environment_context>"
            )
            .to_string(),
        }],
        end_turn: None,
        phase: None,
    });
    let request_item = RolloutItem::ResponseItem(ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: "## My request for Chaos: Recover the conversation title".to_string(),
        }],
        end_turn: None,
        phase: None,
    });
    for (seq, item) in [context_item, request_item].into_iter().enumerate() {
        sqlx::query(
            r#"
INSERT INTO journal_entries (process_id, seq, recorded_at, item_type, payload_json)
VALUES (?, ?, 2, 'response_item', ?)
            "#,
        )
        .bind(process_id.to_string())
        .bind(seq as i64)
        .bind(serde_json::to_string(&item).expect("rollout item should serialize"))
        .execute(runtime.pool())
        .await
        .expect("legacy journal entry should insert");
    }

    sqlx::raw_sql(include_str!(
        "../../db/migrate/sqlite/0013_retry_process_preview_backfill.sql"
    ))
    .execute(runtime.pool())
    .await
    .expect("preview backfill should run");

    let row =
        sqlx::query("SELECT title, first_user_message, updated_at FROM processes WHERE id = ?")
            .bind(process_id.to_string())
            .fetch_one(runtime.pool())
            .await
            .expect("repaired metadata should load");
    assert_eq!(
        row.try_get::<String, _>("first_user_message")
            .expect("first_user_message"),
        "Recover the conversation title"
    );
    assert_eq!(
        row.try_get::<String, _>("title").expect("title"),
        "Recover the conversation title"
    );
    assert_eq!(
        row.try_get::<i64, _>("updated_at").expect("updated_at"),
        2,
        "metadata repair must not make an old session look newly updated"
    );

    let _ = tokio::fs::remove_dir_all(chaos_home).await;
}
