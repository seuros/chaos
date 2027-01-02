use chaos_ipc::ProcessId;
use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::test_support::{postgres_store, sqlite_store};
use crate::{JournalStore, SqliteJournalStore};
use chaos_ipc::execution::InvocationLifecycleState;

mod billing;
mod delivery;
mod descendants;
mod isolation;
mod recovery;
mod replay;

#[tokio::test]
async fn heartbeat_preserves_active_session_listing() {
    let (_home, store) = sqlite_store().await;
    let lease = bound(&store).await;
    let turn_id = Uuid::new_v4();
    store.execution(accept(&lease, turn_id)).await.unwrap();
    let response = store
        .execution(ExecutionRequest::Heartbeat {
            lease: lease.clone(),
            ttl_ms: 30_000,
        })
        .await
        .unwrap();
    let ExecutionResponse::Lease(renewed) = response else {
        panic!("expected renewed lease");
    };
    assert_eq!(renewed.token, lease.token);
    assert_eq!(renewed.owner_id, lease.owner_id);
    let response = store
        .execution(ExecutionRequest::ListSessions {
            scope: "test".into(),
            after: None,
            limit: 1,
        })
        .await
        .unwrap();
    let ExecutionResponse::Sessions(rows) = response else {
        panic!("expected sessions");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, lease.session_id);
    assert_eq!(rows[0].active_turn_id, Some(turn_id));
    assert_eq!(rows[0].turn_count, 1);
}

fn claim_request(id: Uuid, owner: &str) -> ExecutionRequest {
    ExecutionRequest::Claim {
        session_id: id,
        scope: "test".into(),
        owner_id: owner.into(),
        ttl_ms: 30_000,
    }
}

fn claimed(response: ExecutionResponse) -> (ExecutionSession, ExecutionLease) {
    match response {
        ExecutionResponse::Claimed { session, lease } => (session, lease),
        other => panic!("expected claimed session: {other:?}"),
    }
}

async fn claim<S: JournalStore>(
    store: &S,
    id: Uuid,
    owner: &str,
) -> (ExecutionSession, ExecutionLease) {
    claimed(store.execution(claim_request(id, owner)).await.unwrap())
}

fn accept(lease: &ExecutionLease, turn_id: Uuid) -> ExecutionRequest {
    ExecutionRequest::Accept {
        lease: lease.clone(),
        turn_id,
        fingerprint: "a".repeat(64),
    }
}

fn finish_request(
    lease: &ExecutionLease,
    turn_id: Uuid,
    state: TurnLifecycleState,
    outcome: Option<serde_json::Value>,
) -> ExecutionRequest {
    ExecutionRequest::Finish {
        lease: lease.clone(),
        turn_id,
        state,
        outcome,
    }
}

fn bind_process(lease: &ExecutionLease, process_id: ProcessId) -> ExecutionRequest {
    ExecutionRequest::BindProcess {
        lease: lease.clone(),
        process_id,
    }
}

fn bind_new_process(lease: &ExecutionLease) -> ExecutionRequest {
    bind_process(lease, ProcessId::new())
}

fn bind_created_process(lease: &ExecutionLease, process_id: ProcessId) -> ExecutionRequest {
    ExecutionRequest::BindNewProcess {
        lease: lease.clone(),
        process_id,
    }
}

fn dispatch(lease: &ExecutionLease, turn_id: Uuid) -> ExecutionRequest {
    ExecutionRequest::Dispatch {
        lease: lease.clone(),
        turn_id,
    }
}

fn close(lease: &ExecutionLease) -> ExecutionRequest {
    ExecutionRequest::Close {
        lease: lease.clone(),
    }
}

fn release(lease: &ExecutionLease) -> ExecutionRequest {
    ExecutionRequest::Release {
        lease: lease.clone(),
    }
}

fn quarantine(lease: &ExecutionLease) -> ExecutionRequest {
    ExecutionRequest::Quarantine {
        lease: lease.clone(),
    }
}

fn reconcile_idle(lease: &ExecutionLease) -> ExecutionRequest {
    ExecutionRequest::ReconcileIdle {
        lease: lease.clone(),
    }
}

fn get_turn(session_id: Uuid, turn_id: Uuid) -> ExecutionRequest {
    ExecutionRequest::GetTurn {
        session_id,
        turn_id,
    }
}

