//! Saga state machine for the submit path: the persisted progress record,
//! the in-flight run, and the driver that walks forward or compensates.

use std::time::Duration;

use chaos_snitch::tracing::warn;
use dedup_machines::Claim;
use dedup_machines::ClaimId;
use dedup_machines::Dedup;
use saga_machines::Action;
use saga_machines::ActionKey;
use saga_machines::AttemptId;
use saga_machines::Kind;
use saga_machines::Outcome;
use saga_machines::Progress;
use saga_machines::Saga;
use saga_machines::SagaId;
use saga_machines::Settlement;
use saga_machines::Snapshot;
use serde::Deserialize;
use serde::Serialize;

use super::PollWiring;
use super::SubmitEffects;
use super::SubmitReceipt;
use crate::job::CronJob;
use crate::spool_store::SpoolRow;

const STEPS: usize = 5;
const STEP_INSERT_QUEUED: usize = 0;
pub(super) const STEP_SUBMIT: usize = 1;
pub(super) const STEP_INSERT_SUBMITTED: usize = 2;
const STEP_CREATE_POLL_ROW: usize = 3;
const STEP_RETIRE_POLL_ROWS: usize = 4;
const LEDGER_SLOTS: usize = STEPS * 2;
const LEDGER_TTL: Duration = Duration::from_secs(3600);
const COMPENSATION_RETRIES: u32 = 3;
const SAGA_SCOPE: u16 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Direction {
    Forward,
    Compensating,
    Stuck,
}

impl Direction {
    fn kind(self) -> Kind {
        match self {
            Self::Forward => Kind::Forward,
            Self::Compensating | Self::Stuck => Kind::Compensate,
        }
    }

    fn of(kind: Kind) -> Self {
        match kind {
            Kind::Forward => Self::Forward,
            Kind::Compensate => Self::Compensating,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SettledOutcome {
    Success,
    Failure,
    Skipped,
    Stuck,
}

impl SettledOutcome {
    fn of(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Success => Self::Success,
            Outcome::Failure => Self::Failure,
            Outcome::Skipped => Self::Skipped,
            Outcome::Stuck => Self::Stuck,
        }
    }

    fn outcome(self) -> Outcome {
        match self {
            Self::Success => Outcome::Success,
            Self::Failure => Outcome::Failure,
            Self::Skipped => Outcome::Skipped,
            Self::Stuck => Outcome::Stuck,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SettledAction {
    pub(super) direction: Direction,
    pub(super) step: usize,
    pub(super) attempt: u64,
    pub(super) outcome: SettledOutcome,
}

impl SettledAction {
    fn of(settlement: Settlement) -> Self {
        let action = settlement.action;
        Self {
            direction: Direction::of(action.kind()),
            step: action.step(),
            attempt: action.attempt().raw(),
            outcome: SettledOutcome::of(settlement.outcome),
        }
    }

    fn settlement(self, id: SagaId) -> Option<Settlement> {
        let key = ActionKey::new(id, self.step, self.direction.kind());
        Some(Settlement {
            action: Action::new(key, AttemptId::from_raw(self.attempt)?),
            outcome: self.outcome.outcome(),
        })
    }
}

/// Persisted shape of `spool_jobs.saga_json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SagaState {
    pub(super) direction: Direction,
    pub(super) step: usize,
    pub(super) attempt: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) skipped: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) settled: Option<SettledAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) poll: Option<PollWiring>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) poll_cron_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

impl SagaState {
    fn from_snapshot(snapshot: Snapshot, run: &SubmitRun) -> Option<Self> {
        let (direction, step) = match snapshot.progress() {
            Progress::Forward(step) => (Direction::Forward, step),
            Progress::Compensating(step) => (Direction::Compensating, step),
            Progress::Stuck(step) => (Direction::Stuck, step),
            Progress::Complete | Progress::Aborted => return None,
        };
        Some(Self {
            direction,
            step,
            attempt: snapshot.issued(),
            skipped: snapshot.skipped(),
            settled: snapshot.settled().map(SettledAction::of),
            poll: run.poll.clone(),
            poll_cron_id: run.poll_cron_id.clone(),
            error: run.error.clone(),
        })
    }

