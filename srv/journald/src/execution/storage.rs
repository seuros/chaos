use std::time::Duration;

use chaos_ipc::execution::{
    SessionLifecycleEvent, SessionLifecycleState, TurnLifecycleEvent, TurnLifecycleState,
};
use lease_machines::Refusal;

use super::{
    ExecutionLease, ExecutionRequest, ExecutionResolutionRecord, ExecutionResponse,
    ExecutionSession, ExecutionTurn, MAX_EXECUTION_TURNS, conflict, decode, decode_session_state,
    decode_state, invalid, ledger_state, parse_uuid,
};
use crate::JournalError;
use crate::lease_policy::{LeaseRow, ResourceLease, column, epoch_millis, signed};

#[derive(sqlx::FromRow)]
pub(super) struct SessionRow {
    #[sqlx(flatten)]
    pub(super) data: SessionData,
    #[sqlx(flatten)]
    lease: StoredLease,
}

#[derive(sqlx::FromRow)]
pub(super) struct SessionData {
    session_id: String,
    scope: String,
    process_id: Option<String>,
    pub(super) state: String,
    active_turn_id: Option<String>,
    turn_count: i64,
    recovery_epoch: i64,
}

#[derive(sqlx::FromRow)]
struct StoredLease {
    owner_id: String,
    lease_token: Option<i64>,
    expires_at_ms: i64,
    last_issued: i64,
}
type TurnRow = (String, String, String, Option<String>);

macro_rules! session_select_sql {
    ($predicate:literal, $lock:literal) => {
        session_select_sql!($predicate, $lock, ", owner_id, lease_token, expires_at_ms, last_issued")
    };
    ($predicate:literal, $lock:literal, $extra:literal) => {
        concat!(
            "SELECT session_id, scope, process_id, state, active_turn_id,
             (SELECT COUNT(*) FROM execution_turns t
              WHERE t.session_id = execution_sessions.session_id) AS turn_count, recovery_epoch",
            $extra, " FROM execution_sessions ",
            $predicate,
            $lock
        )
    };
}
pub(super) use session_select_sql;

const SELECT_TURN: &str = "SELECT turn_id, fingerprint, state, outcome_json FROM execution_turns
     WHERE session_id = $1 AND turn_id = $2";
const SELECT_RESOLUTION: &str =
    "SELECT request_json, resolved_at_ms FROM execution_resolutions WHERE session_id = $1";

fn resolution(row: (String, i64)) -> Result<ExecutionResolutionRecord, JournalError> {
    Ok(ExecutionResolutionRecord {
        request: decode(&row.0)?,
        resolved_at_ms: row.1,
    })
}

pub(super) fn session(row: &SessionRow) -> Result<ExecutionSession, JournalError> {
    let row = &row.data;
    decode_session(row, row.scope.clone(), row.state.clone())
}

fn decode_session(
    row: &SessionData,
    scope: String,
    state: String,
) -> Result<ExecutionSession, JournalError> {
    Ok(ExecutionSession {
        session_id: parse_uuid(&row.session_id)?,
        scope,
        process_id: row
            .process_id
            .as_ref()
            .map(|id| {
                chaos_ipc::ProcessId::from_string(id).map_err(|source| {
                    JournalError::InvalidProcessId {
                        value: id.clone(),
                        source,
                    }
                })
            })
            .transpose()?,
        state: decode_session_state(state)?,
        active_turn_id: row.active_turn_id.as_deref().map(parse_uuid).transpose()?,
        turn_count: u64::try_from(row.turn_count)
            .map_err(|_| invalid("negative execution turn count"))?,
        recovery_epoch: u64::try_from(row.recovery_epoch)
            .map_err(|_| invalid("negative execution recovery epoch"))?,
    })
}

fn next_epoch(row: &SessionRow) -> Result<i64, JournalError> {
    row.data
        .recovery_epoch
        .checked_add(1)
        .ok_or_else(|| invalid("execution recovery epoch exhausted"))
}

fn lease(row: &SessionRow) -> Result<ExecutionLease, JournalError> {
    let token = row
        .lease
        .lease_token
        .ok_or_else(|| JournalError::LeaseHistory {
            resource: row.data.session_id.clone(),
            message: "no lease is held".to_owned(),
        })?;
    Ok(ExecutionLease {
        session_id: parse_uuid(&row.data.session_id)?,
        owner_id: row.lease.owner_id.clone(),
        token: token.to_string(),
        expires_at_ms: row.lease.expires_at_ms,
    })
}

