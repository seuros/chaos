use super::*;

fn tool(name: &str) -> Tool {
    Tool {
        name: name.to_owned(),
        title: None,
        description: None,
        input_schema: serde_json::json!({"type": "object"}),
        output_schema: None,
        annotations: None,
        icons: None,
        meta: None,
    }
}

#[test]
fn group_tools_by_server_preserves_nested_names_and_ignores_unqualified_tools() {
    let tools = HashMap::from([
        ("mcp__alpha__lookup".to_owned(), tool("lookup")),
        ("mcp__alpha__nested__op".to_owned(), tool("nested__op")),
        ("mcp__beta__lookup".to_owned(), tool("lookup")),
        ("other__alpha__lookup".to_owned(), tool("other")),
        ("mcp__alpha__".to_owned(), tool("missing")),
    ]);
    let grouped = group_tools_by_server(&tools);
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped["alpha"].len(), 2);
    assert_eq!(grouped["alpha"]["lookup"], tool("lookup"));
    assert_eq!(grouped["alpha"]["nested__op"], tool("nested__op"));
    assert_eq!(grouped["beta"]["lookup"], tool("lookup"));
}
