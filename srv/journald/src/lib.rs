#![warn(rust_2024_compatibility, clippy::all)]

//! Session journal storage — canonical append-only process history.
//!
//! Callers use the mounted PostgreSQL database directly when PostgreSQL is the
//! active backend. SQLite uses the journald Unix-socket sidecar:
//! - the journal is append-only and replayable
//! - per-process writer ownership is enforced with leases
//! - SQLite and PostgreSQL implement the same store contract

mod backend_client;
mod bootstrap;
mod client;
mod error;
mod execution;
mod lease_policy;
mod model;
mod postgres;
mod protocol;
mod rama_http;
mod resume;
mod server;
mod sqlite;
mod store;
#[cfg(test)]
mod test_support;

pub use backend_client::JournalClient;
pub use bootstrap::BootstrapPaths;
pub use bootstrap::DEFAULT_BOOTSTRAP_TIMEOUT;
pub use bootstrap::ensure_sqlite_journald_running;
pub use bootstrap::hello_is_compatible;
pub use bootstrap::runtime_socket_dir;
pub use client::JournalClientError;
pub use client::JournalRpcClient;
pub use error::JournalError;
pub use execution::{
    ExecutionAccounting, ExecutionArchiveManifest, ExecutionArchiveRecord, ExecutionBillingReport,
    ExecutionBillingRequest, ExecutionBillingResponse, ExecutionDelivery, ExecutionDeliveryLease,
    ExecutionDeliveryRequest, ExecutionDeliveryState, ExecutionDeliveryStatus, ExecutionEvent,
    ExecutionInvocation, ExecutionInvocationRequest, ExecutionLease, ExecutionMoney,
    ExecutionPriceSchedule, ExecutionReconciliation, ExecutionReconciliationRecord,
    ExecutionReplayBatch, ExecutionReplayEvent, ExecutionReplayRequest, ExecutionReplayResponse,
    ExecutionRequest, ExecutionResolution, ExecutionResolutionRecord, ExecutionResponse,
    ExecutionRetentionRequest, ExecutionRetentionResponse, ExecutionSession, ExecutionTokenPrices,
    ExecutionTurn, InvocationPurpose, InvocationReceipt, InvocationStart, InvocationSummary,
    InvocationTokenUsage, MAX_EXECUTION_INVOCATIONS, MAX_EXECUTION_OUTCOME_BYTES,
    MAX_EXECUTION_TURNS,
};
pub use model::AppendBatchInput;
pub use model::AppendBatchResult;
pub use model::CreateProcessInput;
pub use model::EntrySeq;
pub use model::HelloRequest;
pub use model::HelloResponse;
pub use model::InitializeProcessInput;
pub use model::InitializeProcessResult;
pub use model::JournalEntry;
pub use model::Lease;
pub use model::LeaseToken;
pub use model::LoadedJournal;
pub use model::OwnerId;
pub use model::ParentRef;
pub use model::ProcessRecord;
pub use postgres::PostgresJournalStore;
pub use protocol::AcquireLeaseRequest;
pub use protocol::CreateProcessResponse;
pub use protocol::ErrorCode;
pub use protocol::ErrorPayload;
pub use protocol::GetDefaultProcessRequest;
pub use protocol::GetDefaultProcessResponse;
pub use protocol::GetProcessRequest;
pub use protocol::GetProcessResponse;
pub use protocol::HeartbeatLeaseRequest;
pub use protocol::JournalRequest;
pub use protocol::JournalResponse;
pub use protocol::ListProcessesRequest;
pub use protocol::ListProcessesResponse;
pub use protocol::LoadJournalRequest;
pub use protocol::ReleaseLeaseRequest;
pub use protocol::ReleaseLeaseResponse;
pub use protocol::RequestEnvelope;
pub use protocol::ResponseEnvelope;
pub use protocol::SetDefaultProcessRequest;
pub use protocol::SetDefaultProcessResponse;
pub use protocol::{ArchiveIdleProcessRequest, ArchiveIdleProcessResponse};
pub use rama_http::JOURNAL_RPC_PATH;
pub use rama_http::JournalRpcServer;
pub use rama_http::PROTOCOL_VERSION as JOURNAL_PROTOCOL_VERSION;
pub use rama_http::SERVER_NAME as JOURNAL_SERVER_NAME;
pub use rama_http::SERVER_VERSION as JOURNAL_SERVER_VERSION;
pub use server::JournalServerConfig;
pub use server::default_socket_path;
pub use server::default_socket_runtime_dir;
pub use server::run_sqlite_journal_server;
pub use server::sqlite_db_path;
pub use sqlite::SqliteJournalStore;
pub use store::JournalStore;
