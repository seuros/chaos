use pretty_assertions::assert_eq;

use super::*;

fn credentials(url: &str) -> StoredCredentials {
    serde_json::from_value(serde_json::json!({
        "url": url,
        "client": {
            "server": {
                "issuer": "https://auth.example",
                "authorization_endpoint": "https://auth.example/authorize",
                "token_endpoint": "https://auth.example/token",
            },
            "credentials": {"client_id": "client-1"},
            "resource": url,
        },
        "tokens": {"access_token": "access-1", "refresh_token": "refresh-1"},
    }))
    .unwrap()
}

#[tokio::test]
async fn stored_credentials_belong_to_one_url() {
    chaos_vault::testing::isolate();
    let home = tempfile::tempdir().unwrap();
    let url = "https://mcp.example/mcp";

    save(home.path(), "docs", &credentials(url)).unwrap();

    let loaded = load(home.path(), "docs", url).unwrap().unwrap();
    assert_eq!(loaded.tokens.access_token, "access-1");
    assert_eq!(loaded.client.credentials.client_id, "client-1");
    assert!(
        load(home.path(), "docs", "https://elsewhere.example/mcp")
            .unwrap()
            .is_none()
    );
    assert!(load(home.path(), "other", url).unwrap().is_none());
    let first = authorizer(home.path(), "docs", url).unwrap().unwrap();
    let second = authorizer(home.path(), "docs", url).unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    save(home.path(), "docs", &credentials(url)).unwrap();
    let after_login = authorizer(home.path(), "docs", url).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&first, &after_login));

    assert!(delete(home.path(), "docs").unwrap());
    assert!(!delete(home.path(), "docs").unwrap());
    assert!(load(home.path(), "docs", url).unwrap().is_none());
    assert!(authorizer(home.path(), "docs", url).unwrap().is_none());
}

#[tokio::test]
async fn refreshes_take_turns_through_the_home_lock() {
    let home = tempfile::tempdir().unwrap();
    let url = "https://mcp.example/mcp";
    let store = |name: &str| VaultTokenStore {
        home: home.path().to_path_buf(),
        name: name.to_owned(),
        url: url.to_owned(),
        client: credentials(url).client,
    };
    let (first, second) = (store("docs"), store("other"));

    let held = first.lock().await;
    let waiting = tokio::time::timeout(Duration::from_millis(200), second.lock()).await;
    assert!(waiting.is_err(), "a second refresh waits for the first");
    drop(held);
    tokio::time::timeout(Duration::from_secs(5), second.lock())
        .await
        .expect("the lock is free once the first refresh is done");
}

/// An MCP server whose authorization server takes metadata documents when
/// `cimd` is set; `registrations` is how many registrations it expects.
async fn authorization_server(cimd: bool, registrations: u64) -> wiremock::MockServer {
    use wiremock::Mock;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let server = wiremock::MockServer::start().await;
    let origin = server.uri();
    let mount_metadata = async |route: &str, body: serde_json::Value| {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    };
    mount_metadata(
        "/.well-known/oauth-protected-resource/mcp",
        serde_json::json!({
            "resource": format!("{origin}/mcp"),
            "authorization_servers": [origin],
        }),
    )
    .await;
    mount_metadata(
        "/.well-known/oauth-authorization-server",
        serde_json::json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "code_challenge_methods_supported": ["S256"],
            "client_id_metadata_document_supported": cimd,
        }),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(serde_json::json!({"client_id": "registered"})),
        )
        .expect(registrations)
        .mount(&server)
        .await;
    server
}

async fn client_id(server: &wiremock::MockServer, callback_url: Option<&str>) -> String {
    let pending = begin_login(LoginRequest {
        server_name: "docs".into(),
        url: format!("{}/mcp", server.uri()),
        callback_url: callback_url.map(str::to_owned),
        ..LoginRequest::default()
    })
    .await
    .unwrap();
    pending
        .authorization_url()
        .query_pairs()
        .find(|(key, _)| key == "client_id")
        .unwrap()
        .1
        .into_owned()
}

#[tokio::test]
async fn servers_taking_metadata_documents_need_no_registration() {
    let server = authorization_server(true, 0).await;
    assert_eq!(client_id(&server, None).await, DEFAULT_CLIENT_METADATA_URL);
}

#[tokio::test]
async fn other_servers_and_custom_redirects_still_register() {
    let server = authorization_server(false, 1).await;
    assert_eq!(client_id(&server, None).await, "registered");

    let server = authorization_server(true, 1).await;
    let tunnel = Some("https://serve.example/callback");
    assert_eq!(
        client_id(&server, tunnel).await,
        "registered",
        "the default document does not list this redirect"
    );
}
