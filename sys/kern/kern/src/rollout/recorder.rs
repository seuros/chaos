//! Persist session history into the active journal backend for later replay.

use std::io::Error as IoError;
use std::num::NonZeroU8;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;

use chaos_ipc::ProcessId;
use chaos_ipc::dynamic_tools::DynamicToolSpec;
use chaos_ipc::models::BaseInstructions;
use chaos_ipc::product::CHAOS_VERSION;
use chaos_journald::AppendBatchInput as JournalAppendBatchInput;
use chaos_journald::CreateProcessInput as JournalCreateProcessInput;
use chaos_journald::ErrorCode as JournalErrorCode;
use chaos_journald::InitializeProcessInput as JournalInitializeProcessInput;
use chaos_journald::JournalClient;
use chaos_journald::JournalClientError;
use chaos_journald::JournalEntry;
use chaos_journald::JournalRpcClient;
use chrono_machines::Exponential;
use chrono_machines::Retry;
use jiff::Timestamp;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::{self};
use tokio::sync::oneshot;
use tokio::sync::watch;
use tracing::info;
use tracing::warn;
use uuid::Uuid;

use super::health;
use super::health::PersistenceHealth;
use super::list::Cursor;
use super::list::ProcessItem;
use super::list::ProcessSortKey;
use super::list::ProcessesPage;
use super::metadata;
use super::policy::EventPersistenceMode;
use super::policy::is_persisted_response_item;
use crate::async_breaker::AsyncCircuitBreaker;
use crate::async_breaker::BreakerError;
use crate::async_breaker::breaker_policy;
use crate::default_client::originator;
use crate::error::ChaosErr;
use crate::git_info::collect_git_info;
use crate::path_utils;
use crate::runtime_db;
use crate::runtime_db::RuntimeDbHandle;
use crate::truncate::TruncationPolicy;
use crate::truncate::truncate_text;
use breaker_machines::Policy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::InitialHistory;
use chaos_ipc::protocol::ProtectedContext;
use chaos_ipc::protocol::ResumedHistory;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::SessionMeta;
use chaos_ipc::protocol::SessionMetaLine;
use chaos_ipc::protocol::SessionSource;
use chaos_journald::LoadedJournal;
use chaos_journald::ProcessRecord as JournalProcessRecord;
use chaos_proc::ProcessMetadataBuilder;
use chaos_traits::RolloutConfig;

#[derive(Clone)]
pub struct RolloutRecorder {
    tx: UnboundedSender<RolloutCmd>,
    runtime_db: Option<RuntimeDbHandle>,
    event_persistence_mode: EventPersistenceMode,
    persist_acp_user_items: bool,
    live_rollout_items: Arc<Mutex<Vec<RolloutItem>>>,
    writer_status: watch::Receiver<JournalWriterStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JournalWriterStatus {
    Ready,
    Recovering,
    Fenced,
}

#[derive(Clone)]
pub enum RolloutRecorderParams {
    Create {
        conversation_id: ProcessId,
        forked_from_id: Option<ProcessId>,
        source: SessionSource,
        base_instructions: BaseInstructions,
        dynamic_tools: Vec<DynamicToolSpec>,
        event_persistence_mode: EventPersistenceMode,
        protected_context: Option<ProtectedContext>,
    },
    Resume {
        conversation_id: ProcessId,
        source: SessionSource,
        event_persistence_mode: EventPersistenceMode,
    },
}

enum RolloutCmd {
    AddItems(Vec<RolloutItem>),
    Persist {
        ack: oneshot::Sender<()>,
    },
    /// Ensure all prior writes are processed; respond when flushed.
    Flush {
        ack: oneshot::Sender<()>,
    },
    Confirm {
        ack: oneshot::Sender<std::io::Result<()>>,
    },
    Shutdown {
        ack: oneshot::Sender<std::io::Result<()>>,
    },
}

impl RolloutRecorderParams {
    pub fn conversation_id(&self) -> ProcessId {
        match self {
            RolloutRecorderParams::Create {
                conversation_id, ..
            } => *conversation_id,
            RolloutRecorderParams::Resume {
                conversation_id, ..
            } => *conversation_id,
        }
    }

    pub fn new(
        conversation_id: ProcessId,
        forked_from_id: Option<ProcessId>,
        source: SessionSource,
        base_instructions: BaseInstructions,
        dynamic_tools: Vec<DynamicToolSpec>,
        event_persistence_mode: EventPersistenceMode,
    ) -> Self {
        Self::Create {
            conversation_id,
            forked_from_id,
            source,
            base_instructions,
            dynamic_tools,
            event_persistence_mode,
            protected_context: None,
        }
    }

    /// Record a protected-context snapshot in the session meta. Has no
    /// effect on a resume, which never rewrites the meta.
    pub fn with_protected_context(mut self, snapshot: Option<ProtectedContext>) -> Self {
        if let RolloutRecorderParams::Create {
            protected_context, ..
        } = &mut self
        {
            *protected_context = snapshot;
        }
        self
    }

    pub fn resume(
        conversation_id: ProcessId,
        source: SessionSource,
        event_persistence_mode: EventPersistenceMode,
    ) -> Self {
        Self::Resume {
            conversation_id,
            source,
            event_persistence_mode,
        }
    }
}

const PERSISTED_EXEC_AGGREGATED_OUTPUT_MAX_BYTES: usize = 10_000;

fn sanitize_rollout_item_for_persistence(
    item: RolloutItem,
    mode: EventPersistenceMode,
) -> RolloutItem {
    if mode != EventPersistenceMode::Extended {
        return item;
    }

    match item {
        RolloutItem::EventMsg(EventMsg::ExecCommandEnd(mut event)) => {
            // Persist only a bounded aggregated summary of command output.
            event.aggregated_output = truncate_text(
                &event.aggregated_output,
                TruncationPolicy::Bytes(PERSISTED_EXEC_AGGREGATED_OUTPUT_MAX_BYTES),
            );
            // Drop unnecessary fields from rollout storage since aggregated_output is all we need.
            event.stdout.clear();
            event.stderr.clear();
            event.formatted_output.clear();
            RolloutItem::EventMsg(EventMsg::ExecCommandEnd(event))
        }
        _ => item,
    }
}

impl RolloutRecorder {
    /// Load the canonical append-only journal for a process, preserving entry
    /// sequence numbers and timestamps for bounded transcript inspection.
    pub async fn get_journal_for_process(
        storage_home: &Path,
        process_id: ProcessId,
    ) -> std::io::Result<LoadedJournal> {
        let client = journal_client_for(storage_home)
            .await
            .map_err(IoError::other)?;
        match client.load_journal(process_id).await {
            Ok(loaded) => Ok(loaded),
            Err(JournalClientError::Remote(payload))
                if payload.code == JournalErrorCode::NotFound =>
            {
                Err(IoError::other(format!(
                    "the active journal backend has no process row for {process_id}"
                )))
            }
            Err(err) => Err(IoError::other(format!(
                "failed to load journal for {process_id}: {err}"
            ))),
        }
    }

    /// List processes persisted in the active journal backend.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_processes(
        config: &impl RolloutConfig,
        page_size: usize,
        cursor: Option<&Cursor>,
        sort_key: ProcessSortKey,
        allowed_sources: &[SessionSource],
        default_provider: &str,
        search_term: Option<&str>,
    ) -> std::io::Result<ProcessesPage> {
        Self::list_processes_from_runtime_db(
            config,
            page_size,
            cursor,
            sort_key,
            allowed_sources,
            default_provider,
            /*archived*/ false,
            search_term,
        )
        .await
    }