    fn snapshot(&self, id: SagaId) -> Option<Snapshot> {
        let progress = match self.direction {
            Direction::Forward => Progress::Forward(self.step),
            Direction::Compensating => Progress::Compensating(self.step),
            Direction::Stuck => Progress::Stuck(self.step),
        };
        let settled = match self.settled {
            Some(settled) => Some(settled.settlement(id)?),
            None => None,
        };
        Snapshot::new(
            id,
            SAGA_SCOPE,
            progress,
            self.attempt,
            self.skipped,
            settled,
        )
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if takes &T"
)]
fn is_zero(bits: &u64) -> bool {
    *bits == 0
}

pub(super) struct SubmitRun {
    saga: Saga<STEPS>,
    ledger: Dedup<ActionKey, LEDGER_SLOTS>,
    origin: tokio::time::Instant,
    poll: Option<PollWiring>,
    poll_cron_id: Option<String>,
    poll_job: Option<CronJob>,
    replaced_poll_rows: u64,
    batch_id: Option<String>,
    error: Option<String>,
}

impl SubmitRun {
    pub(super) fn fresh(manifest_id: &str, poll: Option<PollWiring>) -> Self {
        Self::with_saga(
            Saga::with_scope(SagaId::from_bytes(manifest_id.as_bytes()), SAGA_SCOPE),
            poll,
            None,
        )
    }

    pub(super) fn restored(row: &SpoolRow) -> Result<Self, String> {
        let manifest_id = &row.manifest_id;
        let saga_json = row
            .saga_json
            .as_deref()
            .ok_or_else(|| format!("spool row {manifest_id} has no pending saga"))?;
        let state: SagaState = serde_json::from_str(saga_json)
            .map_err(|e| format!("decode saga for {manifest_id}: {e}"))?;
        let id = SagaId::from_bytes(manifest_id.as_bytes());
        let mut saga = state
            .snapshot(id)
            .and_then(|snapshot| Saga::restored(snapshot, SAGA_SCOPE))
            .ok_or_else(|| format!("saga for {manifest_id} does not fit {STEPS} steps"))?;
        if matches!(saga.progress(), Progress::Stuck(_)) {
            saga.unstick()
                .map_err(|refusal| format!("saga for {manifest_id} stays parked: {refusal}"))?;
        }
        let mut run = Self::with_saga(saga, state.poll, row.batch_id.clone());
        run.poll_cron_id = state.poll_cron_id;
        run.error = state.error;
        Ok(run)
    }

