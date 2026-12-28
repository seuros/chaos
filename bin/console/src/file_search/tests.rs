use super::*;

#[test]
fn reporter_rejects_superseded_queries() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let manager = FileSearchManager::new(PathBuf::new(), AppEventSender::new(tx));
    manager.state.lock().unwrap().latest_query = "main".into();
    let reporter = TuiSessionReporter {
        state: Arc::downgrade(&manager.state),
        app_tx: manager.app_tx.clone(),
        session_token: 0,
    };
    for query in ["ma", "main"] {
        reporter.send_snapshot(file_search::FileSearchSnapshot {
            query: query.into(),
            ..Default::default()
        });
    }
    let AppEvent::FileSearchResult { query, .. } = rx.try_recv().unwrap() else {
        panic!("expected a search result");
    };
    assert_eq!(query, "main");
    assert!(rx.is_empty());
}

#[tokio::test]
async fn dropping_manager_stops_active_worker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let dir = tempfile::tempdir().unwrap();
    let manager = FileSearchManager::new(dir.path().into(), AppEventSender::new(tx));
    manager.on_user_query("main".into());
    assert!(manager.state.lock().unwrap().session.is_some());
    drop(manager);
    tokio::time::timeout(Duration::from_secs(5), async {
        while rx.recv().await.is_some() {}
    })
    .await
    .expect("worker retained the app sender");
}
