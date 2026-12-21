use super::*;
use crate::config::ChatgptContextWindow;
use crate::config::OBSERVED_CHATGPT_AUTO_COMPACT_TOKEN_LIMIT;
use crate::config::OBSERVED_CHATGPT_CONTEXT_WINDOW_TOKENS;
use crate::config::test_config;
use chaos_abi::AbiModelInfo;

#[test]
fn tool_output_budget_leaves_room_in_known_windows_and_respects_overrides() {
    let mut config = test_config();
    config.tool_output_token_limit = None;
    for (window, tokens) in [(500_000, 25_000), (32_768, 3276)] {
        let model = model_info_from_abi(&AbiModelInfo {
            max_input_tokens: Some(window),
            ..unknown_model_abi()
        });
        let updated = with_config_overrides(model.clone(), &config);
        assert_eq!(updated.truncation_policy.limit, tokens * 4);
        config.tool_output_token_limit = Some(30_000);
        let updated = with_config_overrides(model, &config);
        assert_eq!(updated.truncation_policy.limit, 120_000);
        config.tool_output_token_limit = None;
    }
}

#[test]
fn with_config_overrides_never_yields_empty_base_instructions() {
    let model = unknown_model();
    // Catalog-only ModelInfo has empty base_instructions.
    assert!(model.base_instructions.is_empty());

    // After kern finalization the sentinel is replaced.
    let finalized = with_config_overrides(model, &test_config());
    assert!(!finalized.base_instructions.is_empty());
}

fn unknown_model() -> ModelInfo {
    model_info_from_abi(&unknown_model_abi())
}

fn unknown_model_abi() -> AbiModelInfo {
    AbiModelInfo {
        id: "unknown-model".to_string(),
        model_family: Default::default(),
        display_name: "unknown-model".to_string(),
        description: None,
        max_input_tokens: None,
        max_output_tokens: None,
        supports_thinking: false,
        supports_images: false,
        supports_structured_output: false,
        reasoning_efforts: Vec::new(),
        native_server_side_tools: vec![],
    }
}

#[test]
fn explicit_base_instructions_bypass_template_rendering() {
    let mut config = test_config();
    let literal = "{% if model.id %}{{ untouched }}{% endif %}\n";
    config.base_instructions = Some(literal.to_owned());

    let updated = with_config_overrides(unknown_model(), &config);

    assert_eq!(updated.base_instructions, literal);
    assert!(updated.model_messages.is_none());
}

#[test]
fn local_prompt_replaces_provider_instructions() {
    let mut model = unknown_model();
    model.base_instructions = "provider prompt".to_owned();
    let config = test_config();

    let updated = with_config_overrides(model, &config);

    assert_eq!(
        updated.base_instructions,
        crate::prompt_template::render(&updated, &config)
    );
    assert_ne!(updated.base_instructions, "provider prompt");
    assert!(updated.model_messages.is_none());
}

fn sol_model() -> ModelInfo {
    let mut model = unknown_model();
    model.slug = "gpt-5.6-sol".to_string();
    model.context_window = Some(272_000);
    model.auto_compact_token_limit = None;
    model
}

#[test]
fn observed_chatgpt_window_expands_sol_and_sets_conservative_compaction() {
    let model = sol_model();
    let mut config = test_config();
    config.chatgpt_context_window = ChatgptContextWindow::Observed400k;

    let updated = with_config_overrides(model, &config);

    assert_eq!(
        updated.context_window,
        Some(OBSERVED_CHATGPT_CONTEXT_WINDOW_TOKENS)
    );
    assert_eq!(
        updated.auto_compact_token_limit,
        Some(OBSERVED_CHATGPT_AUTO_COMPACT_TOKEN_LIMIT)
    );
}

#[test]
fn observed_chatgpt_window_does_not_change_other_models() {
    let mut model = unknown_model();
    model.context_window = Some(272_000);
    model.auto_compact_token_limit = None;
    let mut config = test_config();
    config.chatgpt_context_window = ChatgptContextWindow::Observed400k;

    let updated = with_config_overrides(model, &config);

    assert_eq!(updated.context_window, Some(272_000));
    assert_eq!(updated.auto_compact_token_limit, None);
}

