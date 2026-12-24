use std::fs;

use serde_json::json;

use super::*;

#[tokio::test]
async fn vm_suite() {
    parses_plain_string_statusline_result();
    statusline_renderer_receives_context_and_returns_spans().await;
    default_statusline_renderer_is_available_without_user_scripts().await;
}

fn parses_plain_string_statusline_result() {
    let lua = Lua::new();
    let value = Value::String(lua.create_string("ready").unwrap());

    let spans = parse_statusline_result(value).unwrap();

    assert_eq!(
        spans,
        vec![StatusLineSpan {
            text: "ready".to_string(),
            color: None,
            bold: false,
            line_break: false,
        }]
    );
}

async fn statusline_renderer_receives_context_and_returns_spans() {
    let temp = tempfile::tempdir().unwrap();
    let scripts_dir = temp.path().join(".chaos").join("scripts");
    fs::create_dir_all(&scripts_dir).unwrap();
    fs::write(
        scripts_dir.join("status.lua"),
        r#"
chaos.statusline(function(ctx)
  return {
    { text = ctx.model, color = "green", bold = true },
    { text = " " .. ctx.cwd },
  }
end)
"#,
    )
    .unwrap();

    let handle = crate::spawn(SessionInfo {
        session_id: "session".to_string(),
        cwd: temp.path().to_string_lossy().to_string(),
        provider: "test".to_string(),
        user_scripts: Vec::new(),
        project_scripts_enabled: true,
    })
    .unwrap();

    let spans = handle
        .render_statusline(json!({
            "model": "gpt-test",
            "cwd": "/work/repo",
        }))
        .await
        .unwrap();
    handle.shutdown().await;

    assert_eq!(
        spans,
        vec![
            StatusLineSpan {
                text: "gpt-test".to_string(),
                color: Some("green".to_string()),
                bold: true,
                line_break: false,
            },
            StatusLineSpan {
                text: " /work/repo".to_string(),
                color: None,
                bold: false,
                line_break: false,
            },
        ]
    );
}

async fn default_statusline_renderer_is_available_without_user_scripts() {
    let temp = tempfile::tempdir().unwrap();
    let handle = crate::spawn(SessionInfo {
        session_id: "session".to_string(),
        cwd: temp.path().to_string_lossy().to_string(),
        provider: "test".to_string(),
        user_scripts: Vec::new(),
        project_scripts_enabled: true,
    })
    .unwrap();

    let spans = handle
        .render_statusline(json!({
            "model": "gpt-test",
            "reasoning_effort": "high",
            "cwd_display": "~/repo",
            "context": {
                "remaining_pct": 87,
            },
        }))
        .await
        .unwrap();
    handle.shutdown().await;

    let text = spans
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert_eq!(text, "HUD · HP [===-] 87% · WPN gpt-test high · MAP ~/repo");
}

#[tokio::test]
async fn stored_user_scripts_load_and_untrusted_project_scripts_do_not() {
    let temp = tempfile::tempdir().unwrap();
    let scripts_dir = temp.path().join(".chaos").join("scripts");
    std::fs::create_dir_all(&scripts_dir).unwrap();
    std::fs::write(
        scripts_dir.join("project.lua"),
        r#"chaos.tool({ name = "from_project", description = "p",
  input_schema = { type = "object" }, handler = function() return "p" end })"#,
    )
    .unwrap();
    let stored = crate::ScriptSource {
        name: "stored".to_string(),
        source: r#"chaos.tool({ name = "from_store", description = "s",
  input_schema = { type = "object" }, handler = function() return "s" end })"#
            .to_string(),
    };

    let untrusted = crate::spawn(SessionInfo {
        session_id: "session".to_string(),
        cwd: temp.path().to_string_lossy().to_string(),
        provider: "test".to_string(),
        user_scripts: vec![stored.clone()],
        project_scripts_enabled: false,
    })
    .unwrap();
    let names: Vec<String> = untrusted
        .list_tools()
        .await
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(names, vec!["from_store".to_string()]);

    let trusted = crate::spawn(SessionInfo {
        session_id: "session".to_string(),
        cwd: temp.path().to_string_lossy().to_string(),
        provider: "test".to_string(),
        user_scripts: vec![stored],
        project_scripts_enabled: true,
    })
    .unwrap();
    let mut names: Vec<String> = trusted
        .list_tools()
        .await
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["from_project".to_string(), "from_store".to_string()]
    );
}

