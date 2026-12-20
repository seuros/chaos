use super::*;

#[test]
fn referenced_step_union_exposes_all_discriminators_on_the_wire() {
    let steps = [
        ("pr_opened", "head_prefix"),
        ("pr_merged", "pr"),
        ("run_finished", "workflow"),
    ];
    let variants = steps.map(|(tag, field)| json!({
        "type": "object",
        "properties": {"wait_for": {"type": "string", "const": tag}, (field): {"type": "string"}},
        "required": ["wait_for"]
    }));
    let tool = mcp_tool_to_responses_api_tool(
        "watch_until".into(),
        None,
        json!({"type": "object", "properties": {
            "steps": {"type": "array", "items": {"$ref": "#/$defs/Step"}}
        }, "$defs": {"Step": {"oneOf": variants}}}),
        None,
        false,
    )
    .unwrap();
    let wire = serde_json::to_value(tool).unwrap();
    let item = &wire["parameters"]["properties"]["steps"]["items"];
    assert_eq!(item["required"], json!(["wait_for"]));
    assert_eq!(
        item["properties"]["wait_for"],
        json!({
            "type": "string", "enum": ["pr_opened", "pr_merged", "run_finished"]
        })
    );
    for (_, field) in steps {
        assert_eq!(item["properties"][field], json!({"type": "string"}));
    }
}

#[test]
fn open_string_branch_is_not_narrowed_to_the_other_choices() {
    let schema = parse_tool_input_schema(&json!({"anyOf": [
        {"type": "string", "enum": ["known"]}, {"type": "string"}
    ]}))
    .unwrap();
    assert_eq!(JsonValue::from(&schema), json!({"type": "string"}));
}

fn tree_node(kinds: &[&str]) -> JsonValue {
    let branches: Vec<_> = kinds
        .iter()
        .map(|kind| {
            json!({
                "type": "object",
                "properties": {
                    "type": {"const": kind},
                    "children": {"type": "array", "items": {"$ref": "#/$defs/node"}}
                },
                "required": ["type", "children"]
            })
        })
        .collect();
    json!({"oneOf": branches})
}

#[test]
fn recursive_reference_is_cut_to_the_kind_it_names() {
    let schema = json!({
        "type": "object",
        "properties": {"root": {"$ref": "#/$defs/node"}},
        "$defs": {"node": tree_node(&["sequence", "fallback"])}
    });
    let tool =
        mcp_tool_to_responses_api_tool("run_tree".into(), None, schema, None, false).unwrap();
    let wire = serde_json::to_value(tool).unwrap();
    let root = &wire["parameters"]["properties"]["root"];
    assert_eq!(
        root["properties"]["type"],
        json!({"type": "string", "enum": ["sequence", "fallback"]})
    );
    assert_eq!(root["required"], json!(["type", "children"]));
    let child = &root["properties"]["children"]["items"];
    assert_eq!(child["type"], json!("object"));
    assert!(child.get("$ref").is_none());
}

#[test]
fn mutual_and_root_recursion_terminate() {
    let mutual = json!({
        "type": "object",
        "properties": {"a": {"$ref": "#/$defs/a"}},
        "$defs": {
            "a": {"type": "object", "properties": {"b": {"$ref": "#/$defs/b"}}},
            "b": {"type": "array", "items": {"$ref": "#/$defs/a"}}
        }
    });
    let wire = JsonValue::from(&parse_tool_input_schema(&mutual).unwrap());
    let b = &wire["properties"]["a"]["properties"]["b"];
    assert_eq!(b["type"], json!("array"));
    assert_eq!(b["items"]["type"], json!("object"));

    let root = json!({
        "type": "object",
        "properties": {"next": {"$ref": "#"}, "name": {"type": "string"}}
    });
    let wire = JsonValue::from(&parse_tool_input_schema(&root).unwrap());
    let next = &wire["properties"]["next"];
    assert_eq!(next["properties"]["name"], json!({"type": "string"}));
    assert_eq!(
        next["properties"]["next"],
        json!({"type": "object", "properties": {}})
    );
}

#[test]
fn fan_out_without_recursion_is_bounded() {
    let mut defs = serde_json::Map::new();
    defs.insert("d0".into(), json!({"type": "string"}));
    for i in 1..40 {
        let prev = format!("#/$defs/d{}", i - 1);
        defs.insert(
            format!("d{i}"),
            json!({"type": "object", "properties": {"l": {"$ref": prev}, "r": {"$ref": prev}}}),
        );
    }
    let schema = json!({
        "type": "object",
        "properties": {"x": {"$ref": "#/$defs/d39"}},
        "$defs": defs
    });
    let wire = JsonValue::from(&parse_tool_input_schema(&schema).unwrap());
    assert_eq!(wire["properties"]["x"]["type"], json!("object"));
}

/// The schema that crashed the kernel: a behaviour tree whose nodes hold
/// nodes, as an MCP server published it.
#[test]
fn published_behaviour_tree_schema_converts() {
    let schema: JsonValue = serde_json::from_str(include_str!("testdata/run_tree.json")).unwrap();
    let tool =
        mcp_tool_to_responses_api_tool("run_tree".into(), None, schema, None, false).unwrap();
    let wire = serde_json::to_string(&tool).unwrap();
    assert!(!wire.contains("$ref"));
}
