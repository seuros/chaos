use std::borrow::Cow;

use chaos_ipc::protocol::TurnContextItem;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::migrate::{Migration, Migrator};
use sqlx::types::Json;
use sqlx::{ColumnIndex, Connection, Database, Decode, Encode, Executor, IntoArguments, Row, Type};

use super::{POSTGRES_STATE_MIGRATOR, STATE_MIGRATOR};

const PROCESS_ID: &str = "01a07d43-796f-7881-a045-fdfe8dbdb79a";
const INSERT_ENTRY: &str =
    "INSERT INTO journal_entries (process_id, seq, recorded_at, item_type, payload_json)
     VALUES ($1, $2, $3, $4, $5)";

async fn insert_entry<DB>(
    connection: &mut DB::Connection,
    seq: i64,
    item: &Value,
) -> Result<(), sqlx::Error>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'q> Json<&'q Value>: Encode<'q, DB> + Type<DB>,
{
    sqlx::query::<DB>(INSERT_ENTRY)
        .bind(PROCESS_ID)
        .bind(seq)
        .bind(100 + seq)
        .bind(item["type"].as_str().expect("fixture type"))
        .bind(Json(item))
        .execute(connection)
        .await?;
    Ok(())
}

async fn exercise_repair<DB>(
    connection: &mut DB::Connection,
    upgrade_sql: &'static str,
) -> anyhow::Result<()>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Decode<'q, DB> + Type<DB>,
    for<'q> Json<&'q Value>: Encode<'q, DB> + Type<DB>,
    for<'r> Json<Value>: Decode<'r, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    sqlx::query::<DB>(
        "INSERT INTO processes (id, source, source_json, model_provider, cwd, created_at, updated_at)
         VALUES ($1, 'cli', '\"cli\"', 'process-provider', '/tmp', 10, 20)",
    )
    .bind(PROCESS_ID)
    .execute(&mut *connection)
    .await?;
    // Future metadata must never supply an earlier turn's provider.
    insert_entry::<DB>(connection, 100, &session_meta("future-provider")).await?;
    for (seq, item) in fixtures().iter().enumerate() {
        insert_entry::<DB>(connection, seq as i64, item).await?;
    }

    // Check each historical repair in isolation. Roll back both data and trigger
    // DDL before running the full upgrade so 0017 cannot reinstall its shim later.
    sqlx::raw_sql("SAVEPOINT failed_upgrade")
        .execute(&mut *connection)
        .await?;
    for _ in 0..2 {
        sqlx::raw_sql(upgrade_sql).execute(&mut *connection).await?;
        check_history::<DB>(connection, true).await?;
    }
    assert!(
        sqlx::raw_sql("SELECT * FROM nonexistent_upgrade_test_table")
            .execute(&mut *connection)
            .await
            .is_err()
    );
    sqlx::raw_sql("ROLLBACK TO SAVEPOINT failed_upgrade; RELEASE SAVEPOINT failed_upgrade")
        .execute(&mut *connection)
        .await?;
    check_history::<DB>(connection, false).await
}

fn split_migrations(
    migrator: &'static Migrator,
    version: i64,
) -> (&'static [Migration], &'static [Migration]) {
    let count = migrator
        .migrations
        .iter()
        .position(|step| step.version == version)
        .expect("turn provider migration");
    migrator.migrations.split_at(count)
}

fn session_meta(provider: &str) -> Value {
    json!({"type": "session_meta", "payload": {
        "source": "cli", "base_instructions": null, "model_provider": provider
    }})
}

fn turn() -> Value {
    json!({
        "type": "turn_context",
        "payload": {
            "cwd": "/tmp",
            "approval_policy": "headless",
            "vfs_policy": { "kind": "unrestricted" },
            "socket_policy": "restricted",
            "model": "saved-model",
            "effort": "high",
            "summary": "auto"
        }
    })
}