async fn load_session<S: JournalStore>(store: &S, session_id: Uuid) -> ExecutionSession {
    let ExecutionResponse::Session(session) = store
        .execution(ExecutionRequest::GetSession { session_id })
        .await
        .unwrap()
    else {
        panic!("expected session")
    };
    session
}

async fn load_turn<S: JournalStore>(store: &S, session_id: Uuid, turn_id: Uuid) -> ExecutionTurn {
    let ExecutionResponse::Turn(turn) = store
        .execution(get_turn(session_id, turn_id))
        .await
        .unwrap()
    else {
        panic!("expected a turn");
    };
    turn
}

async fn bound<S: JournalStore>(store: &S) -> ExecutionLease {
    let (_, lease) = claim(store, Uuid::new_v4(), "first").await;
    store.execution(bind_new_process(&lease)).await.unwrap();
    lease
}

async fn assert_execution_idempotency<S: JournalStore>(store: &S) {
    let lease = bound(store).await;
    let turn_id = Uuid::new_v4();
    let first = store.execution(accept(&lease, turn_id)).await.unwrap();
    assert!(matches!(
        first,
        ExecutionResponse::Accepted {
            newly_accepted: true,
            ..
        }
    ));
    assert!(matches!(
        store.execution(accept(&lease, turn_id)).await.unwrap(),
        ExecutionResponse::Accepted {
            newly_accepted: false,
            ..
        }
    ));
    let mut changed = accept(&lease, turn_id);
    if let ExecutionRequest::Accept { fingerprint, .. } = &mut changed {
        *fingerprint = "b".repeat(64);
    }
    assert!(matches!(
        store.execution(changed).await,
        Err(JournalError::ExecutionConflict(_))
    ));
    assert!(
        store
            .execution(accept(&lease, Uuid::new_v4()))
            .await
            .is_err()
    );
    assert!(store.execution(close(&lease)).await.is_err());
    assert!(store.execution(release(&lease)).await.is_err());

    let dispatch = dispatch(&lease, turn_id);
    assert!(matches!(
        store.execution(dispatch.clone()).await.unwrap(),
        ExecutionResponse::Dispatched {
            newly_dispatched: true,
            ..
        }
    ));
    assert!(matches!(
        store.execution(dispatch).await.unwrap(),
        ExecutionResponse::Dispatched {
            newly_dispatched: false,
            ..
        }
    ));
    let finish = finish_request(
        &lease,
        turn_id,
        TurnLifecycleState::Completed,
        Some(json!({"result": "done"})),
    );
    let finished = store.execution(finish.clone()).await.unwrap();
    assert_eq!(store.execution(finish).await.unwrap(), finished);
    assert!(matches!(
        store
            .execution(finish_request(
                &lease,
                turn_id,
                TurnLifecycleState::Failed,
                None
            ))
            .await,
        Err(JournalError::ExecutionConflict(_))
    ));
    store.execution(close(&lease)).await.unwrap();
    assert!(matches!(
        store.execution(accept(&lease, turn_id)).await.unwrap(),
        ExecutionResponse::Accepted {
            turn: ExecutionTurn {
                state: TurnLifecycleState::Completed,
                ..
            },
            newly_accepted: false,
        }
    ));
    store.execution(release(&lease)).await.unwrap();
    let (reopened, _) = claim(store, lease.session_id, "second").await;
    assert_eq!(reopened.state, SessionLifecycleState::Closed);
    assert!(store.execution(accept(&lease, turn_id)).await.is_err());
}

#[tokio::test]
async fn sqlite_execution_retries_never_redispatch_or_replace_terminal_outcomes() {
    let (_home, store) = sqlite_store().await;
    assert_execution_idempotency(&store).await;
}

#[tokio::test]
async fn postgres_execution_retries_never_redispatch_or_replace_terminal_outcomes() {
    let Some(store) = postgres_store("execution").await else {
        return;
    };
    assert_execution_idempotency(&store).await;
    assert_concurrent_ownership(&store).await;
}

