use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn postgres() -> &'static ChaosVfs {
    Box::leak(Box::new(ChaosVfs::from_postgres_pool(
        sqlx::PgPool::connect_lazy("postgres://localhost/unused").unwrap(),
    )))
}

#[tokio::test]
async fn disabled_mounts_do_not_create_runtime_and_postgres_startup_is_lazy() {
    let cache = Runtimes::default();
    let sqlite: &'static ChaosVfs = Box::leak(Box::new(ChaosVfs::from_sqlite_pool(
        sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap(),
    )));
    for mount in [None, Some(sqlite)] {
        assert!(for_mount(mount, PathBuf::from("invalid"), &cache).is_none());
        assert!(cache.lock().unwrap().is_empty());
    }
    let home = tempfile::tempdir().unwrap();
    let mount = postgres();
    let first = for_mount(Some(mount), home.path().to_owned(), &cache).unwrap();
    assert!(first.ready_service().is_none());
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    let second = for_mount(Some(mount), PathBuf::from("/unused"), &cache).unwrap();
    assert!(Arc::ptr_eq(&first, &second), "one mount shares one runtime");
}

/// A home on another database must not search this one's index.
#[tokio::test]
async fn each_postgres_mount_gets_its_own_runtime() {
    let cache = Runtimes::default();
    let first = for_mount(Some(postgres()), PathBuf::from("/unused"), &cache).unwrap();
    let other = for_mount(Some(postgres()), PathBuf::from("/unused"), &cache).unwrap();
    assert!(!Arc::ptr_eq(&first, &other));
}

pub(super) fn failing_runtime(calls: Arc<AtomicUsize>) -> Arc<RecallRuntime> {
    Arc::new(RecallRuntime::new(Arc::new(move |_, _| {
        let calls = calls.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Err("test preparation failure".into())
        })
    })))
}

async fn group_call(
    session: Arc<crate::chaos::Session>,
    turn: Arc<crate::chaos::TurnContext>,
    name: &str,
    groups: serde_json::Value,
) -> Result<crate::tools::context::FunctionToolOutput, crate::function_tool::FunctionCallError> {
    use crate::tools::context::{ToolInvocation, ToolPayload};
    use crate::tools::registry::ToolHandler;
    let invocation = ToolInvocation {
        session,
        turn,
        tracker: Arc::new(tokio::sync::Mutex::new(
            crate::turn_diff_tracker::TurnDiffTracker::default(),
        )),
        call_id: "recall-activation-test".into(),
        tool_name: name.into(),
        tool_namespace: None,
        payload: ToolPayload::Function {
            arguments: serde_json::json!({"groups": groups}).to_string(),
        },
    };
    crate::tools::handlers::ToolGroupsHandler
        .handle(invocation)
        .await
}

