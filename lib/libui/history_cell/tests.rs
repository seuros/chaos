use super::*;
use crate::exec_cell::CommandOutput;
use crate::exec_cell::ExecCall;
use crate::exec_cell::ExecCell;
use chaos_ipc::models::WebSearchAction;
use chaos_ipc::parse_command::ParsedCommand;
use chaos_ipc::protocol::McpAuthStatus;
use chaos_ipc::protocol::McpStartupStatus;
use chaos_kern::config::Config;
use chaos_kern::config::ConfigBuilder;
use chaos_kern::config::types::McpServerConfig;
use chaos_kern::config::types::McpServerTransportConfig;
use chaos_snitch::RuntimeMetricTotals;
use chaos_snitch::RuntimeMetricsSummary;

macro_rules! assert_snapshot {
    ($($arg:tt)*) => {
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            insta::assert_snapshot!($($arg)*);
        })
    };
}

use crate::render::renderable::Renderable;
use chaos_ipc::protocol::McpInvocation;
use pretty_assertions::assert_eq;
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use chaos_ipc::mcp::CallToolResult;
use chaos_ipc::mcp::Tool;
use chaos_ipc::protocol::ExecCommandSource;
use mcp_guest::ContentBlock;

mod mcp_images;

const SMALL_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
async fn test_config() -> (tempfile::TempDir, Config) {
    let chaos_home = tempfile::tempdir().expect("create temp chaos home");
    chaos_kern::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap sqlite");
    let config = ConfigBuilder::default()
        .chaos_home(chaos_home.path().to_path_buf())
        .build()
        .await
        .expect("config");
    (chaos_home, config)
}

fn test_cwd() -> PathBuf {
    std::env::temp_dir()
}

