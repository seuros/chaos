use std::collections::HashMap;

use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::*;
use crate::mcp_admin::login::LoginState;

async fn sqlite_home() -> tempfile::TempDir {
    chaos_vault::testing::isolate();
    let home = tempfile::tempdir().unwrap();
    crate::test_support::bootstrap_sqlite(home.path()).unwrap();
    home
}

fn postgres_home() -> Option<tempfile::TempDir> {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())?;
    chaos_vault::testing::isolate();
    let home = tempfile::tempdir().unwrap();
    crate::user_settings::set_bootstrap(home.path(), "storage_url", "env:TEST_DATABASE_URL")
        .unwrap();
    Some(home)
}

async fn add(home: &Path, name: &str, config: serde_json::Value) {
    let config: McpServerConfig = serde_json::from_value(config).unwrap();
    crate::config::upsert_global_mcp_server(home, name, &config)
        .await
        .unwrap();
}

/// The MCP server events recorded for `server`, oldest first.
async fn events(home: &Path, server: &str) -> Vec<(String, String)> {
    let query = "SELECT event, subject FROM configuration_events \
                 WHERE event LIKE 'mcp_server_%' ORDER BY id";
    let rows: Vec<(String, String)> = match registry(home).await.unwrap() {
        chaos_proc::RuntimeDbHandle::Sqlite(runtime) => sqlx::query_as(query)
            .fetch_all(runtime.pool())
            .await
            .unwrap(),
        chaos_proc::RuntimeDbHandle::Postgres(_) => {
            let url = std::env::var("TEST_DATABASE_URL").unwrap();
            sqlx::query_as(query)
                .fetch_all(&sqlx::PgPool::connect(&url).await.unwrap())
                .await
                .unwrap()
        }
    };
    rows.into_iter()
        .filter_map(|(event, subject)| {
            let subject: serde_json::Value = serde_json::from_str(&subject).unwrap();
            (subject["server"] == server)
                .then(|| (event, subject["actor"].as_str().unwrap().to_owned()))
        })
        .collect()
}

async fn next_change(changes: &mut broadcast::Receiver<ChangeEvent>, home: &Path) -> McpChange {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), changes.recv())
            .await
            .expect("a change is published")
            .unwrap();
        if event.home == home {
            return event.change;
        }
    }
}

use std::time::Duration;

/// The shared Postgres keeps rows across runs, so each run names its own server.
async fn registry_changes_are_audited_and_published(home: &Path) {
    let name = format!("docs-{}", uuid::Uuid::new_v4().simple());
    let name = name.as_str();
    let mut changes = CHANGES.subscribe();
    add(home, name, json!({"command": "docs-server"})).await;

    let entry = set_enabled(home, name, false, "op:alice").await.unwrap();
    assert!(!entry.enabled);
    assert_eq!(next_change(&mut changes, home).await, McpChange::Registry);
    let listed = list(home).await.unwrap();
    let listed = listed.iter().find(|entry| entry.name == name).unwrap();
    assert_eq!(listed.transport, "stdio");
    assert!(!listed.enabled);

    set_enabled(home, name, false, "op:alice").await.unwrap();
    assert!(remove(home, name, "op:bob").await.unwrap());
    assert_eq!(next_change(&mut changes, home).await, McpChange::Registry);
    assert!(!remove(home, name, "op:bob").await.unwrap());
    assert!(set_enabled(home, name, true, "op:alice").await.is_err());
    assert!(
        list(home)
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.name != name)
    );

    assert_eq!(
        events(home, name).await,
        [
            ("mcp_server_disabled", "op:alice"),
            ("mcp_server_removed", "op:bob")
        ]
        .map(|(event, actor)| (event.to_owned(), actor.to_owned()))
    );
}

#[tokio::test]
async fn enable_disable_and_remove_are_audited_and_reach_sessions() {
    let home = sqlite_home().await;
    registry_changes_are_audited_and_published(home.path()).await;
}

#[tokio::test]
async fn enable_disable_and_remove_work_on_postgres() {
    let Some(home) = postgres_home() else {
        tracing::warn!("skipping postgres MCP audit test; TEST_DATABASE_URL not set");
        return;
    };
    registry_changes_are_audited_and_published(home.path()).await;
}

