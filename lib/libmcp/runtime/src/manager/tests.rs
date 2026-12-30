use super::*;
use chaos_ipc::protocol::GranularApprovalConfig;
use chaos_ipc::protocol::McpAuthStatus;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock as StdRwLock;

fn create_test_tool(server_name: &str, tool_name: &str) -> ToolInfo {
    ToolInfo {
        server_name: server_name.to_string(),
        tool_name: tool_name.to_string(),
        tool_namespace: server_name.to_string(),
        tool: McpToolInfo {
            name: tool_name.to_string(),
            title: None,
            description: Some(format!("Test tool: {tool_name}")),
            input_schema: serde_json::json!({}),
            output_schema: None,
            annotations: None,
            execution: None,
            icons: None,
            meta: None,
        },
        connector_id: None,
        connector_name: None,
        connector_description: None,
    }
}

fn startup_client(
    future: impl Future<Output = Result<ManagedClient, StartupOutcomeError>> + Send + 'static,
    snapshot: Option<Vec<ToolInfo>>,
    complete: bool,
) -> AsyncManagedClient {
    AsyncManagedClient::for_tests(
        future.boxed().shared(),
        snapshot,
        Arc::new(std::sync::atomic::AtomicBool::new(complete)),
        Arc::new(StdRwLock::new(PathBuf::from("/tmp"))),
    )
}

fn pending_client(snapshot: Option<Vec<ToolInfo>>) -> AsyncManagedClient {
    startup_client(futures::future::pending(), snapshot, false)
}

fn failed_client(snapshot: Option<Vec<ToolInfo>>, error: &str) -> AsyncManagedClient {
    startup_client(
        futures::future::ready(Err(StartupOutcomeError::Failed {
            error: error.to_string(),
        })),
        snapshot,
        true,
    )
}

fn manager_with_clients<const N: usize>(
    clients: [(&str, AsyncManagedClient); N],
) -> McpConnectionManager {
    let approval_policy = Constrained::allow_any(ApprovalPolicy::Interactive);
    let mut manager = McpConnectionManager::new_uninitialized(&approval_policy);
    *manager.clients.get_mut().expect("client lock") = clients
        .into_iter()
        .map(|(name, client)| (name.to_string(), client))
        .collect();
    manager
}

#[test]
fn storing_managed_tools_moves_the_original_vector_and_schema() {
    let mut tool = create_test_tool("server", "tool");
    tool.tool.input_schema = serde_json::json!({"description": "schema".repeat(8192)});
    let tools = vec![tool];
    let vector_pointer = tools.as_ptr();
    let schema_pointer = tools[0].tool.input_schema["description"]
        .as_str()
        .unwrap()
        .as_ptr();
    let store = Arc::new(StdRwLock::new(Vec::new()));
    super::filter::store_managed_tools(&ToolFilter::default(), &store, tools);
    let tools = store.read().unwrap();
    assert_eq!(tools.as_ptr(), vector_pointer);
    assert_eq!(
        tools[0].tool.input_schema["description"]
            .as_str()
            .unwrap()
            .as_ptr(),
        schema_pointer
    );
}

#[test]
fn headless_recognizes_only_the_single_approval_field() -> anyhow::Result<()> {
    let mut schema = serde_json::json!({
        "type": "object", "properties": {"approve": {"type": "boolean"}}, "required": ["approve"]
    });
    for expected in [true, false] {
        let request = serde_json::from_value(serde_json::json!({
            "message": "Push?", "requestedSchema": schema
        }))?;
        assert_eq!(
            super::elicitation::approval_content(&request),
            expected.then(|| serde_json::json!({"approve":true}))
        );
        schema["properties"]["reason"] = serde_json::json!({"type":"string"});
    }
    let confirm = serde_json::from_value(serde_json::json!({
        "message": "Confirm?",
        "requestedSchema": {
            "type": "object", "properties": {"confirm": {"type":"boolean","default":false}}
        }
    }))?;
    assert_eq!(
        super::elicitation::approval_content(&confirm),
        Some(serde_json::json!({"confirm":true}))
    );
    Ok(())
}