fn render_lines(lines: &[Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

fn render_transcript(cell: &dyn HistoryCell) -> Vec<String> {
    render_lines(&cell.transcript_lines(u16::MAX))
}

fn image_block(data: &str) -> serde_json::Value {
    serde_json::to_value(ContentBlock::Image {
        data: data.to_string(),
        mime_type: "image/png".to_string(),
        annotations: None,
        meta: None,
    })
    .expect("image content should serialize")
}

fn text_block(text: &str) -> serde_json::Value {
    serde_json::to_value(ContentBlock::text(text)).expect("text content should serialize")
}

fn resource_link_block(
    uri: &str,
    name: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> serde_json::Value {
    serde_json::to_value(ContentBlock::ResourceLink {
        uri: uri.to_string(),
        name: name.to_string(),
        title: title.map(str::to_string),
        description: description.map(str::to_string),
        mime_type: None,
        size: None,
        icons: None,
        annotations: None,
        meta: None,
    })
    .expect("resource link content should serialize")
}

pub(crate) async fn history_cell_suite() {
    mcp_images::run();
    exec_interaction_cell_renders_input();
    exec_interaction_cell_renders_wait();
    final_message_separator_hides_short_worked_label_and_includes_runtime_metrics();
    final_message_separator_includes_worked_label_after_one_minute();
    ps_output_empty_snapshot();
    ps_output_multiline_snapshot();
    ps_output_long_command_snapshot();
    ps_output_many_sessions_snapshot();
    ps_output_chunk_leading_whitespace_snapshot();
    error_event_oversized_input_snapshot();
    mcp_tools_output_masks_sensitive_values().await;
    mcp_tools_output_uses_runtime_status().await;
    mcp_tools_output_uses_resource_capability().await;
    mcp_tools_output_uses_tools_capability_and_version().await;
    empty_agent_message_cell_transcript();
    prefixed_wrapped_history_cell_indents_wrapped_lines();
    prefixed_wrapped_history_cell_does_not_split_url_like_token();
    exec_interaction_cell_does_not_split_url_like_stdin_token();
    prefixed_wrapped_history_cell_height_matches_wrapped_rendering();
    exec_interaction_cell_height_matches_wrapped_rendering();
    web_search_history_cell_snapshot();
    web_search_history_cell_wraps_with_indented_continuation();
    web_search_history_cell_short_query_does_not_wrap();
    web_search_history_cell_transcript_snapshot();
    active_mcp_tool_call_snapshot();
    completed_mcp_tool_call_success_snapshot();
    completed_mcp_tool_call_image_after_text_returns_extra_cell();
    completed_mcp_tool_call_accepts_data_url_image_blocks();
    completed_mcp_tool_call_skips_invalid_image_blocks();
    completed_mcp_tool_call_error_snapshot();
    completed_mcp_tool_call_multiple_outputs_snapshot();
    completed_mcp_tool_call_wrapped_outputs_snapshot();
    completed_mcp_tool_call_multiple_outputs_inline_snapshot();
    coalesces_sequential_reads_within_one_call();
    coalesces_reads_across_multiple_calls();
    coalesced_reads_dedupe_names();
    multiline_command_wraps_with_extra_indent_on_subsequent_lines();
    single_line_command_compact_when_fits();
    single_line_command_wraps_with_four_space_continuation();
    multiline_command_without_wrap_uses_branch_then_eight_spaces();
    multiline_command_both_lines_wrap_with_correct_prefixes();
    stderr_tail_more_than_five_lines_snapshot();
    ran_cell_multiline_with_stderr_snapshot();
    user_history_cell_wraps_and_prefixes_each_line_snapshot();
    user_history_cell_renders_remote_image_urls();
    user_history_cell_summarizes_inline_data_urls();
    user_history_cell_numbers_multiple_remote_images();
    user_history_cell_height_matches_rendered_lines_with_remote_images();
    user_history_cell_trims_trailing_blank_message_lines();
    user_history_cell_trims_trailing_blank_message_lines_with_text_elements();
    render_uses_wrapping_for_long_url_like_line();
    plan_update_with_note_and_wrapping_snapshot();
    plan_update_without_note_snapshot();
    plan_update_does_not_split_url_like_tokens_in_note_or_step();
    reasoning_summary_block();
    reasoning_summary_height_matches_wrapped_rendering_for_url_like_content();
    reasoning_summary_block_returns_reasoning_cell_when_feature_disabled();
    reasoning_summary_block_respects_config_overrides().await;
    reasoning_summary_block_falls_back_when_header_is_missing();
    reasoning_summary_block_falls_back_when_summary_is_missing();
    reasoning_summary_block_splits_header_and_summary_when_present();
    deprecation_notice_renders_summary_with_details();
}

fn exec_interaction_cell_renders_input() {
    let cell = new_exec_interaction(Some("echo hello".to_string()), "ls\npwd".to_string());
    let lines = render_transcript(&cell);
    assert_eq!(
        lines,
        vec![
            "↳ Interacted with background terminal · echo hello",
            "  └ ls",
            "    pwd",
        ],
    );
}

fn exec_interaction_cell_renders_wait() {
    let cell = new_exec_interaction(None, String::new());
    let lines = render_transcript(&cell);
    assert_eq!(lines, vec!["• Waited for background terminal"]);
}

fn final_message_separator_hides_short_worked_label_and_includes_runtime_metrics() {
    let summary = RuntimeMetricsSummary {
        tool_calls: RuntimeMetricTotals {
            count: 3,
            duration_ms: 2_450,
        },
        api_calls: RuntimeMetricTotals {
            count: 2,
            duration_ms: 1_200,
        },
        streaming_events: RuntimeMetricTotals {
            count: 6,
            duration_ms: 900,
        },
        responses_api_overhead_ms: 650,
        responses_api_inference_time_ms: 1_940,
        responses_api_engine_iapi_ttft_ms: 410,
        responses_api_engine_service_ttft_ms: 460,
        responses_api_engine_iapi_tbt_ms: 1_180,
        responses_api_engine_service_tbt_ms: 1_240,
        turn_ttft_ms: 0,
        turn_ttfm_ms: 0,
    };
    let cell = FinalMessageSeparator::new(Some(12), Some(summary));
    let rendered = render_lines(&cell.display_lines(600));

    assert_eq!(rendered.len(), 1);
    assert!(!rendered[0].contains("Worked for"));
    assert!(rendered[0].contains("Local tools: 3 calls (2.5s)"));
    assert!(rendered[0].contains("Inference: 2 calls (1.2s)"));
    assert!(rendered[0].contains("Streams: 6 events (900ms)"));
    assert!(rendered[0].contains("Responses API overhead: 650ms"));
    assert!(rendered[0].contains("Responses API inference: 1.9s"));
    assert!(rendered[0].contains("TTFT: 410ms (iapi) 460ms (service)"));
    assert!(rendered[0].contains("TBT: 1.2s (iapi) 1.2s (service)"));
}

fn final_message_separator_includes_worked_label_after_one_minute() {
    let cell = FinalMessageSeparator::new(Some(61), None);
    let rendered = render_lines(&cell.display_lines(200));

    assert_eq!(rendered.len(), 1);
    assert!(rendered[0].contains("Worked for"));
}

fn ps_output_empty_snapshot() {
    let cell = new_exec_processes_output(Vec::new());
    let rendered = render_lines(&cell.display_lines(60)).join("\n");
    assert_snapshot!(rendered);
}

fn ps_output_multiline_snapshot() {
    let cell = new_exec_processes_output(vec![
        ExecProcessDetails {
            command_display: "echo hello\nand then some extra text".to_string(),
            recent_chunks: vec!["hello".to_string(), "done".to_string()],
        },
        ExecProcessDetails {
            command_display: "rg \"foo\" src".to_string(),
            recent_chunks: vec!["src/main.rs:12:foo".to_string()],
        },
    ]);
    let rendered = render_lines(&cell.display_lines(40)).join("\n");
    assert_snapshot!(rendered);
}

fn ps_output_long_command_snapshot() {
    let cell = new_exec_processes_output(vec![ExecProcessDetails {
        command_display: String::from(
            "rg \"foo\" src --glob '**/*.rs' --max-count 1000 --no-ignore --hidden --follow --glob '!target/**'",
        ),
        recent_chunks: vec!["searching...".to_string()],
    }]);
    let rendered = render_lines(&cell.display_lines(36)).join("\n");
    assert_snapshot!(rendered);
}

fn ps_output_many_sessions_snapshot() {
    let cell = new_exec_processes_output(
        (0..20)
            .map(|idx| ExecProcessDetails {
                command_display: format!("command {idx}"),
                recent_chunks: Vec::new(),
            })
            .collect(),
    );
    let rendered = render_lines(&cell.display_lines(32)).join("\n");
    assert_snapshot!(rendered);
}

fn ps_output_chunk_leading_whitespace_snapshot() {
    let cell = new_exec_processes_output(vec![ExecProcessDetails {
        command_display: "just fix".to_string(),
        recent_chunks: vec![
            "  indented first".to_string(),
            "    more indented".to_string(),
        ],
    }]);
    let rendered = render_lines(&cell.display_lines(60)).join("\n");
    assert_snapshot!(rendered);
}

fn error_event_oversized_input_snapshot() {
    let cell = new_error_event(
        "Message exceeds the maximum length of 1048576 characters (1048577 provided).".to_string(),
    );
    let rendered = render_lines(&cell.display_lines(120)).join("\n");
    assert_snapshot!(rendered);
}

async fn mcp_tools_output_masks_sensitive_values() {
    let (_chaos_home, mut config) = test_config().await;
    let mut env = HashMap::new();
    env.insert("TOKEN".to_string(), "secret".to_string());
    let stdio_config = McpServerConfig {
        transport: McpServerTransportConfig::Stdio {
            command: "docs-server".to_string(),
            args: vec![],
            env: Some(env),
            env_vars: vec!["APP_TOKEN".to_string()],
            cwd: None,
        },
        enabled: true,
        required: false,
        disabled_reason: None,
        startup_timeout_sec: None,
        tool_timeout_sec: None,
        enabled_tools: None,
        disabled_tools: None,
        scopes: None,
        oauth_resource: None,
        r#type: None,
        oauth: None,
    };
    let mut servers = config.mcp_servers.get().clone();
    servers.insert("docs".to_string(), stdio_config);

    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), "Bearer secret".to_string());
    let mut env_headers = HashMap::new();
    env_headers.insert("X-API-Key".to_string(), "API_KEY_ENV".to_string());
    let http_config = McpServerConfig {
        transport: McpServerTransportConfig::StreamableHttp {
            url: "https://example.com/mcp".to_string(),
            bearer_token: None,
            bearer_token_env_var: Some("MCP_TOKEN".to_string()),
            http_headers: Some(headers),
            env_http_headers: Some(env_headers),
        },
        enabled: true,
        required: false,
        disabled_reason: None,
        startup_timeout_sec: None,
        tool_timeout_sec: None,
        enabled_tools: None,
        disabled_tools: None,
        scopes: None,
        oauth_resource: None,
        r#type: None,
        oauth: None,
    };
    servers.insert("http".to_string(), http_config);
    config
        .mcp_servers
        .set(servers)
        .expect("test mcp servers should accept any configuration");

    let mut tools: HashMap<String, Tool> = HashMap::new();
    tools.insert(
        "mcp__docs__list".to_string(),
        Tool {
            description: None,
            name: "list".to_string(),
            title: None,
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        },
    );
    tools.insert(
        "mcp__http__ping".to_string(),
        Tool {
            description: None,
            name: "ping".to_string(),
            title: None,
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        },
    );

    let auth_statuses: HashMap<String, McpAuthStatus> = HashMap::new();
    let server_statuses = HashMap::from([
        ("docs".to_string(), McpStartupStatus::Ready),
        ("http".to_string(), McpStartupStatus::Ready),
    ]);
    let cell = new_mcp_tools_output(
        &config,
        chaos_ipc::protocol::McpListToolsResponseEvent {
            tools,
            resources: HashMap::new(),
            resource_templates: HashMap::new(),
            auth_statuses,
            server_statuses,
            server_capabilities: HashMap::from([
                ("docs".to_string(), json!({"tools": {}})),
                ("http".to_string(), json!({"tools": {}})),
            ]),
            server_versions: HashMap::new(),
            servers: HashMap::new(),
        },
    );
    let rendered = render_lines(&cell.display_lines(120)).join("\n");

    assert_snapshot!(rendered);
}

async fn mcp_tools_output_uses_runtime_status() {
    let (_chaos_home, mut config) = test_config().await;
    let server_config: McpServerConfig =
        serde_json::from_value(json!({"command": "test-mcp-server"})).expect("server config");
    let mut servers: HashMap<_, _> = [
        "ready",
        "starting",
        "failed",
        "cancelled",
        "not_initialized",
        "disabled",
    ]
    .into_iter()
    .map(|name| (name.to_string(), server_config.clone()))
    .collect();
    servers
        .get_mut("disabled")
        .expect("disabled config")
        .enabled = false;
    config.mcp_servers.set(servers).expect("set servers");

    let mut server_statuses = HashMap::from([
        ("ready".to_string(), McpStartupStatus::Ready),
        ("starting".to_string(), McpStartupStatus::Starting),
        (
            "failed".to_string(),
            McpStartupStatus::Failed {
                error: "executable not found".to_string(),
            },
        ),
        ("cancelled".to_string(), McpStartupStatus::Cancelled),
    ]);
    let render = |statuses: &HashMap<String, McpStartupStatus>| {
        let cell = new_mcp_tools_output(
            &config,
            chaos_ipc::protocol::McpListToolsResponseEvent {
                tools: HashMap::new(),
                resources: HashMap::new(),
                resource_templates: HashMap::new(),
                auth_statuses: HashMap::new(),
                server_statuses: statuses.clone(),
                server_capabilities: HashMap::new(),
                server_versions: HashMap::new(),
                servers: HashMap::new(),
            },
        );
        render_lines(&cell.display_lines(120)).join("\n")
    };
    let rendered = render(&server_statuses);

    assert!(rendered.contains("  • ready\n    • Status: connected"));
    assert!(rendered.contains("  • starting\n    • Status: starting"));
    assert!(rendered.contains("  • disabled (disabled)"));
    assert!(!rendered.contains("  • failed"));
    assert!(!rendered.contains("  • cancelled"));
    assert!(!rendered.contains("  • not_initialized"));
    assert!(!rendered.contains("Status: enabled"));

    server_statuses.insert("failed".to_string(), McpStartupStatus::Ready);
    server_statuses.insert("starting".to_string(), McpStartupStatus::Cancelled);
    let refreshed = render(&server_statuses);
    assert!(refreshed.contains("  • failed\n    • Status: connected"));
    assert!(!refreshed.contains("  • starting"));
}

async fn mcp_tools_output_uses_resource_capability() {
    let (_chaos_home, mut config) = test_config().await;
    let server_config: McpServerConfig =
        serde_json::from_value(json!({"command": "test-mcp-server"})).expect("server config");
    config
        .mcp_servers
        .set(HashMap::from([("docs".to_string(), server_config)]))
        .expect("set server");
    let statuses = HashMap::from([("docs".to_string(), McpStartupStatus::Ready)]);
    let resource = chaos_ipc::mcp::Resource::from_mcp_value(json!({
        "name": "guide", "uri": "docs://guide"
    }))
    .expect("resource");
    let template: chaos_ipc::mcp::ResourceTemplate = serde_json::from_value(json!({
        "name": "page", "uriTemplate": "docs://{page}"
    }))
    .expect("template");
    let render = |capabilities: Option<serde_json::Value>, populated: bool| {
        let capabilities = capabilities
            .map(|capabilities| ("docs".to_string(), capabilities))
            .into_iter()
            .collect();
        let resources = if populated {
            HashMap::from([("docs".to_string(), vec![resource.clone()])])
        } else {
            HashMap::new()
        };
        let templates = if populated {
            HashMap::from([("docs".to_string(), vec![template.clone()])])
        } else {
            HashMap::new()
        };
        let cell = new_mcp_tools_output(
            &config,
            chaos_ipc::protocol::McpListToolsResponseEvent {
                tools: HashMap::new(),
                resources,
                resource_templates: templates,
                auth_statuses: HashMap::new(),
                server_statuses: statuses.clone(),
                server_capabilities: capabilities,
                server_versions: HashMap::new(),
                servers: HashMap::new(),
            },
        );
        render_lines(&cell.display_lines(120)).join("\n")
    };

    for capabilities in [
        None,
        Some(json!({"tools": {}})),
        Some(json!({"resources": null})),
    ] {
        let rendered = render(capabilities, false);
        assert!(!rendered.contains("    • Resources:"));
        assert!(!rendered.contains("    • Resource templates:"));
    }
    for capabilities in [
        json!({"resources": {}}),
        json!({"resources": {"subscribe": false, "listChanged": false}}),
    ] {
        let empty = render(Some(capabilities), false);
        assert!(empty.contains("    • Resources: (none)"));
        assert!(empty.contains("    • Resource templates: (none)"));
    }
    let populated = render(Some(json!({"resources": {}})), true);
    assert!(populated.contains("    • Resources: guide (docs://guide)"));
    assert!(populated.contains("    • Resource templates: page (docs://{page})"));
}

async fn mcp_tools_output_uses_tools_capability_and_version() {
    let (_chaos_home, mut config) = test_config().await;
    let server_config: McpServerConfig =
        serde_json::from_value(json!({"command": "test-mcp-server"})).expect("server config");
    config
        .mcp_servers
        .set(HashMap::from([("docs".to_string(), server_config)]))
        .expect("set server");

    for (capabilities, version, expected_header, shows_tools) in [
        (None, None, "  • docs", false),
        (
            Some(json!({"resources": {}})),
            Some("1.2.3"),
            "  • docs (1.2.3)",
            false,
        ),
        (Some(json!({"tools": null})), Some(""), "  • docs", false),
        (
            Some(json!({"tools": {}})),
            Some("0.4.0"),
            "  • docs (0.4.0)",
            true,
        ),
        (
            Some(json!({"tools": {"listChanged": false}})),
            Some("  "),
            "  • docs",
            true,
        ),
    ] {
        let cell = new_mcp_tools_output(
            &config,
            chaos_ipc::protocol::McpListToolsResponseEvent {
                tools: HashMap::new(),
                resources: HashMap::new(),
                resource_templates: HashMap::new(),
                auth_statuses: HashMap::new(),
                server_statuses: HashMap::from([("docs".to_string(), McpStartupStatus::Ready)]),
                server_capabilities: capabilities
                    .map(|value| ("docs".to_string(), value))
                    .into_iter()
                    .collect(),
                server_versions: version
                    .map(|value| ("docs".to_string(), value.to_string()))
                    .into_iter()
                    .collect(),
                servers: HashMap::new(),
            },
        );
        let rendered = render_lines(&cell.display_lines(120)).join("\n");
        assert!(rendered.contains(&format!("{expected_header}\n    • Status: connected")));
        assert_eq!(rendered.contains("    • Tools: (none)"), shows_tools);
    }
}

fn empty_agent_message_cell_transcript() {
    let cell = AgentMessageCell::new(vec![Line::default()], false);
    assert!(cell.has_display_content());
    assert_eq!(cell.transcript_lines(80), vec![Line::from("  ")]);
    assert_eq!(cell.desired_transcript_height(80), 1);
    assert!(!AgentMessageCell::new(Vec::new(), false).has_display_content());
    assert!(!PlainHistoryCell::new(Vec::new()).has_display_content());
    assert!(PlainHistoryCell::new(vec![Line::default()]).has_display_content());
    assert!(new_patch_event(HashMap::new(), &test_cwd()).has_display_content());
}

fn prefixed_wrapped_history_cell_indents_wrapped_lines() {
    let summary = Line::from(vec![
        "You ".into(),
        "approved".bold(),
        " chaos to run ".into(),
        "echo something really long to ensure wrapping happens".dim(),
        " this time".bold(),
    ]);
    let cell =
        PrefixedWrappedHistoryCell::new(summary, "✔ ".fg(crate::theme::success_color()), "  ");
    let rendered = render_lines(&cell.display_lines(24));
    assert_eq!(
        rendered,
        vec![
            "✔ You approved chaos to".to_string(),
            "  run echo something".to_string(),
            "  really long to ensure".to_string(),
            "  wrapping happens this".to_string(),
            "  time".to_string(),
        ]
    );
}

fn prefixed_wrapped_history_cell_does_not_split_url_like_token() {
    let url_like = "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890";
    let cell = PrefixedWrappedHistoryCell::new(
        Line::from(url_like),
        "✔ ".fg(crate::theme::success_color()),
        "  ",
    );
    let rendered = render_lines(&cell.display_lines(24));

    assert_eq!(
        rendered
            .iter()
            .filter(|line| line.contains(url_like))
            .count(),
        1,
        "expected full URL-like token in one rendered line, got: {rendered:?}"
    );
}

fn exec_interaction_cell_does_not_split_url_like_stdin_token() {
    let url_like = "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890";
    let cell = ExecInteractionCell::new(Some("true".to_string()), url_like.to_string());
    let rendered = render_lines(&cell.display_lines(24));

    assert_eq!(
        rendered
            .iter()
            .filter(|line| line.contains(url_like))
            .count(),
        1,
        "expected full URL-like token in one rendered line, got: {rendered:?}"
    );
}

fn prefixed_wrapped_history_cell_height_matches_wrapped_rendering() {
    let url_like = "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890/artifacts/reports/performance/summary/detail/with/a/very/long/path";
    let cell: Box<dyn HistoryCell> = Box::new(PrefixedWrappedHistoryCell::new(
        Line::from(url_like),
        "✔ ".fg(crate::theme::success_color()),
        "  ",
    ));

    let width: u16 = 24;
    let logical_height = cell.display_lines(width).len() as u16;
    let wrapped_height = cell.desired_height(width);
    assert!(
        wrapped_height > logical_height,
        "expected wrapped height to exceed logical line count ({logical_height}), got {wrapped_height}"
    );

    let area = Rect::new(0, 0, width, wrapped_height);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    cell.render(area, &mut buf);

    let first_row = (0..area.width)
        .map(|x| {
            let symbol = buf[(x, 0)].symbol();
            if symbol.is_empty() {
                ' '
            } else {
                symbol.chars().next().unwrap_or(' ')
            }
        })
        .collect::<String>();
    assert!(
        first_row.contains("✔"),
        "expected first rendered row to keep the prefix visible, got: {first_row:?}"
    );
}

fn exec_interaction_cell_height_matches_wrapped_rendering() {
    let url_like = "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890/artifacts/reports/performance/summary/detail/with/a/very/long/path";
    let cell: Box<dyn HistoryCell> = Box::new(ExecInteractionCell::new(
        Some("true".to_string()),
        url_like.to_string(),
    ));

    let width: u16 = 24;
    let logical_height = cell.display_lines(width).len() as u16;
    let wrapped_height = cell.desired_height(width);
    assert!(
        wrapped_height > logical_height,
        "expected wrapped height to exceed logical line count ({logical_height}), got {wrapped_height}"
    );

    let area = Rect::new(0, 0, width, wrapped_height);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    cell.render(area, &mut buf);

    let first_row = (0..area.width)
        .map(|x| {
            let symbol = buf[(x, 0)].symbol();
            if symbol.is_empty() {
                ' '
            } else {
                symbol.chars().next().unwrap_or(' ')
            }
        })
        .collect::<String>();
    assert!(
        first_row.contains("Interacted with"),
        "expected first rendered row to keep the header visible, got: {first_row:?}"
    );
}

fn web_search_history_cell_snapshot() {
    let query = "example search query with several generic words to exercise wrapping".to_string();
    let cell = new_web_search_call(
        "call-1".to_string(),
        query.clone(),
        WebSearchAction::Search {
            query: Some(query),
            queries: None,
        },
    );
    let rendered = render_lines(&cell.display_lines(64)).join("\n");

    assert_snapshot!(rendered);
}

fn web_search_history_cell_wraps_with_indented_continuation() {
    let query = "example search query with several generic words to exercise wrapping".to_string();
    let cell = new_web_search_call(
        "call-1".to_string(),
        query.clone(),
        WebSearchAction::Search {
            query: Some(query),
            queries: None,
        },
    );
    let rendered = render_lines(&cell.display_lines(64));

    assert_eq!(
        rendered,
        vec![
            "• Searched example search query with several generic words to".to_string(),
            "  exercise wrapping".to_string(),
        ]
    );
}

fn web_search_history_cell_short_query_does_not_wrap() {
    let query = "short query".to_string();
    let cell = new_web_search_call(
        "call-1".to_string(),
        query.clone(),
        WebSearchAction::Search {
            query: Some(query),
            queries: None,
        },
    );
    let rendered = render_lines(&cell.display_lines(64));

    assert_eq!(rendered, vec!["• Searched short query".to_string()]);
}

fn web_search_history_cell_transcript_snapshot() {
    let query = "example search query with several generic words to exercise wrapping".to_string();
    let cell = new_web_search_call(
        "call-1".to_string(),
        query.clone(),
        WebSearchAction::Search {
            query: Some(query),
            queries: None,
        },
    );
    let rendered = render_lines(&cell.transcript_lines(64)).join("\n");

    assert_snapshot!(rendered);
}

#[test]
fn internal_tool_call_has_no_prefix_in_all_states() {
    for width in [40, 120] {
        let invocation = McpInvocation {
            server: None,
            tool: "read_mcp_resource".into(),
            arguments: Some(json!({"uri": "chaos://sessions"})),
        };
        for state in 0..3 {
            let mut cell = new_active_mcp_tool_call("internal".into(), invocation.clone(), false);
            match state {
                1 => {
                    cell.complete(
                        Duration::from_millis(10),
                        Ok(CallToolResult {
                            content: vec![text_block("done")],
                            is_error: None,
                            structured_content: None,
                            meta: None,
                        }),
                    );
                }
                2 => {
                    cell.complete(Duration::from_millis(10), Err("test error".into()));
                }
                _ => {}
            }
            for lines in [cell.display_lines(width), cell.transcript_lines(width)] {
                let rendered = render_lines(&lines).join("\n");
                assert!(rendered.contains("read_mcp_resource"));
                assert!(!rendered.contains(".read_mcp_resource"));
            }
        }
    }
}

fn active_mcp_tool_call_snapshot() {
    let invocation = McpInvocation {
        server: Some("search".into()),
        tool: "find_docs".into(),
        arguments: Some(json!({
            "query": "ratatui styling",
            "limit": 3,
        })),
    };

    let cell = new_active_mcp_tool_call("call-1".into(), invocation, true);
    let rendered = render_lines(&cell.display_lines(80)).join("\n");

    assert_snapshot!(rendered);
}

fn completed_mcp_tool_call_success_snapshot() {
    let invocation = McpInvocation {
        server: Some("search".into()),
        tool: "find_docs".into(),
        arguments: Some(json!({
            "query": "ratatui styling",
            "limit": 3,
        })),
    };

    let result = CallToolResult {
        content: vec![text_block("Found styling guidance in styles.md")],
        is_error: None,
        structured_content: None,
        meta: None,
    };

    let mut cell = new_active_mcp_tool_call("call-2".into(), invocation, true);
    assert!(
        cell.complete(Duration::from_millis(1420), Ok(result))
            .is_none()
    );

    let rendered = render_lines(&cell.display_lines(80)).join("\n");

    assert_snapshot!(rendered);
}

#[expect(clippy::disallowed_methods, reason = "Source image pixel assertions")]
fn completed_mcp_tool_call_image_after_text_returns_extra_cell() {
    let invocation = McpInvocation {
        server: Some("image".into()),
        tool: "generate".into(),
        arguments: Some(json!({
            "prompt": "tiny image",
        })),
    };

    let result = CallToolResult {
        content: vec![
            text_block("Here is the image:"),
            image_block(SMALL_PNG_BASE64),
        ],
        is_error: None,
        structured_content: None,
        meta: None,
    };

    let mut cell = new_active_mcp_tool_call("call-image".into(), invocation, true);
    let extra_cell = cell
        .complete(Duration::from_millis(25), Ok(result))
        .expect("expected image cell");

    let rendered = render_lines(&extra_cell.display_lines(80));
    assert_eq!(rendered, vec!["Image 1×1 · preview", "▀"]);
    let lines = extra_cell.display_lines(80);
    assert_eq!(lines[1].spans[0].style.fg, Some(Color::Rgb(255, 0, 0)));
    assert_eq!(
        extra_cell.transcript_lines(80),
        lines,
        "the transcript should show the same color preview as chat"
    );
    assert!(
        render_lines(&cell.display_lines(80))
            .join("\n")
            .contains("Here is the image:")
    );
}

fn completed_mcp_tool_call_accepts_data_url_image_blocks() {
    let invocation = McpInvocation {
        server: Some("image".into()),
        tool: "generate".into(),
        arguments: Some(json!({
            "prompt": "tiny image",
        })),
    };

    let data_url = format!("data:image/png;base64,{SMALL_PNG_BASE64}");
    let result = CallToolResult {
        content: vec![image_block(&data_url)],
        is_error: None,
        structured_content: None,
        meta: None,
    };

    let mut cell = new_active_mcp_tool_call("call-image-data-url".into(), invocation, true);
    let extra_cell = cell
        .complete(Duration::from_millis(25), Ok(result))
        .expect("expected image cell");

    let rendered = render_lines(&extra_cell.display_lines(80));
    assert_eq!(rendered, vec!["Image 1×1 · preview", "▀"]);
}

fn completed_mcp_tool_call_skips_invalid_image_blocks() {
    let invocation = McpInvocation {
        server: Some("image".into()),
        tool: "generate".into(),
        arguments: Some(json!({
            "prompt": "tiny image",
        })),
    };

    let result = CallToolResult {
        content: vec![image_block("not-base64"), image_block(SMALL_PNG_BASE64)],
        is_error: None,
        structured_content: None,
        meta: None,
    };

    let mut cell = new_active_mcp_tool_call("call-image-2".into(), invocation, true);
    let extra_cell = cell
        .complete(Duration::from_millis(25), Ok(result))
        .expect("expected image cell");

    let rendered = render_lines(&extra_cell.display_lines(80));
    assert_eq!(rendered, vec!["Image 1×1 · preview", "▀"]);
}

fn completed_mcp_tool_call_error_snapshot() {
    let invocation = McpInvocation {
        server: Some("search".into()),
        tool: "find_docs".into(),
        arguments: Some(json!({
            "query": "ratatui styling",
            "limit": 3,
        })),
    };

    let mut cell = new_active_mcp_tool_call("call-3".into(), invocation, true);
    assert!(
        cell.complete(Duration::from_secs(2), Err("network timeout".into()))
            .is_none()
    );

    let rendered = render_lines(&cell.display_lines(80)).join("\n");

    assert_snapshot!(rendered);
}

fn completed_mcp_tool_call_multiple_outputs_snapshot() {
    let invocation = McpInvocation {
        server: Some("search".into()),
        tool: "find_docs".into(),
        arguments: Some(json!({
            "query": "ratatui styling",
            "limit": 3,
        })),
    };

    let result = CallToolResult {
        content: vec![
            text_block(
                "Found styling guidance in styles.md and additional notes in CONTRIBUTING.md.",
            ),
            resource_link_block(
                "file:///docs/styles.md",
                "styles.md",
                Some("Styles"),
                Some("Link to styles documentation"),
            ),
        ],
        is_error: None,
        structured_content: None,
        meta: None,
    };

    let mut cell = new_active_mcp_tool_call("call-4".into(), invocation, true);
    assert!(
        cell.complete(Duration::from_millis(640), Ok(result))
            .is_none()
    );

    let rendered = render_lines(&cell.display_lines(48)).join("\n");

    assert_snapshot!(rendered);
}

fn completed_mcp_tool_call_wrapped_outputs_snapshot() {
    let invocation = McpInvocation {
        server: Some("metrics".into()),
        tool: "get_nearby_metric".into(),
        arguments: Some(json!({
            "query": "very_long_query_that_needs_wrapping_to_display_properly_in_the_history",
            "limit": 1,
        })),
    };

    let result = CallToolResult {
        content: vec![text_block(
            "Line one of the response, which is quite long and needs wrapping.\nLine two continues the response with more detail.",
        )],
        is_error: None,
        structured_content: None,
        meta: None,
    };

    let mut cell = new_active_mcp_tool_call("call-5".into(), invocation, true);
    assert!(
        cell.complete(Duration::from_millis(1280), Ok(result))
            .is_none()
    );

    let rendered = render_lines(&cell.display_lines(40)).join("\n");

    assert_snapshot!(rendered);
}

fn completed_mcp_tool_call_multiple_outputs_inline_snapshot() {
    let invocation = McpInvocation {
        server: Some("metrics".into()),
        tool: "summary".into(),
        arguments: Some(json!({
            "metric": "trace.latency",
            "window": "15m",
        })),
    };

    let result = CallToolResult {
        content: vec![
            text_block("Latency summary: p50=120ms, p95=480ms."),
            text_block("No anomalies detected."),
        ],
        is_error: None,
        structured_content: None,
        meta: None,
    };

    let mut cell = new_active_mcp_tool_call("call-6".into(), invocation, true);
    assert!(
        cell.complete(Duration::from_millis(320), Ok(result))
            .is_none()
    );

    let rendered = render_lines(&cell.display_lines(120)).join("\n");

    assert_snapshot!(rendered);
}

fn coalesces_sequential_reads_within_one_call() {
    let call_id = "c1".to_string();
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["bash".into(), "-lc".into(), "echo".into()],
            parsed: vec![
                ParsedCommand::Search {
                    query: Some("shimmer_spans".into()),
                    path: None,
                    cmd: "rg shimmer_spans".into(),
                },
                ParsedCommand::Read {
                    name: "shimmer.rs".into(),
                    cmd: "cat shimmer.rs".into(),
                    path: "shimmer.rs".into(),
                },
                ParsedCommand::Read {
                    name: "status_indicator_widget.rs".into(),
                    cmd: "cat status_indicator_widget.rs".into(),
                    path: "status_indicator_widget.rs".into(),
                },
            ],
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call(&call_id, CommandOutput::default(), Duration::from_millis(1));

    let lines = cell.display_lines(80);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn coalesces_reads_across_multiple_calls() {
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: "c1".to_string(),
            command: vec!["bash".into(), "-lc".into(), "echo".into()],
            parsed: vec![ParsedCommand::Search {
                query: Some("shimmer_spans".into()),
                path: None,
                cmd: "rg shimmer_spans".into(),
            }],
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call("c1", CommandOutput::default(), Duration::from_millis(1));
    cell = cell
        .with_added_call(
            "c2".into(),
            vec!["bash".into(), "-lc".into(), "echo".into()],
            vec![ParsedCommand::Read {
                name: "shimmer.rs".into(),
                cmd: "cat shimmer.rs".into(),
                path: "shimmer.rs".into(),
            }],
            ExecCommandSource::Agent,
            None,
        )
        .unwrap();
    cell.complete_call("c2", CommandOutput::default(), Duration::from_millis(1));
    cell = cell
        .with_added_call(
            "c3".into(),
            vec!["bash".into(), "-lc".into(), "echo".into()],
            vec![ParsedCommand::Read {
                name: "status_indicator_widget.rs".into(),
                cmd: "cat status_indicator_widget.rs".into(),
                path: "status_indicator_widget.rs".into(),
            }],
            ExecCommandSource::Agent,
            None,
        )
        .unwrap();
    cell.complete_call("c3", CommandOutput::default(), Duration::from_millis(1));

    let lines = cell.display_lines(80);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn coalesced_reads_dedupe_names() {
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: "c1".to_string(),
            command: vec!["bash".into(), "-lc".into(), "echo".into()],
            parsed: vec![
                ParsedCommand::Read {
                    name: "auth.rs".into(),
                    cmd: "cat auth.rs".into(),
                    path: "auth.rs".into(),
                },
                ParsedCommand::Read {
                    name: "auth.rs".into(),
                    cmd: "cat auth.rs".into(),
                    path: "auth.rs".into(),
                },
                ParsedCommand::Read {
                    name: "shimmer.rs".into(),
                    cmd: "cat shimmer.rs".into(),
                    path: "shimmer.rs".into(),
                },
            ],
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call("c1", CommandOutput::default(), Duration::from_millis(1));
    let lines = cell.display_lines(80);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn multiline_command_wraps_with_extra_indent_on_subsequent_lines() {
    let cmd = "set -o pipefail\ncargo test --all-features --quiet".to_string();
    let call_id = "c1".to_string();
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["bash".into(), "-lc".into(), cmd],
            parsed: Vec::new(),
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call(&call_id, CommandOutput::default(), Duration::from_millis(1));

    let width: u16 = 28;
    let lines = cell.display_lines(width);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn single_line_command_compact_when_fits() {
    let call_id = "c1".to_string();
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["echo".into(), "ok".into()],
            parsed: Vec::new(),
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call(&call_id, CommandOutput::default(), Duration::from_millis(1));
    let lines = cell.display_lines(80);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn single_line_command_wraps_with_four_space_continuation() {
    let call_id = "c1".to_string();
    let long = "a_very_long_token_without_spaces_to_force_wrapping".to_string();
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["bash".into(), "-lc".into(), long],
            parsed: Vec::new(),
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call(&call_id, CommandOutput::default(), Duration::from_millis(1));
    let lines = cell.display_lines(24);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn multiline_command_without_wrap_uses_branch_then_eight_spaces() {
    let call_id = "c1".to_string();
    let cmd = "echo one\necho two".to_string();
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["bash".into(), "-lc".into(), cmd],
            parsed: Vec::new(),
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call(&call_id, CommandOutput::default(), Duration::from_millis(1));
    let lines = cell.display_lines(80);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn multiline_command_both_lines_wrap_with_correct_prefixes() {
    let call_id = "c1".to_string();
    let cmd =
        "first_token_is_long_enough_to_wrap\nsecond_token_is_also_long_enough_to_wrap".to_string();
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["bash".into(), "-lc".into(), cmd],
            parsed: Vec::new(),
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    cell.complete_call(&call_id, CommandOutput::default(), Duration::from_millis(1));
    let lines = cell.display_lines(28);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn stderr_tail_more_than_five_lines_snapshot() {
    let call_id = "c_err".to_string();
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["bash".into(), "-lc".into(), "seq 1 10 1>&2 && false".into()],
            parsed: Vec::new(),
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );
    let stderr: String = (1..=10)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    cell.complete_call(
        &call_id,
        CommandOutput {
            exit_code: 1,
            formatted_output: String::new(),
            aggregated_output: stderr,
        },
        Duration::from_millis(1),
    );

    let rendered = cell
        .display_lines(80)
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_snapshot!(rendered);
}

fn ran_cell_multiline_with_stderr_snapshot() {
    let call_id = "c_wrap_err".to_string();
    let long_cmd =
        "echo this_is_a_very_long_single_token_that_will_wrap_across_the_available_width";
    let mut cell = ExecCell::new(
        ExecCall {
            call_id: call_id.clone(),
            command: vec!["bash".into(), "-lc".into(), long_cmd.to_string()],
            parsed: Vec::new(),
            output: None,
            source: ExecCommandSource::Agent,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: None,
        },
        true,
    );

    let stderr = "error: first line on stderr\nerror: second line on stderr".to_string();
    cell.complete_call(
        &call_id,
        CommandOutput {
            exit_code: 1,
            formatted_output: String::new(),
            aggregated_output: stderr,
        },
        Duration::from_millis(5),
    );

    let width: u16 = 28;
    let rendered = cell
        .display_lines(width)
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_snapshot!(rendered);
}

fn user_history_cell_wraps_and_prefixes_each_line_snapshot() {
    let msg = "one two three four five six seven";
    let cell = UserHistoryCell {
        message: msg.to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: Vec::new(),
    };

    let width: u16 = 12;
    let lines = cell.display_lines(width);
    let rendered = render_lines(&lines).join("\n");

    assert_snapshot!(rendered);
}

fn user_history_cell_renders_remote_image_urls() {
    let cell = UserHistoryCell {
        message: "describe these".to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: vec!["https://example.com/example.png".to_string()],
    };

    let rendered = render_lines(&cell.display_lines(80)).join("\n");

    assert!(rendered.contains("[Image #1]"));
    assert!(rendered.contains("describe these"));
    assert_snapshot!(rendered);
}

fn user_history_cell_summarizes_inline_data_urls() {
    let cell = UserHistoryCell {
        message: "describe inline image".to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: vec!["data:image/png;base64,aGVsbG8=".to_string()],
    };

    let rendered = render_lines(&cell.display_lines(80)).join("\n");

    assert!(rendered.contains("[Image #1]"));
    assert!(rendered.contains("describe inline image"));
}

fn user_history_cell_numbers_multiple_remote_images() {
    let cell = UserHistoryCell {
        message: "describe both".to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: vec![
            "https://example.com/one.png".to_string(),
            "https://example.com/two.png".to_string(),
        ],
    };

    let rendered = render_lines(&cell.display_lines(80)).join("\n");

    assert!(rendered.contains("[Image #1]"));
    assert!(rendered.contains("[Image #2]"));
    assert_snapshot!(rendered);
}

fn user_history_cell_height_matches_rendered_lines_with_remote_images() {
    let cell = UserHistoryCell {
        message: "line one\nline two".to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: vec![
            "https://example.com/one.png".to_string(),
            "https://example.com/two.png".to_string(),
        ],
    };

    let width = 80;
    let rendered_len: u16 = cell
        .display_lines(width)
        .len()
        .try_into()
        .unwrap_or(u16::MAX);
    assert_eq!(cell.desired_height(width), rendered_len);
    assert_eq!(cell.desired_transcript_height(width), rendered_len);
}

fn user_history_cell_trims_trailing_blank_message_lines() {
    let cell = UserHistoryCell {
        message: "line one\n\n   \n\t \n".to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: vec!["https://example.com/one.png".to_string()],
    };

    let rendered = render_lines(&cell.display_lines(80));
    let trailing_blank_count = rendered
        .iter()
        .rev()
        .take_while(|line| line.trim().is_empty())
        .count();
    assert_eq!(trailing_blank_count, 1);
    assert!(rendered.iter().any(|line| line.contains("line one")));
}

fn user_history_cell_trims_trailing_blank_message_lines_with_text_elements() {
    use chaos_ipc::user_input::TextElement;
    let message = "tokenized\n\n\n".to_string();
    let cell = UserHistoryCell {
        message,
        text_elements: vec![TextElement::new(
            (0..8).into(),
            Some("tokenized".to_string()),
        )],
        local_image_paths: Vec::new(),
        remote_image_urls: vec!["https://example.com/one.png".to_string()],
    };

    let rendered = render_lines(&cell.display_lines(80));
    let trailing_blank_count = rendered
        .iter()
        .rev()
        .take_while(|line| line.trim().is_empty())
        .count();
    assert_eq!(trailing_blank_count, 1);
    assert!(rendered.iter().any(|line| line.contains("tokenized")));
}

fn render_uses_wrapping_for_long_url_like_line() {
    let url = "https://example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890/artifacts/reports/performance/summary/detail/with/a/very/long/path/that/keeps/going/for/testing/purposes-only-and-does/not/need/to/resolve/index.html?session_id=abc123def456ghi789jkl012mno345pqr678stu901vwx234yz";
    let cell: Box<dyn HistoryCell> = Box::new(UserHistoryCell {
        message: url.to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: Vec::new(),
    });

    let width: u16 = 52;
    let height = cell.desired_height(width);
    assert!(
        height > 1,
        "expected wrapped height for long URL, got {height}"
    );

    let area = Rect::new(0, 0, width, height);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    cell.render(area, &mut buf);

    let rendered = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| {
                    let symbol = buf[(x, y)].symbol();
                    if symbol.is_empty() {
                        ' '
                    } else {
                        symbol.chars().next().unwrap_or(' ')
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    let rendered_blob = rendered.join("\n");

    assert!(
        rendered_blob.contains("session_id=abc123"),
        "expected URL tail to be visible after wrapping, got:\n{rendered_blob}"
    );

    let non_empty_rows = rendered.iter().filter(|row| !row.trim().is_empty()).count() as u16;
    assert!(
        non_empty_rows > 3,
        "expected long URL to span multiple visible rows, got:\n{rendered_blob}"
    );
}

fn plan_update_with_note_and_wrapping_snapshot() {
    use chaos_ipc::plan_tool::{PlanStatus, PlanTask, PlanUpdate, TaskStatus};

    let update = PlanUpdate {
        plan_id: "plan-id".into(),
        reference: "A3F092/00AF".into(),
        title: "Improve Grafana call error handling and backend availability messages".into(),
        status: PlanStatus::Active,
        revision: 7,
        next_offset: Some(50),
        tasks: vec![
            PlanTask {
                reference: "T3".into(),
                title: "Investigate existing error paths and logging around HTTP timeouts".into(),
                status: TaskStatus::Completed,
                depth: 0,
            },
            PlanTask {
                reference: "T1".into(),
                title: "Improve Grafana client error handling with user‑friendly messages".into(),
                status: TaskStatus::InProgress,
                depth: 0,
            },
            PlanTask {
                reference: "T4".into(),
                title: "Add tests for transient failure scenarios and surfacing to the UI".into(),
                status: TaskStatus::Blocked,
                depth: 1,
            },
            PlanTask {
                reference: "T2".into(),
                title: "Legacy error mapping".into(),
                status: TaskStatus::Cancelled,
                depth: 0,
            },
        ],
    };

    let cell = new_plan_update(update);
    let lines = cell.display_lines(32);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn plan_update_without_note_snapshot() {
    use chaos_ipc::plan_tool::{PlanStatus, PlanTask, PlanUpdate, TaskStatus};

    let update = PlanUpdate {
        plan_id: "plan-id".into(),
        reference: "000000/0000".into(),
        title: "Error handling".into(),
        status: PlanStatus::Active,
        revision: 3,
        next_offset: None,
        tasks: vec![
            PlanTask {
                reference: "T1".into(),
                title: "Define error taxonomy".into(),
                status: TaskStatus::InProgress,
                depth: 0,
            },
            PlanTask {
                reference: "T2".into(),
                title: "Implement mapping to user messages".into(),
                status: TaskStatus::Pending,
                depth: 1,
            },
        ],
    };

    let cell = new_plan_update(update);
    let lines = cell.display_lines(40);
    let rendered = render_lines(&lines).join("\n");
    assert_snapshot!(rendered);
}

fn plan_update_does_not_split_url_like_tokens_in_note_or_step() {
    use chaos_ipc::plan_tool::{PlanStatus, PlanTask, PlanUpdate, TaskStatus};

    let note_url = "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890";
    let step_url = "example.test/api/v1/projects/beta-team/releases/2026-02-17/builds/0987654321/artifacts/reports/performance";
    let update = PlanUpdate {
        plan_id: "plan-id".into(),
        reference: "000000/0000".into(),
        title: format!("Investigate failures under {note_url} immediately."),
        status: PlanStatus::Active,
        revision: 2,
        next_offset: None,
        tasks: vec![PlanTask {
            reference: "T1".into(),
            title: format!("Validate callbacks under {step_url} before rollout."),
            status: TaskStatus::InProgress,
            depth: 0,
        }],
    };

    let cell = new_plan_update(update);
    let rendered = render_lines(&cell.display_lines(30));

    assert_eq!(
        rendered
            .iter()
            .filter(|line| line.contains(note_url))
            .count(),
        1,
        "expected full note URL-like token in one rendered line, got: {rendered:?}"
    );
    assert_eq!(
        rendered
            .iter()
            .filter(|line| line.contains(step_url))
            .count(),
        1,
        "expected full step URL-like token in one rendered line, got: {rendered:?}"
    );
}

fn reasoning_summary_block() {
    let cell = new_reasoning_summary_block(
        "**High level reasoning**\n\nDetailed reasoning goes here.".to_string(),
        &test_cwd(),
    );

    let rendered_display = render_lines(&cell.display_lines(80));
    assert_eq!(rendered_display, vec!["• Detailed reasoning goes here."]);

    let rendered_transcript = render_transcript(cell.as_ref());
    assert_eq!(rendered_transcript, vec!["• Detailed reasoning goes here."]);
}

fn reasoning_summary_height_matches_wrapped_rendering_for_url_like_content() {
    let summary = "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890/artifacts/reports/performance/summary/detail/with/a/very/long/path/that/keeps/going";
    let cell: Box<dyn HistoryCell> = Box::new(ReasoningSummaryCell::new(
        "High level reasoning".to_string(),
        summary.to_string(),
        &test_cwd(),
        false,
    ));
    let width: u16 = 24;

    let logical_height = cell.display_lines(width).len() as u16;
    let wrapped_height = cell.desired_height(width);
    let expected_wrapped_height = Paragraph::new(Text::from(cell.display_lines(width)))
        .wrap(Wrap { trim: false })
        .line_count(width) as u16;
    assert_eq!(wrapped_height, expected_wrapped_height);
    assert!(
        wrapped_height >= logical_height,
        "expected wrapped height to be at least logical line count ({logical_height}), got {wrapped_height}"
    );

    let wrapped_transcript_height = cell.desired_transcript_height(width);
    assert_eq!(wrapped_transcript_height, wrapped_height);

    let area = Rect::new(0, 0, width, wrapped_height);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    cell.render(area, &mut buf);

    let first_row = (0..area.width)
        .map(|x| {
            let symbol = buf[(x, 0)].symbol();
            if symbol.is_empty() {
                ' '
            } else {
                symbol.chars().next().unwrap_or(' ')
            }
        })
        .collect::<String>();
    assert!(
        first_row.contains("•"),
        "expected first rendered row to keep summary bullet visible, got: {first_row:?}"
    );
}

fn reasoning_summary_block_returns_reasoning_cell_when_feature_disabled() {
    let cell =
        new_reasoning_summary_block("Detailed reasoning goes here.".to_string(), &test_cwd());

    let rendered = render_transcript(cell.as_ref());
    assert_eq!(rendered, vec!["• Detailed reasoning goes here."]);
}

async fn reasoning_summary_block_respects_config_overrides() {
    let (_chaos_home, mut config) = test_config().await;
    config.model = Some("gpt-3.5-turbo".to_string());
    config.model_supports_reasoning_summaries = Some(true);
    let cell = new_reasoning_summary_block(
        "**High level reasoning**\n\nDetailed reasoning goes here.".to_string(),
        &test_cwd(),
    );

    let rendered_display = render_lines(&cell.display_lines(80));
    assert_eq!(rendered_display, vec!["• Detailed reasoning goes here."]);
}

fn reasoning_summary_block_falls_back_when_header_is_missing() {
    let cell = new_reasoning_summary_block(
        "**High level reasoning without closing".to_string(),
        &test_cwd(),
    );

    let rendered = render_transcript(cell.as_ref());
    assert_eq!(rendered, vec!["• **High level reasoning without closing"]);
}

fn reasoning_summary_block_falls_back_when_summary_is_missing() {
    let cell = new_reasoning_summary_block(
        "**High level reasoning without closing**".to_string(),
        &test_cwd(),
    );

    let rendered = render_transcript(cell.as_ref());
    assert_eq!(rendered, vec!["• High level reasoning without closing"]);

    let cell = new_reasoning_summary_block(
        "**High level reasoning without closing**\n\n  ".to_string(),
        &test_cwd(),
    );

    let rendered = render_transcript(cell.as_ref());
    assert_eq!(rendered, vec!["• High level reasoning without closing"]);
}

fn reasoning_summary_block_splits_header_and_summary_when_present() {
    let cell = new_reasoning_summary_block(
        "**High level plan**\n\nWe should fix the bug next.".to_string(),
        &test_cwd(),
    );

    let rendered_display = render_lines(&cell.display_lines(80));
    assert_eq!(rendered_display, vec!["• We should fix the bug next."]);

    let rendered_transcript = render_transcript(cell.as_ref());
    assert_eq!(rendered_transcript, vec!["• We should fix the bug next."]);
}

fn deprecation_notice_renders_summary_with_details() {
    let cell = new_deprecation_notice(
        "Deprecated setting `foo`".to_string(),
        Some("Use flag `bar` instead.".to_string()),
    );
    let lines = cell.display_lines(80);
    let rendered = render_lines(&lines);
    assert_eq!(
        rendered,
        vec![
            "⚠ Deprecated setting `foo`".to_string(),
            "Use flag `bar` instead.".to_string(),
        ]
    );
}