    /// List archived processes persisted in the active journal backend.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_archived_processes(
        config: &impl RolloutConfig,
        page_size: usize,
        cursor: Option<&Cursor>,
        sort_key: ProcessSortKey,
        allowed_sources: &[SessionSource],
        default_provider: &str,
        search_term: Option<&str>,
    ) -> std::io::Result<ProcessesPage> {
        Self::list_processes_from_runtime_db(
            config,
            page_size,
            cursor,
            sort_key,
            allowed_sources,
            default_provider,
            /*archived*/ true,
            search_term,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn list_processes_from_runtime_db(
        config: &impl RolloutConfig,
        page_size: usize,
        cursor: Option<&Cursor>,
        sort_key: ProcessSortKey,
        allowed_sources: &[SessionSource],
        default_provider: &str,
        archived: bool,
        search_term: Option<&str>,
    ) -> std::io::Result<ProcessesPage> {
        let runtime_db = runtime_db::get_runtime_db_for(config.storage_home(), default_provider);
        let db_page = runtime_db::list_processes_db(
            runtime_db.as_ref(),
            config.storage_home(),
            page_size,
            cursor,
            sort_key,
            allowed_sources,
            /*model_providers*/ None,
            archived,
            search_term,
        )
        .await
        .ok_or_else(|| {
            IoError::other(
                "failed to list processes from the mounted runtime database; \
                 refusing to scan complete journals for resume metadata",
            )
        })?;

        Ok(processes_page_from_db(db_page))
    }

    /// Find the newest recorded process id, optionally filtering to a matching cwd.
    #[allow(clippy::too_many_arguments)]
    pub async fn find_latest_process_id(
        config: &impl RolloutConfig,
        page_size: usize,
        cursor: Option<&Cursor>,
        sort_key: ProcessSortKey,
        allowed_sources: &[SessionSource],
        filter_cwd: Option<&Path>,
    ) -> std::io::Result<Option<ProcessId>> {
        let client = journal_client_for(config.storage_home())
            .await
            .map_err(IoError::other)?;
        let mut records = client
            .list_processes(Some(false))
            .await
            .map_err(IoError::other)?;
        records.retain(|record| journal_record_matches_filters(record, allowed_sources));
        sort_journal_records(&mut records, sort_key);

        let mut matched = 0usize;
        for record in records {
            if journal_record_is_before_cursor(&record, cursor, sort_key) {
                continue;
            }
            if let Some(cwd) = filter_cwd
                && !cwd_matches(record.cwd.as_path(), cwd)
            {
                continue;
            }
            matched = matched.saturating_add(1);
            if matched > page_size {
                break;
            }
            return Ok(Some(record.process_id));
        }
        Ok(None)
    }

    /// Attempt to create a new [`RolloutRecorder`].
    ///
    /// Newly created sessions defer persistence until `persist()` is called.
    /// Resumed sessions append new items immediately.
    pub async fn new(
        config: &impl RolloutConfig,
        params: RolloutRecorderParams,
        runtime_db_ctx: Option<RuntimeDbHandle>,
        state_builder: Option<ProcessMetadataBuilder>,
    ) -> std::io::Result<Self> {
        // Capture the session ID before consuming params so we can register
        // it as the default session in the background.
        let session_id_for_default = params.conversation_id();
        let persist_acp_user_items = matches!(
            &params,
            RolloutRecorderParams::Create {
                source: SessionSource::Acp,
                ..
            } | RolloutRecorderParams::Resume {
                source: SessionSource::Acp,
                ..
            }
        );
        let update_default_session = !config.unattended_recovery();
        let storage_home = config.storage_home().to_path_buf();

        let (meta, event_persistence_mode, journal_sink, persisted) = match params {
            RolloutRecorderParams::Create {
                conversation_id,
                forked_from_id,
                source,
                base_instructions,
                dynamic_tools,
                event_persistence_mode,
                protected_context,
            } => {
                let session_id = conversation_id;
                let started_at = OffsetDateTime::now_utc();
                let journal_source = source.clone();

                let timestamp_format: &[FormatItem] = format_description!(
                    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                );
                let timestamp = started_at
                    .to_offset(time::UtcOffset::UTC)
                    .format(timestamp_format)
                    .map_err(|e| IoError::other(format!("failed to format timestamp: {e}")))?;

                let session_meta = SessionMeta {
                    id: session_id,
                    forked_from_id,
                    timestamp,
                    cwd: config.cwd().to_path_buf(),
                    originator: originator().value.clone(),
                    cli_version: CHAOS_VERSION.to_string(),
                    agent_nickname: source.get_nickname(),
                    agent_role: source.get_agent_role(),
                    source,
                    model_provider: Some(config.model_provider_id().to_string()),
                    base_instructions: Some(base_instructions),
                    dynamic_tools: if dynamic_tools.is_empty() {
                        None
                    } else {
                        Some(dynamic_tools)
                    },
                    memory_mode: (!config.generate_memories()).then_some("disabled".to_string()),
                    protected_context,
                };

                (
                    Some(session_meta),
                    event_persistence_mode,
                    JournalSink::pending(PendingJournalConfig {
                        process_id: conversation_id,
                        source: journal_source,
                        cwd: config.cwd().to_path_buf(),
                        created_at: Timestamp::now(),
                        model_provider: config.model_provider_id().to_string(),
                        cli_version: CHAOS_VERSION.to_string(),
                        owner_id: Uuid::now_v7().to_string(),
                        storage_home: storage_home.clone(),
                        mode: JournalSinkMode::Create,
                    }),
                    false,
                )
            }
            RolloutRecorderParams::Resume {
                conversation_id,
                source,
                event_persistence_mode,
            } => (
                None,
                event_persistence_mode,
                JournalSink::pending(PendingJournalConfig {
                    process_id: conversation_id,
                    source,
                    cwd: config.cwd().to_path_buf(),
                    created_at: Timestamp::now(),
                    model_provider: config.model_provider_id().to_string(),
                    cli_version: CHAOS_VERSION.to_string(),
                    owner_id: Uuid::now_v7().to_string(),
                    storage_home: storage_home.clone(),
                    mode: JournalSinkMode::Resume,
                }),
                true,
            ),
        };

        let mut journal_sink = journal_sink;
        if persisted && journal_sink.append_items(&[]).await != JournalAppendOutcome::Persisted {
            return Err(journal_sink.failure(&format!(
                "cannot claim journal writer for resumed process {session_id_for_default}"
            )));
        }
        if config.unattended_recovery()
            && let Some(writer) = journal_sink.active()
        {
            let eligibility = match writer.client.get_process(session_id_for_default).await {
                Ok(Some(process)) if process.archived_at.is_none() => Ok(()),
                Ok(_) => Err(IoError::other(
                    "archived or missing process is not eligible for unattended recovery",
                )),
                Err(error) => Err(IoError::other(error)),
            };
            if let Err(error) = eligibility {
                if let Err(cleanup_error) = journal_sink.shutdown().await {
                    warn!(%cleanup_error, "failed to release rejected recovery writer");
                }
                return Err(error);
            }
        }

        // Clone the cwd for the spawned task to collect git info asynchronously
        let cwd = config.cwd().to_path_buf();

        // Persistence is a scribe, not a turn dependency. An unbounded command
        // queue keeps database latency and outages from applying backpressure
        // to event delivery; the in-memory rollout snapshot remains the source
        // for live recovery while the writer catches up.
        let (tx, rx) = mpsc::unbounded_channel::<RolloutCmd>();
        let (status, writer_status) = watch::channel(JournalWriterStatus::Ready);
        let writer_done = tokio_util::sync::CancellationToken::new();
        let (lease_deadline, mut deadline) = watch::channel(
            journal_sink
                .active()
                .and_then(|writer| writer.lease.warning_deadline()),
        );
        let done = writer_done.clone();
        let expiry_status = status.clone();
        tokio::spawn(async move {
            loop {
                let warning_at = *deadline.borrow_and_update();
                tokio::select! {
                    biased;
                    _ = done.cancelled() => break,
                    changed = deadline.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    _ = async {
                        if let Some(at) = warning_at {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        expiry_status.send_if_modified(|status| {
                            if *status == JournalWriterStatus::Ready {
                                *status = JournalWriterStatus::Recovering;
                                true
                            } else {
                                false
                            }
                        });
                        health::set_persistence_health(PersistenceHealth::Failed);
                        tokio::select! {
                            biased;
                            _ = done.cancelled() => break,
                            changed = deadline.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });
        let writer = rollout_writer(
            persisted,
            rx,
            meta,
            cwd,
            runtime_db_ctx.clone(),
            state_builder,
            config.model_provider_id().to_string(),
            config.generate_memories(),
            journal_sink,
            lease_deadline,
            status.clone(),
        );
        tokio::task::spawn(async move {
            if let Err(error) = writer.await {
                tracing::error!(%error, "journal writer stopped; pausing session");
            }
            status.send_replace(JournalWriterStatus::Fenced);
            writer_done.cancel();
        });

        // Fire-and-forget: update the default session pointer in the DB.
        tokio::task::spawn(async move {
            if update_default_session
                && let Err(err) =
                    RolloutRecorder::set_default_session(&storage_home, session_id_for_default)
                        .await
            {
                warn!(%err, "failed to update default session in journal backend");
            }
        });

        Ok(Self {
            tx,
            runtime_db: runtime_db_ctx,
            event_persistence_mode,
            persist_acp_user_items,
            live_rollout_items: Arc::new(Mutex::new(Vec::new())),
            writer_status,
        })
    }

    pub fn runtime_db(&self) -> Option<RuntimeDbHandle> {
        self.runtime_db.clone()
    }

    pub(crate) async fn record_items(&self, items: &[RolloutItem]) -> std::io::Result<()> {
        let mut filtered = Vec::new();
        for item in items {
            // Note that function calls may look a bit strange if they are
            // "fully qualified MCP tool calls," so we could consider
            // reformatting them in that case.
            let public_user = self.persist_acp_user_items
                && matches!(
                    item,
                    RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                        if matches!(event.item, chaos_ipc::items::TurnItem::UserMessage(_))
                );
            if public_user || is_persisted_response_item(item, self.event_persistence_mode) {
                filtered.push(sanitize_rollout_item_for_persistence(
                    item.clone(),
                    self.event_persistence_mode,
                ));
            }
        }
        if filtered.is_empty() {
            return Ok(());
        }
        self.live_rollout_items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(filtered.iter().cloned());
        self.tx
            .send(RolloutCmd::AddItems(filtered))
            .map_err(|e| IoError::other(format!("failed to queue rollout items: {e}")))
    }

    pub fn snapshot_rollout_items(&self) -> Vec<RolloutItem> {
        self.live_rollout_items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Materialize persisted history and commit all buffered items.
    ///
    /// This is idempotent; after first materialization, repeated calls are no-ops.
    pub async fn persist(&self) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Persist { ack: tx })
            .map_err(|e| IoError::other(format!("failed to queue rollout persist: {e}")))?;
        rx.await
            .map_err(|e| IoError::other(format!("failed waiting for rollout persist: {e}")))
    }

    /// Queue first materialization without waiting for storage.
    pub(crate) fn request_persist(&self) -> std::io::Result<()> {
        let (ack, _rx) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Persist { ack })
            .map_err(|e| IoError::other(format!("failed to queue rollout persist: {e}")))
    }

    /// Wait until queued writes have been processed, possibly deferred.
    /// Use `confirm` when storage durability is required.
    pub async fn flush(&self) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Flush { ack: tx })
            .map_err(|e| IoError::other(format!("failed to queue rollout flush: {e}")))?;
        rx.await
            .map_err(|e| IoError::other(format!("failed waiting for rollout flush: {e}")))
    }

    /// Acknowledges a storage commit, not merely admission to the writer queue.
    /// Background execution uses this before exposing recoverable state.
    pub async fn confirm(&self) -> std::io::Result<()> {
        self.persist().await?;
        let (ack, rx) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Confirm { ack })
            .map_err(IoError::other)?;
        rx.await.map_err(IoError::other)?
    }

    /// A recorder with no writer behind it, whose journal state a test controls.
    #[cfg(test)]
    pub(crate) fn with_writer_status(writer_status: watch::Receiver<JournalWriterStatus>) -> Self {
        Self {
            tx: mpsc::unbounded_channel().0,
            runtime_db: None,
            event_persistence_mode: EventPersistenceMode::Limited,
            persist_acp_user_items: false,
            live_rollout_items: Arc::default(),
            writer_status,
        }
    }

    pub(crate) fn writer_status(&self) -> watch::Receiver<JournalWriterStatus> {
        self.writer_status.clone()
    }

    /// PostgreSQL journals are append-only and numbered from zero. Check the
    /// durable cursor under the lease, never just the pre-lease process metadata.
    pub(crate) async fn snapshot_is_current(
        storage_home: &Path,
        process_id: ProcessId,
        next_seq: i64,
    ) -> std::io::Result<bool> {
        let client = journal_client_for(storage_home)
            .await
            .map_err(IoError::other)?;
        if !matches!(client, JournalClient::Postgres(_)) {
            return Ok(false);
        }
        let cursor = client
            .writer_window(process_id, 0, 0)
            .await
            .map_err(IoError::other)?;
        Ok(cursor.next_seq == next_seq)
    }

    pub async fn get_rollout_history_for_process(
        storage_home: &Path,
        process_id: ProcessId,
    ) -> std::io::Result<InitialHistory> {
        Self::read_history(storage_home, process_id, false)
            .await
            .map(|(history, _)| history)
    }

    pub(crate) async fn resume_history(
        storage_home: &Path,
        process_id: ProcessId,
    ) -> std::io::Result<(InitialHistory, i64)> {
        Self::read_history(storage_home, process_id, true).await
    }

    async fn read_history(
        storage_home: &Path,
        process_id: ProcessId,
        resume: bool,
    ) -> std::io::Result<(InitialHistory, i64)> {
        let client = journal_client_for(storage_home)
            .await
            .map_err(IoError::other)?;
        let result = if resume {
            client.load_resume(process_id).await
        } else {
            client.load_journal(process_id).await
        };
        let loaded = match result {
            Ok(loaded) => loaded,
            Err(JournalClientError::Remote(payload))
                if payload.code == JournalErrorCode::NotFound =>
            {
                return Err(IoError::other(format!(
                    "the active journal backend has no process row for resume target {process_id}"
                )));
            }
            Err(err) => {
                return Err(IoError::other(format!(
                    "failed to load resume history from the active journal backend \
                     for {process_id}: {err}"
                )));
            }
        };
        let history: Vec<RolloutItem> = loaded.items.into_iter().map(|entry| entry.item).collect();
        let has_transcript = history.iter().any(|item| {
            matches!(
                item,
                RolloutItem::ResponseItem(_) | RolloutItem::Compacted(_)
            )
        });
        if !has_transcript {
            return Err(IoError::other(format!(
                "the active journal backend has a process row for {process_id} but no transcript \
                 entries ({} item(s), none of them response or compacted history). \
                 The prior session was interrupted before its rollout flushed to this backend. \
                 Refusing to resume from \
                 an empty/unusable journal — silently continuing would discard \
                 the conversation context the model needs.",
                history.len()
            )));
        }
        info!(
            process_id = %process_id,
            journal_items = history.len(),
            "Resumed process history directly from journal"
        );
        Ok((
            InitialHistory::Resumed(ResumedHistory {
                conversation_id: process_id,
                history,
            }),
            loaded.next_seq,
        ))
    }

    /// Returns the default session ID stored in the DB, if any.
    pub async fn get_default_session(storage_home: &Path) -> std::io::Result<Option<ProcessId>> {
        let client = journal_client_for(storage_home)
            .await
            .map_err(IoError::other)?;
        client.get_default_process().await.map_err(IoError::other)
    }

    /// Sets the default session ID in the DB.
    pub async fn set_default_session(
        storage_home: &Path,
        process_id: ProcessId,
    ) -> std::io::Result<()> {
        let client = journal_client_for(storage_home)
            .await
            .map_err(IoError::other)?;
        client
            .set_default_process(process_id)
            .await
            .map_err(IoError::other)
    }

    pub async fn journal_contains_process(
        storage_home: &Path,
        process_id: ProcessId,
    ) -> std::io::Result<bool> {
        let client = journal_client_for(storage_home)
            .await
            .map_err(IoError::other)?;
        client
            .get_process(process_id)
            .await
            .map(|process| process.is_some())
            .map_err(IoError::other)
    }

    pub async fn read_process_cwd_from_journal(
        storage_home: &Path,
        process_id: ProcessId,
    ) -> std::io::Result<Option<PathBuf>> {
        let client = journal_client_for(storage_home)
            .await
            .map_err(IoError::other)?;
        client
            .get_process(process_id)
            .await
            .map(|process| process.map(|record| record.cwd))
            .map_err(|err| {
                IoError::other(format!(
                    "failed to load journal process metadata for cwd lookup on {process_id}: {err}"
                ))
            })
    }

    /// Wait up to 30 seconds for queued writes and the lease release attempt.
    pub async fn shutdown(&self) -> std::io::Result<()> {
        let (tx_done, rx_done) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Shutdown { ack: tx_done })
            .map_err(|error| {
                IoError::other(format!("failed to send rollout shutdown command: {error}"))
            })?;
        tokio::time::timeout(JOURNAL_SHUTDOWN_TIMEOUT, rx_done)
            .await
            .map_err(|_| {
                IoError::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for rollout shutdown; journal cleanup may still be running",
                )
            })?
            .map_err(|error| {
                IoError::other(format!("failed waiting for rollout shutdown: {error}"))
            })?
    }
}