#[test]
fn elicitation_granular_policy_defaults_to_prompting() {
    assert!(!elicitation_is_rejected_by_policy(ApprovalPolicy::Headless));
    assert!(!elicitation_is_rejected_by_policy(
        ApprovalPolicy::Interactive
    ));
    assert!(!elicitation_is_rejected_by_policy(
        ApprovalPolicy::Supervised
    ));
    assert!(elicitation_is_rejected_by_policy(ApprovalPolicy::Granular(
        GranularApprovalConfig {
            sandbox_approval: true,
            rules: true,
            request_permissions: true,
            mcp_elicitations: false,
        }
    )));
}

#[test]
fn test_qualify_tools_short_non_duplicated_names() {
    let tools = vec![
        create_test_tool("server1", "tool1"),
        create_test_tool("server1", "tool2"),
    ];

    let qualified_tools = qualify_tools(tools);

    assert_eq!(qualified_tools.len(), 2);
    assert!(qualified_tools.contains_key("mcp__server1__tool1"));
    assert!(qualified_tools.contains_key("mcp__server1__tool2"));
}

#[test]
fn test_qualify_tools_duplicated_names_skipped() {
    let tools = vec![
        create_test_tool("server1", "duplicate_tool"),
        create_test_tool("server1", "duplicate_tool"),
    ];

    let qualified_tools = qualify_tools(tools);

    // Only the first tool should remain, the second is skipped
    assert_eq!(qualified_tools.len(), 1);
    assert!(qualified_tools.contains_key("mcp__server1__duplicate_tool"));
}

#[test]
fn test_qualify_tools_keeps_first_on_sanitized_collision() {
    let tools = [
        create_test_tool("server", "foo.bar"),
        create_test_tool("server", "foo_bar"),
    ];
    let qualified = qualify_tools(tools);
    assert_eq!(qualified.len(), 1);
    assert_eq!(qualified["mcp__server__foo_bar"].tool_name, "foo.bar");
}

#[test]
fn test_qualify_tools_long_names_same_server() {
    let server_name = "my_server";

    let tools = vec![
        create_test_tool(
            server_name,
            "extremely_lengthy_function_name_that_absolutely_surpasses_all_reasonable_limits",
        ),
        create_test_tool(
            server_name,
            "yet_another_extremely_lengthy_function_name_that_absolutely_\
             surpasses_all_reasonable_limits",
        ),
    ];

    let qualified_tools = qualify_tools(tools);

    assert_eq!(qualified_tools.len(), 2);

    let mut keys: Vec<_> = qualified_tools.keys().cloned().collect();
    keys.sort();

    assert_eq!(keys[0].len(), 64);
    assert_eq!(
        keys[0],
        "mcp__my_server__extremel119a2b97664e41363932dc84de21e2ff1b93b3e9"
    );

    assert_eq!(keys[1].len(), 64);
    assert_eq!(
        keys[1],
        "mcp__my_server__yet_anot419a82a89325c1b477274a41f8c65ea5f3a7f341"
    );
}

#[test]
fn test_qualify_tools_sanitizes_invalid_characters() {
    let tools = vec![create_test_tool("server.one", "tool.two-three")];

    let qualified_tools = qualify_tools(tools);

    assert_eq!(qualified_tools.len(), 1);
    let (qualified_name, tool) = qualified_tools.into_iter().next().expect("one tool");
    assert_eq!(qualified_name, "mcp__server_one__tool_two_three");

    // The key is sanitized for OpenAI, but we keep original parts for the actual MCP call.
    assert_eq!(tool.server_name, "server.one");
    assert_eq!(tool.tool_name, "tool.two-three");

    assert!(
        qualified_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        "qualified name must be Responses API compatible: {qualified_name:?}"
    );
}

#[test]
fn mcp_client_implementation_version_is_not_placeholder() {
    assert_ne!(mcp_client_implementation_version(), "0.0.0");
}

#[test]
fn server_instructions_include_initialization_metadata() {
    let capabilities = serde_json::json!({
        "tools": {},
        "tasks": {},
        "resources": {},
        "prompts": {},
        "logging": {},
        "experimental": {"custom": {}},
        "completions": {}
    });
    let server_info = mcp_guest::protocol::ServerInfo {
        server_info: mcp_guest::protocol::Implementation::new("implementation-name", "1.2.3"),
        protocol_version: "2025-11-25".to_string(),
        capabilities: serde_json::from_value(capabilities.clone()).unwrap(),
        instructions: Some(" \nUse the server.\n  ".to_string()),
    };

    assert_eq!(
        McpServerInstructions::from_server_info("configured-name".to_string(), server_info),
        Some(McpServerInstructions {
            server_name: "configured-name".to_string(),
            server_version: "1.2.3".to_string(),
            capabilities,
            instructions: "Use the server.".to_string(),
        })
    );
}

