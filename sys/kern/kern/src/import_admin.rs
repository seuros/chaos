//! Operator import of another agent's sessions and memories.
//!
//! An importer speaks one neutral format, never chaos internals: chaos maps it
//! onto the journal and Recall here, so the storage schema stays private and an
//! importer built for another format version is refused instead of guessed at.
//! Every call is stateless and idempotent: a session's items are addressed by
//! index, so an interrupted import resumes where the journal stops.
use std::path::{Path, PathBuf};

use anyhow::Context;
use chaos_ipc::ProcessId;
use chaos_ipc::product::CHAOS_VERSION;
use chaos_ipc::protocol::RolloutItem;
use chaos_journald::{
    AppendBatchInput, ErrorCode, InitializeProcessInput, JournalClient, JournalClientError,
    JournalEntry,
};
use chaos_proc::RuntimeDbHandle;
use chaos_proc::planning::Checkout;
use chaos_recall::{MemoryOptions, MemorySource, RecallScope};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub const FORMAT: &str = "chaos-import/v1";
pub const MAX_BATCH_ITEMS: usize = 2_000;
pub const MAX_MEMORY_BYTES: usize = 64 * 1024;
const LEASE_TTL_MS: u64 = 60_000;
const OWNER: &str = "chaos-import";

/// A request chaos will not honor as sent. Nothing is wrong with chaos, so a
/// caller reports it as a bad request rather than a failure.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Refused(pub String);

macro_rules! refuse_unless {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(Refused(format!($($message)+)).into());
        }
    };
}

mod format;
pub use format::{Item, Origin, Parent, Part, SessionHeader, ToolOutput};

#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    pub format: &'static str,
    pub chaos_version: &'static str,
    pub max_batch_items: usize,
    pub max_memory_bytes: usize,
}

pub fn capabilities() -> Capabilities {
    Capabilities {
        format: FORMAT,
        chaos_version: CHAOS_VERSION,
        max_batch_items: MAX_BATCH_ITEMS,
        max_memory_bytes: MAX_MEMORY_BYTES,
    }
}

fn check_format(format: &str) -> anyhow::Result<()> {
    refuse_unless!(
        format == FORMAT,
        "this chaos speaks {FORMAT}, the importer sent {format}; upgrade whichever is older"
    );
    Ok(())
}

/// Where a session's import stands. Item `n` is journal entry `n + 1`;
/// entry 0 is the session metadata chaos writes itself.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionStatus {
    pub exists: bool,
    pub next_index: u64,
}

struct Storage {
    db: RuntimeDbHandle,
    journal: JournalClient,
}

async fn storage(home: &Path) -> anyhow::Result<Storage> {
    let db = crate::user_settings::open(home).await?;
    let journal = crate::rollout::recorder::journal_client_for(db.chaos_home())
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(Storage { db, journal })
}

fn remote_code(err: &JournalClientError) -> Option<ErrorCode> {
    match err {
        JournalClientError::Remote(payload) => Some(payload.code),
        _ => None,
    }
}

pub async fn session_status(
    home: &Path,
    format: &str,
    process_id: ProcessId,
) -> anyhow::Result<SessionStatus> {
    check_format(format)?;
    let storage = storage(home).await?;
    status(&storage.journal, process_id).await
}

async fn status(journal: &JournalClient, process_id: ProcessId) -> anyhow::Result<SessionStatus> {
    match journal.load_journal(process_id).await {
        Ok(loaded) => Ok(SessionStatus {
            exists: true,
            next_index: u64::try_from(loaded.next_seq.saturating_sub(1)).unwrap_or(0),
        }),
        Err(err) if remote_code(&err) == Some(ErrorCode::NotFound) => Ok(SessionStatus {
            exists: false,
            next_index: 0,
        }),
        Err(err) => Err(anyhow::Error::new(err).context("load_journal failed")),
    }
}

fn entries(start_index: u64, items: Vec<Item>) -> anyhow::Result<Vec<JournalEntry>> {
    let first = i64::try_from(start_index)?
        .checked_add(1)
        .context("start_index overflows the journal")?;
    Ok(items
        .into_iter()
        .zip(first..)
        .map(|(item, seq)| JournalEntry {
            seq,
            recorded_at: item.timestamp(),
            item: item.into_rollout(),
        })
        .collect())
}

