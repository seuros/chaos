use crate::LogEntry;
use crate::LogQuery;
use crate::LogRow;
use crate::MinionJob;
use crate::MinionJobCreateParams;
use crate::MinionJobItem;
use crate::MinionJobItemCreateParams;
use crate::MinionJobItemStatus;
use crate::MinionJobProgress;
use crate::MinionJobStatus;
use crate::ProcessMetadata;
use crate::ProcessMetadataBuilder;
use crate::ProcessesPage;
use crate::SortKey;
use crate::apply_rollout_item;
use crate::migrations::POSTGRES_STATE_MIGRATOR;
use crate::migrations::STATE_MIGRATOR;
use crate::model::MinionJobProgressRow;
use crate::model::MinionJobRow;
use crate::model::ProcessRow;
use crate::model::anchor_from_item;
use crate::model::datetime_to_epoch_seconds;
use crate::model::epoch_seconds_to_datetime as timestamp_from_epoch;
use chaos_ipc::ProcessId;
use chaos_ipc::config_types::TrustLevel;
use chaos_ipc::dynamic_tools::DynamicToolSpec;
use chaos_ipc::protocol::RolloutItem;
use chaos_sysctl::types::McpServerConfig;
use log::LevelFilter;
use serde_json::Value;
use sqlx::ConnectOptions;
use sqlx::Connection as _;
use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::postgres::PgConnectOptions;
use sqlx::postgres::PgPoolOptions;
use sqlx::postgres::PgRow;
use sqlx::sqlite::SqliteAutoVacuum;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqliteJournalMode;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::sqlite::SqliteSynchronous;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use processes::{extract_dynamic_tools, extract_memory_mode};

mod agent_roles;
mod documents;
mod hooks;
mod logs;
mod message_history;
mod minion_jobs;
mod planning;
mod processes;
mod recovery_checkpoints;
mod reviewer_orchestration;
mod settings;
pub use agent_roles::AgentRoleRecord;
pub use documents::{DocumentKind, StoredDocument};
pub use recovery_checkpoints::{
    MAX_RECOVERY_CHECKPOINT_BYTES, MAX_RECOVERY_CHECKPOINTS, RecoveryCheckpoint,
    RecoveryCheckpointCommit, RecoveryCheckpointNote, RecoveryCheckpointWrite,
};
pub use settings::{ApprovalState, RememberedApproval, SettingsSnapshot};
#[cfg(test)]
mod test_support;

// "Partition" is the retention bucket we cap at 10 MiB:
// - one bucket per non-null process_id
// - one bucket per processless (process_id IS NULL) non-null process_uuid
// - one bucket for processless rows with process_uuid IS NULL
const LOG_PARTITION_SIZE_LIMIT_BYTES: i64 = 10 * 1024 * 1024;
const LOG_PARTITION_ROW_LIMIT: i64 = 1_000;
const POSTGRES_POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// A clamp wiretap exchange to persist in the runtime DB.
#[derive(Debug, Clone, Default)]
pub struct ClampExchangeRecord {
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    pub method: String,
    pub path: String,
    pub status: Option<i64>,
    pub headers_json: Value,
    pub request_json: Option<Value>,
    pub response_body: Option<String>,
    pub response_truncated: bool,
}

/// One stored project trust decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTrustRecord {
    pub project_path: String,
    pub trust_level: TrustLevel,
    pub updated_at: i64,
}

/// A compare-and-set project trust entry: applied only when the stored decision
/// equals `expected` (`None` means "no stored decision"). An entry whose
/// `expected` already equals `desired` changes nothing but is still checked, so
/// a batch commits only if every entry the operator reviewed is still as seen.
/// There is no way to delete a decision here: a revocation is stored as
/// `Untrusted`, so a later stale manifest cannot mistake it for "never decided".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTrustChange {
    pub project_path: PathBuf,
    pub expected: Option<TrustLevel>,
    pub desired: TrustLevel,
}

fn trust_level_label(level: Option<TrustLevel>) -> String {
    level.map_or_else(|| "none".to_string(), |level| level.to_string())
}

fn project_trust_conflict(change: &ProjectTrustChange, found: Option<TrustLevel>) -> anyhow::Error {
    anyhow::anyhow!(
        "project trust conflict at {}: expected {}, found {}; no changes were applied",
        change.project_path.display(),
        trust_level_label(change.expected),
        trust_level_label(found)
    )
}

/// What an operator did to an MCP server, recorded as a configuration event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerEvent {
    Enabled,
    Disabled,
    Removed,
    LoggedIn,
    LoggedOut,
}

impl McpServerEvent {
    fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "mcp_server_enabled",
            Self::Disabled => "mcp_server_disabled",
            Self::Removed => "mcp_server_removed",
            Self::LoggedIn => "mcp_server_logged_in",
            Self::LoggedOut => "mcp_server_logged_out",
        }
    }
}

fn mcp_server_subject(name: &str, actor: &str) -> anyhow::Result<String> {
    Ok(serde_json::to_string(&serde_json::json!({
        "server": name,
        "actor": actor,
    }))?)
}

/// Who made a batch of project trust changes, recorded with every change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTrustAudit {
    pub installation_id: String,
    pub actor: String,
    pub manifest_digest: Option<String>,
}

/// The `configuration_events` row for one trust write: the event names the
/// stored decision; the subject carries path, before/after, actor and digest.
fn project_trust_event(
    path: &str,
    before: Option<TrustLevel>,
    after: TrustLevel,
    installation_id: Option<&str>,
    actor: &str,
    manifest_digest: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let event = format!("project_trust_{after}");
    let subject = serde_json::to_string(&serde_json::json!({
        "project_path": path,
        "before": trust_level_label(before),
        "after": after.to_string(),
        "installation_id": installation_id,
        "actor": actor,
        "manifest_digest": manifest_digest,
    }))?;
    Ok((event, subject))
}

#[derive(Clone)]
pub struct StateRuntime {
    chaos_home: PathBuf,
    default_provider: String,
    pool: Arc<sqlx::SqlitePool>,
}

#[derive(Clone)]
pub enum RuntimeDbHandle {
    Postgres(Arc<PostgresRuntime>),
    Sqlite(Arc<StateRuntime>),
}

impl std::fmt::Debug for RuntimeDbHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Postgres(_) => "Postgres(..)",
            Self::Sqlite(_) => "Sqlite(..)",
        })
    }
}

#[derive(Clone)]
pub struct PostgresRuntime {
    chaos_home: PathBuf,
    default_provider: String,
    pool: PgPool,
}

impl StateRuntime {
    /// Initialize the runtime DB using the provided ChaOS home and default provider.
    ///
    /// This opens (and migrates) the SQLite database under `chaos_home`.
    ///
    pub async fn init(chaos_home: PathBuf, default_provider: String) -> anyhow::Result<Arc<Self>> {
        tokio::fs::create_dir_all(&chaos_home).await?;
        let runtime_path = runtime_db_path(chaos_home.as_path());
        let pool = Arc::new(open_sqlite(&runtime_path, &STATE_MIGRATOR).await?);
        Ok(Self::from_sqlite_pool(
            chaos_home,
            default_provider,
            Arc::unwrap_or_clone(pool),
        ))
    }