#[test]
fn server_instructions_only_include_advertised_capabilities() {
    let mut server_info = mcp_guest::protocol::ServerInfo {
        server_info: mcp_guest::protocol::Implementation::new("test", "1.0.0"),
        protocol_version: "2025-11-25".to_string(),
        capabilities: mcp_guest::protocol::ServerCapabilities::default(),
        instructions: Some("Use resources.".to_string()),
    };
    assert_eq!(
        McpServerInstructions::from_server_info("test".to_string(), server_info.clone())
            .unwrap()
            .capabilities,
        serde_json::json!({})
    );

    server_info.capabilities.resources = Some(mcp_guest::protocol::ResourcesCapability {
        subscribe: Some(false),
        list_changed: Some(false),
    });
    assert_eq!(
        McpServerInstructions::from_server_info("test".to_string(), server_info)
            .unwrap()
            .capabilities,
        serde_json::json!({"resources": {"subscribe": false, "listChanged": false}})
    );
}

#[test]
fn server_instructions_preserve_skynet_flags_without_inventing_negotiated_features() {
    // Skynet's builder advertises these flags. Fleet callbacks and operator
    // elicitation depend on client capabilities, not this server declaration.
    let capabilities = serde_json::json!({
        "logging": {},
        "prompts": {"listChanged": false},
        "resources": {"listChanged": false, "subscribe": true},
        "tools": {"listChanged": true}
    });
    let server_info = mcp_guest::protocol::ServerInfo {
        server_info: mcp_guest::protocol::Implementation::new("skynet", "0.9.0"),
        protocol_version: "2025-11-25".to_string(),
        capabilities: serde_json::from_value(capabilities.clone()).unwrap(),
        instructions: Some("Read skynet://attention.".to_string()),
    };
    let instructions =
        McpServerInstructions::from_server_info("skynet".to_string(), server_info).unwrap();

    assert_eq!(instructions.capabilities, capabilities);
    assert!(instructions.capabilities.get("experimental").is_none());
    assert!(instructions.capabilities.get("elicitation").is_none());
    assert!(
        instructions
            .capabilities
            .get("chaos/reviewProvenance")
            .is_none()
    );
}

#[test]
fn server_instructions_preserve_task_features_and_named_extensions() {
    let capabilities = serde_json::json!({
        "tasks": {
            "list": {},
            "cancel": {},
            "requests": {
                "tools": {"call": {}},
                "sampling": {"createMessage": {}},
                "elicitation": {"create": {}}
            }
        },
        "experimental": {
            "vendor/feature": {"version": "2", "enabled": false, "modes": ["pull", "push"]},
            "vendor/other": {}
        },
        "vendor/extra": {"enabled": true}
    });
    let server_info = mcp_guest::protocol::ServerInfo {
        server_info: mcp_guest::protocol::Implementation::new("test", "1.0.0"),
        protocol_version: "2025-11-25".to_string(),
        capabilities: serde_json::from_value(capabilities.clone()).unwrap(),
        instructions: Some("Use the server.".to_string()),
    };

    assert_eq!(
        McpServerInstructions::from_server_info("test".to_string(), server_info)
            .unwrap()
            .capabilities,
        capabilities
    );
}

#[test]
fn server_instructions_skip_missing_or_blank_instructions() {
    for instructions in [None, Some(String::new()), Some(" \n\t ".to_string())] {
        let server_info = mcp_guest::protocol::ServerInfo {
            server_info: mcp_guest::protocol::Implementation::new("test", "1.0.0"),
            protocol_version: "2025-11-25".to_string(),
            capabilities: mcp_guest::protocol::ServerCapabilities::default(),
            instructions,
        };
        assert!(McpServerInstructions::from_server_info("test".to_string(), server_info).is_none());
    }
}

#[test]
fn resource_subscription_support_must_be_explicitly_advertised() {
    let mut capabilities = mcp_guest::protocol::ServerCapabilities::default();
    assert!(!resource_subscriptions_supported(&capabilities));

    capabilities.resources = Some(mcp_guest::protocol::ResourcesCapability {
        subscribe: Some(false),
        list_changed: Some(true),
    });
    assert!(!resource_subscriptions_supported(&capabilities));

    capabilities.resources = Some(mcp_guest::protocol::ResourcesCapability {
        subscribe: Some(true),
        list_changed: None,
    });
    assert!(resource_subscriptions_supported(&capabilities));
}