async fn wait_for_failure(runtime: &RecallRuntime) -> String {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let preparation::Status::Failed(error) = runtime.preparation.status() {
                return error;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background preparation did not fail")
}

#[tokio::test]
async fn preflight_and_failed_mixed_batch_are_atomic_disable_is_lazy_and_retry_is_explicit() {
    use serde_json::json;
    let (mut session, turn) = crate::chaos::make_session_and_context().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = failing_runtime(calls.clone());
    session.services.recall = Some(runtime.clone());
    session
        .services
        .tool_group_catalog
        .set_groups_enabled(&session.services.tool_group_state, ["recall", "web"], false)
        .unwrap();
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    assert!(
        group_call(
            session.clone(),
            turn.clone(),
            "enable_tools",
            json!(["recall", "unknown"])
        )
        .await
        .err()
        .unwrap()
        .to_string()
        .contains("unknown")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        group_call(
            session.clone(),
            turn.clone(),
            "enable_tools",
            json!(["web", "recall"])
        )
        .await
        .err()
        .unwrap()
        .to_string()
        .contains("try again later")
    );
    for group in ["web", "recall"] {
        assert!(
            !session
                .services
                .tool_group_catalog
                .is_group_enabled(&session.services.tool_group_state, group)
        );
    }
    assert_eq!(wait_for_failure(&runtime).await, "test preparation failure");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let status = resource_json(&turn.config.chaos_home, Some(&runtime))
        .await
        .unwrap();
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["state"], "failed");
    assert_eq!(status["cache"], "missing");
    assert_eq!(status["error"], "test preparation failure");
    group_call(
        session.clone(),
        turn.clone(),
        "disable_tools",
        json!(["recall"]),
    )
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        group_call(session, turn, "enable_tools", json!(["recall"]))
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("test preparation failure")
    );
    assert_eq!(wait_for_failure(&runtime).await, "test preparation failure");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn preenabled_failure_disables_only_recall_and_does_not_retry_each_turn() {
    let (mut session, turn) = crate::chaos::make_session_and_context().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = failing_runtime(calls.clone());
    session.services.recall = Some(runtime.clone());
    session
        .services
        .tool_group_catalog
        .set_groups_enabled(&session.services.tool_group_state, ["web", "recall"], true)
        .unwrap();
    assert!(prepare_for_router(&session, &turn).await.is_some());
    assert!(
        !session
            .services
            .tool_group_catalog
            .is_group_enabled(&session.services.tool_group_state, "recall")
    );
    assert!(
        session
            .services
            .tool_group_catalog
            .is_group_enabled(&session.services.tool_group_state, "web")
    );
    assert!(prepare_for_router(&session, &turn).await.is_none());
    wait_for_failure(&runtime).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

fn create_snapshot(home: &Path) {
    let snapshot = cache_root(home).join("snapshots").join(assets::REVISION);
    std::fs::create_dir_all(snapshot).unwrap();
}

#[tokio::test]
async fn warming_loads_only_a_cached_model() {
    let home = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = failing_runtime(calls.clone());
    runtime.warm(home.path());
    assert!(matches!(
        runtime.preparation.status(),
        preparation::Status::Idle
    ));
    create_snapshot(home.path());
    runtime.warm(home.path());
    wait_for_failure(&runtime).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn first_turn_preview_waits_for_a_cached_model() {
    let (mut session, mut turn) = crate::chaos::make_session_and_context().await;
    let home = tempfile::tempdir().unwrap();
    create_snapshot(home.path());
    let config = Arc::make_mut(&mut turn.config);
    config.chaos_home = home.path().to_path_buf();
    config.recall_automatic = true;
    let calls = Arc::new(AtomicUsize::new(0));
    session.services.recall = Some(failing_runtime(calls.clone()));
    session
        .services
        .tool_group_catalog
        .set_groups_enabled(&session.services.tool_group_state, ["recall"], true)
        .unwrap();
    inject(&session, &turn, "hello".into(), CancellationToken::new()).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cached_model_is_loaded_before_activation_returns() {
    let (mut session, mut turn) = crate::chaos::make_session_and_context().await;
    let home = tempfile::tempdir().unwrap();
    let config = Arc::make_mut(&mut turn.config);
    config.chaos_home = home.path().to_path_buf();
    create_snapshot(home.path());
    session.services.recall = Some(failing_runtime(Arc::default()));
    assert!(
        activate(&session, &turn)
            .await
            .unwrap_err()
            .contains("activation failed: test preparation failure")
    );
}

#[tokio::test]
async fn missing_backend_fails_activation_without_initialization() {
    let (mut session, turn) = crate::chaos::make_session_and_context().await;
    session.services.recall = None;
    assert!(
        activate(&session, &turn)
            .await
            .unwrap_err()
            .contains("PostgreSQL")
    );
}

#[tokio::test]
async fn background_download_uses_session_grant_and_egress_but_not_turn_only_grant() {
    use chaos_ipc::models::{NetworkPermissions, PermissionProfile};
    use chaos_ipc::permissions::SocketPolicy;
    use chaos_ipc::protocol::{PermissionGrantUpdate, PermissionUpdateScope};
    use std::sync::atomic::AtomicBool;
    let (mut session, mut turn) = crate::chaos::make_session_and_context().await;
    let config = Arc::make_mut(&mut turn.config);
    config.egress_url = Some("https://egress.invalid".into());
    config.permissions.socket_policy = SocketPolicy::Restricted;
    turn.socket_policy = SocketPolicy::Restricted;
    session
        .permission_actor
        .update(
            PermissionUpdateScope::Session,
            None,
            None,
            Some(chaos_ipc::protocol::SandboxPolicy::ReadOnly {
                access: chaos_ipc::protocol::ReadOnlyAccess::FullAccess,
                network_access: false,
            }),
            PermissionGrantUpdate::Unchanged,
            turn.cwd.clone(),
        )
        .await
        .unwrap();
    session.permission_actor.register_turn(&turn).await.unwrap();
    let routed = Arc::new(AtomicBool::new(false));
    let observed = routed.clone();
    let runtime = Arc::new(RecallRuntime::new(Arc::new(move |network, _| {
        observed.store(
            network
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .is_some_and(|egress| egress.endpoint() == "https://egress.invalid"),
            Ordering::SeqCst,
        );
        Box::pin(async move {
            let _ = network?;
            Err("injected download failure".into())
        })
    })));
    session.services.recall = Some(runtime.clone());
    assert!(activate(&session, &turn).await.is_err());
    assert!(
        wait_for_failure(&runtime)
            .await
            .contains("sockets are disabled")
    );
    assert!(!routed.load(Ordering::SeqCst));
    let grant = PermissionProfile {
        network: Some(NetworkPermissions {
            enabled: Some(true),
        }),
        ..Default::default()
    };
    session
        .permission_actor
        .merge_grant(
            PermissionUpdateScope::ActiveTurn {
                turn_id: turn.sub_id.clone(),
            },
            grant.clone(),
        )
        .await
        .unwrap();
    assert!(activate(&session, &turn).await.is_err());
    assert!(wait_for_failure(&runtime).await.contains("session-level"));
    assert!(!routed.load(Ordering::SeqCst));
    session
        .permission_actor
        .merge_grant(PermissionUpdateScope::Session, grant)
        .await
        .unwrap();
    assert!(activate(&session, &turn).await.is_err());
    assert_eq!(
        wait_for_failure(&runtime).await,
        "injected download failure"
    );
    assert!(routed.load(Ordering::SeqCst));
    assert_eq!(
        turn.config.permissions.socket_policy,
        SocketPolicy::Restricted
    );
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL with pgvector and RECALL_MODEL_DIR local artifacts"]
async fn shared_model_and_native_tools_postgres_round_trip() {
    use crate::tools::context::{ToolInvocation, ToolPayload};
    use crate::tools::handlers::recall::Handler;
    use crate::tools::registry::ToolHandler;
    use serde_json::{Value, json};
    use tokio::sync::Mutex;

    let url = std::env::var("TEST_DATABASE_URL").expect("set TEST_DATABASE_URL");
    let directory = PathBuf::from(std::env::var("RECALL_MODEL_DIR").expect("set RECALL_MODEL_DIR"));
    assert!(
        directory.is_absolute(),
        "test model directory must be absolute"
    );
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query("CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public")
        .execute(&admin)
        .await
        .unwrap();
    let schema = format!("kernel_recall_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let search_path = format!("{schema},public");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    // Cleanup also runs when assertions fail; this test never mounts a global VFS.
    let outcome = tokio::spawn({
        let pool = pool.clone();
        async move {
            let runtime = Arc::new(RecallRuntime::new(Arc::new(move |_, cancellation| {
                let pool = pool.clone();
                let directory = directory.clone();
                Box::pin(async move {
                    match RecallState::from_mount(
                        Some(Vfs::Postgres(pool)),
                        RecallConfig::new(directory),
                        cancellation,
                    )
                    .await
                    .map_err(|err| err.to_string())?
                    {
                        RecallState::Ready(service) => Ok(Arc::new(service)),
                        RecallState::Disabled => Err("test initialization disabled".into()),
                    }
                })
            })));
            let first = runtime.prepare(Err("offline test".into())).await.unwrap();
            let second = runtime.prepare(Err("offline test".into())).await.unwrap();
            assert!(Arc::ptr_eq(&first, &second));

            let (mut session, mut turn) = crate::chaos::make_session_and_context().await;
            session.services.recall = Some(runtime);
            turn.mode_capabilities.mutation = true;
            let scope = chaos_recall::RecallScope::Session(session.conversation_id.to_string());
            let session = Arc::new(session);
            let turn = Arc::new(turn);
            group_call(
                session.clone(),
                turn.clone(),
                "enable_tools",
                json!(["recall"]),
            )
            .await
            .unwrap();
            let tracker = Arc::new(Mutex::new(
                crate::turn_diff_tracker::TurnDiffTracker::default(),
            ));
            let call = |name: &'static str, arguments: Value| {
                let invocation = ToolInvocation {
                    session: session.clone(),
                    turn: turn.clone(),
                    tracker: tracker.clone(),
                    call_id: "recall-integration".into(),
                    tool_name: name.into(),
                    tool_namespace: None,
                    payload: ToolPayload::Function {
                        arguments: arguments.to_string(),
                    },
                };
                async move {
                    let output = Handler.handle(invocation).await.unwrap().into_text();
                    serde_json::from_str::<Value>(&output).unwrap()
                }
            };
            let stored = call(
                "recall_store",
                json!({
                    "scope": "session", "id": "build",
                    "content": "Use Cargo to build the Rust project.",
                    "metadata": {"source": "explicit user request"}
                }),
            )
            .await;
            assert_eq!(stored["scope"], serde_json::to_value(&scope).unwrap());
            // Same ID in another session and global must not enter default results.
            for namespace in [
                chaos_recall::RecallScope::Session("another-session".into()),
                chaos_recall::RecallScope::Global,
            ] {
                first
                    .store(
                        namespace,
                        "build".into(),
                        "Use Cargo to build.".into(),
                        json!({}),
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap();
            }
            let result = call(
                "recall_search",
                json!({
                    "scope": "session", "query": "Cargo build"
                }),
            )
            .await;
            assert_eq!(result["matches"].as_array().unwrap().len(), 1);
            assert_eq!(result["matches"][0]["scope"], stored["scope"]);
            assert_eq!(result["matches"][0]["id"], "build");
            assert_eq!(
                result["matches"][0]["metadata"]["source"],
                "explicit user request"
            );
            let expanded = call(
                "recall_search",
                json!({
                    "scope": "session", "query": "Cargo build", "include_global": true
                }),
            )
            .await;
            assert_eq!(expanded["matches"].as_array().unwrap().len(), 2);
            let deleted = call(
                "recall_delete",
                json!({
                    "scope": "session", "id": "build"
                }),
            )
            .await;
            assert_eq!(deleted["scope"], stored["scope"]);
            assert!(
                call(
                    "recall_search",
                    json!({"scope": "session", "query": "Cargo build"})
                )
                .await["matches"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
    })
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    outcome.unwrap();
}