/// Append `items` at `start_index`, creating the process on the first batch.
/// A batch that does not start where the journal ends is refused with the
/// index it should have started at, so a retried or replayed call never
/// duplicates history.
pub async fn append_session(
    home: &Path,
    format: &str,
    header: SessionHeader,
    start_index: u64,
    items: Vec<Item>,
) -> anyhow::Result<SessionStatus> {
    check_format(format)?;
    refuse_unless!(!items.is_empty(), "a batch needs at least one item");
    refuse_unless!(
        items.len() <= MAX_BATCH_ITEMS,
        "a batch holds at most {MAX_BATCH_ITEMS} items, got {}",
        items.len()
    );
    refuse_unless!(
        header.cwd.is_absolute(),
        "cwd must be absolute: {}",
        header.cwd.display()
    );
    let storage = storage(home).await?;
    let mut journal_items = entries(start_index, items)?;
    let mut created = false;
    let lease = if start_index == 0 {
        let mut first = vec![JournalEntry {
            seq: 0,
            recorded_at: header.created_at,
            item: RolloutItem::SessionMeta(header.session_meta()),
        }];
        first.append(&mut journal_items);
        let input = InitializeProcessInput {
            create: header.create_input(),
            owner_id: OWNER.to_string(),
            ttl_ms: LEASE_TTL_MS,
            items: first.clone(),
        };
        match storage.journal.initialize_process(input).await {
            Ok(result) => {
                created = true;
                journal_items = first;
                result.lease
            }
            Err(err) if remote_code(&err) == Some(ErrorCode::AlreadyExists) => {
                journal_items = first.split_off(1);
                acquire(&storage.journal, header.process_id).await?
            }
            Err(err) => return Err(anyhow::Error::new(err).context("initialize_process failed")),
        }
    } else {
        acquire(&storage.journal, header.process_id).await?
    };
    let written = if created {
        Ok(())
    } else {
        append(&storage.journal, &lease, start_index, journal_items.clone()).await
    };
    let released = storage
        .journal
        .release_lease(header.process_id, OWNER.to_string(), lease.lease_token)
        .await;
    written?;
    released.context("release_lease failed")?;
    record_metadata(&storage.db, &header, &journal_items).await;
    status(&storage.journal, header.process_id).await
}

async fn acquire(
    journal: &JournalClient,
    process_id: ProcessId,
) -> anyhow::Result<chaos_journald::Lease> {
    journal
        .acquire_lease(process_id, OWNER.to_string(), LEASE_TTL_MS)
        .await
        .map_err(|err| match remote_code(&err) {
            Some(ErrorCode::NotFound) => Refused(format!(
                "process {process_id} does not exist; its import must start at index 0"
            ))
            .into(),
            Some(ErrorCode::LeaseConflict) => Refused(format!(
                "process {process_id} is held by another writer; \
                 is it being imported or run right now?"
            ))
            .into(),
            _ => anyhow::Error::new(err).context("acquire_lease failed"),
        })
}

async fn append(
    journal: &JournalClient,
    lease: &chaos_journald::Lease,
    start_index: u64,
    items: Vec<JournalEntry>,
) -> anyhow::Result<()> {
    let expected_next_seq = i64::try_from(start_index)? + 1;
    match journal
        .append_batch(AppendBatchInput {
            process_id: lease.process_id,
            owner_id: OWNER.to_string(),
            lease_token: lease.lease_token.clone(),
            expected_next_seq,
            items,
        })
        .await
    {
        Ok(_) => Ok(()),
        Err(err) if remote_code(&err) == Some(ErrorCode::SequenceConflict) => {
            let actual = status(journal, lease.process_id).await?;
            Err(Refused(format!(
                "batch starts at index {start_index} but process {} continues at index {}",
                lease.process_id, actual.next_index
            ))
            .into())
        }
        Err(err) => Err(anyhow::Error::new(err).context("append_batch failed")),
    }
}