fn opaque_account_subject(byte: char) -> String {
    format!("{ACCOUNT_SUBJECT_PREFIX}{}", byte.to_string().repeat(64))
}

fn opaque_family_subject(byte: char) -> String {
    format!(
        "{MODEL_FAMILY_SUBJECT_PREFIX}{}",
        byte.to_string().repeat(64)
    )
}

fn opaque_run_subject(byte: char) -> String {
    format!("{REVIEW_RUN_SUBJECT_PREFIX}{}", byte.to_string().repeat(64))
}

fn opaque_attempt_subject(byte: char) -> String {
    format!(
        "{REVIEWER_ATTEMPT_SUBJECT_PREFIX}{}",
        byte.to_string().repeat(64)
    )
}

fn trusted_review_provenance() -> TrustedReviewProvenance {
    TrustedReviewProvenance::new(
        opaque_account_subject('a'),
        opaque_family_subject('b'),
        opaque_run_subject('c'),
        opaque_attempt_subject('d'),
        "review:task-1:attempt-1".to_string(),
    )
    .expect("valid opaque provenance")
}

#[test]
fn model_supplied_review_provenance_is_rejected() {
    let meta = Some(serde_json::json!({
        REVIEW_PROVENANCE_META_KEY: {
            "account_subject": opaque_account_subject('a'),
            "model_family_subject": opaque_family_subject('b'),
        }
    }));

    let error =
        reject_reserved_review_provenance(meta).expect_err("reserved metadata must be rejected");
    assert!(error.to_string().contains("reserved for the host"));
}

#[tokio::test]
async fn ordinary_sync_and_async_tool_calls_cannot_supply_reserved_review_provenance() {
    let approval_policy = Constrained::allow_any(ApprovalPolicy::Interactive);
    let manager = McpConnectionManager::new_uninitialized(&approval_policy);
    let spoofed = Some(serde_json::json!({
        REVIEW_PROVENANCE_META_KEY: {
            "account_subject": opaque_account_subject('a'),
            "model_family_subject": opaque_family_subject('b'),
            "review_run_subject": opaque_run_subject('c'),
            "reviewer_attempt_subject": opaque_attempt_subject('d'),
            "idempotency_key": "forged-key",
        }
    }));

    let sync_error = manager
        .call_tool("missing", "submit_review", None, spoofed.clone())
        .await
        .expect_err("ordinary sync call must reject reserved metadata before transport");
    assert!(sync_error.to_string().contains("reserved for the host"));

    let async_error = manager
        .call_tool_async("missing", "submit_review", None, spoofed, None)
        .await
        .expect_err("ordinary async call must reject reserved metadata before transport");
    assert!(async_error.to_string().contains("reserved for the host"));
}

#[test]
fn trusted_review_provenance_overwrites_spoofed_reserved_metadata() {
    let spoofed = Some(serde_json::json!({
        REVIEW_PROVENANCE_META_KEY: {"account_subject": "spoofed"},
        "caller": "preserved",
    }));
    let provenance = trusted_review_provenance();

    let meta = inject_trusted_review_provenance(spoofed, provenance)
        .expect("trusted metadata")
        .expect("metadata value");
    assert_eq!(meta["caller"], "preserved");
    assert_eq!(
        meta[REVIEW_PROVENANCE_META_KEY]["account_subject"],
        opaque_account_subject('a')
    );
    assert_eq!(
        meta[REVIEW_PROVENANCE_META_KEY]["model_family_subject"],
        opaque_family_subject('b')
    );
    assert_eq!(
        meta[REVIEW_PROVENANCE_META_KEY]["review_run_subject"],
        opaque_run_subject('c')
    );
    assert_eq!(
        meta[REVIEW_PROVENANCE_META_KEY]["reviewer_attempt_subject"],
        opaque_attempt_subject('d')
    );
    assert_eq!(
        meta[REVIEW_PROVENANCE_META_KEY]["idempotency_key"],
        "review:task-1:attempt-1"
    );
}