fn session() -> HalluacinateHandle {
    session_with(&[])
}

fn session_with(scripts: &[&str]) -> HalluacinateHandle {
    crate::spawn(SessionInfo {
        session_id: "session".to_string(),
        cwd: "/nonexistent".to_string(),
        provider: "test".to_string(),
        user_scripts: scripts
            .iter()
            .enumerate()
            .map(|(index, source)| ScriptSource {
                name: format!("s{index}"),
                source: source.to_string(),
            })
            .collect(),
        project_scripts_enabled: false,
    })
    .unwrap()
}

fn tool(calls: &str, body: &str) -> String {
    format!(
        r#"chaos.tool({{ name = "lua_t", description = "d", calls = {{ {calls} }},
  input_schema = {{ type = "object" }}, handler = function(args) {body} end }})"#
    )
}

async fn define(handle: &HalluacinateHandle, source: String) -> Result<ScriptTool, String> {
    handle.define_tool(source, |_| Ok(())).await
}

fn done(step: ToolStep) -> ToolResult {
    match step {
        ToolStep::Done(result) => result,
        ToolStep::Call(call) => panic!("unexpected call to {}", call.tool),
    }
}

fn call(step: ToolStep) -> PendingCall {
    match step {
        ToolStep::Call(call) => call,
        ToolStep::Done(result) => panic!("finished early: {}", result.output),
    }
}

