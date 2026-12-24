use chaos_ipc::approvals::ElicitationRequest;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::EventMsg;
use chaos_mcp_runtime::ElicitationAction;
use chaos_mcp_runtime::ElicitationResponse;
use serde_json::Value;
use serde_json::json;

use crate::chaos::Session;
use crate::chaos::TurnContext;
use crate::chaos::built_tools;
use crate::tools::context::ToolPayload;
use crate::tools::groups;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::router::ToolCall;
use crate::user_documents;
use crate::user_documents::DocumentKind;

use super::*;

const COUNT_LINES: &str = r#"chaos.tool({
  name = "lua_count", description = "Count lines", calls = { "read_file" },
  input_schema = { type = "object", properties = { path = { type = "string" } } },
  handler = function(args)
    local ok, file = pcall(chaos.call, "read_file", { file_path = args.path })
    if not ok then return "refused: " .. tostring(file) end
    local _, lines = file.text:gsub("needle", "")
    return { found = lines }
  end })"#;

struct Fixture {
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    events: async_channel::Receiver<Event>,
    home: tempfile::TempDir,
}

impl Fixture {
    async fn new(enabled: &[&str], policy: ApprovalPolicy) -> anyhow::Result<Self> {
        Self::with_script(enabled, policy, "").await
    }

    async fn with_script(
        enabled: &[&str],
        policy: ApprovalPolicy,
        script: &str,
    ) -> anyhow::Result<Self> {
        let home = tempfile::tempdir()?;
        crate::test_support::bootstrap_sqlite(home.path())?;
        let (mut session, mut turn, events) =
            crate::chaos::make_session_and_context_with_rx().await;
        let services = &mut Arc::get_mut(&mut session).expect("unshared").services;
        services.halluacinate = Some(chaos_halluacinate::spawn(
            chaos_halluacinate::SessionInfo {
                session_id: "session".into(),
                cwd: home.path().to_string_lossy().into_owned(),
                provider: "test".into(),
                user_scripts: vec![chaos_halluacinate::ScriptSource {
                    name: "user".into(),
                    source: script.into(),
                }],
                project_scripts_enabled: false,
            },
        )?);
        services.tool_group_catalog.set_groups_enabled(
            &services.tool_group_state,
            enabled.iter().copied(),
            true,
        )?;
        let context = Arc::get_mut(&mut turn).expect("unshared");
        Arc::make_mut(&mut context.config).chaos_home = home.path().into();
        context.approval_policy = chaos_sysctl::Constrained::allow_any(policy);
        session.permission_actor.register_turn(&turn).await?;
        *session.active_turn.lock().await = Some(crate::state::ActiveTurn::default());
        Ok(Self {
            session,
            turn,
            events,
            home,
        })
    }

    async fn stored(&self) -> anyhow::Result<Vec<String>> {
        let scripts = user_documents::list(self.home.path(), DocumentKind::Script).await?;
        Ok(scripts.into_iter().map(|script| script.source).collect())
    }

    /// Answer the next approval prompt and return what the user was shown.
    async fn answer(&self, approve: bool) -> anyhow::Result<String> {
        loop {
            let EventMsg::ElicitationRequest(prompt) = self.events.recv().await?.msg else {
                continue;
            };
            let response = ElicitationResponse {
                action: ElicitationAction::Accept,
                content: Some(json!({"approve": approve})),
                meta: None,
            };
            let id = chaos_mcp_runtime::manager::protocol_request_id_to_guest(&prompt.id);
            self.session
                .resolve_elicitation(prompt.server_name, id, response)
                .await?;
            let ElicitationRequest::Form { message, .. } = prompt.request else {
                anyhow::bail!("expected a form");
            };
            return Ok(message);
        }
    }

    /// Exactly what a model response does: fresh router, then dispatch.
    async fn call(&self, tool: &str, arguments: Value) -> anyhow::Result<(String, bool)> {
        let cancellation = CancellationToken::new();
        let router = built_tools(&self.session, &self.turn, &[], &cancellation).await?;
        let runtime = ToolCallRuntime::new(
            router,
            self.session.clone(),
            self.turn.clone(),
            Default::default(),
        );
        let call = ToolCall {
            tool_name: tool.into(),
            tool_namespace: None,
            call_id: "outer".into(),
            payload: ToolPayload::Function {
                arguments: arguments.to_string(),
            },
        };
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            runtime.handle_tool_call(call, cancellation),
        )
        .await??;
        let chaos_ipc::models::ResponseInputItem::FunctionCallOutput { output, .. } = reply else {
            anyhow::bail!("unexpected output: {reply:?}");
        };
        Ok((
            output.body.to_text().unwrap_or_default(),
            output.success == Some(true),
        ))
    }
}

#[tokio::test]
async fn a_tool_created_mid_session_reads_through_the_normal_tool() -> anyhow::Result<()> {
    let fixture = Fixture::new(
        &[groups::SCRIPTING, groups::FILESYSTEM],
        ApprovalPolicy::Interactive,
    )
    .await?;
    let path = fixture.home.path().join("hay.txt");
    std::fs::write(&path, "needle\nhay\nneedle\n")?;

    let (output, ok) = fixture
        .call("create_lua_tool", json!({"source": COUNT_LINES}))
        .await?;
    assert!(ok, "{output}");
    let (output, ok) = fixture.call("lua_count", json!({"path": path})).await?;
    assert!(ok, "{output}");
    assert_eq!(serde_json::from_str::<Value>(&output)?, json!({"found": 2}));
    Ok(())
}

