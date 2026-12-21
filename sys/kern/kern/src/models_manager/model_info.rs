use chaos_ipc::openai_models::ModelInfo;

use crate::config::ChatgptContextWindow;
use crate::config::Config;
use crate::config::OBSERVED_CHATGPT_AUTO_COMPACT_TOKEN_LIMIT;
use crate::config::OBSERVED_CHATGPT_CONTEXT_WINDOW_TOKENS;
use crate::truncate::approx_bytes_for_tokens;

// Re-export pure ABI conversion from the catalog crate.
pub use chaos_model_catalog::model_info_from_abi;

/// Fill a context window the catalog did not provide from one the transport
/// observed (Claude Code reports it under clamp). A catalog window is never
/// replaced, and [`with_config_overrides`] runs afterwards, so explicit
/// `model_context_window` and `model_auto_compact_token_limit` still win. The
/// auto-compaction default follows the catalog rule (80%) so an observed
/// window behaves like a fetched one.
pub(crate) fn with_observed_context_window(
    mut model: ModelInfo,
    observed_context_window: Option<i64>,
) -> ModelInfo {
    if model.context_window.is_none()
        && let Some(context_window) = observed_context_window.filter(|window| *window > 0)
    {
        model.context_window = Some(context_window);
        if model.auto_compact_token_limit.is_none() {
            model.auto_compact_token_limit = Some(
                chaos_model_catalog::default_auto_compact_token_limit(context_window),
            );
        }
    }
    model
}

pub(crate) fn with_config_overrides(mut model: ModelInfo, config: &Config) -> ModelInfo {
    model.model_family = config.model_provider.family_for_model(
        &config.model_provider_id,
        &model.slug,
        &model.model_family,
    );

    if let Some(supports_reasoning_summaries) = config.model_supports_reasoning_summaries
        && supports_reasoning_summaries
    {
        model.supports_reasoning_summaries = true;
    }
    // Antigravity (`agy`) does not publish a remote model catalog; when fallback
    // metadata is synthesized for a Gemini slug under Antigravity, advertise
    // native audio input without widening `default_input_modalities()` or
    // overriding explicit catalog entries.
    if model.used_fallback_model_metadata
        && config.clamp_backend == crate::config::ClampBackend::Antigravity
        && model
            .slug
            .rsplit('/')
            .next()
            .is_some_and(|slug| slug.starts_with("gemini-"))
        && !model
            .input_modalities
            .contains(&chaos_ipc::openai_models::InputModality::Audio)
    {
        model
            .input_modalities
            .push(chaos_ipc::openai_models::InputModality::Audio);
    }
    let use_observed_chatgpt_window = config.model_context_window.is_none()
        && config.chatgpt_context_window == ChatgptContextWindow::Observed400k
        && config.model_provider.is_openai()
        && model.slug == "gpt-5.6-sol";

    if let Some(context_window) = config.model_context_window {
        model.context_window = Some(context_window);
    } else if use_observed_chatgpt_window {
        model.context_window = Some(OBSERVED_CHATGPT_CONTEXT_WINDOW_TOKENS);
    }
    if let Some(auto_compact_token_limit) = config.model_auto_compact_token_limit {
        model.auto_compact_token_limit = Some(auto_compact_token_limit);
    } else if use_observed_chatgpt_window {
        model.auto_compact_token_limit = Some(OBSERVED_CHATGPT_AUTO_COMPACT_TOKEN_LIMIT);
    }
    // Catalogs (including cached entries) can use the entire context as the
    // per-tool budget. Leave room for the existing conversation, parallel
    // calls and generation, without enlarging smaller provider defaults.
    if config.tool_output_token_limit.is_none()
        && let Some(window) = model.context_window.filter(|w| *w > 0)
    {
        let budget = (window / 10).clamp(1, 25_000);
        let limit = match model.truncation_policy.mode {
            chaos_ipc::openai_models::TruncationMode::Bytes => budget * 4,
            chaos_ipc::openai_models::TruncationMode::Tokens => budget,
        };
        model.truncation_policy.limit = model.truncation_policy.limit.min(limit);
    }
    if let Some(token_limit) = config.tool_output_token_limit {
        use chaos_ipc::openai_models::TruncationMode;
        model.truncation_policy = match model.truncation_policy.mode {
            TruncationMode::Bytes => {
                use chaos_ipc::openai_models::TruncationPolicyConfig;
                let byte_limit =
                    i64::try_from(approx_bytes_for_tokens(token_limit)).unwrap_or(i64::MAX);
                TruncationPolicyConfig::bytes(byte_limit)
            }
            TruncationMode::Tokens => {
                use chaos_ipc::openai_models::TruncationPolicyConfig;
                let limit = i64::try_from(token_limit).unwrap_or(i64::MAX);
                TruncationPolicyConfig::tokens(limit)
            }
        };
    }

    // Merge provider-config and provider-derived native tools on top of the
    // ABI-derived ones (union, no duplicates). Providers that run web search
    // themselves must own it for every model they serve, catalogued or not, so
    // that the client-managed `web_search` tool with its `external_web_access`
    // argument is never injected alongside the provider's own.
    let provider_tools = config
        .model_provider
        .native_server_side_tools
        .iter()
        .cloned()
        .chain(
            crate::model_provider_info::native_server_side_tools_for_url(
                config.model_provider.base_url.as_deref(),
            ),
        );
    for tool in provider_tools {
        if !model.native_server_side_tools.contains(&tool) {
            model.native_server_side_tools.push(tool);
        }
    }

    if let Some(base_instructions) = &config.base_instructions {
        model.base_instructions = base_instructions.clone();
        model.model_messages = None;
    } else {
        // Always override server-supplied instructions with the rendered local prompt.
        // The server sends OpenAI-branded personality; ChaOS has its own identity.
        model.base_instructions = crate::prompt_template::render(&model, config);
        model.model_messages = None;
    }

    model
}

#[cfg(test)]
mod tests;