const JOURNALD_SOCKET_ENV: &str = "CHAOS_JOURNALD_SOCKET";
const JOURNALD_BIN_ENV: &str = "CHAOS_JOURNALD_BIN";

static IN_PROCESS_SQLITE_JOURNAL: AtomicBool = AtomicBool::new(false);

/// Serve SQLite journals from the mounted pool instead of a journald sidecar.
/// Only sound while this process is the database's sole writer, as in tests.
pub(crate) fn use_in_process_sqlite_journal() {
    IN_PROCESS_SQLITE_JOURNAL.store(true, std::sync::atomic::Ordering::Relaxed);
}
const JOURNAL_LEASE_TTL: Duration = Duration::from_secs(30);
const JOURNAL_LEASE_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const JOURNAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const JOURNAL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const JOURNAL_APPEND_MAX_ATTEMPTS: u8 = 8;
const JOURNAL_APPEND_RETRY_BASE_DELAY: Duration = Duration::from_millis(25);
const JOURNAL_APPEND_RETRY_MAX_DELAY: Duration = Duration::from_millis(800);
const JOURNAL_BREAKER: Policy =
    breaker_policy(1, Duration::from_secs(60), Duration::from_secs(30), 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalSinkMode {
    /// New session: the process row does not exist yet. The first batch must be
    /// persisted via the atomic `initialize_process` op so the row never appears
    /// without its transcript.
    Create,
    /// Resumed session: the process row already exists, possibly with prior entries.
    /// Attach to it via the legacy `acquire_lease` + `append_batch` path.
    Resume,
}

#[derive(Clone, Debug)]
struct PendingJournalConfig {
    process_id: ProcessId,
    source: SessionSource,
    cwd: PathBuf,
    created_at: Timestamp,
    model_provider: String,
    cli_version: String,
    owner_id: String,
    /// The home whose mounted backend holds this journal.
    storage_home: PathBuf,
    mode: JournalSinkMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalAppendOutcome {
    Persisted,
    Deferred,
}

struct JournalSink {
    machine: sink_machine::DynamicJournalStorage<()>,
    breaker: AsyncCircuitBreaker,
    last_error: Option<anyhow::Error>,
}

mod sink_machine;
use sink_machine::{JournalStorageEvent, JournalStorageState, PendingBatch};

mod lease_machine;
use lease_machine::Lease;

struct ActiveJournalWriter {
    client: JournalClient,
    process_id: ProcessId,
    owner_id: String,
    lease_token: String,
    next_seq: i64,
    pending_items: Vec<RolloutItem>,
    lease: Lease,
}

impl std::fmt::Debug for ActiveJournalWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveJournalWriter")
            .field("process_id", &self.process_id)
            .field("next_seq", &self.next_seq)
            .finish_non_exhaustive()
    }
}