    /// Build a runtime handle around an already-open SQLite pool.
    pub fn from_sqlite_pool(
        chaos_home: PathBuf,
        default_provider: String,
        pool: SqlitePool,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool: Arc::new(pool),
            chaos_home,
            default_provider,
        })
    }

    /// Return the configured ChaOS home directory for this runtime.
    pub fn chaos_home(&self) -> &Path {
        self.chaos_home.as_path()
    }

    /// Return a reference to the runtime SQLite pool.
    pub fn pool(&self) -> &SqlitePool {
        self.pool.as_ref()
    }

    async fn get_project_trust(&self, project_path: &Path) -> anyhow::Result<Option<TrustLevel>> {
        let row = sqlx::query(
            r#"
SELECT trust_level
FROM project_trust
WHERE project_path = ?
            "#,
        )
        .bind(project_path.to_string_lossy().to_string())
        .fetch_optional(self.pool())
        .await?;
        row.map(|row| {
            let trust_level: String = row.try_get("trust_level")?;
            parse_trust_level(&trust_level)
        })
        .transpose()
    }

    async fn set_project_trust(
        &self,
        project_path: &Path,
        trust_level: TrustLevel,
        installation_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let path = project_path.to_string_lossy().to_string();
        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        let before = sqlx::query_scalar::<_, String>(
            "SELECT trust_level FROM project_trust WHERE project_path = ?",
        )
        .bind(&path)
        .fetch_optional(&mut *tx)
        .await?
        .map(|level| parse_trust_level(&level))
        .transpose()?;
        sqlx::query(
            r#"
INSERT INTO project_trust (
    project_path,
    trust_level,
    created_at,
    updated_at
) VALUES (
    ?,
    ?,
    UNIXEPOCH(),
    UNIXEPOCH()
)
ON CONFLICT(project_path) DO UPDATE
SET trust_level = excluded.trust_level,
    updated_at = UNIXEPOCH()
            "#,
        )
        .bind(&path)
        .bind(trust_level.to_string())
        .execute(&mut *tx)
        .await?;
        let (event, subject) = project_trust_event(
            &path,
            before,
            trust_level,
            installation_id,
            "onboarding",
            None,
        )?;
        sqlx::query(
            "INSERT INTO configuration_events (id, event, subject, created_at) \
             VALUES (?, ?, ?, UNIXEPOCH())",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(event)
        .bind(subject)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn list_project_trust(&self) -> anyhow::Result<Vec<ProjectTrustRecord>> {
        let rows = sqlx::query(
            "SELECT project_path, trust_level, updated_at FROM project_trust \
             ORDER BY project_path ASC",
        )
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|row| {
                let trust_level: String = row.try_get("trust_level")?;
                Ok(ProjectTrustRecord {
                    project_path: row.try_get("project_path")?,
                    trust_level: parse_trust_level(&trust_level)?,
                    updated_at: row.try_get("updated_at")?,
                })
            })
            .collect()
    }

    async fn apply_project_trust_changes(
        &self,
        changes: &[ProjectTrustChange],
        audit: &ProjectTrustAudit,
    ) -> anyhow::Result<()> {
        // IMMEDIATE takes the write lock before the first read, so every check
        // and write in this batch happens against one serialized state.
        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        for change in changes {
            let path = change.project_path.to_string_lossy().to_string();
            let ok = match change.expected {
                None => {
                    sqlx::query(
                        r#"
INSERT INTO project_trust (project_path, trust_level, created_at, updated_at)
VALUES (?, ?, UNIXEPOCH(), UNIXEPOCH())
ON CONFLICT(project_path) DO NOTHING
                    "#,
                    )
                    .bind(&path)
                    .bind(change.desired.to_string())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                        == 1
                }
                Some(expected) if expected == change.desired => {
                    let found: Option<String> = sqlx::query_scalar(
                        "SELECT trust_level FROM project_trust WHERE project_path = ?",
                    )
                    .bind(&path)
                    .fetch_optional(&mut *tx)
                    .await?;
                    found.as_deref() == Some(expected.to_string().as_str())
                }
                Some(expected) => {
                    sqlx::query(
                        r#"
UPDATE project_trust
SET trust_level = ?, updated_at = UNIXEPOCH()
WHERE project_path = ? AND trust_level = ?
                    "#,
                    )
                    .bind(change.desired.to_string())
                    .bind(&path)
                    .bind(expected.to_string())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                        == 1
                }
            };
            if !ok {
                let found =
                    sqlx::query("SELECT trust_level FROM project_trust WHERE project_path = ?")
                        .bind(&path)
                        .fetch_optional(&mut *tx)
                        .await?
                        .map(|row| parse_trust_level(&row.try_get::<String, _>("trust_level")?))
                        .transpose()?;
                return Err(project_trust_conflict(change, found));
            }
            if change.expected != Some(change.desired) {
                let (event, subject) = project_trust_event(
                    &path,
                    change.expected,
                    change.desired,
                    Some(audit.installation_id.as_str()),
                    &audit.actor,
                    audit.manifest_digest.as_deref(),
                )?;
                sqlx::query(
                    "INSERT INTO configuration_events (id, event, subject, created_at) \
                     VALUES (?, ?, ?, UNIXEPOCH())",
                )
                .bind(Uuid::now_v7().to_string())
                .bind(event)
                .bind(subject)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn list_global_mcp_servers(
        &self,
    ) -> anyhow::Result<std::collections::BTreeMap<String, McpServerConfig>> {
        let rows = sqlx::query(
            r#"
SELECT name, config_json
FROM global_mcp_servers
ORDER BY name ASC
            "#,
        )
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|row| {
                let name: String = row.try_get("name")?;
                let config_json: String = row.try_get("config_json")?;
                let config = serde_json::from_str::<McpServerConfig>(&config_json)?;
                Ok((name, config))
            })
            .collect()
    }

    async fn get_global_mcp_server(&self, name: &str) -> anyhow::Result<Option<McpServerConfig>> {
        let row = sqlx::query(
            r#"
SELECT config_json
FROM global_mcp_servers
WHERE name = ?
            "#,
        )
        .bind(name)
        .fetch_optional(self.pool())
        .await?;
        row.map(|row| {
            let config_json: String = row.try_get("config_json")?;
            Ok(serde_json::from_str::<McpServerConfig>(&config_json)?)
        })
        .transpose()
    }

    async fn upsert_global_mcp_server(
        &self,
        name: &str,
        config: &McpServerConfig,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
INSERT INTO global_mcp_servers (
    name,
    config_json,
    created_at,
    updated_at
) VALUES (
    ?,
    ?,
    UNIXEPOCH(),
    UNIXEPOCH()
)
ON CONFLICT(name) DO UPDATE
SET config_json = excluded.config_json,
    updated_at = UNIXEPOCH()
            "#,
        )
        .bind(name)
        .bind(serde_json::to_string(config)?)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn record_clamp_exchange(&self, rec: &ClampExchangeRecord) -> anyhow::Result<()> {
        sqlx::query(
            r#"
INSERT INTO clamp_exchanges (
    session_id,
    turn_id,
    created_at,
    method,
    path,
    status,
    headers_json,
    request_json,
    response_body,
    response_truncated
) VALUES (?, ?, UNIXEPOCH(), ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(rec.session_id.as_deref())
        .bind(rec.turn_id.as_deref())
        .bind(&rec.method)
        .bind(&rec.path)
        .bind(rec.status)
        .bind(serde_json::to_string(&rec.headers_json)?)
        .bind(
            rec.request_json
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(rec.response_body.as_deref())
        .bind(i64::from(rec.response_truncated))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn delete_global_mcp_server(&self, name: &str) -> anyhow::Result<bool> {
        let result = sqlx::query(
            r#"
DELETE FROM global_mcp_servers
WHERE name = ?
            "#,
        )
        .bind(name)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn change_global_mcp_server(
        &self,
        name: &str,
        config: Option<&McpServerConfig>,
        event: McpServerEvent,
        actor: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool().begin().await?;
        let changed = match config {
            Some(config) => sqlx::query(
                "INSERT INTO global_mcp_servers (name, config_json, created_at, updated_at) \
                 VALUES (?, ?, UNIXEPOCH(), UNIXEPOCH()) \
                 ON CONFLICT(name) DO UPDATE SET config_json = excluded.config_json, \
                 updated_at = UNIXEPOCH()",
            )
            .bind(name)
            .bind(serde_json::to_string(config)?)
            .execute(&mut *tx)
            .await?
            .rows_affected(),
            None => sqlx::query("DELETE FROM global_mcp_servers WHERE name = ?")
                .bind(name)
                .execute(&mut *tx)
                .await?
                .rows_affected(),
        } > 0;
        if changed {
            sqlx::query(
                "INSERT INTO configuration_events (id, event, subject, created_at) \
                 VALUES (?, ?, ?, UNIXEPOCH())",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(event.as_str())
            .bind(mcp_server_subject(name, actor)?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(changed)
    }

    async fn record_mcp_server_event(
        &self,
        name: &str,
        event: McpServerEvent,
        actor: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO configuration_events (id, event, subject, created_at) \
             VALUES (?, ?, ?, UNIXEPOCH())",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(event.as_str())
        .bind(mcp_server_subject(name, actor)?)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn replace_global_mcp_servers(
        &self,
        servers: &std::collections::BTreeMap<String, McpServerConfig>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("DELETE FROM global_mcp_servers")
            .execute(&mut *tx)
            .await?;
        for (name, config) in servers {
            sqlx::query(
                r#"
INSERT INTO global_mcp_servers (
    name,
    config_json,
    created_at,
    updated_at
) VALUES (
    ?,
    ?,
    UNIXEPOCH(),
    UNIXEPOCH()
)
                "#,
            )
            .bind(name)
            .bind(serde_json::to_string(config)?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl RuntimeDbHandle {
    pub fn from_sqlite_pool(
        chaos_home: PathBuf,
        default_provider: String,
        pool: SqlitePool,
    ) -> Self {
        Self::Sqlite(StateRuntime::from_sqlite_pool(
            chaos_home,
            default_provider,
            pool,
        ))
    }

    pub fn from_postgres_pool(chaos_home: PathBuf, default_provider: String, pool: PgPool) -> Self {
        Self::Postgres(Arc::new(PostgresRuntime {
            chaos_home,
            default_provider,
            pool,
        }))
    }

    pub fn chaos_home(&self) -> &Path {
        match self {
            Self::Postgres(runtime) => runtime.chaos_home.as_path(),
            Self::Sqlite(runtime) => runtime.chaos_home(),
        }
    }

    #[cfg(test)]
    pub(crate) fn sqlite_pool_cloned(&self) -> Option<SqlitePool> {
        match self {
            Self::Postgres(_) => None,
            Self::Sqlite(runtime) => Some(runtime.pool().to_owned()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn list_processes(
        &self,
        page_size: usize,
        anchor: Option<&crate::Anchor>,
        sort_key: crate::SortKey,
        allowed_sources: &[String],
        model_providers: Option<&[String]>,
        archived_only: bool,
        search_term: Option<&str>,
    ) -> anyhow::Result<crate::ProcessesPage> {
        match self {
            Self::Postgres(runtime) => {
                runtime
                    .list_processes(
                        page_size,
                        anchor,
                        sort_key,
                        allowed_sources,
                        model_providers,
                        archived_only,
                        search_term,
                    )
                    .await
            }
            Self::Sqlite(runtime) => {
                runtime
                    .list_processes(
                        page_size,
                        anchor,
                        sort_key,
                        allowed_sources,
                        model_providers,
                        archived_only,
                        search_term,
                    )
                    .await
            }
        }
    }

    pub async fn list_process_ids(
        &self,
        limit: usize,
        anchor: Option<&crate::Anchor>,
        sort_key: crate::SortKey,
        allowed_sources: &[String],
        model_providers: Option<&[String]>,
        archived_only: bool,
    ) -> anyhow::Result<Vec<ProcessId>> {
        match self {
            Self::Postgres(runtime) => {
                runtime
                    .list_process_ids(
                        limit,
                        anchor,
                        sort_key,
                        allowed_sources,
                        model_providers,
                        archived_only,
                    )
                    .await
            }
            Self::Sqlite(runtime) => {
                runtime
                    .list_process_ids(
                        limit,
                        anchor,
                        sort_key,
                        allowed_sources,
                        model_providers,
                        archived_only,
                    )
                    .await
            }
        }
    }

    chaos_dispatch::backend_dispatch! {
        pub async fn archive_process_metadata(
            &self,
            id: ProcessId,
            archived_at: jiff::Timestamp,
        ) -> anyhow::Result<()>;
        pub async fn get_process(&self, id: ProcessId) -> anyhow::Result<Option<ProcessMetadata>>;
        pub async fn find_process_ids_by_parent_and_role(
            &self,
            parent_process_id: ProcessId,
            agent_role: &str,
        ) -> anyhow::Result<Vec<ProcessId>>;
        pub async fn get_dynamic_tools(
            &self,
            process_id: ProcessId,
        ) -> anyhow::Result<Option<Vec<DynamicToolSpec>>>;
        pub async fn persist_dynamic_tools(
            &self,
            process_id: ProcessId,
            tools: Option<&[DynamicToolSpec]>,
        ) -> anyhow::Result<()>;
        pub async fn get_project_trust(
            &self,
            project_path: &Path,
        ) -> anyhow::Result<Option<TrustLevel>>;
        pub async fn set_project_trust(
            &self,
            project_path: &Path,
            trust_level: TrustLevel,
            installation_id: Option<&str>,
        ) -> anyhow::Result<()>;
        pub async fn list_project_trust(&self) -> anyhow::Result<Vec<ProjectTrustRecord>>;
        /// Apply every change or none: each must find exactly its expected decision.
        pub async fn apply_project_trust_changes(
            &self,
            changes: &[ProjectTrustChange],
            audit: &ProjectTrustAudit,
        ) -> anyhow::Result<()>;
        pub async fn list_global_mcp_servers(
            &self,
        ) -> anyhow::Result<std::collections::BTreeMap<String, McpServerConfig>>;
        pub async fn get_global_mcp_server(
            &self,
            name: &str,
        ) -> anyhow::Result<Option<McpServerConfig>>;
        pub async fn upsert_global_mcp_server(
            &self,
            name: &str,
            config: &McpServerConfig,
        ) -> anyhow::Result<()>;
        /// Persist a clamp wiretap exchange.
        pub async fn record_clamp_exchange(&self, rec: &ClampExchangeRecord) -> anyhow::Result<()>;
        pub async fn delete_global_mcp_server(&self, name: &str) -> anyhow::Result<bool>;
        /// Write (`Some`) or delete (`None`) a global server and record `event`
        /// by `actor` in one transaction; `false` when there was nothing to delete.
        pub async fn change_global_mcp_server(
            &self,
            name: &str,
            config: Option<&McpServerConfig>,
            event: McpServerEvent,
            actor: &str,
        ) -> anyhow::Result<bool>;
        pub async fn record_mcp_server_event(
            &self,
            name: &str,
            event: McpServerEvent,
            actor: &str,
        ) -> anyhow::Result<()>;
        pub async fn replace_global_mcp_servers(
            &self,
            servers: &std::collections::BTreeMap<String, McpServerConfig>,
        ) -> anyhow::Result<()>;
        pub async fn mark_process_memory_mode_polluted(
            &self,
            process_id: ProcessId,
        ) -> anyhow::Result<bool>;
        pub async fn apply_rollout_items(
            &self,
            builder: &ProcessMetadataBuilder,
            items: &[RolloutItem],
            new_process_memory_mode: Option<&str>,
            updated_at_override: Option<jiff::Timestamp>,
        ) -> anyhow::Result<()>;
        pub async fn touch_process_updated_at(
            &self,
            process_id: ProcessId,
            updated_at: jiff::Timestamp,
        ) -> anyhow::Result<bool>;
        pub async fn append_message_history_entry(
            &self,
            entry: &chaos_ipc::message_history::HistoryEntry,
            max_bytes: Option<usize>,
        ) -> anyhow::Result<()>;
        pub async fn message_history_metadata(&self) -> anyhow::Result<(u64, usize)>;
        /// Generation token clients echo back so stale history offsets are rejected.
        pub async fn message_history_log_id(&self) -> anyhow::Result<u64>;
        pub async fn get_message_history_entry(
            &self,
            log_id: u64,
            offset: usize,
        ) -> anyhow::Result<Option<chaos_ipc::message_history::HistoryEntry>>;
        pub(crate) async fn create_minion_job(
            &self,
            params: &MinionJobCreateParams,
            items: &[MinionJobItemCreateParams],
        ) -> anyhow::Result<MinionJob>;
        pub(crate) async fn get_minion_job(
            &self,
            job_id: &str,
        ) -> anyhow::Result<Option<MinionJob>>;
        pub(crate) async fn list_minion_job_items(
            &self,
            job_id: &str,
            status: Option<MinionJobItemStatus>,
            limit: Option<usize>,
        ) -> anyhow::Result<Vec<MinionJobItem>>;
        pub(crate) async fn get_minion_job_item(
            &self,
            job_id: &str,
            item_id: &str,
        ) -> anyhow::Result<Option<MinionJobItem>>;
        pub(crate) async fn mark_minion_job_running(&self, job_id: &str) -> anyhow::Result<()>;
        pub(crate) async fn mark_minion_job_completed(&self, job_id: &str) -> anyhow::Result<()>;
        pub(crate) async fn mark_minion_job_failed(
            &self,
            job_id: &str,
            error_message: &str,
        ) -> anyhow::Result<()>;
        pub(crate) async fn mark_minion_job_cancelled(
            &self,
            job_id: &str,
            reason: &str,
        ) -> anyhow::Result<bool>;
        pub(crate) async fn is_minion_job_cancelled(&self, job_id: &str) -> anyhow::Result<bool>;
        pub(crate) async fn mark_minion_job_item_running_with_thread(
            &self,
            job_id: &str,
            item_id: &str,
            process_id: &str,
        ) -> anyhow::Result<bool>;
        pub(crate) async fn mark_minion_job_item_pending(
            &self,
            job_id: &str,
            item_id: &str,
            error_message: Option<&str>,
        ) -> anyhow::Result<bool>;
        pub(crate) async fn report_minion_job_item_result(
            &self,
            job_id: &str,
            item_id: &str,
            reporting_process_id: &str,
            result_json: &Value,
        ) -> anyhow::Result<bool>;
        pub(crate) async fn mark_minion_job_item_completed(
            &self,
            job_id: &str,
            item_id: &str,
        ) -> anyhow::Result<bool>;
        pub(crate) async fn mark_minion_job_item_failed(
            &self,
            job_id: &str,
            item_id: &str,
            error_message: &str,
        ) -> anyhow::Result<bool>;
        pub(crate) async fn get_minion_job_progress(
            &self,
            job_id: &str,
        ) -> anyhow::Result<MinionJobProgress>;
    }
}

impl From<Arc<StateRuntime>> for RuntimeDbHandle {
    fn from(runtime: Arc<StateRuntime>) -> Self {
        Self::Sqlite(runtime)
    }
}

impl AsRef<RuntimeDbHandle> for RuntimeDbHandle {
    fn as_ref(&self) -> &RuntimeDbHandle {
        self
    }
}

async fn open_sqlite(path: &Path, migrator: &'static Migrator) -> anyhow::Result<SqlitePool> {
    let options = sqlite_connect_options_for_path(path);
    open_sqlite_with_options(options, migrator).await
}

async fn open_sqlite_with_options(
    options: SqliteConnectOptions,
    migrator: &'static Migrator,
) -> anyhow::Result<SqlitePool> {
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;
    migrator.run(&pool).await?;
    // For existing databases the auto_vacuum mode is stored in the DB header
    // and cannot be changed by the connect option alone. Check and upgrade
    // on first open, then run an incremental vacuum pass on every open.
    let current: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(&pool)
        .await?;
    if current != SqliteAutoVacuum::Incremental as i64 {
        // Best-effort maintenance: a failed mode upgrade must not prevent opening the DB.
        let _ = sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
            .execute(&pool)
            .await;
        // Full VACUUM is required to write the new mode into the DB header.
        // Best-effort: if another process holds a write lock, skip for now.
        let _ = sqlx::query("VACUUM").execute(&pool).await;
    }
    // Reclaim any pages freed since the last open. Best-effort.
    let _ = sqlx::query("PRAGMA incremental_vacuum")
        .execute(&pool)
        .await;
    Ok(pool)
}

fn sqlite_connect_options_for_path(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .auto_vacuum(SqliteAutoVacuum::Incremental)
        .log_statements(LevelFilter::Off)
}

fn sqlite_connect_options_for_url(database_url: &str) -> anyhow::Result<SqliteConnectOptions> {
    let options = SqliteConnectOptions::from_str(database_url)
        .map_err(|err| anyhow::anyhow!("invalid sqlite database URL: {err}"))?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .auto_vacuum(SqliteAutoVacuum::Incremental)
        .log_statements(LevelFilter::Off);
    Ok(options)
}

pub fn runtime_db_filename() -> String {
    "chaos.sqlite".to_string()
}

pub fn runtime_db_path(chaos_home: &Path) -> PathBuf {
    chaos_home.join(runtime_db_filename())
}

pub async fn open_runtime_db(chaos_home: &Path) -> anyhow::Result<SqlitePool> {
    let runtime_path = runtime_db_path(chaos_home);
    open_runtime_db_at_path(runtime_path.as_path()).await
}

pub async fn open_runtime_db_at_path(path: &Path) -> anyhow::Result<SqlitePool> {
    open_sqlite(path, &STATE_MIGRATOR).await
}

pub async fn open_runtime_db_url(database_url: &str) -> anyhow::Result<SqlitePool> {
    let options = sqlite_connect_options_for_url(database_url)?;
    open_sqlite_with_options(options, &STATE_MIGRATOR).await
}

/// Run `migrator` against Postgres on a dedicated connection that never joins a pool.
///
/// sqlx's migrator takes a session-level `pg_advisory_lock` (one key per database
/// name, shared by every migrator on that database) and releases it only when the
/// whole run succeeds. On a pooled connection, any migration error, or a caller
/// dropping the future, hands the connection back to the pool with the lock still
/// held, and every other process that opens the database then blocks in
/// `pg_advisory_lock` until this process exits. Here the connection is owned by
/// this future: an early return or a cancellation drops the socket, and Postgres
/// releases the session lock when the backend ends.
pub async fn run_postgres_migrator_isolated(
    options: &PgConnectOptions,
    migrator: &Migrator,
) -> anyhow::Result<()> {
    let mut conn = PgConnection::connect_with(options).await?;
    // `run_direct` is exactly what `Migrator::run` does after acquiring, minus the
    // `Acquire` bound that makes `run(&mut conn)` futures non-`Send` in spawned tasks.
    migrator.run_direct(None, &mut conn, false).await?;
    // The run succeeded, so the migrator already unlocked. A failed graceful close
    // still drops the socket, so it is not a reason to fail the open.
    let _ = conn.close().await;
    Ok(())
}

async fn open_postgres_with_options(
    options: PgConnectOptions,
    migrator: &'static Migrator,
) -> anyhow::Result<PgPool> {
    run_postgres_migrator_isolated(&options, migrator).await?;
    let pool = PgPoolOptions::new()
        .acquire_timeout(POSTGRES_POOL_ACQUIRE_TIMEOUT)
        .max_connections(5)
        .connect_with(options)
        .await?;
    Ok(pool)
}

fn postgres_connect_options_for_url(database_url: &str) -> anyhow::Result<PgConnectOptions> {
    let options = PgConnectOptions::from_str(database_url)
        .map_err(|err| anyhow::anyhow!("invalid postgres database URL: {err}"))?
        .log_statements(LevelFilter::Off);
    Ok(options)
}

pub async fn open_runtime_db_postgres_url(database_url: &str) -> anyhow::Result<PgPool> {
    let options = postgres_connect_options_for_url(database_url)?;
    open_postgres_with_options(options, &POSTGRES_STATE_MIGRATOR).await
}

impl PostgresRuntime {
    async fn archive_process_metadata(
        &self,
        id: ProcessId,
        archived_at: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        sqlx::query("UPDATE processes SET archived_at = COALESCE(archived_at, $1) WHERE id = $2")
            .bind(archived_at.as_second())
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn get_project_trust(&self, project_path: &Path) -> anyhow::Result<Option<TrustLevel>> {
        let row = sqlx::query(
            r#"
SELECT trust_level
FROM project_trust
WHERE project_path = $1
            "#,
        )
        .bind(project_path.to_string_lossy().to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let trust_level: String = row.try_get("trust_level")?;
            parse_trust_level(&trust_level)
        })
        .transpose()
    }

    async fn set_project_trust(
        &self,
        project_path: &Path,
        trust_level: TrustLevel,
        installation_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let path = project_path.to_string_lossy().to_string();
        let mut tx = self.pool.begin().await?;
        // `FOR UPDATE` cannot lock a row that does not exist yet, so a plain
        // SELECT-then-upsert could record `before = none` over a decision a
        // concurrent writer committed in between. Insert first: the unique key
        // makes a concurrent inserter wait for us (or us for it). If the row
        // already exists, lock it and read the decision we are replacing.
        let inserted = sqlx::query(
            r#"
INSERT INTO project_trust (
    project_path,
    trust_level,
    created_at,
    updated_at
) VALUES (
    $1,
    $2,
    EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT,
    EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT
)
ON CONFLICT (project_path) DO NOTHING
            "#,
        )
        .bind(&path)
        .bind(trust_level.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let before = if inserted {
            None
        } else {
            // Trust rows are never deleted (a revoke stores a denial), so the
            // conflicting row is still there to lock.
            let before = sqlx::query_scalar::<_, String>(
                "SELECT trust_level FROM project_trust WHERE project_path = $1 FOR UPDATE",
            )
            .bind(&path)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| anyhow::anyhow!("project trust row vanished during onboarding"))?;
            sqlx::query(
                "UPDATE project_trust SET trust_level = $2, \
                 updated_at = EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT \
                 WHERE project_path = $1",
            )
            .bind(&path)
            .bind(trust_level.to_string())
            .execute(&mut *tx)
            .await?;
            Some(parse_trust_level(&before)?)
        };
        let (event, subject) = project_trust_event(
            &path,
            before,
            trust_level,
            installation_id,
            "onboarding",
            None,
        )?;
        sqlx::query(
            "INSERT INTO configuration_events (id, event, subject, created_at) \
             VALUES ($1, $2, $3, EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(event)
        .bind(subject)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn list_project_trust(&self) -> anyhow::Result<Vec<ProjectTrustRecord>> {
        let rows = sqlx::query(
            "SELECT project_path, trust_level, updated_at FROM project_trust \
             ORDER BY project_path ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let trust_level: String = row.try_get("trust_level")?;
                Ok(ProjectTrustRecord {
                    project_path: row.try_get("project_path")?,
                    trust_level: parse_trust_level(&trust_level)?,
                    updated_at: row.try_get("updated_at")?,
                })
            })
            .collect()
    }

    async fn apply_project_trust_changes(
        &self,
        changes: &[ProjectTrustChange],
        audit: &ProjectTrustAudit,
    ) -> anyhow::Result<()> {
        // Every entry either writes its row (INSERT .. ON CONFLICT, conditional
        // UPDATE) or locks it (SELECT .. FOR UPDATE), so all reviewed rows are
        // held until commit and none can change between check and commit.
        // Absence is never asserted by a plain read: an expected-absent entry
        // always inserts, and the unique key arbitrates concurrent inserts.
        let mut tx = self.pool.begin().await?;
        for change in changes {
            let path = change.project_path.to_string_lossy().to_string();
            let ok = match change.expected {
                None => {
                    sqlx::query(
                        r#"
INSERT INTO project_trust (project_path, trust_level, created_at, updated_at)
VALUES ($1, $2, EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT,
        EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT)
ON CONFLICT(project_path) DO NOTHING
                    "#,
                    )
                    .bind(&path)
                    .bind(change.desired.to_string())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                        == 1
                }
                Some(expected) if expected == change.desired => {
                    let found: Option<String> = sqlx::query_scalar(
                        "SELECT trust_level FROM project_trust WHERE project_path = $1 FOR UPDATE",
                    )
                    .bind(&path)
                    .fetch_optional(&mut *tx)
                    .await?;
                    found.as_deref() == Some(expected.to_string().as_str())
                }
                Some(expected) => {
                    sqlx::query(
                        r#"
UPDATE project_trust
SET trust_level = $1, updated_at = EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT
WHERE project_path = $2 AND trust_level = $3
                    "#,
                    )
                    .bind(change.desired.to_string())
                    .bind(&path)
                    .bind(expected.to_string())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                        == 1
                }
            };
            if !ok {
                let found =
                    sqlx::query("SELECT trust_level FROM project_trust WHERE project_path = $1")
                        .bind(&path)
                        .fetch_optional(&mut *tx)
                        .await?
                        .map(|row| parse_trust_level(&row.try_get::<String, _>("trust_level")?))
                        .transpose()?;
                return Err(project_trust_conflict(change, found));
            }
            if change.expected != Some(change.desired) {
                let (event, subject) = project_trust_event(
                    &path,
                    change.expected,
                    change.desired,
                    Some(audit.installation_id.as_str()),
                    &audit.actor,
                    audit.manifest_digest.as_deref(),
                )?;
                sqlx::query(
                    "INSERT INTO configuration_events (id, event, subject, created_at) \
                     VALUES ($1, $2, $3, EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT)",
                )
                .bind(Uuid::now_v7().to_string())
                .bind(event)
                .bind(subject)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn list_global_mcp_servers(
        &self,
    ) -> anyhow::Result<std::collections::BTreeMap<String, McpServerConfig>> {
        let rows = sqlx::query(
            r#"
SELECT name, config_json
FROM global_mcp_servers
ORDER BY name ASC
            "#,
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let name: String = row.try_get("name")?;
                let config_json: serde_json::Value = row.try_get("config_json")?;
                let config = serde_json::from_value::<McpServerConfig>(config_json)?;
                Ok((name, config))
            })
            .collect()
    }

    async fn get_global_mcp_server(&self, name: &str) -> anyhow::Result<Option<McpServerConfig>> {
        let row = sqlx::query(
            r#"
SELECT config_json
FROM global_mcp_servers
WHERE name = $1
            "#,
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let config_json: serde_json::Value = row.try_get("config_json")?;
            Ok(serde_json::from_value::<McpServerConfig>(config_json)?)
        })
        .transpose()
    }

    async fn upsert_global_mcp_server(
        &self,
        name: &str,
        config: &McpServerConfig,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
INSERT INTO global_mcp_servers (
    name,
    config_json,
    created_at,
    updated_at
) VALUES (
    $1,
    $2,
    EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT,
    EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT
)
ON CONFLICT (name) DO UPDATE
SET config_json = EXCLUDED.config_json,
    updated_at = EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT
            "#,
        )
        .bind(name)
        .bind(serde_json::to_value(config)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn record_clamp_exchange(&self, rec: &ClampExchangeRecord) -> anyhow::Result<()> {
        sqlx::query(
            r#"
INSERT INTO clamp_exchanges (
    session_id,
    turn_id,
    created_at,
    method,
    path,
    status,
    headers_json,
    request_json,
    response_body,
    response_truncated
) VALUES (
    $1, $2,
    EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT,
    $3, $4, $5, $6, $7, $8, $9
)
            "#,
        )
        .bind(rec.session_id.as_deref())
        .bind(rec.turn_id.as_deref())
        .bind(&rec.method)
        .bind(&rec.path)
        .bind(rec.status.map(|s| s as i32))
        .bind(&rec.headers_json)
        .bind(rec.request_json.as_ref())
        .bind(rec.response_body.as_deref())
        .bind(rec.response_truncated)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_global_mcp_server(&self, name: &str) -> anyhow::Result<bool> {
        let result = sqlx::query(
            r#"
DELETE FROM global_mcp_servers
WHERE name = $1
            "#,
        )
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn change_global_mcp_server(
        &self,
        name: &str,
        config: Option<&McpServerConfig>,
        event: McpServerEvent,
        actor: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let changed = match config {
            Some(config) => sqlx::query(
                "INSERT INTO global_mcp_servers (name, config_json, created_at, updated_at) \
                 VALUES ($1, $2, EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT, \
                 EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT) \
                 ON CONFLICT (name) DO UPDATE SET config_json = EXCLUDED.config_json, \
                 updated_at = EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT",
            )
            .bind(name)
            .bind(serde_json::to_value(config)?)
            .execute(&mut *tx)
            .await?
            .rows_affected(),
            None => sqlx::query("DELETE FROM global_mcp_servers WHERE name = $1")
                .bind(name)
                .execute(&mut *tx)
                .await?
                .rows_affected(),
        } > 0;
        if changed {
            sqlx::query(
                "INSERT INTO configuration_events (id, event, subject, created_at) \
                 VALUES ($1, $2, $3, EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(event.as_str())
            .bind(mcp_server_subject(name, actor)?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(changed)
    }

    async fn record_mcp_server_event(
        &self,
        name: &str,
        event: McpServerEvent,
        actor: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO configuration_events (id, event, subject, created_at) \
             VALUES ($1, $2, $3, EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(event.as_str())
        .bind(mcp_server_subject(name, actor)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn replace_global_mcp_servers(
        &self,
        servers: &std::collections::BTreeMap<String, McpServerConfig>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM global_mcp_servers")
            .execute(&mut *tx)
            .await?;
        for (name, config) in servers {
            sqlx::query(
                r#"
INSERT INTO global_mcp_servers (
    name,
    config_json,
    created_at,
    updated_at
) VALUES (
    $1,
    $2,
    EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT,
    EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::BIGINT
)
                "#,
            )
            .bind(name)
            .bind(serde_json::to_value(config)?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn get_process(&self, id: ProcessId) -> anyhow::Result<Option<crate::ProcessMetadata>> {
        let row = sqlx::query(
            r#"
SELECT
    id,
    created_at,
    updated_at,
    source,
    agent_nickname,
    agent_role,
    model_provider,
    cwd,
    cli_version,
    title,
    sandbox_policy,
    approval_mode,
    tokens_used,
    first_user_message,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url
FROM processes
WHERE id = $1
            "#,
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(process_from_pg_row).transpose()
    }

    async fn find_process_ids_by_parent_and_role(
        &self,
        parent_process_id: ProcessId,
        agent_role: &str,
    ) -> anyhow::Result<Vec<ProcessId>> {
        let rows = sqlx::query(
            r#"
SELECT id
FROM processes
WHERE parent_process_id = $1
  AND agent_role = $2
  AND archived_at IS NULL
ORDER BY created_at ASC, id ASC
            "#,
        )
        .bind(parent_process_id.to_string())
        .bind(agent_role)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let id: String = row.try_get("id")?;
                Ok(ProcessId::try_from(id)?)
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    async fn list_processes(
        &self,
        page_size: usize,
        anchor: Option<&crate::Anchor>,
        sort_key: crate::SortKey,
        allowed_sources: &[String],
        model_providers: Option<&[String]>,
        archived_only: bool,
        search_term: Option<&str>,
    ) -> anyhow::Result<crate::ProcessesPage> {
        let limit = page_size.saturating_add(1);
        let mut builder = QueryBuilder::<sqlx::Postgres>::new(
            r#"
SELECT
    id,
    created_at,
    updated_at,
    source,
    agent_nickname,
    agent_role,
    model_provider,
    cwd,
    cli_version,
    title,
    sandbox_policy,
    approval_mode,
    tokens_used,
    first_user_message,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url
FROM processes
            "#,
        );
        push_process_filters_postgres(
            &mut builder,
            archived_only,
            allowed_sources,
            model_providers,
            anchor,
            sort_key,
            search_term,
        );
        push_process_order_and_limit_postgres(&mut builder, sort_key, limit);

        let rows = builder.build().fetch_all(&self.pool).await?;
        let mut items = rows
            .iter()
            .map(process_from_pg_row)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let num_scanned_rows = items.len();
        let next_anchor = if items.len() > page_size {
            items.pop();
            items
                .last()
                .and_then(|item| anchor_from_item(item, sort_key))
        } else {
            None
        };
        Ok(crate::ProcessesPage {
            items,
            next_anchor,
            num_scanned_rows,
        })
    }

    async fn list_process_ids(
        &self,
        limit: usize,
        anchor: Option<&crate::Anchor>,
        sort_key: crate::SortKey,
        allowed_sources: &[String],
        model_providers: Option<&[String]>,
        archived_only: bool,
    ) -> anyhow::Result<Vec<ProcessId>> {
        let mut builder = QueryBuilder::<sqlx::Postgres>::new("SELECT id FROM processes");
        push_process_filters_postgres(
            &mut builder,
            archived_only,
            allowed_sources,
            model_providers,
            anchor,
            sort_key,
            None,
        );
        push_process_order_and_limit_postgres(&mut builder, sort_key, limit);

        let rows = builder.build().fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                let id: String = row.try_get("id")?;
                Ok(ProcessId::try_from(id)?)
            })
            .collect()
    }

    async fn get_dynamic_tools(
        &self,
        process_id: ProcessId,
    ) -> anyhow::Result<Option<Vec<DynamicToolSpec>>> {
        let rows = sqlx::query(
            r#"
SELECT name, description, input_schema, defer_loading
FROM process_dynamic_tools
WHERE process_id = $1
ORDER BY position ASC
            "#,
        )
        .bind(process_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }

        let mut tools = Vec::with_capacity(rows.len());
        for row in rows {
            tools.push(DynamicToolSpec {
                name: row.try_get("name")?,
                description: row.try_get("description")?,
                input_schema: row.try_get("input_schema")?,
                defer_loading: row.try_get("defer_loading")?,
            });
        }
        Ok(Some(tools))
    }

    async fn persist_dynamic_tools(
        &self,
        process_id: ProcessId,
        tools: Option<&[DynamicToolSpec]>,
    ) -> anyhow::Result<()> {
        let Some(tools) = tools else {
            return Ok(());
        };
        if tools.is_empty() {
            return Ok(());
        }

        let mut tx = self.pool.begin().await?;
        let process_id = process_id.to_string();
        for (idx, tool) in tools.iter().enumerate() {
            let position = i64::try_from(idx).unwrap_or(i64::MAX);
            sqlx::query(
                r#"
INSERT INTO process_dynamic_tools (
    process_id,
    position,
    name,
    description,
    input_schema,
    defer_loading
) VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT(process_id, position) DO NOTHING
                "#,
            )
            .bind(process_id.as_str())
            .bind(position)
            .bind(tool.name.as_str())
            .bind(tool.description.as_str())
            .bind(&tool.input_schema)
            .bind(tool.defer_loading)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn mark_process_memory_mode_polluted(
        &self,
        process_id: ProcessId,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "UPDATE processes SET memory_mode = 'polluted'
             WHERE id = $1 AND memory_mode != 'polluted'",
        )
        .bind(process_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn apply_rollout_items(
        &self,
        builder: &ProcessMetadataBuilder,
        items: &[RolloutItem],
        new_process_memory_mode: Option<&str>,
        updated_at_override: Option<jiff::Timestamp>,
    ) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        let existing_metadata = self.get_process(builder.id).await?;
        let mut metadata = existing_metadata
            .clone()
            .unwrap_or_else(|| builder.build(&self.default_provider));
        for item in items {
            apply_rollout_item(&mut metadata, item, &self.default_provider);
        }
        if let Some(existing_metadata) = existing_metadata.as_ref() {
            metadata.prefer_existing_git_info(existing_metadata);
        }
        let updated_at = updated_at_override.unwrap_or_else(jiff::Timestamp::now);
        metadata.updated_at = updated_at;

        self.upsert_process(&metadata, new_process_memory_mode)
            .await?;

        if let Some(memory_mode) = extract_memory_mode(items) {
            let _ = sqlx::query("UPDATE processes SET memory_mode = $1 WHERE id = $2")
                .bind(memory_mode)
                .bind(builder.id.to_string())
                .execute(&self.pool)
                .await?;
        }
        if let Some(dynamic_tools) = extract_dynamic_tools(items) {
            self.persist_dynamic_tools(builder.id, dynamic_tools.as_deref())
                .await?;
        }
        Ok(())
    }

    async fn upsert_process(
        &self,
        metadata: &crate::ProcessMetadata,
        creation_memory_mode: Option<&str>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
INSERT INTO processes (
    id,
    source_json,
    created_at,
    updated_at,
    source,
    agent_nickname,
    agent_role,
    model_provider,
    cwd,
    cli_version,
    title,
    sandbox_policy,
    approval_mode,
    tokens_used,
    first_user_message,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url,
    memory_mode
) VALUES (
    $1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
    $11, $12, $13, $14, $15, $16, $17, $18, $19, $20
)
ON CONFLICT(id) DO UPDATE SET
    source_json = excluded.source_json,
    created_at = excluded.created_at,
    updated_at = excluded.updated_at,
    source = excluded.source,
    agent_nickname = excluded.agent_nickname,
    agent_role = excluded.agent_role,
    model_provider = excluded.model_provider,
    cwd = excluded.cwd,
    cli_version = excluded.cli_version,
    title = excluded.title,
    sandbox_policy = excluded.sandbox_policy,
    approval_mode = excluded.approval_mode,
    tokens_used = excluded.tokens_used,
    first_user_message = excluded.first_user_message,
    archived_at = COALESCE(processes.archived_at, excluded.archived_at),
    git_sha = excluded.git_sha,
    git_branch = excluded.git_branch,
    git_origin_url = excluded.git_origin_url
            "#,
        )
        .bind(metadata.id.to_string())
        .bind(serde_json::Value::String(metadata.source.clone()))
        .bind(metadata.created_at.as_second())
        .bind(metadata.updated_at.as_second())
        .bind(metadata.source.as_str())
        .bind(metadata.agent_nickname.as_deref())
        .bind(metadata.agent_role.as_deref())
        .bind(metadata.model_provider.as_str())
        .bind(metadata.cwd.display().to_string())
        .bind(metadata.cli_version.as_str())
        .bind(metadata.title.as_str())
        .bind(metadata.sandbox_policy.as_str())
        .bind(metadata.approval_mode.as_str())
        .bind(metadata.tokens_used)
        .bind(metadata.first_user_message.as_deref().unwrap_or_default())
        .bind(metadata.archived_at.map(jiff::Timestamp::as_second))
        .bind(metadata.git_sha.as_deref())
        .bind(metadata.git_branch.as_deref())
        .bind(metadata.git_origin_url.as_deref())
        .bind(creation_memory_mode.unwrap_or("enabled"))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn touch_process_updated_at(
        &self,
        process_id: ProcessId,
        updated_at: jiff::Timestamp,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query("UPDATE processes SET updated_at = $1 WHERE id = $2")
            .bind(updated_at.as_second())
            .bind(process_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn append_message_history_entry(
        &self,
        entry: &chaos_ipc::message_history::HistoryEntry,
        max_bytes: Option<usize>,
    ) -> anyhow::Result<()> {
        let estimated_bytes = estimated_history_entry_bytes(entry)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            r#"
INSERT INTO message_history (conversation_id, ts, text, estimated_bytes)
VALUES ($1, $2, $3, $4)
            "#,
        )
        .bind(&entry.conversation_id)
        .bind(i64::try_from(entry.ts).unwrap_or(i64::MAX))
        .bind(&entry.text)
        .bind(estimated_bytes)
        .execute(&mut *tx)
        .await?;
        prune_message_history_after_insert_postgres(estimated_bytes, max_bytes, &mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn message_history_metadata(&self) -> anyhow::Result<(u64, usize)> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_history")
            .fetch_one(&self.pool)
            .await?;
        Ok((
            self.message_history_log_id().await.unwrap_or(0),
            usize::try_from(count).unwrap_or(0),
        ))
    }

    async fn get_message_history_entry(
        &self,
        log_id: u64,
        offset: usize,
    ) -> anyhow::Result<Option<chaos_ipc::message_history::HistoryEntry>> {
        let current_log_id = self.message_history_log_id().await.unwrap_or(0);
        if log_id != 0 && current_log_id != 0 && current_log_id != log_id {
            return Ok(None);
        }

        let row = sqlx::query(
            r#"
SELECT conversation_id, ts, text
FROM message_history
ORDER BY id ASC
LIMIT 1 OFFSET $1
            "#,
        )
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .fetch_optional(&self.pool)
        .await?;

        row.map(
            |row| -> anyhow::Result<chaos_ipc::message_history::HistoryEntry> {
                Ok(chaos_ipc::message_history::HistoryEntry {
                    conversation_id: row.try_get("conversation_id")?,
                    ts: u64::try_from(row.try_get::<i64, _>("ts")?).unwrap_or(0),
                    text: row.try_get("text")?,
                })
            },
        )
        .transpose()
    }

    async fn create_minion_job(
        &self,
        params: &MinionJobCreateParams,
        items: &[MinionJobItemCreateParams],
    ) -> anyhow::Result<MinionJob> {
        let now = jiff::Timestamp::now().as_second();
        let input_headers_json = serde_json::to_value(&params.input_headers)?;
        let max_runtime_seconds = params
            .max_runtime_seconds
            .map(i64::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("invalid max_runtime_seconds value"))?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            r#"
INSERT INTO agent_jobs (
    id,
    name,
    status,
    instruction,
    auto_export,
    max_runtime_seconds,
    output_schema_json,
    input_headers_json,
    input_csv_path,
    output_csv_path,
    created_at,
    updated_at,
    started_at,
    completed_at,
    last_error
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, NULL, NULL, NULL)
            "#,
        )
        .bind(params.id.as_str())
        .bind(params.name.as_str())
        .bind(MinionJobStatus::Pending.as_str())
        .bind(params.instruction.as_str())
        .bind(params.auto_export)
        .bind(max_runtime_seconds)
        .bind(params.output_schema_json.as_ref())
        .bind(&input_headers_json)
        .bind(params.input_csv_path.as_str())
        .bind(params.output_csv_path.as_str())
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        for item in items {
            sqlx::query(
                r#"
INSERT INTO agent_job_items (
    job_id,
    item_id,
    row_index,
    source_id,
    row_json,
    status,
    assigned_process_id,
    attempt_count,
    result_json,
    last_error,
    created_at,
    updated_at,
    completed_at,
    reported_at
) VALUES ($1, $2, $3, $4, $5, $6, NULL, 0, NULL, NULL, $7, $8, NULL, NULL)
                "#,
            )
            .bind(params.id.as_str())
            .bind(item.item_id.as_str())
            .bind(item.row_index)
            .bind(item.source_id.as_deref())
            .bind(&item.row_json)
            .bind(MinionJobItemStatus::Pending.as_str())
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;

        let job_id = params.id.as_str();
        self.get_minion_job(job_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("failed to load created minion job {job_id}"))
    }

    async fn get_minion_job(&self, job_id: &str) -> anyhow::Result<Option<MinionJob>> {
        let row = sqlx::query(
            r#"
SELECT
    id,
    name,
    status,
    instruction,
    CASE WHEN auto_export THEN 1 ELSE 0 END AS auto_export,
    max_runtime_seconds,
    output_schema_json::text AS output_schema_json,
    input_headers_json::text AS input_headers_json,
    input_csv_path,
    output_csv_path,
    created_at,
    updated_at,
    started_at,
    completed_at,
    last_error
FROM agent_jobs
WHERE id = $1
            "#,
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(minion_job_from_pg_row).transpose()
    }

    async fn list_minion_job_items(
        &self,
        job_id: &str,
        status: Option<MinionJobItemStatus>,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<MinionJobItem>> {
        let mut builder = QueryBuilder::<sqlx::Postgres>::new(
            r#"
SELECT
    job_id,
    item_id,
    row_index,
    source_id,
    row_json::text AS row_json,
    status,
    assigned_process_id,
    attempt_count,
    result_json::text AS result_json,
    last_error,
    created_at,
    updated_at,
    completed_at,
    reported_at
FROM agent_job_items
WHERE job_id =
            "#,
        );
        builder.push_bind(job_id);
        if let Some(status) = status {
            builder.push(" AND status = ");
            builder.push_bind(status.as_str());
        }
        builder.push(" ORDER BY row_index ASC");
        if let Some(limit) = limit {
            builder.push(" LIMIT ");
            builder.push_bind(limit as i64);
        }
        let rows = builder.build().fetch_all(&self.pool).await?;
        rows.iter().map(minion_job_item_from_pg_row).collect()
    }

    async fn get_minion_job_item(
        &self,
        job_id: &str,
        item_id: &str,
    ) -> anyhow::Result<Option<MinionJobItem>> {
        let row = sqlx::query(
            r#"
SELECT
    job_id,
    item_id,
    row_index,
    source_id,
    row_json::text AS row_json,
    status,
    assigned_process_id,
    attempt_count,
    result_json::text AS result_json,
    last_error,
    created_at,
    updated_at,
    completed_at,
    reported_at
FROM agent_job_items
WHERE job_id = $1 AND item_id = $2
            "#,
        )
        .bind(job_id)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(minion_job_item_from_pg_row).transpose()
    }

    async fn mark_minion_job_running(&self, job_id: &str) -> anyhow::Result<()> {
        let status = self.get_minion_job_status(job_id).await?;
        anyhow::ensure!(
            status == MinionJobStatus::Pending,
            "cannot transition job {job_id} from {status:?} to Running"
        );

        let now = jiff::Timestamp::now().as_second();
        sqlx::query(
            r#"
UPDATE agent_jobs
SET
    status = $1,
    updated_at = $2,
    started_at = COALESCE(started_at, $3),
    completed_at = NULL,
    last_error = NULL
WHERE id = $4 AND status = $5
            "#,
        )
        .bind(MinionJobStatus::Running.as_str())
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(status.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_minion_job_completed(&self, job_id: &str) -> anyhow::Result<()> {
        let status = self.get_minion_job_status(job_id).await?;
        anyhow::ensure!(
            status == MinionJobStatus::Running,
            "cannot transition job {job_id} from {status:?} to Completed"
        );

        let now = jiff::Timestamp::now().as_second();
        sqlx::query(
            r#"
UPDATE agent_jobs
SET status = $1, updated_at = $2, completed_at = $3, last_error = NULL
WHERE id = $4 AND status = $5
            "#,
        )
        .bind(MinionJobStatus::Completed.as_str())
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(status.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_minion_job_failed(
        &self,
        job_id: &str,
        error_message: &str,
    ) -> anyhow::Result<()> {
        let status = self.get_minion_job_status(job_id).await?;
        anyhow::ensure!(
            matches!(status, MinionJobStatus::Pending | MinionJobStatus::Running),
            "cannot transition job {job_id} from {status:?} to Failed"
        );

        let now = jiff::Timestamp::now().as_second();
        sqlx::query(
            r#"
UPDATE agent_jobs
SET status = $1, updated_at = $2, completed_at = $3, last_error = $4
WHERE id = $5 AND status = $6
            "#,
        )
        .bind(MinionJobStatus::Failed.as_str())
        .bind(now)
        .bind(now)
        .bind(error_message)
        .bind(job_id)
        .bind(status.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_minion_job_cancelled(&self, job_id: &str, reason: &str) -> anyhow::Result<bool> {
        let status = self.get_minion_job_status(job_id).await?;
        if !matches!(status, MinionJobStatus::Pending | MinionJobStatus::Running) {
            return Ok(false);
        }

        let now = jiff::Timestamp::now().as_second();
        let result = sqlx::query(
            r#"
UPDATE agent_jobs
SET status = $1, updated_at = $2, completed_at = $3, last_error = $4
WHERE id = $5 AND status = $6
            "#,
        )
        .bind(MinionJobStatus::Cancelled.as_str())
        .bind(now)
        .bind(now)
        .bind(reason)
        .bind(job_id)
        .bind(status.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn get_minion_job_status(&self, job_id: &str) -> anyhow::Result<MinionJobStatus> {
        let row = sqlx::query("SELECT status FROM agent_jobs WHERE id = $1")
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await?;
        let row = row.ok_or_else(|| anyhow::anyhow!("minion job {job_id} not found"))?;
        let status: String = row.try_get("status")?;
        MinionJobStatus::parse(status.as_str())
    }

    async fn is_minion_job_cancelled(&self, job_id: &str) -> anyhow::Result<bool> {
        let row = sqlx::query(
            r#"
SELECT status
FROM agent_jobs
WHERE id = $1
            "#,
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let status: String = row.try_get("status")?;
        Ok(MinionJobStatus::parse(status.as_str())? == MinionJobStatus::Cancelled)
    }

    async fn mark_minion_job_item_running_with_thread(
        &self,
        job_id: &str,
        item_id: &str,
        process_id: &str,
    ) -> anyhow::Result<bool> {
        let now = jiff::Timestamp::now().as_second();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = $1,
    assigned_process_id = $2,
    attempt_count = attempt_count + 1,
    updated_at = $3,
    last_error = NULL
WHERE job_id = $4 AND item_id = $5 AND status = $6
            "#,
        )
        .bind(MinionJobItemStatus::Running.as_str())
        .bind(process_id)
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(MinionJobItemStatus::Pending.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn mark_minion_job_item_pending(
        &self,
        job_id: &str,
        item_id: &str,
        error_message: Option<&str>,
    ) -> anyhow::Result<bool> {
        let now = jiff::Timestamp::now().as_second();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = $1,
    assigned_process_id = NULL,
    updated_at = $2,
    last_error = $3
WHERE job_id = $4 AND item_id = $5 AND status = $6
            "#,
        )
        .bind(MinionJobItemStatus::Pending.as_str())
        .bind(now)
        .bind(error_message)
        .bind(job_id)
        .bind(item_id)
        .bind(MinionJobItemStatus::Running.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn report_minion_job_item_result(
        &self,
        job_id: &str,
        item_id: &str,
        reporting_process_id: &str,
        result_json: &Value,
    ) -> anyhow::Result<bool> {
        let now = jiff::Timestamp::now().as_second();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    result_json = $1,
    reported_at = $2,
    updated_at = $3,
    last_error = NULL
WHERE
    job_id = $4
    AND item_id = $5
    AND status = $6
    AND assigned_process_id = $7
            "#,
        )
        .bind(result_json)
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(MinionJobItemStatus::Running.as_str())
        .bind(reporting_process_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn mark_minion_job_item_completed(
        &self,
        job_id: &str,
        item_id: &str,
    ) -> anyhow::Result<bool> {
        let now = jiff::Timestamp::now().as_second();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = $1,
    completed_at = $2,
    updated_at = $3,
    assigned_process_id = NULL
WHERE
    job_id = $4
    AND item_id = $5
    AND status = $6
    AND result_json IS NOT NULL
            "#,
        )
        .bind(MinionJobItemStatus::Completed.as_str())
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(MinionJobItemStatus::Running.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn mark_minion_job_item_failed(
        &self,
        job_id: &str,
        item_id: &str,
        error_message: &str,
    ) -> anyhow::Result<bool> {
        let now = jiff::Timestamp::now().as_second();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = $1,
    completed_at = $2,
    updated_at = $3,
    last_error = $4,
    assigned_process_id = NULL
WHERE
    job_id = $5
    AND item_id = $6
    AND status = $7
            "#,
        )
        .bind(MinionJobItemStatus::Failed.as_str())
        .bind(now)
        .bind(now)
        .bind(error_message)
        .bind(job_id)
        .bind(item_id)
        .bind(MinionJobItemStatus::Running.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn get_minion_job_progress(&self, job_id: &str) -> anyhow::Result<MinionJobProgress> {
        let row = sqlx::query_as::<_, MinionJobProgressRow>(
            r#"
SELECT
    COUNT(*) AS total_items,
    SUM(CASE WHEN status = $1 THEN 1 ELSE 0 END) AS pending_items,
    SUM(CASE WHEN status = $2 THEN 1 ELSE 0 END) AS running_items,
    SUM(CASE WHEN status = $3 THEN 1 ELSE 0 END) AS completed_items,
    SUM(CASE WHEN status = $4 THEN 1 ELSE 0 END) AS failed_items
FROM agent_job_items
WHERE job_id = $5
            "#,
        )
        .bind(MinionJobItemStatus::Pending.as_str())
        .bind(MinionJobItemStatus::Running.as_str())
        .bind(MinionJobItemStatus::Completed.as_str())
        .bind(MinionJobItemStatus::Failed.as_str())
        .bind(job_id)
        .fetch_one(&self.pool)
        .await?;

        Ok(row.into())
    }

    /// Storage identity of the history table: the relation filenode changes on
    /// TRUNCATE or rewrite, like the SQLite file inode changes on recreate.
    async fn message_history_log_id(&self) -> anyhow::Result<u64> {
        let filenode: Option<i64> =
            sqlx::query_scalar("SELECT pg_relation_filenode('message_history')::bigint")
                .fetch_one(&self.pool)
                .await?;
        Ok(filenode.and_then(|id| u64::try_from(id).ok()).unwrap_or(0))
    }
}

fn process_from_pg_row(row: &PgRow) -> anyhow::Result<crate::ProcessMetadata> {
    let first_user_message: String = row.try_get("first_user_message")?;
    let id: String = row.try_get("id")?;
    Ok(crate::ProcessMetadata {
        id: ProcessId::try_from(id)?,
        created_at: timestamp_from_epoch(row.try_get("created_at")?)?,
        updated_at: timestamp_from_epoch(row.try_get("updated_at")?)?,
        source: row.try_get("source")?,
        agent_nickname: row.try_get("agent_nickname")?,
        agent_role: row.try_get("agent_role")?,
        model_provider: row.try_get("model_provider")?,
        cwd: PathBuf::from(row.try_get::<String, _>("cwd")?),
        cli_version: row.try_get("cli_version")?,
        title: row.try_get("title")?,
        sandbox_policy: row.try_get("sandbox_policy")?,
        approval_mode: row.try_get("approval_mode")?,
        tokens_used: row.try_get("tokens_used")?,
        first_user_message: (!first_user_message.is_empty()).then_some(first_user_message),
        archived_at: row
            .try_get::<Option<i64>, _>("archived_at")?
            .map(timestamp_from_epoch)
            .transpose()?,
        git_sha: row.try_get("git_sha")?,
        git_branch: row.try_get("git_branch")?,
        git_origin_url: row.try_get("git_origin_url")?,
    })
}

fn minion_job_from_pg_row(row: &PgRow) -> anyhow::Result<MinionJob> {
    let output_schema_json = row
        .try_get::<Option<String>, _>("output_schema_json")?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    let input_headers_json: String = row.try_get("input_headers_json")?;
    let input_headers = serde_json::from_str(input_headers_json.as_str())?;
    let max_runtime_seconds = row
        .try_get::<Option<i64>, _>("max_runtime_seconds")?
        .map(u64::try_from)
        .transpose()
        .map_err(|_| anyhow::anyhow!("invalid max_runtime_seconds value"))?;
    let status: String = row.try_get("status")?;
    Ok(MinionJob {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        status: MinionJobStatus::parse(status.as_str())?,
        instruction: row.try_get("instruction")?,
        auto_export: row.try_get::<i64, _>("auto_export")? != 0,
        max_runtime_seconds,
        output_schema_json,
        input_headers,
        input_csv_path: row.try_get("input_csv_path")?,
        output_csv_path: row.try_get("output_csv_path")?,
        created_at: timestamp_from_epoch(row.try_get("created_at")?)?,
        updated_at: timestamp_from_epoch(row.try_get("updated_at")?)?,
        started_at: row
            .try_get::<Option<i64>, _>("started_at")?
            .map(timestamp_from_epoch)
            .transpose()?,
        completed_at: row
            .try_get::<Option<i64>, _>("completed_at")?
            .map(timestamp_from_epoch)
            .transpose()?,
        last_error: row.try_get("last_error")?,
    })
}

fn minion_job_item_from_pg_row(row: &PgRow) -> anyhow::Result<MinionJobItem> {
    let status: String = row.try_get("status")?;
    Ok(MinionJobItem {
        job_id: row.try_get("job_id")?,
        item_id: row.try_get("item_id")?,
        row_index: row.try_get("row_index")?,
        source_id: row.try_get("source_id")?,
        row_json: serde_json::from_str(row.try_get::<String, _>("row_json")?.as_str())?,
        status: MinionJobItemStatus::parse(status.as_str())?,
        assigned_process_id: row.try_get("assigned_process_id")?,
        attempt_count: row.try_get("attempt_count")?,
        result_json: row
            .try_get::<Option<String>, _>("result_json")?
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        last_error: row.try_get("last_error")?,
        created_at: timestamp_from_epoch(row.try_get("created_at")?)?,
        updated_at: timestamp_from_epoch(row.try_get("updated_at")?)?,
        completed_at: row
            .try_get::<Option<i64>, _>("completed_at")?
            .map(timestamp_from_epoch)
            .transpose()?,
        reported_at: row
            .try_get::<Option<i64>, _>("reported_at")?
            .map(timestamp_from_epoch)
            .transpose()?,
    })
}

fn estimated_history_entry_bytes(
    entry: &chaos_ipc::message_history::HistoryEntry,
) -> anyhow::Result<i64> {
    let mut serialized = serde_json::to_string(entry)?;
    serialized.push('\n');
    Ok(i64::try_from(serialized.len()).unwrap_or(i64::MAX))
}

fn trim_target_bytes(max_bytes: i64, newest_entry_len: i64) -> i64 {
    const HISTORY_SOFT_CAP_RATIO: f64 = 0.8;

    let soft_cap_bytes = ((max_bytes as f64) * HISTORY_SOFT_CAP_RATIO)
        .floor()
        .clamp(1.0, max_bytes as f64) as i64;
    soft_cap_bytes.max(newest_entry_len)
}

async fn prune_message_history_after_insert_postgres(
    newest_entry_len: i64,
    max_bytes: Option<usize>,
    tx: &mut PgConnection,
) -> anyhow::Result<()> {
    let Some(max_bytes) = max_bytes else {
        return Ok(());
    };
    if max_bytes == 0 {
        return Ok(());
    }

    let max_bytes = i64::try_from(max_bytes).unwrap_or(i64::MAX);
    let total_bytes: i64 =
        sqlx::query_scalar("SELECT COALESCE(SUM(estimated_bytes), 0)::BIGINT FROM message_history")
            .fetch_one(&mut *tx)
            .await?;

    if total_bytes <= max_bytes {
        return Ok(());
    }

    let trim_target = trim_target_bytes(max_bytes, newest_entry_len);
    sqlx::query(
        r#"
DELETE FROM message_history
WHERE id IN (
    SELECT id
    FROM (
        SELECT
            id,
            (SUM(estimated_bytes) OVER (ORDER BY id DESC))::BIGINT AS cumulative_bytes
        FROM message_history
    ) ranked
    WHERE cumulative_bytes > $1
)
        "#,
    )
    .bind(trim_target)
    .execute(&mut *tx)
    .await?;

    Ok(())
}

fn push_process_filters_postgres<'a>(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    archived_only: bool,
    allowed_sources: &'a [String],
    model_providers: Option<&'a [String]>,
    anchor: Option<&crate::Anchor>,
    sort_key: crate::SortKey,
    search_term: Option<&'a str>,
) {
    builder.push(" WHERE 1 = 1");
    if archived_only {
        builder.push(" AND archived_at IS NOT NULL");
    } else {
        builder.push(" AND archived_at IS NULL");
    }
    if !allowed_sources.is_empty() {
        builder.push(" AND source IN (");
        let mut separated = builder.separated(", ");
        for source in allowed_sources {
            separated.push_bind(source);
        }
        separated.push_unseparated(")");
    }
    if let Some(model_providers) = model_providers
        && !model_providers.is_empty()
    {
        builder.push(" AND model_provider IN (");
        let mut separated = builder.separated(", ");
        for provider in model_providers {
            separated.push_bind(provider);
        }
        separated.push_unseparated(")");
    }
    if let Some(search_term) = search_term {
        builder.push(" AND position(");
        builder.push_bind(search_term);
        builder.push(" in title) > 0");
    }
    if let Some(anchor) = anchor {
        let anchor_ts = anchor.ts.as_second();
        let column = match sort_key {
            crate::SortKey::CreatedAt => "created_at",
            crate::SortKey::UpdatedAt => "updated_at",
        };
        builder.push(" AND (");
        builder.push(column);
        builder.push(" < ");
        builder.push_bind(anchor_ts);
        builder.push(" OR (");
        builder.push(column);
        builder.push(" = ");
        builder.push_bind(anchor_ts);
        builder.push(" AND id < ");
        builder.push_bind(anchor.id.to_string());
        builder.push("))");
    }
}

fn push_process_order_and_limit_postgres(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    sort_key: crate::SortKey,
    limit: usize,
) {
    let order_column = match sort_key {
        crate::SortKey::CreatedAt => "created_at",
        crate::SortKey::UpdatedAt => "updated_at",
    };
    builder.push(" ORDER BY ");
    builder.push(order_column);
    builder.push(" DESC, id DESC");
    builder.push(" LIMIT ");
    builder.push_bind(limit as i64);
}

fn parse_trust_level(value: &str) -> anyhow::Result<TrustLevel> {
    match value {
        "trusted" => Ok(TrustLevel::Trusted),
        "untrusted" => Ok(TrustLevel::Untrusted),
        other => anyhow::bail!("invalid trust level `{other}` in runtime storage"),
    }
}

#[cfg(test)]
mod tests;