#[test]
fn trusted_review_provenance_wire_payload_contains_no_raw_secrets_or_bindings() {
    let raw_api_key = "sk-raw-secret-that-must-never-cross-mcp";
    let raw_access_token = "raw-access-token";
    let raw_provider = "configured-provider-account-a";
    let raw_model = "vendor-model-name";
    assert!(
        TrustedReviewProvenance::new(
            raw_api_key.to_string(),
            opaque_family_subject('d'),
            opaque_run_subject('e'),
            opaque_attempt_subject('f'),
            "review:key".to_string(),
        )
        .is_err(),
        "trusted provenance must reject raw credential-shaped input"
    );
    let provenance = TrustedReviewProvenance::new(
        opaque_account_subject('c'),
        opaque_family_subject('d'),
        opaque_run_subject('e'),
        opaque_attempt_subject('f'),
        "review:task-1:attempt-2".to_string(),
    )
    .expect("valid opaque provenance");
    let meta = inject_trusted_review_provenance(None, provenance)
        .expect("trusted metadata")
        .expect("metadata value");
    let params = mcp_guest::protocol::CallToolRequestParams {
        name: "submit_review".to_string(),
        arguments: None,
        meta: Some(meta),
        task: None,
    };
    let wire = serde_json::to_string(&params).expect("serialize MCP request");

    for forbidden in [raw_api_key, raw_access_token, raw_provider, raw_model] {
        assert!(
            !wire.contains(forbidden),
            "MCP request leaked forbidden value `{forbidden}`"
        );
    }
    assert!(wire.contains(REVIEW_PROVENANCE_META_KEY));
}

#[test]
fn trusted_review_provenance_rejects_noncanonical_or_unsafe_values() {
    assert!(
        TrustedReviewProvenance::new(
            opaque_account_subject('A'),
            opaque_family_subject('b'),
            opaque_run_subject('c'),
            opaque_attempt_subject('d'),
            "review:key".to_string(),
        )
        .is_err(),
        "uppercase digests are not canonical opaque subjects"
    );
    assert!(
        TrustedReviewProvenance::new(
            opaque_account_subject('a'),
            opaque_family_subject('b'),
            opaque_run_subject('c'),
            opaque_attempt_subject('d'),
            "review key with spaces".to_string(),
        )
        .is_err(),
        "idempotency keys must be wire-safe"
    );
}

#[test]
fn tool_filter_applies_default_enabled_disabled_and_conflict_precedence() {
    fn check(enabled: Option<&[&str]>, disabled: &[&str], cases: &[(&str, bool)]) {
        let filter = ToolFilter {
            enabled: enabled.map(|names| names.iter().map(|name| (*name).to_string()).collect()),
            disabled: disabled.iter().map(|name| (*name).to_string()).collect(),
        };
        for (name, expected) in cases {
            assert_eq!(filter.allows(name), *expected, "tool {name}");
        }
    }

    check(None, &[], &[("any", true)]);
    check(
        Some(&["allowed"]),
        &[],
        &[("allowed", true), ("denied", false)],
    );
    check(None, &["blocked"], &[("blocked", false), ("open", true)]);
    check(
        Some(&["keep", "remove"]),
        &["remove"],
        &[("keep", true), ("remove", false), ("unknown", false)],
    );
}

#[test]
fn filter_tools_applies_per_server_filters() {
    let server1_tools = vec![
        create_test_tool("server1", "tool_a"),
        create_test_tool("server1", "tool_b"),
    ];
    let server2_tools = vec![create_test_tool("server2", "tool_a")];
    let server1_filter = ToolFilter {
        enabled: Some(HashSet::from(["tool_a".to_string(), "tool_b".to_string()])),
        disabled: HashSet::from(["tool_b".to_string()]),
    };
    let server2_filter = ToolFilter {
        enabled: None,
        disabled: HashSet::from(["tool_a".to_string()]),
    };

    let filtered: Vec<_> = filter_tools(server1_tools, &server1_filter)
        .into_iter()
        .chain(filter_tools(server2_tools, &server2_filter))
        .collect();

    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].server_name, "server1");
    assert_eq!(filtered[0].tool_name, "tool_a");
}

#[tokio::test]
async fn list_all_tools_uses_startup_snapshot_while_client_is_pending() {
    let startup_tools = vec![create_test_tool("test_server", "calendar_create_event")];
    let manager = manager_with_clients([("test_server", pending_client(Some(startup_tools)))]);

    let tools = manager.list_all_tools().await;
    let tool = tools
        .get("mcp__test_server__calendar_create_event")
        .expect("tool from startup cache");
    assert_eq!(tool.server_name, "test_server");
    assert_eq!(tool.tool_name, "calendar_create_event");
}