impl JournalSink {
    fn pending(config: PendingJournalConfig) -> Self {
        let process_id = config.process_id;
        let machine = sink_machine::JournalStorage::new(())
            .with_pending_data(PendingBatch {
                config,
                items: Vec::new(),
            })
            .into_dynamic();
        Self {
            last_error: None,
            machine,
            breaker: AsyncCircuitBreaker::new(
                format!("rollout-scribe:{process_id}"),
                JOURNAL_BREAKER,
            ),
        }
    }

    fn active(&self) -> Option<&ActiveJournalWriter> {
        self.machine.active_data()
    }

    fn active_mut(&mut self) -> Option<&mut ActiveJournalWriter> {
        self.machine.active_data_mut()
    }

    fn activate(&mut self, writer: ActiveJournalWriter) {
        assert!(
            self.machine
                .handle(JournalStorageEvent::Connect(Some(writer)))
                .is_ok(),
            "only pending journal storage can connect"
        );
    }

    fn failure(&self, context: &str) -> IoError {
        match &self.last_error {
            Some(error) => {
                // Keep this expected resume failure typed across the recorder's
                // I/O boundary. The full journal cause was already logged.
                if let Some(ChaosErr::SessionInUse(process_id)) = error.downcast_ref::<ChaosErr>() {
                    return IoError::other(ChaosErr::SessionInUse(*process_id));
                }
                IoError::other(format!("{context}: {error:#}"))
            }
            None => IoError::other(context.to_string()),
        }
    }

    fn has_pending_items(&self) -> bool {
        match self.machine.current_state() {
            JournalStorageState::Disabled => false,
            JournalStorageState::Pending => self
                .machine
                .pending_data()
                .is_some_and(|batch| !batch.items.is_empty()),
            JournalStorageState::Active => self
                .active()
                .is_some_and(|writer| !writer.pending_items.is_empty()),
        }
    }

    fn pending_items_snapshot(&self) -> Vec<RolloutItem> {
        match self.machine.current_state() {
            JournalStorageState::Disabled => Vec::new(),
            JournalStorageState::Pending => self
                .machine
                .pending_data()
                .map_or_else(Vec::new, |batch| batch.items.clone()),
            JournalStorageState::Active => self
                .active()
                .map_or_else(Vec::new, |writer| writer.pending_items.clone()),
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        if !self.has_pending_items() {
            return None;
        }
        self.breaker.retry_after()
    }

    async fn retry_pending(&mut self) -> Option<Vec<RolloutItem>> {
        let pending_items = self.pending_items_snapshot();
        if pending_items.is_empty() {
            return None;
        }

        (self.append_items(&[]).await == JournalAppendOutcome::Persisted).then_some(pending_items)
    }

    async fn append_items(&mut self, items: &[RolloutItem]) -> JournalAppendOutcome {
        if items.is_empty()
            && !self.has_pending_items()
            && !self
                .machine
                .pending_data()
                .is_some_and(|batch| batch.config.mode == JournalSinkMode::Resume)
        {
            return JournalAppendOutcome::Persisted;
        }

        match self.machine.current_state() {
            JournalStorageState::Disabled => JournalAppendOutcome::Deferred,
            JournalStorageState::Pending => {
                let batch = self
                    .machine
                    .pending_data_mut()
                    .unwrap_or_else(|| unreachable!("pending journal storage owns its batch"));
                batch.items.extend(items.iter().cloned());
                let config_for_call = batch.config.clone();
                let connect_result = self
                    .breaker
                    .call(|| async {
                        match config_for_call.mode {
                            JournalSinkMode::Create => ActiveJournalWriter::initialize(
                                config_for_call,
                                batch.items.as_slice(),
                            )
                            .await
                            .map_err(anyhow::Error::msg),
                            JournalSinkMode::Resume => {
                                ActiveJournalWriter::attach_resumed(
                                    config_for_call,
                                    batch.items.as_slice(),
                                )
                                .await
                            }
                        }
                    })
                    .await;
                match connect_result {
                    Ok(writer) => {
                        self.last_error = None;
                        health::set_persistence_health(PersistenceHealth::Healthy);
                        self.activate(writer);
                        JournalAppendOutcome::Persisted
                    }
                    Err(BreakerError::Open) => JournalAppendOutcome::Deferred,
                    Err(BreakerError::Operation(err)) => {
                        warn!("failed to initialize journal sink: {err:#}");
                        self.last_error = Some(err);
                        health::set_persistence_health(PersistenceHealth::Failed);
                        JournalAppendOutcome::Deferred
                    }
                }
            }
            JournalStorageState::Active => {
                let writer = self
                    .machine
                    .active_data_mut()
                    .unwrap_or_else(|| unreachable!("active journal storage owns its writer"));
                match self.breaker.call(|| writer.append_items(items)).await {
                    Ok(()) => {
                        self.last_error = None;
                        health::set_persistence_health(PersistenceHealth::Healthy);
                        JournalAppendOutcome::Persisted
                    }
                    Err(BreakerError::Open) => {
                        writer.defer_items(items);
                        JournalAppendOutcome::Deferred
                    }
                    Err(BreakerError::Operation(err)) => {
                        warn!("journal append deferred after failure: {err}");
                        self.last_error = Some(anyhow::Error::msg(err));
                        health::set_persistence_health(PersistenceHealth::Failed);
                        JournalAppendOutcome::Deferred
                    }
                }
            }
        }
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        let mut result = Ok(());
        if let Some(writer) = self.machine.active_data_mut() {
            match tokio::time::timeout(JOURNAL_REQUEST_TIMEOUT, writer.flush_pending_items()).await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!("failed to flush pending journal items during shutdown: {err}");
                }
                Err(_) => {
                    warn!("timed out flushing pending journal items during shutdown");
                }
            }
            // Cleanup must not be gated by the write circuit breaker or a failed
            // flush. Use the writer's original client, regardless of the currently
            // mounted database, and await release before acknowledging shutdown.
            if let Err(error) = writer.release_lease().await {
                warn!(%error, "failed to release journal lease during shutdown");
                result = Err(IoError::other(error));
            }
        }
        assert!(
            self.machine.handle(JournalStorageEvent::Disable).is_ok(),
            "journal storage can always shut down"
        );
        result
    }
}