    fn with_saga(saga: Saga<STEPS>, poll: Option<PollWiring>, batch_id: Option<String>) -> Self {
        Self {
            saga,
            ledger: Dedup::new(),
            origin: tokio::time::Instant::now(),
            poll,
            poll_cron_id: None,
            poll_job: None,
            replaced_poll_rows: 0,
            batch_id,
            error: None,
        }
    }

    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

pub(super) async fn drive<E: SubmitEffects>(
    effects: &mut E,
    mut run: SubmitRun,
) -> Result<SubmitReceipt, String> {
    let mut compensation_failures = 0;
    let mut stall = None;
    while let Some(action) = run
        .saga
        .next_action()
        .map_err(|refusal| format!("submit saga cannot issue its next action: {refusal}"))?
    {
        let now = run.now();
        let ticket = match action.claim_in(&mut run.ledger, now, LEDGER_TTL) {
            Ok(Claim::Acquired(id)) => Ticket::Fresh(id),
            Ok(Claim::Completed(())) => Ticket::Done,
            Ok(Claim::InProgress) | Err(_) => Ticket::Refused,
        };
        let outcome = match ticket {
            Ticket::Done => Outcome::Success,
            Ticket::Refused => {
                return Err(format!(
                    "submit saga ledger refused step {} ({:?})",
                    action.step(),
                    action.kind()
                ));
            }
            Ticket::Fresh(claim) => match execute(effects, &mut run, action).await {
                Ok(outcome) => {
                    let now = run.now();
                    if let Err(refusal) = run.ledger.complete(claim, now) {
                        warn!(step = action.step(), %refusal, "submit saga ledger kept no record");
                    }
                    outcome
                }
                Err(error) => {
                    if let Err(refusal) = run.ledger.abandon(claim) {
                        warn!(step = action.step(), %refusal, "submit saga ledger kept its claim");
                    }
                    if action.kind() == Kind::Forward {
                        run.error = Some(error);
                        Outcome::Failure
                    } else {
                        compensation_failures += 1;
                        if compensation_failures > COMPENSATION_RETRIES {
                            stall = Some(error);
                            Outcome::Stuck
                        } else {
                            Outcome::Failure
                        }
                    }
                }
            },
        };
        run.saga
            .resolve(action, outcome)
            .map_err(|refusal| format!("submit saga rejected its own attempt: {refusal}"))?;
        persist(effects, &run).await?;
    }
    match run.saga.progress() {
        Progress::Stuck(step) => Err(format!(
            "submit saga compensation stalled at step {step}: {}",
            stall.unwrap_or_default()
        )),
        Progress::Complete => {
            let batch_id = run
                .batch_id
                .ok_or_else(|| "submit saga completed without a batch id".to_string())?;
            Ok(SubmitReceipt {
                batch_id,
                poll_job: run.poll_job,
                replaced_poll_rows: run.replaced_poll_rows,
            })
        }
        _ => Err(run
            .error
            .unwrap_or_else(|| "submit saga aborted".to_string())),
    }
}

enum Ticket {
    Fresh(ClaimId),
    Done,
    Refused,
}

async fn persist<E: SubmitEffects>(effects: &mut E, run: &SubmitRun) -> Result<(), String> {
    let state = SagaState::from_snapshot(run.saga.snapshot(), run);
    effects
        .persist(state.as_ref(), run.batch_id.as_deref())
        .await
}

async fn execute<E: SubmitEffects>(
    effects: &mut E,
    run: &mut SubmitRun,
    action: Action,
) -> Result<Outcome, String> {
    match (action.kind(), action.step()) {
        (Kind::Forward, STEP_INSERT_QUEUED) => effects.insert_queued().await?,
        (Kind::Forward, STEP_SUBMIT) => {
            if run.batch_id.is_none() {
                run.batch_id = Some(effects.submit().await?);
            }
        }
        (Kind::Forward, STEP_INSERT_SUBMITTED) => {
            let batch_id = run
                .batch_id
                .as_deref()
                .ok_or_else(|| "submit saga lost its batch id".to_string())?;
            effects.insert_submitted(batch_id).await?;
        }
        (Kind::Forward, STEP_CREATE_POLL_ROW) => {
            let Some(poll) = &run.poll else {
                return Ok(Outcome::Skipped);
            };
            let job = effects.create_poll_row(poll).await?;
            run.poll_cron_id = Some(job.id.clone());
            run.poll_job = Some(job);
        }
        (Kind::Forward, STEP_RETIRE_POLL_ROWS) => {
            let Some(keep) = &run.poll_cron_id else {
                return Ok(Outcome::Skipped);
            };
            run.replaced_poll_rows = effects.retire_poll_rows(keep).await?;
        }
        (Kind::Compensate, STEP_INSERT_QUEUED | STEP_INSERT_SUBMITTED) => {
            let error = run.error.as_deref().unwrap_or("submit saga aborted");
            effects.mark_failed(error).await?;
        }
        (Kind::Compensate, STEP_SUBMIT) => {
            if let Some(batch_id) = run.batch_id.as_deref() {
                effects.cancel(batch_id).await?;
            }
        }
        (Kind::Compensate, STEP_CREATE_POLL_ROW) => {
            if let Some(job_id) = run.poll_cron_id.as_deref() {
                effects.delete_poll_row(job_id).await?;
            }
        }
        _ => {}
    }
    Ok(Outcome::Success)
}