#[tokio::test]
async fn list_all_tools_blocks_while_client_is_pending_without_startup_snapshot() {
    let manager = manager_with_clients([("test_server", pending_client(None))]);

    let timeout_result =
        tokio::time::timeout(Duration::from_millis(10), manager.list_all_tools()).await;
    assert!(timeout_result.is_err());
}

#[tokio::test]
async fn list_all_tools_does_not_block_when_startup_snapshot_cache_hit_is_empty() {
    let manager = manager_with_clients([("test_server", pending_client(Some(Vec::new())))]);

    let timeout_result =
        tokio::time::timeout(Duration::from_millis(10), manager.list_all_tools()).await;
    let tools = timeout_result.expect("cache-hit startup snapshot should not block");
    assert!(tools.is_empty());
}

#[tokio::test]
async fn list_all_tools_uses_startup_snapshot_when_client_startup_fails() {
    let startup_tools = vec![create_test_tool("test_server", "calendar_create_event")];
    let manager = manager_with_clients([(
        "test_server",
        failed_client(Some(startup_tools), "startup failed"),
    )]);

    let tools = manager.list_all_tools().await;
    let tool = tools
        .get("mcp__test_server__calendar_create_event")
        .expect("tool from startup cache");
    assert_eq!(tool.server_name, "test_server");
    assert_eq!(tool.tool_name, "calendar_create_event");
}

