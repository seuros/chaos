use crate::error::ApiError;
pub(crate) const MIME_APPLICATION_JSON: &str = "application/json";
pub(crate) const MIME_TEXT_EVENT_STREAM: &str = "text/event-stream";
use chaos_abi::RateLimitSnapshot;
use chaos_abi::ReasoningEffort as ReasoningEffortConfig;
use chaos_abi::ReasoningSummary as ReasoningSummaryConfig;
use chaos_abi::ResponseItem;
use chaos_abi::TokenUsage;
use chaos_abi::Verbosity as VerbosityConfig;
use rama::futures::Stream;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use tokio::sync::mpsc;

/// Read the opt-in, provider-neutral output cap without treating an invalid cap
/// as an uncapped request. The kernel normally validates this before dispatch.
pub(crate) fn max_output_tokens(
    request: &chaos_abi::TurnRequest,
) -> Result<Option<u32>, chaos_abi::AbiError> {
    request
        .extensions
        .get("max_output_tokens")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| chaos_abi::AbiError::InvalidRequest {
                    message: "max_output_tokens must be a positive u32".to_string(),
                })
        })
        .transpose()
}

/// Flattens a tool-call output body into the plain text that the chat-style
/// wire formats (Anthropic, chat completions, LSD) expect.
pub(crate) fn function_output_text(body: &chaos_ipc::models::FunctionCallOutputBody) -> String {
    match body {
        chaos_ipc::models::FunctionCallOutputBody::Text(text) => text.clone(),
        chaos_ipc::models::FunctionCallOutputBody::ContentItems(items) => items
            .iter()
            .filter_map(|c| match c {
                chaos_ipc::models::FunctionCallOutputContentItem::InputText { text } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Canonical input payload for the memory summarize endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct MemorySummarizeInput {
    pub model: String,
    #[serde(rename = "traces")]
    pub raw_memories: Vec<RawMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawMemory {
    pub id: String,
    pub metadata: RawMemoryMetadata,
    pub items: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawMemoryMetadata {
    pub source_path: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MemorySummarizeOutput {
    #[serde(rename = "trace_summary", alias = "raw_memory")]
    pub raw_memory: String,
    pub memory_summary: String,
}

#[derive(Debug)]
pub enum ResponseEvent {
    Created,
    OutputItemDone(ResponseItem),
    OutputItemAdded(ResponseItem),
    /// Emitted when the server includes `OpenAI-Model` on the stream response.
    /// This can differ from the requested model when backend safety routing applies.
    ServerModel(String),
    /// Emitted when `X-Reasoning-Included: true` is present on the response,
    /// meaning the server already accounted for past reasoning tokens and the
    /// client should not re-estimate them.
    ServerReasoningIncluded(bool),
    Completed {
        response_id: String,
        token_usage: Option<TokenUsage>,
    },
    OutputTextDelta(String),
    ReasoningSummaryDelta {
        delta: String,
        summary_index: i64,
    },
    ReasoningContentDelta {
        delta: String,
        content_index: i64,
    },
    ReasoningSummaryPartAdded {
        summary_index: i64,
    },
    RateLimits(RateLimitSnapshot),
    ModelsEtag(String),
    /// Context window the transport observed for the model that served this
    /// sample, in tokens (Claude Code reports it under `result.modelUsage`).
    /// Emitted before `Completed`.
    ModelContextWindow {
        model: String,
        context_window: i64,
    },
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Reasoning {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffortConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReasoningSummaryConfig>,
}

/// The OpenAI Responses API caps `reasoning.effort` at `max`; `ultra` is a
/// client-side tier that rides the wire as `max`.
pub(crate) fn effort_for_openai_wire(effort: ReasoningEffortConfig) -> ReasoningEffortConfig {
    match effort {
        ReasoningEffortConfig::Ultra => ReasoningEffortConfig::Max,
        other => other,
    }
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TextFormatType {
    #[default]
    JsonSchema,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextFormat {
    /// Format type used by the OpenAI text controls.
    pub r#type: TextFormatType,
    /// When true, the server is expected to strictly validate responses.
    pub strict: bool,
    /// JSON schema for the desired output.
    pub schema: Value,
    /// Friendly name for the format, used in telemetry/debugging.
    pub name: String,
}

/// Controls the `text` field for the Responses API, combining verbosity and
/// optional JSON schema output formatting.
#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<OpenAiVerbosity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<TextFormat>,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OpenAiVerbosity {
    Low,
    #[default]
    Medium,
    High,
}

impl From<VerbosityConfig> for OpenAiVerbosity {
    fn from(v: VerbosityConfig) -> Self {
        match v {
            VerbosityConfig::Low => OpenAiVerbosity::Low,
            VerbosityConfig::Medium => OpenAiVerbosity::Medium,
            VerbosityConfig::High => OpenAiVerbosity::High,
        }
    }
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ResponsesApiRequest {
    pub model: String,
    pub instructions: String,
    pub input: Vec<ResponseItem>,
    pub tools: Vec<serde_json::Value>,
    pub tool_choice: String,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<Reasoning>,
    pub store: bool,
    pub stream: bool,
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextControls>,
    /// Opt-in output budget; omitted rather than defaulted for ordinary turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

impl From<&ResponsesApiRequest> for ResponseCreateWsRequest {
    fn from(request: &ResponsesApiRequest) -> Self {
        Self {
            model: request.model.clone(),
            instructions: request.instructions.clone(),
            previous_response_id: None,
            input: request.input.clone(),
            tools: request.tools.clone(),
            tool_choice: request.tool_choice.clone(),
            parallel_tool_calls: request.parallel_tool_calls,
            reasoning: request.reasoning.clone(),
            store: request.store,
            include: request.include.clone(),
            service_tier: request.service_tier.clone(),
            prompt_cache_key: request.prompt_cache_key.clone(),
            text: request.text.clone(),
            max_output_tokens: request.max_output_tokens,
            generate: None,
            client_metadata: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ResponseCreateWsRequest {
    pub model: String,
    pub instructions: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    pub input: Vec<ResponseItem>,
    pub tools: Vec<Value>,
    pub tool_choice: String,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<Reasoning>,
    pub store: bool,
    // WebSocket v2 always streams and rejects the HTTP `stream` parameter.
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextControls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_metadata: Option<HashMap<String, String>>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum ResponsesWsRequest {
    #[serde(rename = "response.create")]
    ResponseCreate(ResponseCreateWsRequest),
}

#[derive(Serialize)]
#[serde(tag = "type", rename = "response.create")]
pub(crate) struct ResponseCreateWsRequestRef<'a> {
    pub model: &'a str,
    pub instructions: &'a str,
    pub input: &'a [ResponseItem],
    pub tools: &'a [Value],
    pub tool_choice: &'a str,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<&'a Reasoning>,
    pub store: bool,
    pub include: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<&'a TextControls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

impl<'a> From<&'a ResponsesApiRequest> for ResponseCreateWsRequestRef<'a> {
    fn from(request: &'a ResponsesApiRequest) -> Self {
        Self {
            model: &request.model,
            instructions: &request.instructions,
            input: &request.input,
            tools: &request.tools,
            tool_choice: &request.tool_choice,
            parallel_tool_calls: request.parallel_tool_calls,
            reasoning: request.reasoning.as_ref(),
            store: request.store,
            include: &request.include,
            service_tier: request.service_tier.as_deref(),
            prompt_cache_key: request.prompt_cache_key.as_deref(),
            text: request.text.as_ref(),
            max_output_tokens: request.max_output_tokens,
        }
    }
}

pub fn create_text_param_for_request(
    verbosity: Option<VerbosityConfig>,
    output_schema: &Option<Value>,
) -> Option<TextControls> {
    if verbosity.is_none() && output_schema.is_none() {
        return None;
    }

    Some(TextControls {
        verbosity: verbosity.map(std::convert::Into::into),
        format: output_schema.as_ref().map(|schema| TextFormat {
            r#type: TextFormatType::JsonSchema,
            strict: true,
            schema: schema.clone(),
            name: "codex_output_schema".to_string(),
        }),
    })
}

pub struct ResponseStream {
    pub rx_event: mpsc::Receiver<Result<ResponseEvent, ApiError>>,
}

impl Stream for ResponseStream {
    type Item = Result<ResponseEvent, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx_event.poll_recv(cx)
    }
}

/// The text a document travels as where a provider has no document block.
pub(crate) fn document_text(name: Option<&str>, text: &str) -> String {
    let header = name.map(|n| format!("[{n}]\n")).unwrap_or_default();
    format!("{header}{text}")
}

/// The description a freeform tool carries where only function tools exist.
pub(crate) fn freeform_tool_description(tool: &chaos_abi::FreeformToolDef) -> String {
    format!("{}\n\nFormat: {}", tool.description, tool.definition)
}

/// The single-string-input schema a freeform tool is wrapped in.
pub(crate) fn freeform_tool_parameters(tool: &chaos_abi::FreeformToolDef) -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "input": {
                "type": "string",
                "description": format!("Input in {} format: {}", tool.format_type, tool.syntax),
            }
        },
        "required": ["input"],
    })
}

/// The turn's input followed by its ephemeral items.
pub(crate) fn full_input(request: &chaos_abi::TurnRequest) -> Vec<ResponseItem> {
    [request.input.as_slice(), request.ephemeral.as_slice()].concat()
}

/// The command line of a local shell call.
pub(crate) fn local_shell_command(action: &chaos_ipc::models::LocalShellAction) -> String {
    match action {
        chaos_ipc::models::LocalShellAction::Exec(exec) => exec.command.join(" "),
    }
}

/// The request's model, or the adapter's default when the request names none.
pub(crate) fn model_or_default(
    request_model: &str,
    default_model: &Option<String>,
    provider: &str,
) -> Result<String, chaos_abi::AbiError> {
    if !request_model.is_empty() {
        return Ok(request_model.to_string());
    }
    default_model
        .clone()
        .ok_or_else(|| chaos_abi::AbiError::InvalidRequest {
            message: format!("no model configured for {provider} provider"),
        })
}

/// A document as the plain text part chat-style providers accept.
pub(crate) fn document_text_part(name: Option<&str>, text: &str) -> Value {
    serde_json::json!({"type": "text", "text": document_text(name, text)})
}

/// The event that opens an assistant message before its first text delta.
pub(crate) fn assistant_message_added() -> chaos_abi::TurnEvent {
    chaos_abi::TurnEvent::OutputItemAdded(ResponseItem::Message {
        id: None,
        role: "assistant".to_string(),
        content: vec![],
        phase: None,
        end_turn: None,
    })
}

/// Sends a model-discovery request that carries no body.
pub(crate) async fn send_models_request(
    egress: Option<chaos_client::Egress>,
    builder: rama::http::request::Builder,
) -> Result<rama::http::Response, chaos_abi::ListModelsError> {
    use rama::Service;

    let request = builder
        .body(rama::http::Body::empty())
        .map_err(models_failure)?;

    chaos_client::default_rama_http_client_with_egress(egress)
        .serve(request)
        .await
        .map_err(|e| models_failure(format_args!("transport: {e}")))
}

/// The failure a model-discovery response with an error `status` stands for.
pub(crate) async fn models_http_error(
    status: rama::http::StatusCode,
    response: rama::http::Response,
) -> chaos_abi::ListModelsError {
    use rama::http::body::util::BodyExt;

    let body = response
        .into_body()
        .collect()
        .await
        .map(|b| String::from_utf8_lossy(&b.to_bytes()).to_string())
        .unwrap_or_default();
    chaos_abi::ListModelsError::Failed {
        message: format!("HTTP {status}: {body}"),
    }
}

pub(crate) async fn models_response_body(
    response: rama::http::Response,
) -> Result<rama::bytes::Bytes, chaos_abi::ListModelsError> {
    use rama::http::body::util::BodyExt;

    Ok(response
        .into_body()
        .collect()
        .await
        .map_err(models_failure)?
        .to_bytes())
}

pub(crate) fn models_failure(error: impl std::fmt::Display) -> chaos_abi::ListModelsError {
    chaos_abi::ListModelsError::Failed {
        message: error.to_string(),
    }
}

pub(crate) fn decode_models_body<T: serde::de::DeserializeOwned>(
    body: &[u8],
) -> Result<T, chaos_abi::ListModelsError> {
    serde_json::from_slice(body).map_err(|e| models_failure(format_args!("parse: {e}")))
}

pub(crate) fn tool_arguments(arguments: String) -> String {
    if arguments.is_empty() {
        "{}".to_string()
    } else {
        arguments
    }
}