#[test]
fn explicit_context_window_disables_observed_chatgpt_preset() {
    let model = sol_model();
    let mut config = test_config();
    config.chatgpt_context_window = ChatgptContextWindow::Observed400k;
    config.model_context_window = Some(500_000);

    let updated = with_config_overrides(model, &config);

    assert_eq!(updated.context_window, Some(500_000));
    assert_eq!(updated.auto_compact_token_limit, None);
}

#[test]
fn explicit_compaction_limit_overrides_observed_chatgpt_preset() {
    let model = sol_model();
    let mut config = test_config();
    config.chatgpt_context_window = ChatgptContextWindow::Observed400k;
    config.model_auto_compact_token_limit = Some(340_000);

    let updated = with_config_overrides(model, &config);

    assert_eq!(
        updated.context_window,
        Some(OBSERVED_CHATGPT_CONTEXT_WINDOW_TOKENS)
    );
    assert_eq!(updated.auto_compact_token_limit, Some(340_000));
}

#[test]
fn observed_context_window_fills_missing_catalog_window() {
    let model = with_observed_context_window(unknown_model(), Some(1_000_000));

    assert_eq!(model.context_window, Some(1_000_000));
    assert_eq!(model.auto_compact_token_limit, Some(800_000));
}

#[test]
fn observed_context_window_never_replaces_a_catalog_window() {
    let model = with_observed_context_window(sol_model(), Some(1_000_000));

    assert_eq!(model.context_window, Some(272_000));
    assert_eq!(model.auto_compact_token_limit, None);
}

#[test]
fn observed_context_window_ignores_absent_and_non_positive_values() {
    assert_eq!(
        with_observed_context_window(unknown_model(), None).context_window,
        None
    );
    assert_eq!(
        with_observed_context_window(unknown_model(), Some(0)).context_window,
        None
    );
}

#[test]
fn explicit_config_still_overrides_an_observed_window() {
    let mut config = test_config();
    config.model_context_window = Some(500_000);
    config.model_auto_compact_token_limit = Some(400_000);

    let model = with_config_overrides(
        with_observed_context_window(unknown_model(), Some(1_000_000)),
        &config,
    );

    assert_eq!(model.context_window, Some(500_000));
    assert_eq!(model.auto_compact_token_limit, Some(400_000));
}

#[test]
fn reasoning_summaries_override_only_enables_support() {
    for (model_support, override_support, expected) in [
        (false, true, true),
        (true, false, true),
        (false, false, false),
    ] {
        let mut model = unknown_model();
        model.supports_reasoning_summaries = model_support;
        let mut config = test_config();
        config.model_supports_reasoning_summaries = Some(override_support);
        let updated = with_config_overrides(model, &config);
        assert_eq!(
            updated.supports_reasoning_summaries, expected,
            "model={model_support}, override={override_support}"
        );
    }
}

#[test]
fn provider_native_tools_are_merged_from_config_and_base_url() {
    let mut model = unknown_model();
    model.native_server_side_tools = vec!["web_search".to_string()];
    let mut config = test_config();
    config.model_provider.base_url = Some("https://api.x.ai/v1".to_string());
    config.model_provider.native_server_side_tools = vec!["code_execution".to_string()];

    let updated = with_config_overrides(model, &config);

    assert_eq!(
        updated.native_server_side_tools,
        vec![
            "web_search".to_string(),
            "code_execution".to_string(),
            "x_search".to_string(),
        ]
    );
}

#[test]
fn provider_effort_levels_become_the_models_reasoning_levels() {
    use chaos_ipc::openai_models::ReasoningEffort;
    let model = model_info_from_abi(&AbiModelInfo {
        supports_thinking: true,
        reasoning_efforts: vec![
            ReasoningEffort::Low,
            ReasoningEffort::High,
            ReasoningEffort::Max,
        ],
        ..unknown_model_abi()
    });
    let levels: Vec<_> = model
        .supported_reasoning_levels
        .iter()
        .map(|preset| preset.effort)
        .collect();
    assert_eq!(
        levels,
        [
            ReasoningEffort::Low,
            ReasoningEffort::High,
            ReasoningEffort::Max
        ]
    );
    assert!(model.supports_reasoning_summaries);
    assert!(unknown_model().supported_reasoning_levels.is_empty());
}