#[tokio::test]
async fn a_lua_tool_cannot_reach_a_tool_the_session_has_disabled() -> anyhow::Result<()> {
    let fixture = Fixture::new(&[groups::SCRIPTING], ApprovalPolicy::Interactive).await?;
    let (output, ok) = fixture
        .call("create_lua_tool", json!({"source": COUNT_LINES}))
        .await?;
    assert!(ok, "{output}");
    let (output, _) = fixture
        .call("lua_count", json!({"path": "/etc/hosts"}))
        .await?;
    assert!(output.contains("no longer available"), "{output}");
    Ok(())
}

#[tokio::test]
async fn saving_without_a_human_stores_nothing() -> anyhow::Result<()> {
    let fixture = Fixture::new(&[groups::SCRIPTING], ApprovalPolicy::Headless).await?;
    let (output, ok) = fixture
        .call("create_lua_tool", json!({"source": COUNT_LINES}))
        .await?;
    assert!(ok, "{output}");
    let (output, ok) = fixture
        .call("save_lua_tool", json!({"name": "lua_count"}))
        .await?;
    assert!(!ok);
    assert!(output.contains("elicitation is unavailable"), "{output}");
    assert!(fixture.stored().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn saving_stores_exactly_what_the_user_approved() -> anyhow::Result<()> {
    let fixture = Fixture::new(&[groups::SCRIPTING], ApprovalPolicy::Interactive).await?;
    let (output, ok) = fixture
        .call("create_lua_tool", json!({"source": COUNT_LINES}))
        .await?;
    assert!(ok, "{output}");
    for (approve, expected) in [(false, vec![]), (true, vec![COUNT_LINES.to_string()])] {
        let (saved, shown) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                fixture.call("save_lua_tool", json!({"name": "lua_count"})),
                fixture.answer(approve),
            )
        })
        .await?;
        let (output, ok) = saved?;
        assert_eq!(ok, approve, "{output}");
        assert!(shown?.contains(COUNT_LINES));
        assert_eq!(fixture.stored().await?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn a_before_tool_veto_also_covers_calls_made_by_lua_tools() -> anyhow::Result<()> {
    let fixture = Fixture::with_script(
        &[groups::SCRIPTING, groups::FILESYSTEM],
        ApprovalPolicy::Interactive,
        r#"chaos.on("before_tool", function(e)
             if e.tool == "read_file" and e.arguments.file_path:find("secret") then
               return { deny = "keep out" }
             end
           end)"#,
    )
    .await?;
    let secret = fixture.home.path().join("secret.txt");
    let open = fixture.home.path().join("open.txt");
    std::fs::write(&secret, "needle\n")?;
    std::fs::write(&open, "needle\n")?;

    let (output, ok) = fixture
        .call("read_file", json!({"file_path": secret}))
        .await?;
    assert!(!ok && output.contains("keep out"), "{output}");
    let (output, ok) = fixture
        .call("read_file", json!({"file_path": open}))
        .await?;
    assert!(ok, "{output}");

    let (output, ok) = fixture
        .call("create_lua_tool", json!({"source": COUNT_LINES}))
        .await?;
    assert!(ok, "{output}");
    let (output, _) = fixture.call("lua_count", json!({"path": secret})).await?;
    assert!(
        output.contains("refused: ") && output.contains("keep out"),
        "{output}"
    );
    Ok(())
}

#[tokio::test]
async fn a_broken_guard_refuses_the_call() -> anyhow::Result<()> {
    let fixture = Fixture::with_script(
        &[groups::FILESYSTEM],
        ApprovalPolicy::Interactive,
        r#"chaos.on("before_tool", function(e) return e.nothing.here end)"#,
    )
    .await?;
    let path = fixture.home.path().join("open.txt");
    std::fs::write(&path, "text\n")?;
    let (output, ok) = fixture
        .call("read_file", json!({"file_path": path}))
        .await?;
    assert!(
        !ok && output.contains("before_tool hook failed"),
        "{output}"
    );
    Ok(())
}

#[tokio::test]
async fn after_tool_sees_the_result() -> anyhow::Result<()> {
    let fixture = Fixture::with_script(
        &[groups::FILESYSTEM],
        ApprovalPolicy::Interactive,
        r#"local seen = "nothing"
           chaos.on("after_tool", function(e)
             local found = e.output:find("text") ~= nil
             seen = e.tool .. " " .. tostring(e.success) .. " " .. tostring(found)
           end)
           chaos.tool({ name = "seen", description = "d", input_schema = { type = "object" },
             handler = function() return seen end })"#,
    )
    .await?;
    let path = fixture.home.path().join("open.txt");
    std::fs::write(&path, "text\n")?;
    fixture
        .call("read_file", json!({"file_path": path}))
        .await?;
    let (output, _) = fixture.call("seen", json!({})).await?;
    assert_eq!(output, "read_file true true");
    Ok(())
}
