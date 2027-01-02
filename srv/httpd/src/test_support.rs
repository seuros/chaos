use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use chaos_kern::ChaosAuth;
use chaos_kern::config::ConfigBuilder;
use chaos_kern::test_support::{
    auth_manager_from_auth_with_home, process_table_with_models_provider_and_home,
};
use rama::bytes::Bytes;
use rama::futures::stream;
use rama::http::body::util::BodyExt;
use rama::http::{Body, Request, Response};
use tokio::sync::Semaphore;

use crate::{ServeCli, ServerState, monitor, sessions::SessionManager};

/// Local listener with explicit test limits and no credentials from the environment.
pub(crate) fn serve_cli() -> ServeCli {
    ServeCli {
        bind: "127.0.0.1".into(),
        body_limit: 4096,
        timeout: 5,
        max_concurrent: 1,
        session_ttl: 60,
        max_sessions: 8,
        mcp_max_streams: 4,
        ..Default::default()
    }
}

pub(crate) fn trigger(body: Body) -> Request {
    Request::builder()
        .method("POST")
        .uri("/api/trigger")
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .body(body)
        .unwrap()
}

pub(crate) async fn server_state(
    body_limit: usize,
    retained_sessions: bool,
) -> (tempfile::TempDir, Arc<ServerState>) {
    server_state_with(body_limit, retained_sessions, monitor::Access::default()).await
}

pub(crate) async fn server_state_with(
    body_limit: usize,
    retained_sessions: bool,
    monitor_access: monitor::Access,
) -> (tempfile::TempDir, Arc<ServerState>) {
    let home = tempfile::tempdir().unwrap();
    chaos_kern::test_support::bootstrap_sqlite(home.path()).unwrap();
    let config = ConfigBuilder::default()
        .chaos_home(home.path().to_path_buf())
        .fallback_cwd(Some(home.path().to_path_buf()))
        .build()
        .await
        .unwrap();
    let auth = ChaosAuth::from_api_key("test");
    let table = process_table_with_models_provider_and_home(
        auth.clone(),
        config.model_provider.clone(),
        home.path().to_path_buf(),
    );
    let state = Arc::new(ServerState {
        mobile: None,
        config: Arc::new(config),
        process_table: Arc::new(table),
        auth_manager: auth_manager_from_auth_with_home(auth, home.path().to_path_buf()),
        bearer_token: Arc::from("test-token"),
        recovery_token: None,
        semaphore: Arc::new(Semaphore::new(1)),
        max_concurrent: 1,
        timeout: Duration::from_secs(1),
        body_limit,
        monitor: monitor::MonitorState::new(
            monitor_access,
            Arc::new(chaos_kern::mcp_admin::Logins::new(
                home.path().to_path_buf(),
                None,
                None,
            )),
        ),
        sessions: retained_sessions
            .then(|| Arc::new(SessionManager::new(4, Duration::from_secs(60)))),
        #[cfg(feature = "mcpd")]
        mcp: None,
    });
    (home, state)
}

pub(crate) fn counting_body(polls: &Arc<AtomicUsize>) -> Body {
    let polls = polls.clone();
    Body::from_stream(stream::poll_fn(move |_| {
        polls.fetch_add(1, Ordering::SeqCst);
        Poll::Ready(Some(Ok::<_, Infallible>("1234")))
    }))
}

pub(crate) async fn body_bytes(response: Response) -> Bytes {
    response.into_body().collect().await.unwrap().to_bytes()
}

pub(crate) async fn body_json(response: Response) -> serde_json::Value {
    serde_json::from_slice(&body_bytes(response).await).unwrap()
}
