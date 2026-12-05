//! Runtime data for persisted session metadata.
//!
//! This crate owns process metadata, log indexes, and the database schema
//! used by session journals. SQLite journal access is mediated by
//! journald; PostgreSQL journal access uses the mounted database directly.

mod extract;
mod migrations;
pub mod minion_jobs;
mod model;
pub mod planning;
pub mod reviewer_orchestrations;
mod runtime;

pub use model::LogEntry;
pub use model::LogQuery;
pub use model::LogRow;
pub use model::LogTailBatch;
pub use model::LogTailCursor;
pub use runtime::AgentRoleRecord;
/// Preferred entrypoint: owns configuration and metrics.
pub use runtime::ClampExchangeRecord;
pub use runtime::RuntimeDbHandle;
pub use runtime::StateRuntime;
pub use runtime::{ApprovalState, RememberedApproval, SettingsSnapshot};
pub use runtime::{DocumentKind, StoredDocument};
pub use runtime::{
    MAX_RECOVERY_CHECKPOINT_BYTES, MAX_RECOVERY_CHECKPOINTS, RecoveryCheckpoint,
    RecoveryCheckpointCommit, RecoveryCheckpointNote, RecoveryCheckpointWrite,
};
pub use runtime::{McpServerEvent, ProjectTrustAudit, ProjectTrustChange, ProjectTrustRecord};

/// Low-level storage engine: useful for focused tests.
///
/// Most consumers should prefer [`StateRuntime`].
pub use extract::apply_rollout_item;
pub use extract::rollout_item_affects_process_metadata;
pub use model::Anchor;
pub use model::BackfillStats;
pub use model::ExtractionOutcome;
pub use model::MinionJob;
pub use model::MinionJobCreateParams;
pub use model::MinionJobItem;
pub use model::MinionJobItemCreateParams;
pub use model::MinionJobItemStatus;
pub use model::MinionJobProgress;
pub use model::MinionJobStatus;
pub use model::ProcessMetadata;
pub use model::ProcessMetadataBuilder;
pub use model::ProcessesPage;
pub use model::ReviewAttemptState;
pub use model::ReviewAttemptTransitionData;
pub use model::ReviewRun;
pub use model::ReviewRunCreateParams;
pub use model::ReviewerAttempt;
pub use model::ReviewerAttemptCreateParams;
pub use model::SortKey;
pub use runtime::open_runtime_db;
pub use runtime::open_runtime_db_at_path;
pub use runtime::open_runtime_db_postgres_url;
pub use runtime::open_runtime_db_url;
pub use runtime::run_postgres_migrator_isolated;
pub use runtime::runtime_db_filename;
pub use runtime::runtime_db_path;
