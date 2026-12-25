use super::{PostgresRuntime, StateRuntime};
use chaos_ipc::message_history::HistoryEntry;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::MetadataExt;

const HISTORY_SOFT_CAP_RATIO: f64 = 0.8;

// The composer rejects late responses by log ID, even when two projects share
// the same database. The path itself, not the token, filters the rows.
fn project_log_id(storage_id: u64, project_path: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    (storage_id, project_path).hash(&mut hasher);
    hasher.finish().max(1)
}

macro_rules! history_backend {
    ($runtime:ty, $connection:ty) => {
        impl $runtime {
            pub async fn append_message_history_entry(
                &self,
                project_path: &str,
                entry: &HistoryEntry,
                max_bytes: Option<usize>,
            ) -> anyhow::Result<()> {
                let estimated_bytes = estimated_history_entry_bytes(entry)?;
                let mut tx = self.pool().begin().await?;
                sqlx::query(
                    "INSERT INTO message_history \
                     (project_path, conversation_id, ts, text, estimated_bytes) \
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .bind(project_path)
                .bind(&entry.conversation_id)
                .bind(i64::try_from(entry.ts).unwrap_or(i64::MAX))
                .bind(&entry.text)
                .bind(estimated_bytes)
                .execute(&mut *tx)
                .await?;
                if let Some(limit) = max_bytes.filter(|limit| *limit > 0) {
                    Self::prune_message_history(&mut tx, limit, estimated_bytes).await?;
                }
                tx.commit().await?;
                Ok(())
            }

            pub async fn message_history_metadata(
                &self,
                project_path: &str,
            ) -> anyhow::Result<(u64, usize)> {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM message_history WHERE project_path = $1",
                )
                .bind(project_path)
                .fetch_one(self.pool())
                .await?;
                let storage_id = self.message_history_log_id().await.unwrap_or(0);
                Ok((
                    project_log_id(storage_id, project_path),
                    usize::try_from(count)?,
                ))
            }

            pub async fn get_message_history_entry(
                &self,
                project_path: &str,
                log_id: u64,
                offset: usize,
            ) -> anyhow::Result<Option<HistoryEntry>> {
                let storage_id = self.message_history_log_id().await.unwrap_or(0);
                if log_id != 0 && log_id != project_log_id(storage_id, project_path) {
                    return Ok(None);
                }

                let row = sqlx::query_as::<_, (String, i64, String)>(
                    "SELECT conversation_id, ts, text FROM message_history \
                     WHERE project_path = $1 ORDER BY id ASC LIMIT 1 OFFSET $2",
                )
                .bind(project_path)
                .bind(i64::try_from(offset).unwrap_or(i64::MAX))
                .fetch_optional(self.pool())
                .await?;
                Ok(row.map(|(conversation_id, ts, text)| HistoryEntry {
                    conversation_id,
                    ts: u64::try_from(ts).unwrap_or(0),
                    text,
                }))
            }

            // max_bytes still caps the entire store, not each project's share.
            async fn prune_message_history(
                tx: &mut $connection,
                max_bytes: usize,
                newest_entry_len: i64,
            ) -> anyhow::Result<()> {
                let max_bytes = i64::try_from(max_bytes).unwrap_or(i64::MAX);
                let total_bytes: i64 = sqlx::query_scalar(
                    "SELECT CAST(COALESCE(SUM(estimated_bytes), 0) AS BIGINT) FROM message_history",
                )
                .fetch_one(&mut *tx)
                .await?;
                if total_bytes > max_bytes {
                    sqlx::query(
                        "DELETE FROM message_history WHERE id IN (
                            SELECT id FROM (
                                SELECT id, CAST(SUM(estimated_bytes) OVER (ORDER BY id DESC)
                                                AS BIGINT) AS cumulative_bytes
                                FROM message_history
                            ) ranked WHERE cumulative_bytes > $1
                        )",
                    )
                    .bind(trim_target_bytes(max_bytes, newest_entry_len))
                    .execute(&mut *tx)
                    .await?;
                }
                Ok(())
            }
        }
    };
}

history_backend!(StateRuntime, sqlx::SqliteConnection);
history_backend!(PostgresRuntime, sqlx::PgConnection);

fn estimated_history_entry_bytes(entry: &HistoryEntry) -> anyhow::Result<i64> {
    let mut serialized = serde_json::to_string(entry)?;
    serialized.push('\n');
    Ok(i64::try_from(serialized.len()).unwrap_or(i64::MAX))
}

fn trim_target_bytes(max_bytes: i64, newest_entry_len: i64) -> i64 {
    let soft_cap_bytes = ((max_bytes as f64) * HISTORY_SOFT_CAP_RATIO)
        .floor()
        .clamp(1.0, max_bytes as f64) as i64;
    soft_cap_bytes.max(newest_entry_len)
}

impl StateRuntime {
    /// Storage identity of the history: the database file inode, which
    /// changes when the file is recreated. The file name comes from the open
    /// connection; the storage URL may name any path, not only the home file.
    pub(crate) async fn message_history_log_id(&self) -> anyhow::Result<u64> {
        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(self.pool())
                .await?;
        anyhow::ensure!(!file.is_empty(), "runtime database is not file-backed");
        let metadata = std::fs::metadata(file)?;
        Ok(metadata.ino())
    }
}
