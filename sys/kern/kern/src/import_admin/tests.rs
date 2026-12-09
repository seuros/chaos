use super::*;
use chaos_ipc::models::{ContentItem, ResponseItem};
use pretty_assertions::assert_eq;

fn ts(value: &str) -> jiff::Timestamp {
    value.parse().unwrap()
}

fn header(cwd: &Path) -> SessionHeader {
    SessionHeader {
        process_id: ProcessId::new(),
        parent: None,
        origin: Origin {
            agent: "claude-code".to_string(),
            version: "2.1.332".to_string(),
        },
        cwd: cwd.to_path_buf(),
        created_at: ts("2026-12-01T10:00:00Z"),
        title: Some("Port the importer".to_string()),
        model_provider: Some("anthropic".to_string()),
    }
}

fn user(text: &str) -> Item {
    Item::User {
        timestamp: ts("2026-12-01T10:00:01Z"),
        parts: vec![Part::Text {
            text: text.to_string(),
        }],
    }
}

fn assistant(text: &str) -> Item {
    Item::Assistant {
        timestamp: ts("2026-12-01T10:00:02Z"),
        text: text.to_string(),
    }
}

async fn sqlite_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    crate::test_support::bootstrap_sqlite(home.path()).unwrap();
    home
}

#[test]
fn items_map_onto_response_items() {
    let call = Item::ToolCall {
        timestamp: ts("2026-12-01T10:00:00Z"),
        call_id: "toolu_1".to_string(),
        name: "Bash".to_string(),
        arguments: serde_json::json!({"command": "ls"}),
    };
    let RolloutItem::ResponseItem(ResponseItem::FunctionCall {
        name, arguments, ..
    }) = call.into_rollout()
    else {
        panic!("a tool call is a function call");
    };
    assert_eq!(name, "Bash");
    assert_eq!(arguments, r#"{"command":"ls"}"#);

    let failed = Item::ToolResult {
        timestamp: ts("2026-12-01T10:00:00Z"),
        call_id: "toolu_1".to_string(),
        output: ToolOutput::Text("denied".to_string()),
        is_error: true,
    };
    let RolloutItem::ResponseItem(ResponseItem::FunctionCallOutput { output, .. }) =
        failed.into_rollout()
    else {
        panic!("a tool result is a function call output");
    };
    assert_eq!(output.success, Some(false));

    let thinking = Item::Reasoning {
        timestamp: ts("2026-12-01T10:00:00Z"),
        text: "hmm".to_string(),
        signature: Some("sig".to_string()),
    };
    let RolloutItem::ResponseItem(ResponseItem::Reasoning {
        encrypted_content, ..
    }) = thinking.into_rollout()
    else {
        panic!("reasoning stays reasoning");
    };
    assert_eq!(encrypted_content.as_deref(), Some("sig"));

    let image = Item::User {
        timestamp: ts("2026-12-01T10:00:00Z"),
        parts: vec![Part::Image {
            media_type: "image/png".to_string(),
            data: "AAAA".to_string(),
        }],
    };
    let RolloutItem::ResponseItem(ResponseItem::Message { content, .. }) = image.into_rollout()
    else {
        panic!("a user item is a message");
    };
    assert_eq!(
        content,
        vec![ContentItem::InputImage {
            image_url: "data:image/png;base64,AAAA".to_string()
        }]
    );
}

#[test]
fn unknown_fields_and_kinds_are_refused() {
    let extra = serde_json::json!({
        "kind": "assistant", "timestamp": "2026-12-01T10:00:00Z", "text": "hi", "mood": "smug"
    });
    assert!(serde_json::from_value::<Item>(extra).is_err());
    let unknown = serde_json::json!({"kind": "telepathy", "timestamp": "2026-12-01T10:00:00Z"});
    assert!(serde_json::from_value::<Item>(unknown).is_err());
}

#[tokio::test]
async fn another_format_is_refused() {
    let home = sqlite_home().await;
    let err = session_status(home.path(), "chaos-import/v0", ProcessId::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains(FORMAT), "{err}");
}

#[tokio::test]
async fn batches_append_in_order_and_resume() -> anyhow::Result<()> {
    let home = sqlite_home().await;
    append_in_order_and_resume(home.path()).await
}

#[tokio::test]
async fn batches_append_in_order_and_resume_on_postgres() -> anyhow::Result<()> {
    if std::env::var("TEST_DATABASE_URL").is_ok_and(|url| !url.trim().is_empty()) {
        let home = tempfile::tempdir()?;
        crate::user_settings::set_bootstrap(home.path(), "storage_url", "env:TEST_DATABASE_URL")?;
        append_in_order_and_resume(home.path()).await
    } else {
        tracing::warn!("skipping postgres import test; TEST_DATABASE_URL not set");
        Ok(())
    }
}

async fn append_in_order_and_resume(home: &Path) -> anyhow::Result<()> {
    let cwd = tempfile::tempdir()?;
    let header = header(cwd.path());
    let id = header.process_id;

    assert_eq!(
        session_status(home, FORMAT, id).await?,
        SessionStatus {
            exists: false,
            next_index: 0
        }
    );

    let after_first = append_session(
        home,
        FORMAT,
        header.clone(),
        0,
        vec![user("ship it"), assistant("shipped")],
    )
    .await?;
    assert_eq!(after_first.next_index, 2);

    // A replayed first batch is refused with where the journal really stands.
    let replay = append_session(home, FORMAT, header.clone(), 0, vec![user("ship it")])
        .await
        .unwrap_err();
    assert!(
        replay.to_string().contains("continues at index 2"),
        "{replay}"
    );

    let gap = append_session(home, FORMAT, header.clone(), 5, vec![user("later")])
        .await
        .unwrap_err();
    assert!(gap.to_string().contains("continues at index 2"), "{gap}");

    let done = append_session(home, FORMAT, header.clone(), 2, vec![user("again")]).await?;
    assert_eq!(done.next_index, 3);

    let db = crate::user_settings::open(home).await?;
    let process = db.get_process(id).await?.expect("imported process row");
    assert_eq!(process.source, "imported");
    assert_eq!(process.title, "Port the importer");
    assert_eq!(process.first_user_message.as_deref(), Some("ship it"));
    assert_eq!(process.created_at, header.created_at);
    Ok(())
}

#[tokio::test]
async fn a_subagent_is_a_child_of_its_session() -> anyhow::Result<()> {
    let home = sqlite_home().await;
    let cwd = tempfile::tempdir()?;
    let parent = header(cwd.path());
    append_session(home.path(), FORMAT, parent.clone(), 0, vec![user("go")]).await?;
    let mut child = header(cwd.path());
    child.parent = Some(Parent {
        process_id: parent.process_id,
        depth: 1,
    });
    append_session(home.path(), FORMAT, child.clone(), 0, vec![user("look")]).await?;

    let db = crate::user_settings::open(home.path()).await?;
    let row = db.get_process(child.process_id).await?.expect("child row");
    assert!(
        row.source.contains(&parent.process_id.to_string()),
        "{}",
        row.source
    );
    Ok(())
}

#[tokio::test]
async fn memory_needs_a_known_project_or_a_workspace() {
    let home = sqlite_home().await;
    let cwd = tempfile::tempdir().unwrap();
    let memory = Memory {
        cwd: cwd.path().to_path_buf(),
        id: "note".to_string(),
        content: "remember the milk".to_string(),
        metadata: serde_json::Map::new(),
        sources: Vec::new(),
    };
    let err = import_memory(home.path(), FORMAT, None, memory)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("pass a workspace"), "{err:#}");
}

#[tokio::test]
async fn a_memory_gets_its_own_directory_whatever_the_order() -> anyhow::Result<()> {
    let home = sqlite_home().await;
    let db = crate::user_settings::open(home.path()).await?;
    let workspace = db.planning_create_workspace("imports").await?;
    let parent = tempfile::tempdir()?;
    let child = parent.path().join("child");
    std::fs::create_dir(&child)?;
    let project = |cwd: PathBuf| {
        let db = &db;
        let workspace = workspace.id.clone();
        async move {
            let (checkout, registered) = project_for(db, "install", &cwd, Some(&workspace)).await?;
            anyhow::Ok((checkout.project_id, registered))
        }
    };

    let (outer, registered) = project(parent.path().to_path_buf()).await?;
    assert!(registered);
    let (inner, registered) = project(child.clone()).await?;
    assert!(registered);
    assert_ne!(inner, outer);
    assert_eq!(project(child).await?, (inner, false));
    assert_eq!(project(parent.path().to_path_buf()).await?, (outer, false));

    let err = project_for(&db, "install", Path::new("/"), Some(&workspace.id))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("home directory"), "{err:#}");
    Ok(())
}
