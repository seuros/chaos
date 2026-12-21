use super::*;

#[test]
fn references_survive_regardless_of_definition_order() -> Result<(), serde_json::Error> {
    let mut defs = json!({
        "d0": {"type": "string"},
        "used": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}
    });
    // Small document, exponentially large if expanded even once.
    for i in 1..40 {
        let prev = format!("#/$defs/d{}", i - 1);
        defs[format!("d{i}")] = json!({
            "type": "object", "properties": {"l": {"$ref": prev}, "r": {"$ref": prev}}
        });
    }
    let props = json!({"x": {"$ref": "#/$defs/used"}, "tree": {"$ref": "#/$defs/d39"}});
    for schema in [
        json!({"$defs": defs, "type": "object", "properties": props}),
        json!({"type": "object", "properties": props, "$defs": defs}),
    ] {
        let mut wire = serde_json::to_value(parse_tool_input_schema(&schema)?)?;
        sanitize_json_schema(&mut wire);
        assert_eq!(wire, schema);
    }
    Ok(())
}

#[test]
fn malformed_argument_envelopes_are_rejected() {
    for schema in [
        JsonValue::Null,
        json!({"type": "array"}),
        json!({"properties": []}),
        json!({"required": [42]}),
    ] {
        assert!(parse_tool_input_schema(&schema).is_err());
    }
}