/// Title, preview and timestamps come from the items, exactly as for a live
/// session; the journal is already durable, so a failure here only costs the
/// picker its preview until the next batch.
async fn record_metadata(db: &RuntimeDbHandle, header: &SessionHeader, items: &[JournalEntry]) {
    let Some(builder) = crate::rollout::metadata::builder_from_session_meta(&header.session_meta())
    else {
        return;
    };
    let rollout: Vec<RolloutItem> = items.iter().map(|entry| entry.item.clone()).collect();
    let updated_at = items.last().map(|entry| entry.recorded_at);
    crate::runtime_db::apply_rollout_items(
        Some(db),
        header.model_provider.as_deref().unwrap_or_default(),
        Some(&builder),
        &rollout,
        "import",
        None,
        updated_at,
    )
    .await;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Memory {
    pub cwd: PathBuf,
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub metadata: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    pub sources: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MemoryReceipt {
    pub project_id: String,
    pub checkout: PathBuf,
    pub registered: bool,
}

/// Store a memory in the Recall scope of the project bound to exactly `cwd`.
/// An unbound directory is registered as a project in `workspace` and bound
/// to this installation; without a workspace it is refused.
pub async fn import_memory(
    home: &Path,
    format: &str,
    workspace: Option<&str>,
    memory: Memory,
) -> anyhow::Result<MemoryReceipt> {
    check_format(format)?;
    refuse_unless!(
        memory.content.len() <= MAX_MEMORY_BYTES,
        "memory {} is {} bytes; imports take at most {MAX_MEMORY_BYTES}",
        memory.id,
        memory.content.len()
    );
    let storage = storage(home).await?;
    let installation = crate::user_settings::installation_id(home)?;
    let (checkout, registered) =
        project_for(&storage.db, &installation, &memory.cwd, workspace).await?;
    let service = crate::recall::cached_service(home.to_path_buf(), storage.db.chaos_home())
        .await
        .map_err(anyhow::Error::msg)?;
    let options = MemoryOptions {
        sources: memory
            .sources
            .into_iter()
            .map(|path| MemorySource::File {
                path,
                fragment: None,
            })
            .collect(),
        ..MemoryOptions::default()
    };
    service
        .store_memory(
            RecallScope::Project(checkout.project_id.clone()),
            memory.id,
            memory.content,
            serde_json::Value::Object(memory.metadata),
            options,
            CancellationToken::new(),
        )
        .await?;
    Ok(MemoryReceipt {
        project_id: checkout.project_id,
        checkout: checkout.path,
        registered,
    })
}

/// The checkout bound to exactly `cwd`, registering one when there is none.
/// A session in a subdirectory resolves to the nearest bound ancestor, but an
/// import never files a memory there: the directory it was written in gets its
/// own project, whatever order the memories arrive in. The home directory and
/// its ancestors are never registered here, since binding one would claim
/// every unbound directory beneath it.
async fn project_for(
    db: &RuntimeDbHandle,
    installation: &str,
    cwd: &Path,
    workspace: Option<&str>,
) -> anyhow::Result<(Checkout, bool)> {
    let path = std::fs::canonicalize(cwd)
        .map_err(|err| Refused(format!("cannot resolve {}: {err}", cwd.display())))?;
    if let Some(checkout) = db
        .planning_checkout(installation, &path)
        .await?
        .filter(|checkout| checkout.path == path)
    {
        return Ok((checkout, false));
    }
    let home = std::env::home_dir().and_then(|home| std::fs::canonicalize(home).ok());
    refuse_unless!(
        !home.is_some_and(|home| home.starts_with(&path)),
        "{} holds the home directory; bind it to a project yourself",
        path.display()
    );
    let workspace = workspace.ok_or_else(|| {
        Refused(format!(
            "{} is not a registered project; pass a workspace to register it",
            path.display()
        ))
    })?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| Refused(format!("{} has no directory name", path.display())))?;
    let project = db
        .planning_register_project(workspace, &name)
        .await
        .with_context(|| format!("cannot register {name} in workspace {workspace}"))?;
    Ok((
        db.planning_bind(installation, &project.id, &path).await?,
        true,
    ))
}

#[cfg(test)]
mod tests;
