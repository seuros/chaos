use std::sync::atomic::{AtomicUsize, Ordering};

use chaos_argv::Arg0DispatchPaths;
use mcp_host::transport::http::HttpBearerAuthSet;
use rama::http::body::util::BodyExt;
use rama::http::{Body, StatusCode};
use serde_json::{Value, json};

use super::*;
use crate::test_support::{counting_body, serve_cli, server_state};

mod workflow_http;

fn mcp_cli() -> ServeCli {
    ServeCli {
        mcp: true,
        ..serve_cli()
    }
}

fn request(method: &str, token: Option<&str>, body: Body) -> Request {
    let mut request = Request::builder().method(method).uri("/mcp");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    request.body(body).unwrap()
}

fn post(session: Option<&str>, value: Value) -> Request {
    post_as("test-token", session, value)
}

fn post_as(token: &str, session: Option<&str>, value: Value) -> Request {
    let mut request = request(
        "POST",
        Some(token),
        Body::from(serde_json::to_string(&value).unwrap()),
    );
    let headers = request.headers_mut();
    headers.insert("content-type", "application/json".parse().unwrap());
    headers.insert(
        "accept",
        "application/json, text/event-stream".parse().unwrap(),
    );
    if let Some(session) = session {
        headers.insert("mcp-session-id", session.parse().unwrap());
        headers.insert("mcp-protocol-version", "2025-11-25".parse().unwrap());
    }
    request
}

async fn open_session<S>(service: &S, token: &str) -> String
where
    S: Service<Request, Output = Response>,
    S::Error: std::fmt::Debug,
{
    let response = service
        .serve(post_as(token, None, initialize()))
        .await
        .unwrap();
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    answer(response).await;
    let response = service
        .serve(post_as(
            token,
            Some(&session),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    session
}

fn initialize() -> Value {
    json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{
            "protocolVersion":"2025-11-25",
            "capabilities":{},
            "clientInfo":{"name":"httpd-test","version":"1"}
        }
    })
}

