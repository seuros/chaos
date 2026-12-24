//! Lets the model define Lua tools, and keep them once the user agrees.

use chaos_halluacinate::{AuthoredTool, HalluacinateHandle, ScriptTool};
use chaos_parrot::sanitize::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::function_tool::FunctionCallError;
use crate::tools::context::{FunctionToolOutput, ToolInvocation};
use crate::tools::handlers::{extract_function_arguments, parse_arguments};
use crate::tools::registry::{ToolHandler, ToolKind};
use crate::user_documents::{self, DocumentKind};

/// Keeps authored tools apart from every built-in and MCP tool.
const PREFIX: &str = "lua_";
const SAVE: &str = "save_lua_tool";

pub struct LuaToolHandler {
    pub handle: HalluacinateHandle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveArgs {
    name: String,
}

impl ToolHandler for LuaToolHandler {
    type Output = FunctionToolOutput;

    fn kind(&self) -> ToolKind {
        ToolKind::Function
    }

    /// A session tool has no effects of its own; storing one does.
    fn is_mutating(
        &self,
        invocation: &ToolInvocation,
    ) -> impl std::future::Future<Output = bool> + Send + '_ {
        let saving = invocation.tool_name == SAVE;
        async move { saving }
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<Self::Output, FunctionCallError> {
        let arguments =
            extract_function_arguments(invocation.payload.clone(), &invocation.tool_name)?;
        let output = if invocation.tool_name == SAVE {
            let args: SaveArgs = parse_arguments(&arguments)?;
            self.save(&invocation, &args.name)
                .await
                .map_err(|error| FunctionCallError::RespondToModel(format!("{error:#}")))?
        } else {
            let args: CreateArgs = parse_arguments(&arguments)?;
            let tool = self
                .handle
                .define_tool(args.source, check)
                .await
                .map_err(FunctionCallError::RespondToModel)?;
            json!({"tool": tool.name, "calls": tool.calls, "lifetime": "session"})
        };
        Ok(FunctionToolOutput::from_text(
            output.to_string(),
            Some(true),
        ))
    }
}

impl LuaToolHandler {
    async fn save(
        &self,
        invocation: &ToolInvocation,
        name: &str,
    ) -> anyhow::Result<serde_json::Value> {
        use anyhow::Context;
        let authored = self
            .handle
            .authored_tool(name)
            .await
            .with_context(|| format!("no tool named `{name}` was created in this session"))?;
        let home = &invocation.turn.config.chaos_home;
        let replaces = user_documents::get(home, DocumentKind::Script, name)
            .await?
            .is_some();
        crate::human_approval::confirm(
            &invocation.session,
            &invocation.turn,
            "chaos-lua",
            "saving the Lua tool",
            approval_message(&authored, replaces),
        )
        .await?;
        user_documents::import(home, DocumentKind::Script, name, &authored.source).await?;
        Ok(json!({"saved": name, "applies": "new sessions"}))
    }
}

fn approval_message(authored: &AuthoredTool, replaces: bool) -> String {
    let ScriptTool {
        name,
        description,
        calls,
        ..
    } = &authored.tool;
    let calls = if calls.is_empty() {
        "none".to_string()
    } else {
        calls.join(", ")
    };
    let action = if replaces {
        "REPLACE the stored script"
    } else {
        "Load this Lua tool"
    };
    format!(
        "{action} in every new session?\n\nTool: {name}\nPurpose: {description}\n\
         Can call: {calls}\n\n{}",
        authored.source
    )
}

fn check(tool: &ScriptTool) -> Result<(), String> {
    let name = &tool.name;
    let valid = name.len() <= 64
        && name.strip_prefix(PREFIX).is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        });
    if !valid {
        return Err(format!(
            "tool name must be `{PREFIX}` followed by a-z, 0-9 or _, at most 64 characters"
        ));
    }
    if tool.description.trim().is_empty() {
        return Err("tool description must not be empty".to_string());
    }
    if let Some(control) = tool
        .calls
        .iter()
        .find(|call| chaos_synopsis::tree::is_control_tool(call))
    {
        return Err(format!("lua tools may not call `{control}`"));
    }
    JsonSchema::try_from(tool.input_schema.clone())
        .map(|_| ())
        .map_err(|error| format!("invalid input_schema: {error}"))
}

#[cfg(test)]
mod tests;
