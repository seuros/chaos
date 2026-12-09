use std::path::PathBuf;

use chaos_ipc::ProcessId;
use chaos_ipc::models::{
    ContentItem, FunctionCallOutputBody, FunctionCallOutputContentItem, FunctionCallOutputPayload,
    ReasoningItemContent, ResponseItem,
};
use chaos_ipc::product::CHAOS_VERSION;
use chaos_ipc::protocol::{
    CompactedItem, RolloutItem, SessionMeta, SessionMetaLine, SessionSource, SubAgentSource,
};
use chaos_journald::{CreateProcessInput, ParentRef};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub agent: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Parent {
    pub process_id: ProcessId,
    pub depth: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionHeader {
    pub process_id: ProcessId,
    #[serde(default)]
    pub parent: Option<Parent>,
    pub origin: Origin,
    pub cwd: PathBuf,
    pub created_at: jiff::Timestamp,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model_provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Part {
    Text { text: String },
    Image { media_type: String, data: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ToolOutput {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Item {
    User {
        timestamp: jiff::Timestamp,
        parts: Vec<Part>,
    },
    Assistant {
        timestamp: jiff::Timestamp,
        text: String,
    },
    Reasoning {
        timestamp: jiff::Timestamp,
        text: String,
        #[serde(default)]
        signature: Option<String>,
    },
    ToolCall {
        timestamp: jiff::Timestamp,
        call_id: String,
        name: String,
        arguments: serde_json::Value,
    },
    ToolResult {
        timestamp: jiff::Timestamp,
        call_id: String,
        output: ToolOutput,
        #[serde(default)]
        is_error: bool,
    },
    Compaction {
        timestamp: jiff::Timestamp,
        summary: String,
    },
}

impl Item {
    pub(super) fn timestamp(&self) -> jiff::Timestamp {
        match self {
            Self::User { timestamp, .. }
            | Self::Assistant { timestamp, .. }
            | Self::Reasoning { timestamp, .. }
            | Self::ToolCall { timestamp, .. }
            | Self::ToolResult { timestamp, .. }
            | Self::Compaction { timestamp, .. } => *timestamp,
        }
    }

    pub(super) fn into_rollout(self) -> RolloutItem {
        match self {
            Self::User { parts, .. } => RolloutItem::ResponseItem(user_message(parts)),
            Self::Assistant { text, .. } => RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "assistant".to_string(),
                content: vec![ContentItem::OutputText { text }],
                end_turn: None,
                phase: None,
            }),
            Self::Reasoning {
                text, signature, ..
            } => RolloutItem::ResponseItem(ResponseItem::Reasoning {
                id: String::new(),
                summary: Vec::new(),
                content: Some(vec![ReasoningItemContent::ReasoningText { text }]),
                encrypted_content: signature,
            }),
            Self::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => RolloutItem::ResponseItem(ResponseItem::FunctionCall {
                id: None,
                name,
                namespace: None,
                arguments: arguments.to_string(),
                call_id,
                provider_metadata: None,
            }),
            Self::ToolResult {
                call_id,
                output,
                is_error,
                ..
            } => RolloutItem::ResponseItem(ResponseItem::FunctionCallOutput {
                call_id,
                output: FunctionCallOutputPayload {
                    body: match output {
                        ToolOutput::Text(text) => FunctionCallOutputBody::Text(text),
                        ToolOutput::Parts(parts) => FunctionCallOutputBody::ContentItems(
                            parts.into_iter().map(output_part).collect(),
                        ),
                    },
                    success: Some(!is_error),
                },
                tool_name: None,
            }),
            Self::Compaction { summary, .. } => RolloutItem::Compacted(CompactedItem {
                replacement_history: vec![user_message(vec![Part::Text {
                    text: summary.clone(),
                }])],
                message: summary,
            }),
        }
    }
}

fn data_url(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

fn user_message(parts: Vec<Part>) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: parts
            .into_iter()
            .map(|part| match part {
                Part::Text { text } => ContentItem::InputText { text },
                Part::Image { media_type, data } => ContentItem::InputImage {
                    image_url: data_url(&media_type, &data),
                },
            })
            .collect(),
        end_turn: None,
        phase: None,
    }
}

fn output_part(part: Part) -> FunctionCallOutputContentItem {
    match part {
        Part::Text { text } => FunctionCallOutputContentItem::InputText { text },
        Part::Image { media_type, data } => FunctionCallOutputContentItem::InputImage {
            image_url: data_url(&media_type, &data),
            detail: None,
        },
    }
}

impl SessionHeader {
    fn source(&self) -> SessionSource {
        match &self.parent {
            None => SessionSource::Imported,
            Some(parent) => SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id: parent.process_id,
                depth: parent.depth,
                agent_nickname: None,
                agent_role: None,
            }),
        }
    }

    pub(super) fn session_meta(&self) -> SessionMetaLine {
        let source = self.source();
        SessionMetaLine {
            meta: SessionMeta {
                id: self.process_id,
                forked_from_id: None,
                timestamp: self
                    .created_at
                    .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string(),
                cwd: self.cwd.clone(),
                originator: format!("{}/{}", self.origin.agent, self.origin.version),
                cli_version: CHAOS_VERSION.to_string(),
                agent_nickname: None,
                agent_role: None,
                source,
                model_provider: self.model_provider.clone(),
                base_instructions: None,
                dynamic_tools: None,
                memory_mode: None,
                protected_context: None,
            },
            git: None,
        }
    }

    pub(super) fn create_input(&self) -> CreateProcessInput {
        CreateProcessInput {
            process_id: self.process_id,
            parent: self.parent.as_ref().map(|parent| ParentRef {
                parent_process_id: parent.process_id,
                fork_at_seq: 0,
            }),
            source: self.source(),
            cwd: self.cwd.clone(),
            created_at: self.created_at,
            title: self.title.clone(),
            model_provider: self.model_provider.clone(),
            cli_version: Some(CHAOS_VERSION.to_string()),
        }
    }
}