fn lease_row(id: &str, row: &StoredLease) -> Result<LeaseRow, JournalError> {
    Ok(LeaseRow {
        owner_id: row.owner_id.clone(),
        token: row
            .lease_token
            .map(|token| column(id, "lease_token", token))
            .transpose()?,
        last_issued: column(id, "last_issued", row.last_issued)?,
        expires_at: Duration::from_millis(column(id, "expires_at_ms", row.expires_at_ms)?),
    })
}

pub(crate) fn clock(now: i64) -> Result<Duration, JournalError> {
    u64::try_from(now)
        .map(Duration::from_millis)
        .map_err(|_| JournalError::InvalidTimestamp {
            value: now.to_string(),
            message: "storage clock precedes the Unix epoch".to_owned(),
        })
}

fn fenced() -> JournalError {
    conflict("execution lease expired or writer was fenced")
}

fn turn(row: TurnRow) -> Result<ExecutionTurn, JournalError> {
    Ok(ExecutionTurn {
        turn_id: parse_uuid(&row.0)?,
        fingerprint: row.1,
        state: decode_state(row.2)?,
        outcome: row.3.as_deref().map(decode).transpose()?,
    })
}

pub(super) fn check_lease(
    row: &SessionRow,
    expected: &ExecutionLease,
    now: i64,
) -> Result<(), JournalError> {
    // Caller-provided expires_at_ms is informational, never an authority.
    let id = &row.data.session_id;
    let authority = ResourceLease::restore(id, Some(&lease_row(id, &row.lease)?))?;
    authority
        .verify(&expected.owner_id, &expected.token, clock(now)?)
        .map_err(|_| fenced())
}

fn not_found() -> JournalError {
    JournalError::ExecutionNotFound
}

macro_rules! guarded {
    ($query:expr, $tx:expr) => {
        if $query.execute(&mut *$tx).await?.rows_affected() != 1 {
            return Err(conflict("execution state changed concurrently"));
        }
    };
}

macro_rules! lose_active_turn {
    ($tx:expr, $id:expr, $turn_id:expr) => {{
        let mut active = turn(
            sqlx::query_as::<_, TurnRow>(SELECT_TURN)
                .bind($id)
                .bind($turn_id.to_string())
                .fetch_one(&mut *$tx)
                .await?,
        )?;
        let from = active.state;
        active
            .state
            .fire(TurnLifecycleEvent::Lose)
            .map_err(|_| conflict("execution turn is not active"))?;
        guarded!(
            sqlx::query(
                "UPDATE execution_turns SET state = $1
                 WHERE session_id = $2 AND turn_id = $3 AND state = $4",
            )
            .bind(active.state.as_str())
            .bind($id)
            .bind($turn_id.to_string())
            .bind(from.as_str()),
            $tx
        );
    }};
}

fn unique_error(error: sqlx::Error, message: &str) -> JournalError {
    if let sqlx::Error::Database(db) = &error
        && db.is_unique_violation()
    {
        return conflict(message);
    }
    error.into()
}

