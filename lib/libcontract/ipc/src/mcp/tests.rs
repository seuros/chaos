use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;

#[test]
fn tool_schemas_use_only_mcp_field_names() {
    let tool: Tool = serde_json::from_value(json!({
        "name": "search",
        "inputSchema": {"type": "object"},
        "outputSchema": {"type": "string"},
        "output_schema": {},
        "execution": {"taskSupport": "optional"},
    }))
    .expect("MCP tool with extra fields");
    assert_eq!(tool.input_schema, json!({"type": "object"}));
    assert_eq!(tool.output_schema, Some(json!({"type": "string"})));
    assert!(serde_json::from_value::<Tool>(json!({"name": "search", "input_schema": {}})).is_err());
}

#[test]
fn resources_and_templates_use_only_mcp_field_names() {
    let resource = Resource::from_mcp_value(json!({
        "name": "guide",
        "uri": "docs://guide",
        "mimeType": "text/plain",
        "mime_type": "text/html",
    }))
    .expect("MCP resource with extra fields");
    assert_eq!(resource.mime_type.as_deref(), Some("text/plain"));

    let template: ResourceTemplate = serde_json::from_value(json!({
        "name": "page",
        "uriTemplate": "docs://{page}",
        "mimeType": "text/plain",
        "mime_type": "text/html",
    }))
    .expect("MCP template with extra fields");
    assert_eq!(template.uri_template, "docs://{page}");
    assert_eq!(template.mime_type.as_deref(), Some("text/plain"));
    assert!(
        serde_json::from_value::<ResourceTemplate>(json!({
            "name": "page", "uri_template": "docs://{page}"
        }))
        .is_err()
    );
}

#[test]
fn resource_size_deserializes_without_narrowing() {
    let resource = |size| json!({"name": "guide", "uri": "docs://guide", "size": size});
    for (size, expected) in [
        (json!(5_000_000_000u64), Some(5_000_000_000)),
        (json!(-1), Some(-1)),
        (json!(u64::MAX), None),
        (json!(1.5), None),
    ] {
        let parsed = Resource::from_mcp_value(resource(size)).expect("should deserialize");
        assert_eq!(parsed.size, expected);
    }
    assert!(Resource::from_mcp_value(resource(json!("large"))).is_err());
}