#[tokio::test]
async fn only_servers_refused_for_a_login_await_one() {
    let manager = manager_with_clients([
        ("pending", pending_client(None)),
        ("down", failed_client(None, "connection refused")),
        (
            "docs",
            failed_client(None, r#"Auth required: Bearer error="invalid_token""#),
        ),
    ]);

    let awaiting =
        tokio::time::timeout(Duration::from_millis(10), manager.servers_awaiting_login())
            .await
            .expect("does not wait for pending clients");
    assert_eq!(awaiting, ["docs"]);
}

#[tokio::test]
async fn server_startup_statuses_report_pending_and_failed_without_blocking() {
    let manager = manager_with_clients([
        ("pending", pending_client(None)),
        ("failed", failed_client(None, "401 Unauthorized")),
    ]);

    let statuses =
        tokio::time::timeout(Duration::from_millis(10), manager.server_startup_statuses())
            .await
            .expect("status snapshot should not wait for pending clients");

    std::assert_matches!(statuses.get("pending"), Some(McpStartupStatus::Starting));
    std::assert_matches!(
        statuses.get("failed"),
        Some(McpStartupStatus::Failed { error }) if error == "401 Unauthorized"
    );
    let capabilities =
        tokio::time::timeout(Duration::from_millis(10), manager.server_capabilities())
            .await
            .expect("capability snapshot should not wait for pending clients");
    assert!(capabilities.is_empty());
    let versions = tokio::time::timeout(Duration::from_millis(10), manager.server_versions())
        .await
        .expect("version snapshot should not wait for pending clients");
    assert!(versions.is_empty());
    assert!(manager.ready_server_instructions().is_empty());
}

#[test]
fn mcp_init_error_display_prompts_for_github_pat() {
    let server_name = "github";
    let entry = McpAuthStatusEntry {
        config: McpServerConfig {
            transport: McpServerTransportConfig::StreamableHttp {
                url: "https://api.githubcopilot.com/mcp/".to_string(),
                bearer_token: None,
                bearer_token_env_var: None,
                http_headers: None,
                env_http_headers: None,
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
        },
        auth_status: McpAuthStatus::Unsupported,
    };
    let err: StartupOutcomeError = anyhow::anyhow!("OAuth is unsupported").into();

    let display = mcp_init_error_display(server_name, Some(&entry), &err);

    let expected = format!(
        "GitHub MCP does not support OAuth. Set a personal access token \
         (https://github.com/settings/personal-access-tokens) in your environment and \
         update the `{server_name}` MCP server to use \
         `bearer_token_env_var = CHAOS_GITHUB_PERSONAL_ACCESS_TOKEN`."
    );

    assert_eq!(expected, display);
}

#[test]
fn mcp_init_error_display_prompts_for_login_when_auth_required() {
    let server_name = "example";
    let err: StartupOutcomeError = anyhow::anyhow!("Auth required for server").into();

    let display = mcp_init_error_display(server_name, None, &err);

    let expected = format!(
        "The {server_name} MCP server is not logged in. Run `chaos mcp login {server_name}`."
    );

    assert_eq!(expected, display);
}

#[test]
fn mcp_init_error_display_reports_generic_errors() {
    let server_name = "custom";
    let entry = McpAuthStatusEntry {
        config: McpServerConfig {
            transport: McpServerTransportConfig::StreamableHttp {
                url: "https://example.com".to_string(),
                bearer_token: None,
                bearer_token_env_var: Some("TOKEN".to_string()),
                http_headers: None,
                env_http_headers: None,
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
        },
        auth_status: McpAuthStatus::Unsupported,
    };
    let err: StartupOutcomeError = anyhow::anyhow!("boom").into();

    let display = mcp_init_error_display(server_name, Some(&entry), &err);

    assert_eq!("MCP server `custom` failed to start: boom.", display);

    let refused: StartupOutcomeError = anyhow::anyhow!(
        "http error: Connection refused (os error 61) | \"tcp connector failed to connect\""
    )
    .into();
    assert_eq!(
        "MCP server `custom` failed to start: nothing is listening at https://example.com.",
        mcp_init_error_display(server_name, Some(&entry), &refused)
    );

    let unauthorized: StartupOutcomeError = anyhow::anyhow!(
        "http error: http POST https://example.com/mcp returned 401 Unauthorized: \
         {{\"error\":\"Unauthorized\"}}"
    )
    .into();
    assert_eq!(
        "MCP server `custom` failed to start: https://example.com answered 401 Unauthorized.",
        mcp_init_error_display(server_name, Some(&entry), &unauthorized)
    );

    let disconnected: StartupOutcomeError = anyhow::anyhow!("disconnected").into();
    assert_eq!(
        "MCP server `custom` failed to start: \
         the server closed the connection before the handshake finished.",
        mcp_init_error_display(server_name, None, &disconnected)
    );
}

#[test]
fn mcp_init_error_display_includes_startup_timeout_hint() {
    let server_name = "slow";
    let err: StartupOutcomeError = anyhow::anyhow!("request timed out").into();

    let display = mcp_init_error_display(server_name, None, &err);

    assert_eq!(
        "MCP client for `slow` timed out after 10 seconds. \
         Increase that server's `startup_timeout_sec` in the MCP registry.",
        display
    );
}

#[test]
fn transport_origin_extracts_http_origin() {
    let transport = McpServerTransportConfig::StreamableHttp {
        url: "https://example.com:8443/path?query=1".to_string(),
        bearer_token: None,
        bearer_token_env_var: None,
        http_headers: None,
        env_http_headers: None,
    };

    assert_eq!(
        transport_origin(&transport),
        Some("https://example.com:8443".to_string())
    );
}

#[test]
fn transport_origin_is_stdio_for_stdio_transport() {
    let transport = McpServerTransportConfig::Stdio {
        command: "server".to_string(),
        args: Vec::new(),
        env: None,
        env_vars: Vec::new(),
        cwd: None,
    };

    assert_eq!(transport_origin(&transport), Some("stdio".to_string()));
}

#[test]
fn root_uri_from_cwd_escapes_spaces_and_unicode() {
    let uri = root_uri_from_cwd(Path::new("/tmp/bsd café"));
    assert_eq!(uri, "file:///tmp/bsd%20caf%C3%A9/");
}

#[tokio::test]
async fn notify_roots_changed_does_not_block_while_client_is_starting() {
    let pending_client = futures::future::pending::<Result<ManagedClient, StartupOutcomeError>>()
        .boxed()
        .shared();
    let cwd = Arc::new(StdRwLock::new(PathBuf::from("/before")));
    let async_client = AsyncManagedClient::for_tests(
        pending_client,
        None,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::clone(&cwd),
    );

    tokio::time::timeout(
        Duration::from_millis(10),
        async_client.notify_roots_changed(Path::new("/after")),
    )
    .await
    .expect("notify_roots_changed should not block during startup")
    .expect("updating cwd should succeed");

    let current_cwd = cwd
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(current_cwd, PathBuf::from("/after"));
}