macro_rules! impl_storage {
    ($store:ty, $begin:expr, $lock:literal, $clock:literal, $replay:ident, $retention:ident) => {
        impl $store {
            pub(crate) async fn execute_ledger(
                &self,
                request: ExecutionRequest,
            ) -> Result<ExecutionResponse, JournalError> {
                request.validate()?;
                let mut claim_policy = None;
                let mut new_process = false;
                let mut metered = false;
                let request = match request {
                    ExecutionRequest::Replay { request } => return super::replay::$replay(self.pool(), request).await.map(ExecutionResponse::Replay),
                    ExecutionRequest::Retention { request } => return super::retention::$retention(self.pool(), &request).await.map(ExecutionResponse::Retention),
                    // PostgreSQL dispatches its optional financial subsystem
                    // before entering the portable execution ledger.
                    ExecutionRequest::Billing { .. } => return Err(not_found()),
                    ExecutionRequest::Invocation { request } => return self.execute_invocation(request).await,
                    ExecutionRequest::AcceptMetered { lease, turn_id, fingerprint } => {
                        metered = true;
                        ExecutionRequest::Accept { lease, turn_id, fingerprint }
                    }
                    ExecutionRequest::Delivery { request } => return self.execute_delivery(request).await,
                    ExecutionRequest::GetScope { scope } => {
                        let digest = sqlx::query_scalar::<_, Option<String>>(
                            "SELECT policy_digest FROM execution_scopes WHERE scope = $1",
                        ).bind(scope).fetch_optional(self.pool()).await?.flatten();
                        return Ok(ExecutionResponse::Scope(digest));
                    }
                    ExecutionRequest::BindScope { scope, policy_digest } => {
                        let mut tx = self.pool().begin_with($begin).await?;
                        sqlx::query(
                            "INSERT INTO execution_scopes (scope, policy_digest) VALUES ($1, NULL)
                             ON CONFLICT(scope) DO NOTHING",
                        ).bind(&scope).execute(&mut *tx).await?;
                        let existing = sqlx::query_scalar::<_, Option<String>>(concat!(
                            "SELECT policy_digest FROM execution_scopes WHERE scope = $1", $lock
                        )).bind(&scope).fetch_one(&mut *tx).await?;
                        if let Some(existing) = existing {
                            if existing != policy_digest {
                                return Err(conflict("execution scope policy is immutable"));
                            }
                        } else {
                            let count: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM execution_sessions WHERE scope = $1",
                            ).bind(&scope).fetch_one(&mut *tx).await?;
                            if count != 0 {
                                return Err(conflict("legacy scope cannot adopt an unverified policy"));
                            }
                            sqlx::query("UPDATE execution_scopes SET policy_digest = $1 WHERE scope = $2")
                                .bind(&policy_digest).bind(&scope).execute(&mut *tx).await?;
                        }
                        tx.commit().await?;
                        return Ok(ExecutionResponse::Scope(Some(policy_digest)));
                    }
                    ExecutionRequest::ClaimBound { session_id, scope, policy_digest, owner_id, ttl_ms } => {
                        claim_policy = Some(policy_digest);
                        ExecutionRequest::Claim { session_id, scope, owner_id, ttl_ms }
                    }
                    ExecutionRequest::BindNewProcess { lease, process_id } => {
                        new_process = true;
                        ExecutionRequest::BindProcess { lease, process_id }
                    }
                    request => request,
                };
                match &request {
                    ExecutionRequest::GetResolution { session_id } => {
                        let record = sqlx::query_as::<_, (String, i64)>(SELECT_RESOLUTION)
                            .bind(session_id.to_string())
                            .fetch_optional(self.pool())
                            .await?
                            .map(resolution)
                            .transpose()?;
                        return Ok(ExecutionResponse::Resolution(record));
                    }
                    ExecutionRequest::GetSession { session_id } => {
                        let row = sqlx::query_as::<_, SessionRow>(session_select_sql!(
                            "WHERE session_id = $1", ""
                        ))
                            .bind(session_id.to_string())
                            .fetch_optional(self.pool())
                            .await?
                            .ok_or_else(not_found)?;
                        return Ok(ExecutionResponse::Session(session(&row)?));
                    }
                    ExecutionRequest::GetTurn { session_id, turn_id } => {
                        let row = sqlx::query_as::<_, TurnRow>(SELECT_TURN)
                            .bind(session_id.to_string())
                            .bind(turn_id.to_string())
                            .fetch_optional(self.pool())
                            .await?
                            .ok_or_else(not_found)?;
                        return Ok(ExecutionResponse::Turn(turn(row)?));
                    }
                    ExecutionRequest::ListSessions { scope, after, limit } => {
                        use rama::futures::StreamExt;
                        let mut rows = sqlx::query_as::<_, SessionData>(session_select_sql!(
                            "WHERE scope = $1 AND session_id > $2 ORDER BY session_id LIMIT $3", "", ""
                        ))
                        .bind(scope)
                        .bind(after.map(|id| id.to_string()).unwrap_or_default())
                        .bind(i64::from(*limit))
                        .fetch(self.pool());
                        let mut sessions = Vec::new();
                        while let Some(row) = rows.next().await {
                            let mut row = row?;
                            let scope = std::mem::take(&mut row.scope);
                            let state = std::mem::take(&mut row.state);
                            sessions.push(decode_session(&row, scope, state)?);
                        }
                        return Ok(ExecutionResponse::Sessions(sessions));
                    }
                    _ => {}
                }

                let id = request.session_id()
                    .ok_or_else(|| invalid("execution mutation requires a session id"))?
                    .to_string();
                let mut tx = self.pool().begin_with($begin).await?;
                if let ExecutionRequest::Heartbeat { lease: expected, ttl_ms } = request {
                    let row = sqlx::query_as::<_, StoredLease>(concat!(
                        "SELECT owner_id, lease_token, expires_at_ms, last_issued
                         FROM execution_sessions WHERE session_id = $1", $lock
                    )).bind(&id).fetch_optional(&mut *tx).await?.ok_or_else(not_found)?;
                    // Sample the storage clock only after locking the lease.
                    let now: i64 = sqlx::query_scalar($clock).fetch_one(&mut *tx).await?;
                    let mut authority = ResourceLease::restore(&id, Some(&lease_row(&id, &row)?))?;
                    let renewed = authority.renew(
                        &expected.owner_id, &expected.token, clock(now)?, Duration::from_millis(ttl_ms),
                    ).map_err(|_| fenced())?;
                    let expires_at_ms = epoch_millis(renewed.expires_at())?;
                    sqlx::query("UPDATE execution_sessions SET expires_at_ms = $1 WHERE session_id = $2")
                        .bind(expires_at_ms).bind(&id).execute(&mut *tx).await?;
                    tx.commit().await?;
                    return Ok(ExecutionResponse::Lease(ExecutionLease { expires_at_ms, ..expected }));
                }
                if let ExecutionRequest::Claim { scope, .. } = &request {
                    // Serialize policy bootstrap with ALL claims, including
                    // legacy clients. No claim can bypass a bound namespace.
                    sqlx::query(
                        "INSERT INTO execution_scopes (scope, policy_digest) VALUES ($1, NULL)
                         ON CONFLICT(scope) DO NOTHING",
                    ).bind(scope).execute(&mut *tx).await?;
                    let binding = sqlx::query_scalar::<_, Option<String>>(concat!(
                        "SELECT policy_digest FROM execution_scopes WHERE scope = $1", $lock
                    )).bind(scope).fetch_one(&mut *tx).await?;
                    if binding != claim_policy {
                        return Err(conflict("execution scope policy does not match"));
                    }
                    let mut born = SessionLifecycleState::default();
                    born.fire(SessionLifecycleEvent::Ready)
                        .map_err(|_| invalid("a new execution session cannot become idle"))?;
                    // ON CONFLICT waits for a competing creator on PostgreSQL.
                    // Lease acquisition still happens only under the row lock.
                    sqlx::query(
                        "INSERT INTO execution_sessions
                         (session_id, scope, state, owner_id, expires_at_ms)
                         VALUES ($1, $2, $3, '', 0)
                         ON CONFLICT(session_id) DO NOTHING",
                    )
                    .bind(&id)
                    .bind(scope)
                    .bind(ledger_state(born)?)
                    .execute(&mut *tx)
                    .await?;
                }
                let mut row = sqlx::query_as::<_, SessionRow>(session_select_sql!(
                    "WHERE session_id = $1", $lock
                ))
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(not_found)?;
                // Read the storage clock AFTER acquiring the write lock.
                let now: i64 = sqlx::query_scalar($clock).fetch_one(&mut *tx).await?;
                let current = session(&row)?;

                let response = match request {
                    ExecutionRequest::Claim { scope, owner_id, ttl_ms, .. } => {
                        if current.scope != scope {
                            return Err(conflict("execution session belongs to another scope"));
                        }
                        let mut authority = ResourceLease::restore(&id, Some(&lease_row(&id, &row.lease)?))?;
                        let ttl = Duration::from_millis(ttl_ms);
                        match authority.acquire(&owner_id, clock(now)?, ttl) {
                            Err(Refusal::Held) => {
                                ExecutionResponse::Claimed { session: current, lease: lease(&row)? }
                            }
                            Err(Refusal::Occupied) => {
                                return Err(conflict("execution session already has a live owner"));
                            }
                            Ok(granted) => {
                                let expires = epoch_millis(granted.expires_at())?;
                                let mut state = current.state;
                                if let Some(turn_id) = current.active_turn_id {
                                    super::invocations::fence_invocations!(tx, &id, turn_id.to_string(), now);
                                    lose_active_turn!(tx, &id, turn_id);
                                    state.fire(SessionLifecycleEvent::Lose)
                                        .map_err(|_| conflict("execution turn is not active"))?;
                                }
                                // An expired owner may have launched autonomous
                                // work even without an HTTP turn. Only an orderly
                                // release (deadline 0), or no bound process, makes
                                // idle handoff safe without explicit containment.
                                if row.lease.expires_at_ms != 0
                                    && current.process_id.is_some()
                                    && state == SessionLifecycleState::Idle
                                {
                                    state.fire(SessionLifecycleEvent::Lose)
                                        .map_err(|_| {
                                            conflict("idle execution cannot be quarantined")
                                        })?;
                                }
                                if state == SessionLifecycleState::Unknown {
                                    row.data.recovery_epoch = next_epoch(&row)?;
                                }
                                let token = signed(&id, "lease_token", granted.token().raw())?;
                                guarded!(sqlx::query(
                                    "UPDATE execution_sessions SET owner_id = $1, lease_token = $2,
                                     last_issued = $2, expires_at_ms = $3, state = $4,
                                     recovery_epoch = $5
                                     WHERE session_id = $6 AND state = $7",
                                )
                                .bind(&owner_id)
                                .bind(token)
                                .bind(expires)
                                .bind(ledger_state(state)?)
                                .bind(row.data.recovery_epoch)
                                .bind(&id)
                                .bind(ledger_state(current.state)?), tx);
                                row.data.state = ledger_state(state)?.into();
                                row.lease.owner_id = owner_id;
                                row.lease.lease_token = Some(token);
                                row.lease.expires_at_ms = expires;
                                row.lease.last_issued = token;
                                ExecutionResponse::Claimed { session: session(&row)?, lease: lease(&row)? }
                            }
                            Err(other) => {
                                return Err(conflict(&format!("execution claim produced no grant: {other:?}")));
                            }
                        }
                    }
                    ExecutionRequest::BindProcess { lease: expected, process_id } => {
                        check_lease(&row, &expected, now)?;
                        let policy = sqlx::query_scalar::<_, Option<String>>(
                            "SELECT policy_digest FROM execution_scopes WHERE scope = $1",
                        ).bind(&current.scope).fetch_one(&mut *tx).await?;
                        // A process's tenant/policy ownership survives closure.
                        // Caller-supplied or legacy history cannot manufacture it.
                        if new_process || policy.is_none() {
                            sqlx::query(
                                "INSERT INTO execution_process_bindings (process_id, scope, policy_digest)
                                 VALUES ($1, $2, $3) ON CONFLICT(process_id) DO NOTHING",
                            ).bind(process_id.to_string()).bind(&current.scope).bind(&policy)
                                .execute(&mut *tx).await?;
                        }
                        let binding = sqlx::query_as::<_, (Option<String>, Option<String>)>(concat!(
                            "SELECT scope, policy_digest FROM execution_process_bindings WHERE process_id = $1", $lock
                        )).bind(process_id.to_string()).fetch_optional(&mut *tx).await?
                            .ok_or_else(|| conflict("unverified process history cannot be resumed"))?;
                        let descendant: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM execution_descendants WHERE process_id = $1")
                            .bind(process_id.to_string()).fetch_one(&mut *tx).await?;
                        if descendant != 0 {
                            return Err(conflict("descendant histories cannot be resumed as standalone sessions"));
                        }
                        if binding.0.as_deref() != Some(current.scope.as_str()) || binding.1 != policy {
                            return Err(conflict("process history belongs to a different tenant or policy"));
                        }
                        if let Some(previous) = current.process_id {
                            if previous != process_id {
                                return Err(conflict("execution process mapping is immutable"));
                            }
                        } else {
                            if current.state != SessionLifecycleState::Idle
                                && !(current.state == SessionLifecycleState::Unknown
                                    && current.active_turn_id.is_none())
                            {
                                return Err(conflict("only an idle or quarantined startup can bind a process"));
                            }
                            row.data.process_id = Some(process_id.to_string());
                            sqlx::query("UPDATE execution_sessions SET process_id = $1 WHERE session_id = $2")
                                .bind(&row.data.process_id)
                                .bind(&id)
                                .execute(&mut *tx)
                                .await
                                .map_err(|error| unique_error(error,
                                    "process already belongs to a live or unknown execution session"))?;
                        }
                        ExecutionResponse::Session(session(&row)?)
                    }
                    ExecutionRequest::Accept { lease: expected, turn_id, fingerprint } => {
                        check_lease(&row, &expected, now)?;
                        let previous = sqlx::query_as::<_, TurnRow>(SELECT_TURN)
                            .bind(&id)
                            .bind(turn_id.to_string())
                            .fetch_optional(&mut *tx)
                            .await?;
                        if let Some(previous) = previous {
                            let previous = turn(previous)?;
                            if previous.fingerprint != fingerprint {
                                return Err(conflict("execution turn id reused with different payload"));
                            }
                            ExecutionResponse::Accepted { turn: previous, newly_accepted: false }
                        } else {
                            let mut state = current.state;
                            if current.process_id.is_none() {
                                return Err(conflict("execution session is not idle with a bound process"));
                            }
                            state.fire(SessionLifecycleEvent::Busy)
                                .map_err(|_| {
                                    conflict("execution session is not idle with a bound process")
                                })?;
                            let mut accepted = TurnLifecycleState::default();
                            accepted.fire(TurnLifecycleEvent::Accept)
                                .map_err(|_| invalid("a new execution turn cannot be accepted"))?;
                            let count: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM execution_turns WHERE session_id = $1",
                            )
                            .bind(&id)
                            .fetch_one(&mut *tx)
                            .await?;
                            if count >= MAX_EXECUTION_TURNS {
                                return Err(conflict("execution session turn limit reached"));
                            }
                            sqlx::query(
                                "INSERT INTO execution_turns (session_id, turn_id, fingerprint, state, accounting_enabled, accounting_coverage)
                                 VALUES ($1, $2, $3, $4, $5, $6)",
                            )
                            .bind(&id)
                            .bind(turn_id.to_string())
                            .bind(&fingerprint)
                            .bind(accepted.as_str())
                            .bind(i32::from(metered))
                            .bind(if metered { "root_and_descendant_logical_sampling_and_compaction" } else { "unmetered" })
                            .execute(&mut *tx)
                            .await?;
                            guarded!(sqlx::query(
                                "UPDATE execution_sessions SET state = $1, active_turn_id = $2
                                 WHERE session_id = $3 AND state = $4",
                            )
                            .bind(ledger_state(state)?)
                            .bind(turn_id.to_string())
                            .bind(&id)
                            .bind(ledger_state(current.state)?), tx);
                            ExecutionResponse::Accepted {
                                turn: ExecutionTurn {
                                    turn_id,
                                    fingerprint,
                                    state: accepted,
                                    outcome: None,
                                },
                                newly_accepted: true,
                            }
                        }
                    }
                    ExecutionRequest::Dispatch { lease: expected, turn_id } => {
                        check_lease(&row, &expected, now)?;
                        if current.state != SessionLifecycleState::Running
                            || current.active_turn_id != Some(turn_id)
                        {
                            return Err(conflict("execution turn is not active"));
                        }
                        let previous = sqlx::query_as::<_, TurnRow>(SELECT_TURN)
                            .bind(&id)
                            .bind(turn_id.to_string())
                            .fetch_one(&mut *tx)
                            .await?;
                        let mut previous = turn(previous)?;
                        let newly_dispatched = previous.state != TurnLifecycleState::Running;
                        if newly_dispatched {
                            let from = previous.state;
                            previous.state.fire(TurnLifecycleEvent::Start)
                                .map_err(|_| conflict("execution turn cannot be dispatched"))?;
                            guarded!(sqlx::query(
                                "UPDATE execution_turns SET state = $1
                                 WHERE session_id = $2 AND turn_id = $3 AND state = $4",
                            )
                            .bind(previous.state.as_str())
                            .bind(&id)
                            .bind(turn_id.to_string())
                            .bind(from.as_str()), tx);
                        }
                        ExecutionResponse::Dispatched { turn: previous, newly_dispatched }
                    }
                    ExecutionRequest::Finish { lease: expected, turn_id, state, outcome } => {
                        check_lease(&row, &expected, now)?;
                        let previous = sqlx::query_as::<_, TurnRow>(SELECT_TURN)
                            .bind(&id)
                            .bind(turn_id.to_string())
                            .fetch_optional(&mut *tx)
                            .await?
                            .ok_or_else(not_found)?;
                        let mut previous = turn(previous)?;
                        if previous.state.is_final() {
                            if previous.state != state || previous.outcome != outcome {
                                return Err(conflict("execution terminal outcome is immutable"));
                            }
                        } else {
                            if current.active_turn_id != Some(turn_id) {
                                return Err(conflict("execution turn is not active"));
                            }
                            let from = previous.state;
                            previous.state.conclude(state)
                                .map_err(|_| conflict("undispatched execution cannot complete"))?;
                            let mut session_state = current.state;
                            session_state.fire(if !state.is_final() {
                                SessionLifecycleEvent::Lose
                            } else if session_state == SessionLifecycleState::Unknown {
                                SessionLifecycleEvent::Reconcile
                            } else {
                                SessionLifecycleEvent::Settle
                            }).map_err(|_| conflict("execution turn is not active"))?;
                            let outcome_json = outcome.as_ref().map(serde_json::to_string).transpose()
                                .map_err(|source| JournalError::Serialize { field: "execution outcome", source })?;
                            guarded!(sqlx::query(
                                "UPDATE execution_turns SET state = $1, outcome_json = $2
                                 WHERE session_id = $3 AND turn_id = $4 AND state = $5",
                            )
                            .bind(previous.state.as_str())
                            .bind(outcome_json)
                            .bind(&id)
                            .bind(turn_id.to_string())
                            .bind(from.as_str()), tx);
                            guarded!(sqlx::query(
                                "UPDATE execution_sessions SET state = $1, active_turn_id = $2,
                                 recovery_epoch = $3 WHERE session_id = $4 AND state = $5",
                            )
                            .bind(ledger_state(session_state)?)
                            .bind(if state.is_final() { None } else { Some(turn_id.to_string()) })
                            .bind(if state == TurnLifecycleState::Unknown {
                                next_epoch(&row)?
                            } else {
                                row.data.recovery_epoch
                            })
                            .bind(&id)
                            .bind(ledger_state(current.state)?), tx);
                            previous.outcome = outcome;
                            super::invocations::fence_invocations!(tx, &id, turn_id.to_string(), now);
                            if state.is_final() {
                                super::outbox::enqueue!(tx, &current, Some(previous.clone()), None, now);
                            }
                        }
                        ExecutionResponse::Turn(previous)
                    }
                    ExecutionRequest::Quarantine { lease: expected } => {
                        check_lease(&row, &expected, now)?;
                        let mut state = current.state;
                        state.fire(SessionLifecycleEvent::Lose)
                            .map_err(|_| conflict("closed execution cannot be quarantined"))?;
                        if let Some(turn_id) = current.active_turn_id {
                            super::invocations::fence_invocations!(tx, &id, turn_id.to_string(), now);
                            lose_active_turn!(tx, &id, turn_id);
                        }
                        row.data.recovery_epoch = next_epoch(&row)?;
                        guarded!(sqlx::query(
                            "UPDATE execution_sessions SET state = $1, recovery_epoch = $2
                             WHERE session_id = $3 AND state = $4",
                        )
                        .bind(ledger_state(state)?)
                        .bind(row.data.recovery_epoch)
                        .bind(&id)
                        .bind(ledger_state(current.state)?), tx);
                        row.data.state = ledger_state(state)?.into();
                        ExecutionResponse::Session(session(&row)?)
                    }
                    ExecutionRequest::ReconcileIdle { lease: expected } => {
                        check_lease(&row, &expected, now)?;
                        let refused = || {
                            conflict(
                                "only an unknown session without an active turn can reconcile idle",
                            )
                        };
                        if current.active_turn_id.is_some() {
                            return Err(refused());
                        }
                        let mut state = current.state;
                        state.fire(SessionLifecycleEvent::Reconcile).map_err(|_| refused())?;
                        guarded!(sqlx::query(
                            "UPDATE execution_sessions SET state = $1
                             WHERE session_id = $2 AND state = $3",
                        )
                        .bind(ledger_state(state)?)
                        .bind(&id)
                        .bind(ledger_state(current.state)?), tx);
                        row.data.state = ledger_state(state)?.into();
                        ExecutionResponse::Session(session(&row)?)
                    }
                    ExecutionRequest::Close { lease: expected } => {
                        check_lease(&row, &expected, now)?;
                        if current.active_turn_id.is_some() {
                            return Err(conflict("unfinished execution cannot be closed"));
                        }
                        if !current.state.is_final() {
                            let mut state = current.state;
                            state.fire(SessionLifecycleEvent::Shut)
                                .map_err(|_| conflict("unfinished execution cannot be closed"))?;
                            guarded!(sqlx::query(
                                "UPDATE execution_sessions SET state = $1
                                 WHERE session_id = $2 AND state = $3",
                            )
                            .bind(ledger_state(state)?)
                            .bind(&id)
                            .bind(ledger_state(current.state)?), tx);
                            row.data.state = ledger_state(state)?.into();
                        }
                        ExecutionResponse::Session(session(&row)?)
                    }
                    ExecutionRequest::Release { lease: expected } => {
                        let mut authority = ResourceLease::restore(&id, Some(&lease_row(&id, &row.lease)?))?;
                        let released =
                            authority.release(&expected.owner_id, &expected.token, clock(now)?);
                        if released.is_err() {
                            return Err(fenced());
                        }
                        if current.active_turn_id.is_some()
                            || current.state == SessionLifecycleState::Unknown
                        {
                            return Err(conflict("unfinished execution cannot release ownership"));
                        }
                        sqlx::query("UPDATE execution_sessions SET expires_at_ms = 0, lease_token = NULL WHERE session_id = $1")
                            .bind(&id)
                            .execute(&mut *tx)
                            .await?;
                        ExecutionResponse::Released
                    }
                    ExecutionRequest::Resolve { lease: expected, resolution: requested } => {
                        let previous = sqlx::query_as::<_, (String, i64)>(SELECT_RESOLUTION)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await?;
                        if let Some(previous) = previous {
                            let previous = resolution(previous)?;
                            if previous.request != requested {
                                return Err(conflict("execution resolution is immutable"));
                            }
                            // No writes: a lost acknowledgement can reconcile
                            // even though resolution atomically released the lease.
                            ExecutionResponse::Resolved(previous)
                        } else {
                            check_lease(&row, &expected, now)?;
                            let retargeted =
                                || conflict("resolution target changed or is not quarantined");
                            if current.process_id != requested.expected_process_id
                                || current.active_turn_id != requested.expected_turn_id
                                || current.recovery_epoch != requested.expected_recovery_epoch
                            {
                                return Err(retargeted());
                            }
                            let mut state = current.state;
                            state.fire(SessionLifecycleEvent::Resolve).map_err(|_| retargeted())?;
                            if let Some(turn_id) = current.active_turn_id {
                                super::invocations::fence_invocations!(tx, &id, turn_id.to_string(), now);
                                let quarantined = || conflict("resolution turn is not quarantined");
                                let mut resolved = turn(sqlx::query_as::<_, TurnRow>(SELECT_TURN)
                                    .bind(&id)
                                    .bind(turn_id.to_string())
                                    .fetch_one(&mut *tx)
                                    .await?)?;
                                if resolved.state != TurnLifecycleState::Unknown {
                                    return Err(quarantined());
                                }
                                resolved.state.conclude(TurnLifecycleState::Interrupted)
                                    .map_err(|_| quarantined())?;
                                let outcome = requested.outcome.as_ref()
                                    .map(serde_json::to_string).transpose()
                                    .map_err(|source| JournalError::Serialize {
                                        field: "execution resolution outcome", source
                                    })?;
                                let changed = sqlx::query(
                                    "UPDATE execution_turns SET state = $1, outcome_json = $2
                                     WHERE session_id = $3 AND turn_id = $4 AND state = $5",
                                )
                                .bind(resolved.state.as_str())
                                .bind(outcome)
                                .bind(&id)
                                .bind(turn_id.to_string())
                                .bind(TurnLifecycleState::Unknown.as_str())
                                .execute(&mut *tx)
                                .await?;
                                if changed.rows_affected() != 1 {
                                    return Err(quarantined());
                                }
                            }
                            let resolved_turn = if let Some(turn_id) = current.active_turn_id {
                                Some(turn(sqlx::query_as::<_, TurnRow>(SELECT_TURN)
                                    .bind(&id).bind(turn_id.to_string()).fetch_one(&mut *tx).await?)?)
                            } else { None };
                            super::outbox::enqueue!(tx, &current, resolved_turn, Some(requested.resolution_id), now);
                            guarded!(sqlx::query(
                                "UPDATE execution_sessions SET state = $1,
                                 active_turn_id = NULL, expires_at_ms = 0
                                 WHERE session_id = $2 AND state = $3",
                            )
                            .bind(ledger_state(state)?)
                            .bind(&id)
                            .bind(ledger_state(current.state)?), tx);
                            let request_json = serde_json::to_string(&requested)
                                .map_err(|source| JournalError::Serialize {
                                    field: "execution resolution", source
                                })?;
                            sqlx::query(
                                "INSERT INTO execution_resolutions
                                 (session_id, resolution_id, request_json, resolved_at_ms)
                                 VALUES ($1, $2, $3, $4)",
                            )
                            .bind(&id)
                            .bind(requested.resolution_id.to_string())
                            .bind(request_json)
                            .bind(now)
                            .execute(&mut *tx)
                            .await
                            .map_err(|error| unique_error(error,
                                "resolution id already belongs to another session"))?;
                            ExecutionResponse::Resolved(ExecutionResolutionRecord {
                                request: requested,
                                resolved_at_ms: now,
                            })
                        }
                    }
                    _ => unreachable!("read requests returned before transaction"),
                };
                tx.commit().await?;
                Ok(response)
            }
        }
    };
}

impl_storage!(
    crate::SqliteJournalStore,
    "BEGIN IMMEDIATE",
    "",
    "SELECT CAST(strftime('%s', 'now') AS INTEGER) * 1000 +
     CAST(substr(strftime('%f', 'now'), 4, 3) AS INTEGER)",
    execute_replay_sqlite,
    execute_retention_sqlite
);
impl_storage!(
    crate::PostgresJournalStore,
    "BEGIN",
    " FOR UPDATE",
    "SELECT CAST(EXTRACT(EPOCH FROM clock_timestamp()) * 1000 AS BIGINT)",
    execute_replay_postgres,
    execute_retention_postgres
);