#[tokio::test]
async fn chaos_call_suspends_until_the_host_answers() {
    let handle = session();
    let body = r#"
local first = chaos.call("read_file", { path = args.path })
local ok, err = pcall(chaos.call, "read_file")
return { text = first.text, missing = first.nothing == nil, ok = ok, err = err }"#;
    define(&handle, tool(r#""read_file""#, body)).await.unwrap();

    let pending = call(handle.call_tool("lua_t", json!({"path": "/a"})).await);
    assert_eq!(
        (pending.tool.as_str(), &pending.args),
        ("read_file", &json!({"path": "/a"}))
    );
    // The engine keeps serving everyone else while a call is outstanding.
    assert_eq!(handle.list_tools().await.len(), 1);

    let answer = json!({"text": "hello", "nothing": null});
    let pending = call(handle.resume_tool(pending, Ok(answer)).await);
    assert_eq!(pending.args, json!({}));
    let result = done(handle.resume_tool(pending, Err("denied".to_string())).await);
    assert!(result.success, "{}", result.output);
    let output: JsonValue = serde_json::from_str(&result.output).unwrap();
    assert_eq!(output["text"], "hello");
    assert_eq!(output["missing"], true);
    assert_eq!(output["ok"], false);
    assert!(output["err"].as_str().unwrap().contains("denied"));
}

#[tokio::test]
async fn undeclared_calls_never_reach_the_host() {
    let handle = session();
    for body in [
        r#"return chaos.call("exec_command", { cmd = "id" })"#,
        r#"return coroutine.yield("exec_command", { cmd = "id" })"#,
    ] {
        define(&handle, tool(r#""read_file""#, body)).await.unwrap();
        let result = done(handle.call_tool("lua_t", json!({})).await);
        assert!(!result.output.contains("uid="));
        if !result.success {
            assert!(result.output.contains("exec_command"), "{}", result.output);
        }
    }
}

#[tokio::test]
async fn an_endless_tool_calls_loop_is_stopped() {
    let handle = session();
    let body = r#"while true do pcall(chaos.call, "read_file", {}) end"#;
    define(&handle, tool(r#""read_file""#, body)).await.unwrap();
    let mut step = handle.call_tool("lua_t", json!({})).await;
    for _ in 0..MAX_CALLS {
        step = handle.resume_tool(call(step), Ok(json!({}))).await;
    }
    let result = done(step);
    assert!(!result.success);
    assert!(result.output.contains("more than"), "{}", result.output);
}

#[tokio::test]
async fn define_tool_accepts_one_tool_and_nothing_else() {
    let handle = session();
    let good = tool("", "return 1");
    for (source, reason) in [
        ("return 1".to_string(), "exactly once"),
        (
            "chaos.on('stop', function() end)".to_string(),
            "only chaos.tool",
        ),
        (
            "chaos.statusline(function() return 'x' end)".to_string(),
            "only chaos.tool",
        ),
        ("\u{1b}Lua".to_string(), "binary"),
        ("x".repeat(MAX_AUTHORED_SOURCE + 1), "exceeds"),
        (
            format!("{good}\n{}", good.replace("lua_t", "lua_u")),
            "exactly once",
        ),
    ] {
        let error = define(&handle, source).await.unwrap_err();
        assert!(error.contains(reason), "{reason}: {error}");
    }
    let vetoed = handle
        .define_tool(good.clone(), |_| Err("vetoed".to_string()))
        .await;
    assert_eq!(vetoed.unwrap_err(), "vetoed");
    assert!(handle.list_tools().await.is_empty());

    define(&handle, good).await.unwrap();
    let newer = tool("", "return 2");
    define(&handle, newer.clone()).await.unwrap();
    assert_eq!(handle.list_tools().await.len(), 1);
    assert_eq!(done(handle.call_tool("lua_t", json!({})).await).output, "2");
    assert_eq!(handle.authored_tool("lua_t").await.unwrap().source, newer);
}

#[tokio::test]
async fn a_tool_that_exhausts_memory_leaves_the_others_alone() {
    let handle = session();
    let body = r#"local t = {} while true do t[#t + 1] = ("x"):rep(100000) .. #t end"#;
    define(&handle, tool("", body)).await.unwrap();
    let result = done(handle.call_tool("lua_t", json!({})).await);
    assert!(!result.success);
    assert!(result.output.contains("memory"), "{}", result.output);
    assert!(
        handle
            .render_statusline(json!({"model": "m"}))
            .await
            .is_some()
    );
}

#[tokio::test]
async fn every_handler_runs_and_the_first_veto_wins() {
    let handle = session_with(&[
        r#"chaos.on("before_tool", function(e) error("broken") end)"#,
        r#"chaos.on("before_tool", function(e)
             if e.tool == "shell" then return { deny = "no shell" } end end)
           chaos.on("before_tool", function() return { deny = "second" } end)"#,
        r#"chaos.on("before_turn", function() return { context = "a" } end)
           chaos.on("before_turn", function() return { context = "b", stop = "s" } end)"#,
    ]);
    assert!(handle.has_hook("before_tool") && !handle.has_hook("stop"));

    let verdict = handle
        .dispatch_hook("before_tool", json!({"tool": "shell"}))
        .await;
    assert_eq!(verdict.deny.as_deref(), Some("no shell"));
    assert_eq!(verdict.errors.len(), 1);
    assert!(verdict.errors[0].contains("broken"));

    let verdict = handle.dispatch_hook("before_turn", json!({})).await;
    assert_eq!(verdict.context, ["a", "b"]);
    assert_eq!(verdict.stop.as_deref(), Some("s"));
}

#[tokio::test]
async fn unusable_answers_are_errors_not_consent() {
    for answer in [
        "false",
        "{ denny = 'x' }",
        "{ deny = '' }",
        "{ deny = true and {} }",
        "{ context = 'x' }",
        "{ 'x' }",
    ] {
        let script = format!("chaos.on('before_tool', function() return {answer} end)");
        let verdict = session_with(&[&script])
            .dispatch_hook("before_tool", json!({}))
            .await;
        assert_eq!(verdict.deny, None, "{answer}");
        assert_eq!(verdict.errors.len(), 1, "{answer}");
    }
}

#[tokio::test]
async fn an_unknown_event_fails_the_script() {
    let handle = session_with(&["chaos.on('before_tol', function() end)"]);
    assert!(handle.load_errors()[0].contains("unknown event 'before_tol'"));
}