#[tokio::test]
async fn restart_at_acceptance_and_dispatch_boundaries_is_unknown_not_replayed() {
    for dispatched in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("journal.sqlite");
        let store = SqliteJournalStore::open(&path).await.unwrap();
        let lease = bound(&store).await;
        let turn_id = Uuid::new_v4();
        store.execution(accept(&lease, turn_id)).await.unwrap();
        if dispatched {
            store.execution(dispatch(&lease, turn_id)).await.unwrap();
        }
        // Deterministic owner loss: expire the stored lease, not a test clock.
        sqlx::query("UPDATE execution_sessions SET expires_at_ms = 0 WHERE session_id = $1")
            .bind(lease.session_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        store.pool().close().await;
        drop(store);

        let restarted = SqliteJournalStore::open(&path).await.unwrap();
        let (session, successor) = claim(&restarted, lease.session_id, "successor").await;
        assert_eq!(session.state, SessionLifecycleState::Unknown);
        assert_eq!(session.active_turn_id, Some(turn_id));
        assert_ne!(lease.token, successor.token);
        assert!(matches!(
            restarted
                .execution(accept(&successor, turn_id))
                .await
                .unwrap(),
            ExecutionResponse::Accepted {
                turn: ExecutionTurn {
                    state: TurnLifecycleState::Unknown,
                    ..
                },
                newly_accepted: false,
            }
        ));
        for old_write in [
            ExecutionRequest::Heartbeat {
                lease: lease.clone(),
                ttl_ms: 30_000,
            },
            dispatch(&lease, turn_id),
            finish_request(&lease, turn_id, TurnLifecycleState::Completed, None),
        ] {
            assert!(restarted.execution(old_write).await.is_err());
        }
        assert!(
            restarted
                .execution(dispatch(&successor, turn_id))
                .await
                .is_err()
        );
        assert!(
            restarted
                .execution(accept(&successor, Uuid::new_v4()))
                .await
                .is_err()
        );
        assert!(restarted.execution(close(&successor)).await.is_err());
        // Only an explicit, independently established containment outcome may
        // unblock the session. Taking over/reading/deduplicating never does.
        restarted
            .execution(finish_request(
                &successor,
                turn_id,
                TurnLifecycleState::Interrupted,
                Some(json!({"containment": "externally verified"})),
            ))
            .await
            .unwrap();
        restarted
            .execution(accept(&successor, Uuid::new_v4()))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn failed_acceptance_or_terminal_write_rolls_back_the_whole_transition() {
    let (_home, store) = sqlite_store().await;
    let lease = bound(&store).await;
    let turn_id = Uuid::new_v4();
    sqlx::raw_sql(
        "CREATE TRIGGER fail_accept BEFORE UPDATE OF state ON execution_sessions
         WHEN NEW.state = 'active'
         BEGIN SELECT RAISE(ABORT, 'injected acceptance failure'); END;",
    )
    .execute(store.pool())
    .await
    .unwrap();
    assert!(store.execution(accept(&lease, turn_id)).await.is_err());
    assert!(matches!(
        store.execution(get_turn(lease.session_id, turn_id)).await,
        Err(JournalError::ExecutionNotFound)
    ));
    sqlx::query("DROP TRIGGER fail_accept")
        .execute(store.pool())
        .await
        .unwrap();
    assert!(matches!(
        store.execution(accept(&lease, turn_id)).await.unwrap(),
        ExecutionResponse::Accepted {
            newly_accepted: true,
            ..
        }
    ));
    store.execution(dispatch(&lease, turn_id)).await.unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF state ON execution_sessions
         WHEN NEW.state = 'idle'
         BEGIN SELECT RAISE(ABORT, 'injected terminal failure'); END;",
    )
    .execute(store.pool())
    .await
    .unwrap();
    let finish = finish_request(
        &lease,
        turn_id,
        TurnLifecycleState::Completed,
        Some(json!({"result": "done"})),
    );
    assert!(store.execution(finish.clone()).await.is_err());
    assert!(matches!(
        store
            .execution(get_turn(lease.session_id, turn_id))
            .await
            .unwrap(),
        ExecutionResponse::Turn(ExecutionTurn {
            state: TurnLifecycleState::Running,
            outcome: None,
            ..
        })
    ));
    assert!(
        store
            .execution(accept(&lease, Uuid::new_v4()))
            .await
            .is_err()
    );
    sqlx::query("DROP TRIGGER fail_finish")
        .execute(store.pool())
        .await
        .unwrap();
    store.execution(finish).await.unwrap();
    store
        .execution(accept(&lease, Uuid::new_v4()))
        .await
        .unwrap();
}

#[tokio::test]
async fn terminal_commit_survives_restart_and_idle_process_mapping_is_retained() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("journal.sqlite");
    let store = SqliteJournalStore::open(&path).await.unwrap();
    let lease = bound(&store).await;
    let turn_id = Uuid::new_v4();
    store.execution(accept(&lease, turn_id)).await.unwrap();
    store.execution(dispatch(&lease, turn_id)).await.unwrap();
    let finished = store
        .execution(finish_request(
            &lease,
            turn_id,
            TurnLifecycleState::Completed,
            Some(json!({"result": "persisted"})),
        ))
        .await
        .unwrap();
    store.execution(release(&lease)).await.unwrap();
    store.pool().close().await;
    drop(store);
    let store = SqliteJournalStore::open(&path).await.unwrap();
    let (session, lease) = claim(&store, lease.session_id, "successor").await;
    assert_eq!(session.state, SessionLifecycleState::Idle);
    assert!(session.process_id.is_some());
    assert_eq!(
        store
            .execution(get_turn(lease.session_id, turn_id))
            .await
            .unwrap(),
        finished
    );
}

