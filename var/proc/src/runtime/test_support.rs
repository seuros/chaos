#[cfg(test)]
use chaos_ipc::ProcessId;
#[cfg(test)]
use chaos_ipc::models::ContentItem;
#[cfg(test)]
use chaos_ipc::models::ResponseItem;
#[cfg(test)]
use chaos_ipc::protocol::ApprovalPolicy;
#[cfg(test)]
use chaos_ipc::protocol::RolloutItem;
#[cfg(test)]
use chaos_ipc::protocol::SandboxPolicy;
#[cfg(test)]
use sqlx::PgPool;
#[cfg(test)]
use sqlx::postgres::PgConnectOptions;
#[cfg(test)]
use sqlx::postgres::PgPoolOptions;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use std::str::FromStr;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::time::SystemTime;
#[cfg(test)]
use std::time::UNIX_EPOCH;
#[cfg(test)]
use uuid::Uuid;

#[cfg(test)]
use super::RuntimeDbHandle;
#[cfg(test)]
use super::StateRuntime;
#[cfg(test)]
use crate::ProcessMetadata;

#[cfg(test)]
pub(super) fn unique_temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    std::env::temp_dir().join(format!(
        "chaos-state-runtime-test-{nanos}-{}",
        Uuid::new_v4()
    ))
}

#[cfg(test)]
pub(crate) fn user_message_item(content: ContentItem) -> RolloutItem {
    RolloutItem::ResponseItem(ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![content],
        end_turn: None,
        phase: None,
    })
}

#[cfg(test)]
pub(super) async fn init_runtime() -> (PathBuf, Arc<StateRuntime>) {
    let chaos_home = unique_temp_dir();
    let runtime = StateRuntime::init(chaos_home.clone(), "test-provider".to_string())
        .await
        .expect("initialize runtime");
    (chaos_home, runtime)
}

#[cfg(test)]
pub(super) async fn open_sqlite_db(home: &Path) -> anyhow::Result<RuntimeDbHandle> {
    Ok(RuntimeDbHandle::Sqlite(
        StateRuntime::init(home.into(), "test".into()).await?,
    ))
}

#[cfg(test)]
pub(super) async fn sqlite_db() -> anyhow::Result<(tempfile::TempDir, RuntimeDbHandle)> {
    let home = tempfile::tempdir()?;
    let db = open_sqlite_db(home.path()).await?;
    Ok((home, db))
}

#[cfg(test)]
pub(super) async fn postgres_test_schema(
    prefix: &str,
    admin_connections: u32,
    connections: u32,
) -> anyhow::Result<(PgPool, PgPool, String)> {
    let url = std::env::var("TEST_DATABASE_URL")?;
    let admin = PgPoolOptions::new()
        .max_connections(admin_connections)
        .connect(&url)
        .await?;
    let schema = format!("{prefix}_{}", Uuid::new_v4().simple());
    // The schema name contains only a fixed prefix and a locally generated UUID.
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let options = PgConnectOptions::from_str(&url)?.options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(connections)
        .connect_with(options)
        .await?;
    Ok((pool, admin, schema))
}

#[cfg(test)]
pub(super) async fn drop_postgres_test_schema(
    pool: PgPool,
    admin: PgPool,
    schema: &str,
) -> anyhow::Result<()> {
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

#[cfg(test)]
pub(super) fn test_process_metadata(
    _codex_home: &Path,
    process_id: ProcessId,
    cwd: PathBuf,
) -> ProcessMetadata {
    let now = jiff::Timestamp::from_second(1_700_000_000).expect("timestamp");
    ProcessMetadata {
        id: process_id,
        created_at: now,
        updated_at: now,
        source: "cli".to_string(),
        agent_nickname: None,
        agent_role: None,
        model_provider: "test-provider".to_string(),
        cwd,
        cli_version: "0.0.0".to_string(),
        title: String::new(),
        sandbox_policy: crate::extract::enum_to_string(&SandboxPolicy::new_read_only_policy()),
        approval_mode: crate::extract::enum_to_string(&ApprovalPolicy::Interactive),
        tokens_used: 0,
        first_user_message: Some("hello".to_string()),
        archived_at: None,
        git_sha: None,
        git_branch: None,
        git_origin_url: None,
    }
}