impl ActiveJournalWriter {
    fn defer_items(&mut self, items: &[RolloutItem]) {
        self.pending_items.extend(items.iter().cloned());
    }
    /// Atomically create the process row, acquire the writer lease, and append the first
    /// batch of items in one journald transaction. Used only for `JournalSinkMode::Create`
    /// — readers will never observe a process row that lacks transcript entries via this path.
    ///
    /// If the process row unexpectedly exists (concurrent writer race, leftover state from a
    /// pre-upgrade crash), this refuses rather than silently appending to it. Resumed
    /// sessions go through `attach_resumed`, not this function.
    async fn initialize(
        config: PendingJournalConfig,
        items: &[RolloutItem],
    ) -> Result<Self, String> {
        std::debug_assert_matches!(config.mode, JournalSinkMode::Create);
        let client = journal_client_for(&config.storage_home).await?;

        let create_input = JournalCreateProcessInput {
            process_id: config.process_id,
            parent: None,
            source: config.source.clone(),
            cwd: config.cwd.clone(),
            created_at: config.created_at,
            title: None,
            model_provider: Some(config.model_provider.clone()),
            cli_version: Some(config.cli_version.clone()),
        };

        let now = jiff::Timestamp::now();
        let journal_items = items
            .iter()
            .cloned()
            .enumerate()
            .map(|(offset, item)| JournalEntry {
                seq: offset as i64,
                recorded_at: now,
                item,
            })
            .collect();

        let init_input = JournalInitializeProcessInput {
            create: create_input,
            owner_id: config.owner_id.clone(),
            ttl_ms: JOURNAL_LEASE_TTL.as_millis() as u64,
            items: journal_items,
        };

        match client.initialize_process(init_input).await {
            Ok(result) => Ok(Self {
                client,
                process_id: config.process_id,
                owner_id: config.owner_id,
                lease: Lease::new(&result.lease.lease_token, Instant::now()).ok_or_else(|| {
                    format!(
                        "initialize_process returned a malformed lease token {:?}",
                        result.lease.lease_token
                    )
                })?,
                lease_token: result.lease.lease_token,
                next_seq: result.next_seq,
                pending_items: Vec::new(),
            }),
            Err(JournalClientError::Remote(payload))
                if payload.code == JournalErrorCode::AlreadyExists =>
            {
                Err(format!(
                    "initialize_process refused: process row for {} already exists \
                     under Create mode (concurrent writer or pre-upgrade leftover); \
                     refusing to silently append",
                    config.process_id
                ))
            }
            Err(err) => Err(format!("initialize_process failed: {err}")),
        }
    }

    /// Attach to an existing process row for `JournalSinkMode::Resume`. The row was
    /// created by a prior incarnation of this conversation; we tolerate redundant
    /// `create_process` (AlreadyExists is the common case), acquire a fresh lease,
    /// and append the current batch via the standard path.
    async fn attach_resumed(
        config: PendingJournalConfig,
        items: &[RolloutItem],
    ) -> anyhow::Result<Self> {
        std::debug_assert_matches!(config.mode, JournalSinkMode::Resume);
        let client = journal_client_for(&config.storage_home)
            .await
            .map_err(anyhow::Error::msg)?;
        let mut writer = Self::connect_existing(client, &config).await?;
        if let Err(error) = writer.append_items(items).await {
            if let Err(cleanup_error) = writer.release_lease().await {
                warn!(%cleanup_error, "failed to release partially attached journal writer");
            }
            return Err(anyhow::Error::msg(error));
        }
        Ok(writer)
    }

    /// Acquire a lease against an existing process row and load its `next_seq`.
    /// Tolerates the redundant `create_process` because journald is the source of
    /// truth for whether the row exists.
    async fn connect_existing(
        client: JournalClient,
        config: &PendingJournalConfig,
    ) -> anyhow::Result<Self> {
        let create_input = JournalCreateProcessInput {
            process_id: config.process_id,
            parent: None,
            source: config.source.clone(),
            cwd: config.cwd.clone(),
            created_at: config.created_at,
            title: None,
            model_provider: Some(config.model_provider.clone()),
            cli_version: Some(config.cli_version.clone()),
        };
        match client.create_process(create_input).await {
            Ok(_) => {}
            Err(JournalClientError::Remote(payload))
                if payload.code == JournalErrorCode::AlreadyExists => {}
            Err(err) => {
                return Err(anyhow::Error::new(err).context("create_process failed"));
            }
        }

        let lease = client
            .acquire_lease(
                config.process_id,
                config.owner_id.clone(),
                JOURNAL_LEASE_TTL.as_millis() as u64,
            )
            .await
            .map_err(|err| {
                let in_use = matches!(&err, JournalClientError::Remote(payload)
                    if payload.code == JournalErrorCode::LeaseConflict);
                let error = anyhow::Error::new(err);
                if in_use {
                    error.context(ChaosErr::SessionInUse(config.process_id))
                } else {
                    error.context("acquire_lease failed")
                }
            })?;
        let mut writer = Self {
            client,
            process_id: config.process_id,
            owner_id: config.owner_id.clone(),
            lease: Lease::new(&lease.lease_token, Instant::now()).ok_or_else(|| {
                anyhow::anyhow!(
                    "acquire_lease returned a malformed lease token {:?}",
                    lease.lease_token
                )
            })?,
            lease_token: lease.lease_token,
            next_seq: 0,
            pending_items: Vec::new(),
        };
        match writer.client.writer_window(config.process_id, 0, 0).await {
            Ok(loaded) => {
                writer.next_seq = loaded.next_seq;
                Ok(writer)
            }
            Err(error) => {
                if let Err(cleanup_error) = writer.release_lease().await {
                    warn!(%cleanup_error, "failed to release partially connected journal writer");
                }
                Err(anyhow::Error::new(error).context("load_journal failed"))
            }
        }
    }