/// An authorization server and MCP resource at one origin.
async fn oauth_server() -> MockServer {
    let server = MockServer::start().await;
    let origin = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": format!("{origin}/mcp"),
            "authorization_servers": [origin],
            "scopes_supported": ["mcp"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "code_challenge_methods_supported": ["S256"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"client_id": "client-1"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "access-1",
            "refresh_token": "refresh-1",
            "expires_in": 3600,
        })))
        .mount(&server)
        .await;
    server
}

fn query(url: &str) -> HashMap<String, String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

/// What a browser does after approval: follow the redirect.
async fn browser_returns(redirect: &str) -> String {
    let url = url::Url::parse(redirect).unwrap();
    let address = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
    let target = &redirect[redirect.find(url.path()).unwrap()..];
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

async fn settled(logins: &Logins, login_id: &str) -> LoginStatus {
    for _ in 0..100 {
        let status = logins.status(login_id).unwrap();
        if status.state != LoginState::Pending {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("login {login_id} never settled");
}

#[tokio::test]
async fn a_login_settles_once_by_browser_paste_or_cancel() {
    let home = sqlite_home().await;
    let server = oauth_server().await;
    let url = format!("{}/mcp", server.uri());
    add(home.path(), "play", json!({"url": url})).await;
    let logins = Logins::new(home.path().to_path_buf(), None, None);
    let mut changes = CHANGES.subscribe();

    // The browser reaches the loopback listener.
    let first = logins.start("play", None, "op:alice").await.unwrap();
    assert_eq!(first.state, LoginState::Pending);
    let params = query(&first.authorization_url);
    assert_eq!(params["scope"], "mcp");
    let page = browser_returns(&format!(
        "{}?code=code-1&state={}",
        params["redirect_uri"], params["state"]
    ))
    .await;
    assert!(page.contains("Authorization complete"));
    assert_eq!(
        settled(&logins, &first.login_id).await.state,
        LoginState::Succeeded
    );
    assert_eq!(
        next_change(&mut changes, home.path()).await,
        McpChange::Credentials("play".into())
    );
    let stored = oauth::load(home.path(), "play", &url).unwrap().unwrap();
    assert_eq!(stored.tokens.access_token, "access-1");

    // The redirect is pasted back; a forged one fails the login.
    let pasted = logins.start("play", None, "op:alice").await.unwrap();
    let params = query(&pasted.authorization_url);
    let status = logins
        .complete(
            &pasted.login_id,
            &format!(
                "{}?code=code-2&state={}",
                params["redirect_uri"], params["state"]
            ),
        )
        .await
        .unwrap();
    assert_eq!(status.state, LoginState::Succeeded);
    let forged = logins.start("play", None, "op:alice").await.unwrap();
    let status = logins
        .complete(
            &forged.login_id,
            "http://127.0.0.1:1/callback?code=c&state=nope",
        )
        .await
        .unwrap();
    assert_eq!(status.state, LoginState::Failed);
    assert!(status.error.unwrap().contains("state"));

    // A new login replaces a pending one; cancelled logins stay cancelled.
    let stale = logins.start("play", None, "op:alice").await.unwrap();
    let fresh = logins.start("play", None, "op:alice").await.unwrap();
    assert_eq!(
        logins.status(&stale.login_id).unwrap().state,
        LoginState::Cancelled
    );
    assert_eq!(
        logins.cancel(&fresh.login_id).await.unwrap().state,
        LoginState::Cancelled
    );
    let params = query(&fresh.authorization_url);
    let late = logins
        .complete(
            &fresh.login_id,
            &format!(
                "{}?code=c&state={}",
                params["redirect_uri"], params["state"]
            ),
        )
        .await
        .unwrap();
    assert_eq!(late.state, LoginState::Cancelled);

    assert!(logout(home.path(), "play", "op:bob").await.unwrap());
    assert!(!logout(home.path(), "play", "op:bob").await.unwrap());
    assert!(oauth::load(home.path(), "play", &url).unwrap().is_none());
    assert_eq!(
        events(home.path(), "play").await,
        [
            ("mcp_server_logged_in", "op:alice"),
            ("mcp_server_logged_in", "op:alice"),
            ("mcp_server_logged_out", "op:bob"),
        ]
        .map(|(event, actor)| (event.to_owned(), actor.to_owned()))
    );
}