async fn answer(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = tokio::time::timeout(Duration::from_secs(5), response.into_body().collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    let text = std::str::from_utf8(&bytes).unwrap();
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .find(|message| message.get("id").is_some())
        .unwrap_or_else(|| serde_json::from_str(text).unwrap())
}

async fn mount() -> (tempfile::TempDir, Arc<crate::ServerState>) {
    let (home, mut state) = server_state(4096, false).await;
    let kernel = chaos_mcpd::build_server(
        state.config.clone(),
        Arg0DispatchPaths {
            alcatraz_exe: std::path::PathBuf::from("/unused-test-alcatraz"),
        },
    )
    .await
    .unwrap();
    Arc::get_mut(&mut state).unwrap().mcp = Some(
        McpEndpoint::new(
            kernel,
            &ServeCli {
                operator_token: Some("operator-token".into()),
                ..mcp_cli()
            },
            "test-token",
            home.path(),
            state.monitor.mcp.logins(),
        )
        .unwrap(),
    );
    (home, state)
}

#[test]
fn plain_mcp_runs_the_control_plane_environment_check() {
    // Plain --mcp serves agents behind the bearer and may carry the operator
    // token, so it gets the same startup check as --sessions.
    assert!(crate::checks_control_plane_environment(&mcp_cli()));
    assert!(crate::checks_control_plane_environment(&ServeCli {
        sessions: true,
        ..serve_cli()
    }));
    assert!(!crate::checks_control_plane_environment(&serve_cli()));
}

#[test]
fn mcp_rejects_invalid_listener_and_operator_settings() {
    assert!(validate_cli(&serve_cli()).is_ok());
    for invalid in [
        ServeCli {
            session_recovery_only: true,
            ..mcp_cli()
        },
        ServeCli {
            mcp_max_streams: 0,
            ..mcp_cli()
        },
        ServeCli {
            operator_token: Some("operator-token".into()),
            ..serve_cli()
        },
        ServeCli {
            operator_token: Some(" ".into()),
            ..mcp_cli()
        },
        ServeCli {
            operator_token: Some("same".into()),
            bearer_token: Some("same".into()),
            ..mcp_cli()
        },
        ServeCli {
            operator_token: Some("same".into()),
            recovery_token: Some("same".into()),
            ..mcp_cli()
        },
        ServeCli {
            mcp_allowed_origin: vec!["https://one.example".into()],
            ..serve_cli()
        },
    ] {
        assert!(validate_cli(&invalid).is_err(), "{invalid:?}");
    }
    for invalid in ["*", "null", "file:///tmp", "https://one.example/path"] {
        let cli = ServeCli {
            mcp_allowed_origin: vec![invalid.into()],
            ..mcp_cli()
        };
        assert!(validate_cli(&cli).is_err(), "{invalid}");
    }
}

#[test]
fn mcp_transport_uses_listener_limits_and_origins() {
    let enabled = ServeCli {
        mcp_allowed_origin: vec!["https://one.example".into(), "https://two.example".into()],
        ..mcp_cli()
    };
    validate_cli(&enabled).expect("valid MCP listener");
    let config = transport_config(&enabled, "test-token").unwrap();
    assert_eq!(config.allowed_origins, enabled.mcp_allowed_origin);
    assert_eq!(config.max_request_body_size, enabled.body_limit);
    assert_eq!(config.max_sessions, enabled.max_sessions);
    assert_eq!(config.max_sse_connections, enabled.mcp_max_streams);
    assert_eq!(
        config.session_timeout,
        Duration::from_secs(enabled.session_ttl)
    );
    assert_eq!(config.request_timeout, Duration::from_secs(enabled.timeout));
    assert!(transport_config(&enabled, "invalid bearer token").is_err());
}

#[tokio::test]
async fn disabled_endpoint_and_nearby_paths_preserve_existing_routes() {
    let (_home, state) = server_state(4096, false).await;
    let service = crate::api::http_service(state);
    for path in ["/mcp", "/mcp/", "/mcp/tools", "/mcpx"] {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            service.serve(request).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        service
            .serve(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn sdk_authenticates_every_method_before_reading_and_rejects_duplicate_headers() {
    let (_home, state) = mount().await;
    let service = crate::api::http_service(state.clone());
    let polls = Arc::new(AtomicUsize::new(0));
    for method in ["POST", "GET", "DELETE", "PATCH", "HEAD"] {
        for token in [None, Some("wrong"), Some("recovery-token")] {
            let response = service
                .serve(request(method, token, counting_body(&polls)))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
            let challenge = match token {
                None => "Bearer",
                Some(_) => "Bearer error=\"invalid_token\"",
            };
            assert_eq!(response.headers()["www-authenticate"], challenge);
        }
    }
    for bearer in ["Basic test-token", "Bearer", "Bearer test-token other"] {
        let mut invalid = request("POST", None, counting_body(&polls));
        invalid
            .headers_mut()
            .insert("authorization", bearer.parse().unwrap());
        assert_eq!(
            service.serve(invalid).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for header in [
        "authorization",
        "origin",
        "content-type",
        "mcp-session-id",
        "mcp-protocol-version",
        "last-event-id",
    ] {
        let mut duplicate = request("POST", Some("test-token"), counting_body(&polls));
        let value = if header == "authorization" {
            "Bearer test-token"
        } else {
            "same"
        };
        duplicate
            .headers_mut()
            .append(header, value.parse().unwrap());
        duplicate
            .headers_mut()
            .append(header, value.parse().unwrap());
        assert_eq!(
            service.serve(duplicate).await.unwrap().status(),
            StatusCode::BAD_REQUEST,
            "{header}"
        );
    }
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    assert_eq!(
        service
            .serve(request("PATCH", Some("test-token"), Body::empty()))
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    state.shutdown_sessions().await;
}

#[tokio::test]
async fn shared_post_ingress_rejects_unread_bodies_but_keeps_controls_available() {
    let (_home, state) = mount().await;
    let service = crate::api::http_service(state.clone());
    let initialized = service.serve(post(None, initialize())).await.unwrap();
    let session = initialized.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    // The response still owns its unread SSE body, but not the ingress permit.
    assert_eq!(state.semaphore.available_permits(), 1);
    answer(initialized).await;

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(rama::futures::stream::once(async move {
        let _ = started_tx.send(());
        resume_rx.await.unwrap();
        Ok::<_, std::convert::Infallible>(serde_json::to_string(&initialize()).unwrap())
    }));
    let mut stalled = post(None, initialize());
    *stalled.body_mut() = body;
    let ingress_service = service.clone();
    let ingress = tokio::spawn(async move { ingress_service.serve(stalled).await.unwrap() });
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.semaphore.available_permits(), 0);

    let polls = Arc::new(AtomicUsize::new(0));
    let mut saturated = post(None, initialize());
    *saturated.body_mut() = counting_body(&polls);
    assert_eq!(
        service.serve(saturated).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let trigger = Request::builder()
        .method("POST")
        .uri("/api/trigger")
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .body(counting_body(&polls))
        .unwrap();
    assert_eq!(
        service.serve(trigger).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    for (path, expected) in [
        ("/api/health", StatusCode::OK),
        ("/monitor", StatusCode::OK),
        ("/api/trigger", StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(
            service
                .serve(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    let mut get = request("GET", Some("test-token"), Body::empty());
    get.headers_mut()
        .insert("mcp-session-id", session.parse().unwrap());
    get.headers_mut()
        .insert("accept", "text/event-stream".parse().unwrap());
    let stream = service.serve(get).await.unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    drop(stream);
    let mut delete = request("DELETE", Some("test-token"), Body::empty());
    delete
        .headers_mut()
        .insert("mcp-session-id", session.parse().unwrap());
    assert_eq!(
        service.serve(delete).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );

    resume_tx.send(()).unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), ingress)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.semaphore.available_permits(), 1);
    answer(response).await;
    state.shutdown_sessions().await;
}

#[tokio::test]
async fn origins_preflight_body_and_protocol_admission_stay_with_sdk() {
    let (_home, state) = mount().await;
    let endpoint = state.mcp.as_ref().unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    for method in ["OPTIONS", "POST", "GET", "DELETE"] {
        let mut denied = request(method, Some("test-token"), counting_body(&polls));
        denied
            .headers_mut()
            .insert("origin", "https://untrusted.example".parse().unwrap());
        assert_eq!(
            endpoint.handle(denied).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    let mut preflight = request("OPTIONS", None, Body::empty());
    preflight
        .headers_mut()
        .insert("origin", "http://localhost:8080".parse().unwrap());
    preflight
        .headers_mut()
        .insert("access-control-request-method", "POST".parse().unwrap());
    let response = endpoint.handle(preflight).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        "http://localhost:8080"
    );
    let mut bad_media = post(None, initialize());
    bad_media
        .headers_mut()
        .insert("content-type", "text/plain".parse().unwrap());
    assert_eq!(
        endpoint.handle(bad_media).await.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    let mut bad_accept = post(None, initialize());
    bad_accept
        .headers_mut()
        .insert("accept", "application/json".parse().unwrap());
    assert_eq!(
        endpoint.handle(bad_accept).await.status(),
        StatusCode::NOT_ACCEPTABLE
    );
    let mut oversized = post(None, initialize());
    *oversized.body_mut() = Body::from("x".repeat(4097));
    assert_eq!(
        endpoint.handle(oversized).await.status(),
        StatusCode::BAD_REQUEST
    );
    state.shutdown_sessions().await;
}

#[tokio::test]
async fn authenticated_factory_lists_tools_resources_tasks_and_independent_sessions() {
    let (_home, state) = mount().await;
    let service = crate::api::http_service(state.clone());
    let mut ids = Vec::new();
    for _ in 0..2 {
        let response = service.serve(post(None, initialize())).await.unwrap();
        let session = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let initialized = answer(response).await;
        assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
        assert!(initialized["result"]["capabilities"]["tasks"].is_object());
        let response = service
            .serve(post(
                Some(&session),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        for (method, key) in [
            ("tools/list", "tools"),
            ("resources/list", "resources"),
            ("tasks/list", "tasks"),
        ] {
            let response = service
                .serve(post(
                    Some(&session),
                    json!({"jsonrpc":"2.0","id":2,"method":method}),
                ))
                .await
                .unwrap();
            let result = answer(response).await;
            assert!(result.get("error").is_none(), "{result}");
            assert!(result["result"][key].is_array(), "{result}");
            if key != "tasks" {
                assert!(!result["result"][key].as_array().unwrap().is_empty());
            }
        }
        ids.push(session);
    }
    assert_ne!(ids[0], ids[1]);

    // The operator trust and import tools are listed, but only the operator token's
    // principal reaches them through the real transport.
    let response = service
        .serve(post(
            Some(&ids[0]),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}),
        ))
        .await
        .unwrap();
    let tools = answer(response).await["result"]["tools"].clone();
    for name in [
        "trust_list",
        "trust_show",
        "trust_set",
        "trust_export",
        "trust_plan",
        "trust_apply",
        "mcp_list",
        "mcp_login",
        "mcp_login_complete",
        "mcp_login_status",
        "mcp_login_cancel",
        "mcp_logout",
        "mcp_set_enabled",
        "mcp_remove",
        "import_capabilities",
        "import_session_status",
        "import_session_append",
        "import_memory",
        "recall_reindex",
    ] {
        assert!(
            tools
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name),
            "{name} missing from {tools}"
        );
    }
    let response = service
        .serve(post(
            Some(&ids[0]),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call",
                   "params":{"name":"trust_list","arguments":{}}}),
        ))
        .await
        .unwrap();
    let refused = answer(response).await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let operator = open_session(&service, "operator-token").await;
    let response = service
        .serve(post_as(
            "operator-token",
            Some(&operator),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call",
                   "params":{"name":"trust_list","arguments":{}}}),
        ))
        .await
        .unwrap();
    let listed = answer(response).await;
    assert!(listed.get("error").is_none(), "{listed}");
    assert_ne!(listed["result"]["isError"], true, "{listed}");
    assert!(
        listed["result"]["structuredContent"]["entries"].is_array(),
        "{listed}"
    );
    let response = service
        .serve(post(
            Some(&ids[0]),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call",
                   "params":{"name":"mcp_list","arguments":{}}}),
        ))
        .await
        .unwrap();
    let refused = answer(response).await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let response = service
        .serve(post_as(
            "operator-token",
            Some(&operator),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call",
                   "params":{"name":"mcp_list","arguments":{}}}),
        ))
        .await
        .unwrap();
    let listed = answer(response).await;
    assert_ne!(listed["result"]["isError"], true, "{listed}");
    assert!(
        listed["result"]["structuredContent"]["servers"].is_array(),
        "{listed}"
    );

    let endpoint = state.mcp.as_ref().unwrap();
    let sessions = endpoint.sessions.clone();
    assert_eq!(sessions.session_count(), 3);
    let mut owners: Vec<_> = sessions
        .sessions()
        .into_iter()
        .map(|session| session.owner.unwrap().subject)
        .collect();
    owners.sort();
    assert_eq!(owners, ["chaos-client", "chaos-client", "chaos-operator"]);
    let mut delete = request("DELETE", Some("test-token"), Body::empty());
    delete
        .headers_mut()
        .insert("mcp-session-id", ids[0].parse().unwrap());
    assert_eq!(
        service.serve(delete).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(sessions.session_count(), 2);
    let response = service
        .serve(post(
            Some(&ids[1]),
            json!({"jsonrpc":"2.0","id":3,"method":"tasks/list"}),
        ))
        .await
        .unwrap();
    assert!(answer(response).await["result"]["tasks"].is_array());
    state.shutdown_sessions().await;
    assert_eq!(sessions.session_count(), 0);
    assert_eq!(
        service
            .serve(post(None, initialize()))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn sdk_pins_principal_to_session_and_explicit_nonlocal_origin() {
    // Production has one operator credential, not a multi-user product. This
    // fixture proves the delegated SDK path still enforces principal pinning.
    let cli = ServeCli {
        bind: "0.0.0.0".into(),
        mcp_allowed_origin: vec!["https://operator.example".into()],
        ..mcp_cli()
    };
    let mut config = transport_config(&cli, "test-token").unwrap();
    config.bearer_auth = Some(
        HttpBearerAuthSet::new([
            HttpBearerAuthConfig::new("test-token", "owner").unwrap(),
            HttpBearerAuthConfig::new("other-token", "other").unwrap(),
        ])
        .unwrap(),
    );
    let service = McpHttpService::new(
        Arc::new(mcp_host::Server::builder("pinning-test", "1").build()),
        config,
    )
    .unwrap();
    let response = service.handle(post(None, initialize())).await;
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    answer(response).await;
    for method in ["GET", "DELETE", "POST"] {
        let mut wrong_owner = if method == "POST" {
            post(
                Some(&session),
                json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            )
        } else {
            let mut request = request(method, None, Body::empty());
            request
                .headers_mut()
                .insert("mcp-session-id", session.parse().unwrap());
            request
        };
        wrong_owner
            .headers_mut()
            .insert("authorization", "Bearer other-token".parse().unwrap());
        if method == "GET" {
            wrong_owner
                .headers_mut()
                .insert("accept", "text/event-stream".parse().unwrap());
        }
        assert_eq!(
            service.handle(wrong_owner).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    for (origin, expected) in [
        ("https://operator.example", StatusCode::NO_CONTENT),
        ("http://localhost:8080", StatusCode::FORBIDDEN),
    ] {
        let mut preflight = request("OPTIONS", None, Body::empty());
        preflight
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        assert_eq!(service.handle(preflight).await.status(), expected);
    }
}

#[tokio::test]
async fn sdk_bounds_sessions_and_streams_without_treating_disconnect_as_delete() {
    let config = transport_config(
        &ServeCli {
            mcp_max_streams: 1,
            max_sessions: 1,
            ..mcp_cli()
        },
        "test-token",
    )
    .unwrap();
    let service = McpHttpService::new(
        Arc::new(mcp_host::Server::builder("bounded-test", "1").build()),
        config,
    )
    .unwrap();
    let response = service.handle(post(None, initialize())).await;
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    answer(response).await;
    let get = || {
        let mut request = request("GET", Some("test-token"), Body::empty());
        request
            .headers_mut()
            .insert("accept", "text/event-stream".parse().unwrap());
        request
            .headers_mut()
            .insert("mcp-session-id", session.parse().unwrap());
        request
    };
    let stream = service.handle(get()).await;
    assert_eq!(stream.status(), StatusCode::OK);
    assert_eq!(
        service.handle(get()).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        service.handle(post(None, initialize())).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(stream);
    assert_eq!(service.session_handle().session_count(), 1);
    let reconnected = service.handle(get()).await;
    assert_eq!(reconnected.status(), StatusCode::OK);
}

#[tokio::test]
async fn operator_tools_are_absent_without_an_operator_token() {
    let (home, mut state) = server_state(4096, false).await;
    let kernel = chaos_mcpd::build_server(
        state.config.clone(),
        Arg0DispatchPaths {
            alcatraz_exe: std::path::PathBuf::from("/unused-test-alcatraz"),
        },
    )
    .await
    .unwrap();
    Arc::get_mut(&mut state).unwrap().mcp = Some(
        McpEndpoint::new(
            kernel,
            &mcp_cli(),
            "test-token",
            home.path(),
            state.monitor.mcp.logins(),
        )
        .unwrap(),
    );
    let service = crate::api::http_service(state.clone());
    let session = open_session(&service, "test-token").await;
    let response = service
        .serve(post(
            Some(&session),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ))
        .await
        .unwrap();
    let tools = answer(response).await["result"]["tools"].clone();
    assert!(
        !tools
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"].as_str().unwrap().starts_with("trust_")),
        "{tools}"
    );
    for operator_only in [
        "mcp_list",
        "mcp_login",
        "mcp_login_complete",
        "mcp_login_status",
        "mcp_login_cancel",
        "mcp_logout",
        "mcp_set_enabled",
        "mcp_remove",
    ] {
        assert!(
            !tools
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == operator_only),
            "{operator_only} in {tools}"
        );
    }
    state.shutdown_sessions().await;
}