fn turn_with_provider(provider: Value) -> Value {
    let mut item = turn();
    item["payload"]["model_provider"] = provider;
    item
}

fn fixtures() -> Vec<Value> {
    vec![
        turn(),
        session_meta("session-provider"),
        turn(),
        turn_with_provider(json!("turn-provider")),
        turn_with_provider(Value::Null),
        json!({"type": "response_item", "payload": {"type": "other"}}),
        session_meta("later-provider"),
        turn(),
    ]
}

fn check_rows(rows: Vec<(i64, i64, Value)>, upgraded: bool) {
    let expected = [
        Some("process-provider"),
        None,
        Some("session-provider"),
        Some("turn-provider"),
        Some("session-provider"),
        None,
        None,
        Some("later-provider"),
    ];
    assert_eq!(rows.len(), expected.len());
    for (index, ((seq, timestamp, actual), (mut original, provider))) in rows
        .into_iter()
        .zip(fixtures().into_iter().zip(expected))
        .enumerate()
    {
        assert_eq!(seq, index as i64);
        assert_eq!(timestamp, 100 + seq);
        if upgraded && let Some(provider) = provider {
            original["payload"]["model_provider"] = json!(provider);
            let turn =
                TurnContextItem::deserialize(&actual["payload"]).expect("strict turn must load");
            assert_eq!(turn.model_provider, provider);
            assert_eq!(turn.model, "saved-model");
        }
        assert_eq!(actual, original, "only the missing provider may change");
    }
}

async fn check_history<DB>(connection: &mut DB::Connection, upgraded: bool) -> anyhow::Result<()>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Decode<'q, DB> + Type<DB>,
    for<'r> Json<Value>: Decode<'r, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    let rows = sqlx::query::<DB>(
        "SELECT seq, recorded_at, payload_json FROM journal_entries WHERE seq < 100 ORDER BY seq",
    )
    .fetch_all(&mut *connection)
    .await?;
    check_rows(
        rows.into_iter()
            .map(|row| (row.get(0), row.get(1), row.get::<Json<Value>, _>(2).0))
            .collect(),
        upgraded,
    );
    let updated_at =
        sqlx::query_scalar::<DB, i64>("SELECT updated_at FROM processes WHERE id = $1")
            .bind(PROCESS_ID)
            .fetch_one(&mut *connection)
            .await?;
    assert_eq!(updated_at, 20);
    for statement in [
        "UPDATE journal_entries SET recorded_at = 999",
        "DELETE FROM journal_entries",
    ] {
        sqlx::raw_sql("SAVEPOINT guard_check")
            .execute(&mut *connection)
            .await?;
        let error = sqlx::query::<DB>(statement)
            .execute(&mut *connection)
            .await
            .err()
            .expect("append-only guard");
        assert!(error.to_string().contains("append-only"));
        sqlx::raw_sql("ROLLBACK TO SAVEPOINT guard_check; RELEASE SAVEPOINT guard_check")
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_turn_provider_upgrade_preserves_history_and_guards() -> anyhow::Result<()> {
    sqlite_upgrade(16).await
}

#[tokio::test]
async fn sqlite_turn_provider_upgrade_rejects_invalid_writes() -> anyhow::Result<()> {
    sqlite_upgrade(17).await
}

async fn sqlite_upgrade(version: i64) -> anyhow::Result<()> {
    let mut connection = sqlx::SqliteConnection::connect("sqlite::memory:").await?;
    let (before, pending) = split_migrations(&STATE_MIGRATOR, version);
    Migrator {
        migrations: Cow::Borrowed(before),
        ..Migrator::DEFAULT
    }
    .run(&mut connection)
    .await?;
    exercise_repair::<sqlx::Sqlite>(&mut connection, pending[0].sql.as_str()).await?;
    STATE_MIGRATOR.run(&mut connection).await?;
    exercise_writes::<sqlx::Sqlite>(&mut connection).await?;
    // A later startup must accept the recorded checksums and remain a no-op.
    STATE_MIGRATOR.run(&mut connection).await?;
    connection.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; uses a transaction-local schema and rolls it back"]
async fn postgres_turn_provider_upgrade_preserves_history_and_guards() -> anyhow::Result<()> {
    postgres_upgrade(16).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; uses a transaction-local schema and rolls it back"]
async fn postgres_turn_provider_upgrade_rejects_invalid_writes() -> anyhow::Result<()> {
    postgres_upgrade(17).await
}

async fn postgres_upgrade(version: i64) -> anyhow::Result<()> {
    // Never open the production runtime/migrator: isolate all DDL and fixtures.
    let url = std::env::var("TEST_DATABASE_URL")?;
    let mut connection = sqlx::PgConnection::connect(&url).await?;
    let mut tx = connection.begin().await?;
    let schema = format!("turn_provider_test_{}", uuid::Uuid::new_v4().simple());
    // The identifier contains only a fixed prefix and locally generated hex.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {schema}; SET LOCAL search_path = {schema};"
    )))
    .execute(&mut *tx)
    .await?;
    let (before, pending) = split_migrations(&POSTGRES_STATE_MIGRATOR, version);
    for step in before {
        sqlx::raw_sql(step.sql.as_str()).execute(&mut *tx).await?;
    }
    exercise_repair::<sqlx::Postgres>(&mut tx, pending[0].sql.as_str()).await?;
    for step in pending {
        sqlx::raw_sql(step.sql.as_str()).execute(&mut *tx).await?;
    }
    exercise_writes::<sqlx::Postgres>(&mut tx).await?;
    tx.rollback().await?;
    connection.close().await?;
    Ok(())
}

