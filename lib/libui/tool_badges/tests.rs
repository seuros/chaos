use super::*;

pub(crate) fn tool_badges_suite() {
    merged_annotations_upgrade_closed_world_tool_to_writes();
    snake_case_annotations_are_ignored();
}

fn merged_annotations_upgrade_closed_world_tool_to_writes() {
    let annotations = serde_json::to_value(ToolAnnotations {
        read_only_hint: Some(false),
        open_world_hint: Some(false),
        ..Default::default()
    })
    .expect("serialize MCP annotations");
    let style = tool_name_style_from_labels_and_annotations(
        &["closed-world".to_string()],
        Some(&annotations),
    );

    assert_eq!(style.fg, Some(crate::theme::warning_color()));
}

fn snake_case_annotations_are_ignored() {
    let mut annotations = serde_json::json!({
        "read_only_hint": false,
        "open_world_hint": false
    });
    assert_eq!(
        tool_name_style_from_annotations(Some(&annotations)),
        tool_name_style()
    );

    annotations["readOnlyHint"] = false.into();
    let style = tool_name_style_from_annotations(Some(&annotations));
    assert_eq!(style.fg, Some(crate::theme::warning_color()));
}