#[tokio::test]
async fn concurrent_claim_and_admission_have_one_winner() {
    let (_home, store) = sqlite_store().await;
    assert_concurrent_ownership(&store).await;
}

async fn assert_concurrent_ownership<S: JournalStore>(store: &S) {
    let id = Uuid::new_v4();
    let (a, b) = tokio::join!(
        store.execution(claim_request(id, "a")),
        store.execution(claim_request(id, "b")),
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let (_, lease) = claimed(a.or(b).unwrap());
    let (_, same) = claim(store, id, &lease.owner_id).await;
    assert_eq!(lease, same, "claim retry must not rotate the token");
    store.execution(bind_new_process(&lease)).await.unwrap();
    let (a, b) = tokio::join!(
        store.execution(accept(&lease, Uuid::new_v4())),
        store.execution(accept(&lease, Uuid::new_v4())),
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let ExecutionResponse::Accepted { turn, .. } = a.or(b).unwrap() else {
        panic!("expected accepted turn");
    };
    let dispatch = ExecutionRequest::Dispatch {
        lease,
        turn_id: turn.turn_id,
    };
    let (a, b) = tokio::join!(store.execution(dispatch.clone()), store.execution(dispatch),);
    let newly_dispatched = |response: ExecutionResponse| {
        matches!(
            response,
            ExecutionResponse::Dispatched {
                newly_dispatched: true,
                ..
            }
        )
    };
    assert_eq!(
        usize::from(newly_dispatched(a.unwrap())) + usize::from(newly_dispatched(b.unwrap())),
        1,
        "two dispatch callers must authorize only one executor submission"
    );
}

#[tokio::test]
async fn idle_owner_loss_and_autonomous_work_require_explicit_containment() {
    let (_home, store) = sqlite_store().await;
    let original = bound(&store).await;
    sqlx::query("UPDATE execution_sessions SET expires_at_ms = 1 WHERE session_id = $1")
        .bind(original.session_id.to_string())
        .execute(store.pool())
        .await
        .unwrap();
    let (session, lease) = claim(&store, original.session_id, "successor").await;
    assert_eq!(session.state, SessionLifecycleState::Unknown);
    assert_eq!(session.active_turn_id, None);
    assert!(
        store
            .execution(accept(&lease, Uuid::new_v4()))
            .await
            .is_err()
    );
    assert!(store.execution(close(&lease)).await.is_err());
    assert!(store.execution(release(&lease)).await.is_err());
    store.execution(reconcile_idle(&lease)).await.unwrap();
    // Autonomous activity can quarantine an otherwise idle control-plane
    // record; no fake HTTP turn is manufactured.
    store.execution(quarantine(&lease)).await.unwrap();
    assert!(
        store
            .execution(accept(&lease, Uuid::new_v4()))
            .await
            .is_err()
    );
    store.execution(reconcile_idle(&lease)).await.unwrap();
    let turn_id = Uuid::new_v4();
    store.execution(accept(&lease, turn_id)).await.unwrap();
    store.execution(quarantine(&lease)).await.unwrap();
    assert!(
        store.execution(reconcile_idle(&lease)).await.is_err(),
        "an active unknown turn requires a terminal record"
    );
    assert!(matches!(
        store.execution(accept(&lease, turn_id)).await.unwrap(),
        ExecutionResponse::Accepted {
            turn: ExecutionTurn {
                state: TurnLifecycleState::Unknown,
                ..
            },
            newly_accepted: false,
        }
    ));
    store
        .execution(finish_request(
            &lease,
            turn_id,
            TurnLifecycleState::Unknown,
            Some(json!({"partial": "uncertain"})),
        ))
        .await
        .unwrap();
    assert!(
        store
            .execution(accept(&lease, Uuid::new_v4()))
            .await
            .is_err()
    );
    store
        .execution(finish_request(
            &lease,
            turn_id,
            TurnLifecycleState::Interrupted,
            None,
        ))
        .await
        .unwrap();
    store.execution(close(&lease)).await.unwrap();
    // Confirm that closing releases the live-process uniqueness reservation,
    // while retaining the closed session's immutable mapping/tombstones.
    let (_, another) = claim(&store, Uuid::new_v4(), "another").await;
    store
        .execution(ExecutionRequest::BindProcess {
            lease: another,
            process_id: session.process_id.unwrap(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn scope_process_ownership_and_storage_loss_fail_closed() {
    let (_home, store) = sqlite_store().await;
    let lease = bound(&store).await;
    assert!(
        store
            .execution(ExecutionRequest::Claim {
                session_id: lease.session_id,
                scope: "different".into(),
                owner_id: lease.owner_id.clone(),
                ttl_ms: 30_000,
            })
            .await
            .is_err()
    );
    let (_, second) = claim(&store, Uuid::new_v4(), "second").await;
    let original = load_session(&store, lease.session_id).await;
    assert!(
        store
            .execution(bind_process(&second, original.process_id.unwrap()))
            .await
            .is_err()
    );
    assert!(
        store
            .execution(accept(&second, Uuid::new_v4()))
            .await
            .is_err()
    );
    let turn_id = Uuid::new_v4();
    store.execution(accept(&lease, turn_id)).await.unwrap();
    assert!(
        store
            .execution(finish_request(
                &lease,
                turn_id,
                TurnLifecycleState::Completed,
                None
            ))
            .await
            .is_err()
    );
    let mut forged = lease.clone();
    forged.token = u64::MAX.to_string();
    forged.expires_at_ms = i64::MAX;
    assert!(
        store
            .execution(ExecutionRequest::Heartbeat {
                lease: forged,
                ttl_ms: 30_000,
            })
            .await
            .is_err()
    );
    store.pool().close().await;
    assert!(
        store
            .execution(accept(&lease, Uuid::new_v4()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn exhausted_turn_capacity_preserves_old_retry_tombstones() {
    let (_home, store) = sqlite_store().await;
    let first = bound(&store).await;
    let mut oldest = None;
    for _ in 0..MAX_EXECUTION_TURNS {
        let turn_id = Uuid::new_v4();
        oldest.get_or_insert(turn_id);
        store.execution(accept(&first, turn_id)).await.unwrap();
        store
            .execution(finish_request(
                &first,
                turn_id,
                TurnLifecycleState::Interrupted,
                None,
            ))
            .await
            .unwrap();
    }
    assert!(
        store
            .execution(accept(&first, Uuid::new_v4()))
            .await
            .is_err()
    );
    assert!(matches!(
        store
            .execution(accept(&first, oldest.unwrap()))
            .await
            .unwrap(),
        ExecutionResponse::Accepted {
            newly_accepted: false,
            ..
        }
    ));
}

#[tokio::test]
async fn every_persisted_state_string_loads() {
    let (_home, store) = sqlite_store().await;
    let lease = bound(&store).await;
    let turn_id = Uuid::new_v4();
    store.execution(accept(&lease, turn_id)).await.unwrap();
    for (stored, expected) in [
        ("idle", SessionLifecycleState::Idle),
        ("active", SessionLifecycleState::Running),
        ("unknown", SessionLifecycleState::Unknown),
        ("closed", SessionLifecycleState::Closed),
    ] {
        let active = matches!(stored, "active" | "unknown").then(|| turn_id.to_string());
        sqlx::query(
            "UPDATE execution_sessions SET state = $1, active_turn_id = $2 WHERE session_id = $3",
        )
        .bind(stored)
        .bind(active)
        .bind(lease.session_id.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        let ExecutionResponse::Session(session) = store
            .execution(ExecutionRequest::GetSession {
                session_id: lease.session_id,
            })
            .await
            .unwrap()
        else {
            panic!("expected a session");
        };
        assert_eq!(session.state, expected);
        assert_eq!(expected.ledger_str(), Some(stored));
        assert_eq!(
            serde_json::to_value(&session).unwrap()["state"],
            json!(stored)
        );
    }
    for (stored, expected) in [
        ("accepted", TurnLifecycleState::Accepted),
        ("running", TurnLifecycleState::Running),
        ("completed", TurnLifecycleState::Completed),
        ("failed", TurnLifecycleState::Failed),
        ("interrupted", TurnLifecycleState::Interrupted),
        ("timed_out", TurnLifecycleState::TimedOut),
        ("unknown", TurnLifecycleState::Unknown),
    ] {
        sqlx::query("UPDATE execution_turns SET state = $1 WHERE turn_id = $2")
            .bind(stored)
            .bind(turn_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let turn = load_turn(&store, lease.session_id, turn_id).await;
        assert_eq!(turn.state, expected);
        assert_eq!(expected.as_str(), stored);
    }
    for (stored, expected) in [
        ("started", InvocationLifecycleState::Started),
        ("completed", InvocationLifecycleState::Completed),
        ("unknown", InvocationLifecycleState::Unknown),
    ] {
        assert_eq!(
            decode_state::<InvocationLifecycleState>(stored.into()).unwrap(),
            expected
        );
        assert_eq!(expected.as_str(), stored);
    }
    assert!(decode_session_state("running".into()).is_err());
}

async fn session_state<S: JournalStore>(store: &S, session_id: Uuid) -> SessionLifecycleState {
    let ExecutionResponse::Session(session) = store
        .execution(ExecutionRequest::GetSession { session_id })
        .await
        .unwrap()
    else {
        panic!("expected a session");
    };
    session.state
}

#[tokio::test]
async fn ledger_refuses_illegal_transitions_without_writing() {
    let (_home, store) = sqlite_store().await;
    let lease = bound(&store).await;
    let conflict = |result: Result<ExecutionResponse, JournalError>| {
        assert!(
            matches!(result, Err(JournalError::ExecutionConflict(_))),
            "{result:?}"
        );
    };
    conflict(store.execution(reconcile_idle(&lease)).await);
    assert_eq!(
        session_state(&store, lease.session_id).await,
        SessionLifecycleState::Idle
    );

    let turn_id = Uuid::new_v4();
    store.execution(accept(&lease, turn_id)).await.unwrap();
    conflict(
        store
            .execution(finish_request(
                &lease,
                turn_id,
                TurnLifecycleState::Completed,
                None,
            ))
            .await,
    );
    assert_eq!(
        session_state(&store, lease.session_id).await,
        SessionLifecycleState::Running
    );
    store.execution(quarantine(&lease)).await.unwrap();
    conflict(store.execution(dispatch(&lease, turn_id)).await);
    conflict(store.execution(close(&lease)).await);
    assert_eq!(
        session_state(&store, lease.session_id).await,
        SessionLifecycleState::Unknown
    );
    let turn = load_turn(&store, lease.session_id, turn_id).await;
    assert_eq!(turn.state, TurnLifecycleState::Unknown);

    store
        .execution(finish_request(
            &lease,
            turn_id,
            TurnLifecycleState::Interrupted,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        session_state(&store, lease.session_id).await,
        SessionLifecycleState::Idle
    );
    store.execution(close(&lease)).await.unwrap();
    store.execution(close(&lease)).await.unwrap();
    conflict(store.execution(quarantine(&lease)).await);
    conflict(store.execution(accept(&lease, Uuid::new_v4())).await);
    assert_eq!(
        session_state(&store, lease.session_id).await,
        SessionLifecycleState::Closed
    );
}