async fn exercise_writes<DB>(connection: &mut DB::Connection) -> anyhow::Result<()>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Decode<'q, DB> + Type<DB>,
    for<'q> Json<&'q Value>: Encode<'q, DB> + Type<DB>,
    for<'r> Json<Value>: Decode<'r, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    check_history::<DB>(connection, true).await?;

    // Neither session nor process metadata may supply a provider for new turns.
    for item in [
        turn(),
        turn_with_provider(Value::Null),
        turn_with_provider(json!("")),
        turn_with_provider(json!(" \t\n")),
        turn_with_provider(json!("\u{a0}\u{2003}")),
        turn_with_provider(json!(42)),
        turn_with_provider(json!(false)),
        turn_with_provider(json!([])),
        turn_with_provider(json!({})),
        json!({"type": "turn_context"}),
        json!({"type": "turn_context", "payload": null}),
    ] {
        sqlx::raw_sql("SAVEPOINT malformed_turn")
            .execute(&mut *connection)
            .await?;
        let error = insert_entry::<DB>(connection, 8, &item)
            .await
            .expect_err("turn without a nonblank provider must fail");
        assert!(
            error.to_string().contains("model_provider"),
            "{item}: {error}"
        );
        sqlx::raw_sql("ROLLBACK TO SAVEPOINT malformed_turn; RELEASE SAVEPOINT malformed_turn")
            .execute(&mut *connection)
            .await?;
    }

    // Validate the provider without trimming it or rewriting any other fields.
    let canonical = turn_with_provider(json!(" writer-provider "));
    insert_entry::<DB>(connection, 8, &canonical).await?;
    let stored = sqlx::query_scalar::<DB, Json<Value>>(
        "SELECT payload_json FROM journal_entries WHERE process_id = $1 AND seq = 8",
    )
    .bind(PROCESS_ID)
    .fetch_one(&mut *connection)
    .await?;
    assert_eq!(stored.0, canonical);
    TurnContextItem::deserialize(&stored.0["payload"])?;
    let response = json!({"type": "response_item", "payload": {"type": "other"}});
    insert_entry::<DB>(connection, 9, &response).await?;
    Ok(())
}
