use super::*;

fn tool(name: &str, calls: &[&str], schema: serde_json::Value) -> ScriptTool {
    ScriptTool {
        name: name.into(),
        description: "d".into(),
        input_schema: schema,
        calls: calls.iter().map(ToString::to_string).collect(),
    }
}

#[test]
fn check_rejects_names_schemas_and_calls_the_session_cannot_honour() {
    let object = json!({"type": "object"});
    assert_eq!(
        check(&tool("lua_count", &["read_file"], object.clone())),
        Ok(())
    );
    for (candidate, reason) in [
        (tool("read_file", &[], object.clone()), "tool name"),
        (tool("lua_", &[], object.clone()), "tool name"),
        (tool("lua_Bad-name", &[], object.clone()), "tool name"),
        (tool("lua_a", &["spawn_agent"], object.clone()), "may not"),
        (tool("lua_a", &["save_lua_tool"], object.clone()), "may not"),
        (tool("lua_a", &["mcp__x__enable_tools"], object), "may not"),
        (
            tool("lua_a", &[], json!({"type": "object", "required": {}})),
            "input_schema",
        ),
    ] {
        let error = check(&candidate).expect_err(reason);
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[test]
fn approval_shows_the_reach_and_the_exact_source() {
    let authored = AuthoredTool {
        tool: tool("lua_count", &["read_file"], json!({})),
        source: "-- every byte".into(),
    };
    let message = approval_message(&authored, true);
    for part in [
        "REPLACE",
        "lua_count",
        "Can call: read_file",
        "-- every byte",
    ] {
        assert!(message.contains(part), "{part}: {message}");
    }
}
