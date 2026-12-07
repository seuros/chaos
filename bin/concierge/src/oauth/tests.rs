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
