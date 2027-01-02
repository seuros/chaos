use chaos_ipc::ProcessId;
use serde_json::Value;

use super::PostgresJournalStore;
use super::codec::{process_row_to_record, serialize_source};
use super::transactions::insert_journal_entry;
use crate::error::JournalError;
use crate::lease_policy::signed;
use crate::model::{
    CreateProcessInput, InitializeProcessInput, InitializeProcessResult, ProcessRecord,
};
use crate::store::{ProcessInitialization, new_process_record, process_insert_error, source_label};

fn process_insert(
    record: &ProcessRecord,
    source_json: Value,
) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    let parent_process_id = record
        .parent
        .as_ref()
        .map(|parent| parent.parent_process_id.to_string());
    let fork_at_seq = record.parent.as_ref().map(|parent| parent.fork_at_seq);
    sqlx::query(
        "INSERT INTO processes (
            id,
            parent_process_id,
            fork_at_seq,
            source,
            source_json,
            cwd,
            created_at,
            updated_at,
            archived_at,
            title,
            model_provider,
            cli_version,
            agent_nickname,
            agent_role
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULL, $9, $10, $11, $12, $13)",
    )
    .bind(record.process_id.to_string())
    .bind(parent_process_id)
    .bind(fork_at_seq)
    .bind(source_label(&record.source))
    .bind(source_json)
    .bind(record.cwd.to_string_lossy().to_string())
    .bind(record.created_at.as_second())
    .bind(record.updated_at.as_second())
    .bind(&record.title)
    .bind(&record.model_provider)
    .bind(record.cli_version.as_deref().unwrap_or_default())
    .bind(&record.agent_nickname)
    .bind(&record.agent_role)
}

impl PostgresJournalStore {
    pub(super) async fn create_process_inner(
        &self,
        input: CreateProcessInput,
    ) -> Result<ProcessRecord, JournalError> {
        let created_at = input.created_at;
        let input = new_process_record(input, created_at);
        let source_json = serialize_source(&input.source)?;
        process_insert(&input, source_json)
            .execute(&self.pool)
            .await
            .map_err(|err| process_insert_error(input.process_id, err))?;
        Ok(input)
    }

    pub(super) async fn initialize_process_inner(
        &self,
        input: InitializeProcessInput,
    ) -> Result<InitializeProcessResult, JournalError> {
        ProcessInitialization::validate(&input)?;
        let source_json = serialize_source(&input.create.source)?;
        let init = ProcessInitialization::plan(input)?;
        let resource = init.process.process_id.to_string();

        let insert = process_insert(&init.process, source_json);

        let mut tx = self.pool.begin().await?;
        insert
            .execute(&mut *tx)
            .await
            .map_err(|err| process_insert_error(init.process.process_id, err))?;

        for entry in &init.items {
            insert_journal_entry(&mut tx, &init.process.process_id, entry).await?;
        }

        sqlx::query(
            "INSERT INTO process_leases
                 (process_id, owner_id, lease_token, last_issued, expires_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(init.process.process_id.to_string())
        .bind(&init.owner_id)
        .bind(signed(&resource, "lease_token", init.grant.token)?)
        .bind(signed(&resource, "last_issued", init.grant.last_issued)?)
        .bind(init.lease_expires_at)
        .bind(init.now.as_second())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        init.finish()
    }

    pub(super) async fn get_process_inner(
        &self,
        process_id: &ProcessId,
    ) -> Result<Option<ProcessRecord>, JournalError> {
        let row = sqlx::query(process_select_sql!("WHERE p.id = $1"))
            .bind(process_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(process_row_to_record).transpose()
    }

    pub(super) async fn list_processes_inner(
        &self,
        archived: Option<bool>,
    ) -> Result<Vec<ProcessRecord>, JournalError> {
        let rows = sqlx::query(process_select_sql!(
            "WHERE (
                $1::BOOLEAN IS NULL
                OR ($1 = TRUE AND p.archived_at IS NOT NULL)
                OR ($1 = FALSE AND p.archived_at IS NULL)
             )",
        ))
        .bind(archived)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(process_row_to_record).collect()
    }
}