    async fn append_items(&mut self, items: &[RolloutItem]) -> Result<(), String> {
        self.defer_items(items);
        if self.pending_items.is_empty() {
            return Ok(());
        }

        let mut retry = journal_append_retry();
        loop {
            self.ensure_lease().await?;

            let expected_next_seq = self.next_seq;
            let journal_items = self
                .pending_items
                .iter()
                .cloned()
                .enumerate()
                .map(|(offset, item)| JournalEntry {
                    seq: expected_next_seq + offset as i64,
                    recorded_at: Timestamp::now(),
                    item,
                })
                .collect();

            match tokio::time::timeout(
                JOURNAL_REQUEST_TIMEOUT,
                self.client.append_batch(JournalAppendBatchInput {
                    process_id: self.process_id,
                    owner_id: self.owner_id.clone(),
                    lease_token: self.lease_token.clone(),
                    expected_next_seq,
                    items: journal_items,
                }),
            )
            .await
            .unwrap_or_else(|_| {
                Err(JournalClientError::Transport(
                    "journal append timed out".into(),
                ))
            }) {
                Ok(result) => {
                    self.next_seq = result.next_seq;
                    self.pending_items.clear();
                    return Ok(());
                }
                Err(JournalClientError::Remote(payload))
                    if payload.code == JournalErrorCode::SequenceConflict =>
                {
                    // A lost append response may mean the batch committed.
                    // Reconcile the exact sequence range, never move the cursor
                    // forward and append the same history a second time.
                    let loaded = match tokio::time::timeout(
                        JOURNAL_REQUEST_TIMEOUT,
                        self.client.writer_window(
                            self.process_id,
                            self.next_seq,
                            self.pending_items.len(),
                        ),
                    )
                    .await
                    .map_err(|_| "journal reconciliation timed out".to_string())?
                    {
                        Ok(loaded) => loaded,
                        Err(error) => {
                            return Err(format!("journal reconciliation failed: {error}"));
                        }
                    };
                    if let Some(committed) = self.committed_pending_prefix(&loaded) {
                        self.next_seq = loaded.next_seq;
                        self.pending_items.drain(..committed);
                        if self.pending_items.is_empty() {
                            return Ok(());
                        }
                        continue;
                    }
                    self.lease.fence();
                    return Err(
                        "journal sequence conflict does not match the pending batch; writer fenced"
                            .into(),
                    );
                }
                Err(JournalClientError::Remote(payload))
                    if payload.code == JournalErrorCode::LeaseExpired =>
                {
                    self.lease
                        .expire()
                        .map_err(|refusal| format!("journal lease expiry refused: {refusal}"))?;
                    return Err("journal lease expired; retaining batch for recovery".into());
                }
                Err(JournalClientError::Remote(payload))
                    if payload.code == JournalErrorCode::InvalidLease =>
                {
                    self.lease.fence();
                    return Err("journal ownership lost during append; writer fenced".into());
                }
                Err(JournalClientError::Remote(payload)) if payload.retryable => {
                    let Ok(delay) = retry.failed(0) else {
                        health::set_persistence_health(PersistenceHealth::Failing);
                        warn!(
                            process_id = %self.process_id,
                            max_attempts = JOURNAL_APPEND_MAX_ATTEMPTS,
                            error = ?payload,
                            "journal append retry budget exhausted; retaining batch for next flush"
                        );
                        return Err("journal append retry budget exhausted".to_string());
                    };
                    health::set_persistence_health(PersistenceHealth::Degraded);
                    warn!(
                        process_id = %self.process_id,
                        attempt = retry.failures(),
                        max_attempts = JOURNAL_APPEND_MAX_ATTEMPTS,
                        error = ?payload,
                        "retrying journal append after retryable failure"
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(err) => {
                    return Err(format!("append_batch failed: {err}"));
                }
            }
        }
    }

    async fn flush_pending_items(&mut self) -> Result<(), String> {
        self.append_items(&[]).await
    }

    fn committed_pending_prefix(&self, loaded: &LoadedJournal) -> Option<usize> {
        let committed = usize::try_from(loaded.next_seq.checked_sub(self.next_seq)?).ok()?;
        let prefix = self.pending_items.get(..committed)?;
        batch_matches_journal(loaded, self.next_seq, prefix).then_some(committed)
    }

    async fn ensure_lease(&mut self) -> Result<(), String> {
        if self.lease.fenced() {
            return Err("journal writer is fenced".into());
        }
        if !self.lease.renewal_due(Instant::now()) {
            return Ok(());
        }

        self.lease
            .refresh(Instant::now())
            .map_err(|refusal| format!("journal lease refresh refused: {refusal}"))?;
        let result = tokio::time::timeout(JOURNAL_REQUEST_TIMEOUT, self.refresh_lease())
            .await
            .unwrap_or_else(|_| Err("journal lease refresh timed out; will retry".into()));
        if result.is_ok() && !self.lease.confirm(&self.lease_token, Instant::now()) {
            self.lease.fence();
            return Err("journal lease renewal returned a stale token; writer fenced".into());
        }
        result
    }

    async fn refresh_lease(&mut self) -> Result<(), String> {
        if self.lease.needs_reacquire() {
            return self.reacquire_lease().await;
        }
        match self
            .client
            .heartbeat_lease(
                self.process_id,
                self.owner_id.clone(),
                self.lease_token.clone(),
                JOURNAL_LEASE_TTL.as_millis() as u64,
            )
            .await
        {
            Ok(lease) => {
                self.lease_token = lease.lease_token;
                Ok(())
            }
            Err(JournalClientError::Remote(payload))
                if payload.code == JournalErrorCode::LeaseExpired =>
            {
                self.lease
                    .expire()
                    .map_err(|refusal| format!("journal lease expiry refused: {refusal}"))?;
                self.reacquire_lease().await
            }
            Err(err) => {
                if matches!(&err, JournalClientError::Remote(payload)
                if matches!(
                    payload.code,
                    JournalErrorCode::InvalidLease | JournalErrorCode::LeaseConflict
                )) {
                    self.lease.fence();
                }
                Err(format!("heartbeat_lease failed: {err}"))
            }
        }
    }

    async fn reacquire_lease(&mut self) -> Result<(), String> {
        let lease = match self
            .client
            .acquire_lease(
                self.process_id,
                self.owner_id.clone(),
                JOURNAL_LEASE_TTL.as_millis() as u64,
            )
            .await
        {
            Ok(lease) => lease,
            Err(error) => {
                if matches!(&error, JournalClientError::Remote(payload)
                if matches!(
                    payload.code,
                    JournalErrorCode::LeaseConflict | JournalErrorCode::InvalidLease
                )) {
                    self.lease.fence();
                }
                return Err(format!("journal lease recovery failed: {error}"));
            }
        };
        self.lease_token = lease.lease_token;
        let loaded = self
            .client
            .writer_window(self.process_id, self.next_seq, self.pending_items.len())
            .await
            .map_err(|error| format!("journal lease recovery reconciliation failed: {error}"))?;
        if self.committed_pending_prefix(&loaded).is_none() {
            self.lease.fence();
            return Err("journal changed during lease expiry; writer fenced".into());
        }
        if !self.lease.reacquire(&self.lease_token, Instant::now()) {
            self.lease.fence();
            return Err("journal lease recovery returned a stale token; writer fenced".into());
        }
        info!(process_id = %self.process_id, "journal writer lease recovered");
        Ok(())
    }

    async fn release_lease(&self) -> Result<(), String> {
        match tokio::time::timeout(
            JOURNAL_REQUEST_TIMEOUT,
            self.client.release_lease(
                self.process_id,
                self.owner_id.clone(),
                self.lease_token.clone(),
            ),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            // There is no longer a live lease owned by this token. In particular,
            // never clear another writer's lease after a takeover.
            Ok(Err(JournalClientError::Remote(payload)))
                if matches!(
                    payload.code,
                    JournalErrorCode::InvalidLease
                        | JournalErrorCode::LeaseExpired
                        | JournalErrorCode::NotFound
                ) =>
            {
                Ok(())
            }
            Ok(Err(error)) => Err(format!("release_lease failed: {error}")),
            Err(_) => Err("release_lease timed out".into()),
        }
    }
}

const JOURNAL_APPEND_RETRY: Exponential = match Exponential::new(
    JOURNAL_APPEND_RETRY_BASE_DELAY,
    2.0,
    JOURNAL_APPEND_RETRY_MAX_DELAY,
    0.0,
) {
    Some(shape) => shape,
    None => panic!("journal append backoff shape is invalid"),
};

fn journal_append_retry() -> Retry {
    Retry::new(
        JOURNAL_APPEND_RETRY.into(),
        NonZeroU8::new(JOURNAL_APPEND_MAX_ATTEMPTS),
    )
}

fn batch_matches_journal(loaded: &LoadedJournal, first_seq: i64, batch: &[RolloutItem]) -> bool {
    let mut persisted = loaded
        .items
        .iter()
        .filter(|entry| entry.seq >= first_seq && entry.seq < first_seq + batch.len() as i64);
    batch.iter().enumerate().all(|(offset, item)| {
        persisted.next().is_some_and(|entry| {
            entry.seq == first_seq + offset as i64 && rollout_items_match(&entry.item, item)
        })
    }) && persisted.next().is_none()
}

fn rollout_items_match(left: &RolloutItem, right: &RolloutItem) -> bool {
    match (left, right) {
        (RolloutItem::ResponseItem(left), RolloutItem::ResponseItem(right)) if left == right => {
            true
        }
        (RolloutItem::BackgroundTask(left), RolloutItem::BackgroundTask(right))
            if left == right =>
        {
            true
        }
        (RolloutItem::CompactionControl(left), RolloutItem::CompactionControl(right))
            if left == right =>
        {
            true
        }
        _ => serde_json::to_value(left).ok() == serde_json::to_value(right).ok(),
    }
}

/// Connect to the journal of the backend serving `storage_home`.
/// Consumers must not silently bootstrap SQLite when PostgreSQL was selected.
pub async fn journal_client_for(storage_home: &Path) -> Result<JournalClient, String> {
    let vfs = chaos_vfs::pool_for(storage_home).map_err(|err| {
        format!(
            "journal backend is unavailable because runtime storage was not mounted: {err}; \
             refusing to bootstrap SQLite without an explicit SQLite mount"
        )
    })?;
    let pool = match vfs {
        chaos_vfs::Vfs::Postgres(pool) => return Ok(JournalClient::postgres_pool(pool)),
        chaos_vfs::Vfs::Sqlite(pool) => pool,
    };

    if let Some(socket_path) = std::env::var_os(JOURNALD_SOCKET_ENV)
        && !socket_path.is_empty()
    {
        let client = JournalRpcClient::new(PathBuf::from(socket_path));
        let hello = client
            .hello("chaos-kern")
            .await
            .map_err(|err| format!("env-provided journald hello failed: {err}"))?;
        if !chaos_journald::hello_is_compatible(&hello) {
            return Err(format!(
                "env-provided journald at {} reports server {} version {} protocol {}; \
                 this client requires {} version {} protocol {}",
                client.socket_path().display(),
                hello.server_name,
                hello.server_version,
                hello.protocol_version,
                chaos_journald::JOURNAL_SERVER_NAME,
                chaos_journald::JOURNAL_SERVER_VERSION,
                chaos_journald::JOURNAL_PROTOCOL_VERSION,
            ));
        }
        return Ok(JournalClient::rpc(client));
    }

    if IN_PROCESS_SQLITE_JOURNAL.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(JournalClient::sqlite_pool(pool));
    }

    let binary_path = std::env::var_os(JOURNALD_BIN_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let sqlite_db_path = mounted_sqlite_db_path(&pool)?;
    let (client, _paths) =
        JournalRpcClient::bootstrap_for_sqlite_db(&sqlite_db_path, binary_path.as_deref())
            .await
            .map_err(|err| err.to_string())?;
    Ok(JournalClient::rpc(client))
}

/// journald must serve the database this process mounted, not the one
/// `CHAOS_HOME` would name.
fn mounted_sqlite_db_path(pool: &sqlx::SqlitePool) -> Result<PathBuf, String> {
    let options = pool.connect_options();
    let path = options.get_filename();
    let name = path.to_string_lossy();
    if name == ":memory:" || name.starts_with("file:") {
        return Err(format!(
            "journal backend needs an on-disk SQLite database; {name} is not one"
        ));
    }
    std::fs::canonicalize(path)
        .map_err(|err| format!("resolve SQLite database {}: {err}", path.display()))
}

fn journal_record_matches_filters(
    record: &JournalProcessRecord,
    allowed_sources: &[SessionSource],
) -> bool {
    if !allowed_sources.is_empty() && !allowed_sources.contains(&record.source) {
        return false;
    }
    true
}

fn sort_journal_records(records: &mut [JournalProcessRecord], sort_key: ProcessSortKey) {
    records.sort_by(|left, right| {
        journal_record_sort_timestamp(right, sort_key)
            .cmp(&journal_record_sort_timestamp(left, sort_key))
            .then_with(|| {
                process_uuid(&right.process_id)
                    .unwrap_or(Uuid::nil())
                    .cmp(&process_uuid(&left.process_id).unwrap_or(Uuid::nil()))
            })
    });
}

fn journal_record_sort_timestamp(
    record: &JournalProcessRecord,
    sort_key: ProcessSortKey,
) -> OffsetDateTime {
    let seconds = match sort_key {
        ProcessSortKey::CreatedAt => record.created_at.as_second(),
        ProcessSortKey::UpdatedAt => record.updated_at.as_second(),
    };
    OffsetDateTime::from_unix_timestamp(seconds).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn journal_record_is_before_cursor(
    record: &JournalProcessRecord,
    cursor: Option<&Cursor>,
    sort_key: ProcessSortKey,
) -> bool {
    let Some(cursor) = cursor else {
        return false;
    };
    let ts = journal_record_sort_timestamp(record, sort_key);
    let id = process_uuid(&record.process_id).unwrap_or(Uuid::nil());
    ts > cursor.ts() || (ts == cursor.ts() && id >= cursor.id())
}

fn process_uuid(process_id: &ProcessId) -> Option<Uuid> {
    Uuid::parse_str(&process_id.to_string()).ok()
}

fn processes_page_from_db(db_page: chaos_proc::ProcessesPage) -> ProcessesPage {
    let items = db_page
        .items
        .into_iter()
        .map(|item| {
            let first_user_message = item.first_user_message.or_else(|| {
                let title = item.title.trim();
                (!title.is_empty()).then(|| title.to_string())
            });
            ProcessItem {
                process_id: Some(item.id),
                first_user_message,
                cwd: Some(item.cwd),
                git_branch: item.git_branch,
                git_sha: item.git_sha,
                git_origin_url: item.git_origin_url,
                source: Some(
                    serde_json::from_value(serde_json::Value::String(item.source))
                        .unwrap_or(SessionSource::Unknown),
                ),
                agent_nickname: item.agent_nickname,
                agent_role: item.agent_role,
                model_provider: Some(item.model_provider),
                tokens_used: Some(item.tokens_used),
                cli_version: Some(item.cli_version),
                created_at: Some(item.created_at.to_string()),
                updated_at: Some(item.updated_at.to_string()),
            }
        })
        .collect();
    ProcessesPage {
        items,
        next_cursor: db_page.next_anchor.map(|anchor| {
            let ts = OffsetDateTime::from_unix_timestamp(anchor.ts.as_second())
                .unwrap_or(OffsetDateTime::UNIX_EPOCH);
            Cursor::new(ts, anchor.id)
        }),
        num_scanned_records: db_page.num_scanned_rows,
        reached_scan_limit: false,
    }
}

#[allow(clippy::too_many_arguments)]
async fn rollout_writer(
    mut persisted: bool,
    mut rx: mpsc::UnboundedReceiver<RolloutCmd>,
    mut meta: Option<SessionMeta>,
    cwd: std::path::PathBuf,
    runtime_db_ctx: Option<RuntimeDbHandle>,
    mut state_builder: Option<ProcessMetadataBuilder>,
    default_provider: String,
    generate_memories: bool,
    mut journal_sink: JournalSink,
    lease_deadline: watch::Sender<Option<Instant>>,
    status: watch::Sender<JournalWriterStatus>,
) -> std::io::Result<()> {
    let mut buffered_items = Vec::<RolloutItem>::new();
    let mut deferred_memory_mode: Option<&'static str> = None;

    enum RolloutWriterEvent {
        Command(Option<RolloutCmd>),
        RetryDeferred,
        Heartbeat,
    }

    let mut heartbeat = tokio::time::interval(JOURNAL_LEASE_REFRESH_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let warning_at = journal_sink
            .active()
            .and_then(|writer| writer.lease.warning_deadline());
        lease_deadline.send_if_modified(|current| {
            if *current == warning_at {
                return false;
            }
            *current = warning_at;
            true
        });
        if let Some(writer) = journal_sink.active() {
            let current = if writer.lease.fenced() {
                JournalWriterStatus::Fenced
            } else if writer.lease.at_risk(Instant::now()) {
                JournalWriterStatus::Recovering
            } else {
                JournalWriterStatus::Ready
            };
            status.send_if_modified(|status| {
                let changed = *status != current;
                *status = current;
                changed
            });
        }
        let event = if let Some(delay) = journal_sink.retry_after() {
            tokio::select! {
                cmd = rx.recv() => RolloutWriterEvent::Command(cmd),
                _ = tokio::time::sleep(delay) => RolloutWriterEvent::RetryDeferred,
                _ = heartbeat.tick() => RolloutWriterEvent::Heartbeat,
            }
        } else {
            tokio::select! {
                cmd = rx.recv() => RolloutWriterEvent::Command(cmd),
                _ = heartbeat.tick() => RolloutWriterEvent::Heartbeat,
            }
        };

        let cmd = match event {
            RolloutWriterEvent::Heartbeat => {
                if let Some(writer) = journal_sink.active_mut()
                    && !writer.lease.fenced()
                {
                    match writer.ensure_lease().await {
                        Ok(()) if !journal_sink.has_pending_items() => {
                            health::set_persistence_health(PersistenceHealth::Healthy);
                        }
                        Ok(()) => {}
                        Err(error) => {
                            warn!(%error, "journal lease unavailable; will retry");
                            journal_sink.last_error = Some(anyhow::Error::msg(error));
                            health::set_persistence_health(PersistenceHealth::Failed);
                        }
                    }
                }
                continue;
            }
            RolloutWriterEvent::RetryDeferred => {
                if let Some(items) = journal_sink.retry_pending().await {
                    info!(
                        deferred_items = items.len(),
                        "journal circuit probe succeeded; persisted deferred rollout items"
                    );
                    sync_process_state_after_write(
                        runtime_db_ctx.as_ref(),
                        state_builder.as_ref(),
                        items.as_slice(),
                        default_provider.as_str(),
                        deferred_memory_mode.take(),
                    )
                    .await;
                }
                continue;
            }
            RolloutWriterEvent::Command(Some(cmd)) => cmd,
            RolloutWriterEvent::Command(None) => break,
        };

        match cmd {
            RolloutCmd::AddItems(items) => {
                if items.is_empty() {
                    continue;
                }

                if !persisted {
                    buffered_items.extend(items);
                    continue;
                }

                write_and_reconcile_items(
                    items.as_slice(),
                    runtime_db_ctx.as_ref(),
                    state_builder.as_ref(),
                    default_provider.as_str(),
                    &mut journal_sink,
                    &mut deferred_memory_mode,
                )
                .await?;
            }
            RolloutCmd::Persist { ack } => {
                if !persisted {
                    // Build the opening batch as one contiguous write so the journal
                    // never shows a process row with only a header — either the
                    // SessionMeta plus all currently-buffered transcript lands
                    // together via the atomic initialize_process op, or nothing does.
                    let mut first_batch: Vec<RolloutItem> =
                        Vec::with_capacity(buffered_items.len() + 1);
                    let memory_mode: Option<&'static str> = if let Some(session_meta) = meta.take()
                    {
                        let session_meta_line = build_session_meta_line(
                            session_meta,
                            &cwd,
                            runtime_db_ctx.as_ref(),
                            &mut state_builder,
                        )
                        .await;
                        first_batch.push(RolloutItem::SessionMeta(session_meta_line));
                        (!generate_memories).then_some("disabled")
                    } else {
                        None
                    };
                    first_batch.append(&mut buffered_items);
                    if !first_batch.is_empty() {
                        let mut reconcile_items = journal_sink.pending_items_snapshot();
                        reconcile_items.extend(first_batch.iter().cloned());
                        match journal_sink.append_items(first_batch.as_slice()).await {
                            JournalAppendOutcome::Persisted => {
                                sync_process_state_after_write(
                                    runtime_db_ctx.as_ref(),
                                    state_builder.as_ref(),
                                    reconcile_items.as_slice(),
                                    default_provider.as_str(),
                                    memory_mode.or_else(|| deferred_memory_mode.take()),
                                )
                                .await;
                            }
                            JournalAppendOutcome::Deferred => {
                                if memory_mode.is_some() {
                                    deferred_memory_mode = memory_mode;
                                }
                            }
                        }
                    }
                    persisted = true;
                }
                let _ = ack.send(());
            }
            RolloutCmd::Flush { ack } => {
                let _ = ack.send(());
            }
            RolloutCmd::Confirm { ack } => {
                let result = match journal_sink.active_mut() {
                    Some(writer) => writer.ensure_lease().await.map_err(IoError::other),
                    _ => Err(journal_sink.failure("journal has no confirmed writer lease")),
                };
                let result = match result {
                    Ok(())
                        if journal_sink.append_items(&[]).await
                            == JournalAppendOutcome::Persisted =>
                    {
                        Ok(())
                    }
                    Ok(()) => {
                        Err(journal_sink.failure("journal commit deferred; state is not durable"))
                    }
                    Err(error) => Err(error),
                };
                let _ = ack.send(result);
            }
            RolloutCmd::Shutdown { ack } => {
                let result = journal_sink.shutdown().await;
                let _ = ack.send(result);
                return Ok(());
            }
        }
    }

    journal_sink.shutdown().await
}

/// Assemble the SessionMeta rollout line (with git enrichment) and seed the runtime-db
/// state builder. The caller is responsible for actually persisting the line via the
/// journal sink — splitting these halves lets the writer task bundle SessionMeta with
/// any buffered transcript items into a single atomic first batch.
async fn build_session_meta_line(
    session_meta: SessionMeta,
    cwd: &Path,
    runtime_db_ctx: Option<&RuntimeDbHandle>,
    state_builder: &mut Option<ProcessMetadataBuilder>,
) -> SessionMetaLine {
    let git_info = collect_git_info(cwd).await;
    let session_meta_line = SessionMetaLine {
        meta: session_meta,
        git: git_info,
    };
    if runtime_db_ctx.is_some() {
        *state_builder = metadata::builder_from_session_meta(&session_meta_line);
    }
    session_meta_line
}

async fn write_and_reconcile_items(
    items: &[RolloutItem],
    runtime_db_ctx: Option<&RuntimeDbHandle>,
    state_builder: Option<&ProcessMetadataBuilder>,
    default_provider: &str,
    journal_sink: &mut JournalSink,
    deferred_memory_mode: &mut Option<&'static str>,
) -> std::io::Result<()> {
    let mut reconcile_items = journal_sink.pending_items_snapshot();
    reconcile_items.extend(items.iter().cloned());
    if journal_sink.append_items(items).await == JournalAppendOutcome::Persisted {
        sync_process_state_after_write(
            runtime_db_ctx,
            state_builder,
            reconcile_items.as_slice(),
            default_provider,
            deferred_memory_mode.take(),
        )
        .await;
    }
    Ok(())
}

async fn sync_process_state_after_write(
    runtime_db_ctx: Option<&RuntimeDbHandle>,
    state_builder: Option<&ProcessMetadataBuilder>,
    items: &[RolloutItem],
    default_provider: &str,
    new_process_memory_mode: Option<&str>,
) {
    let updated_at = Timestamp::now();
    if new_process_memory_mode.is_some()
        || items
            .iter()
            .any(chaos_proc::rollout_item_affects_process_metadata)
    {
        runtime_db::apply_rollout_items(
            runtime_db_ctx,
            default_provider,
            state_builder,
            items,
            "rollout_writer",
            new_process_memory_mode,
            Some(updated_at),
        )
        .await;
        return;
    }

    let process_id = state_builder
        .map(|builder| builder.id)
        .or_else(|| metadata::builder_from_items(items).map(|builder| builder.id));
    match runtime_db::touch_process_updated_at(
        runtime_db_ctx,
        process_id,
        updated_at,
        "rollout_writer",
    )
    .await
    {
        runtime_db::TouchProcessResult::Updated | runtime_db::TouchProcessResult::Unavailable => {
            return;
        }
        runtime_db::TouchProcessResult::Missing => {}
    }
    runtime_db::apply_rollout_items(
        runtime_db_ctx,
        default_provider,
        state_builder,
        items,
        "rollout_writer",
        new_process_memory_mode,
        Some(updated_at),
    )
    .await;
}

fn cwd_matches(session_cwd: &Path, cwd: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (
        path_utils::normalize_for_path_comparison(session_cwd),
        path_utils::normalize_for_path_comparison(cwd),
    ) {
        return ca == cb;
    }
    session_cwd == cwd
}

#[cfg(test)]
mod lease_tests;

#[cfg(test)]
mod goal_tests;

#[cfg(test)]
mod tests;
