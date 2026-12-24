//! Lua API surface — the `chaos` global table.
//!
//! Exposes `chaos.log.*`, `chaos.on()`, `chaos.tool()`, `chaos.call()`, and read-only
//! session context to Lua scripts. This is the only bridge between the
//! Lua world and Rust internals.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use chaos_snitch::tracing;
use mlua::Function;
use mlua::Lua;
use mlua::LuaSerdeExt;
use mlua::RegistryKey;
use mlua::Result as LuaResult;
use mlua::Table;
use mlua::Value;
use mlua::serde::SerializeOptions;
use serde_json::Value as JsonValue;

use crate::handle::HOOK_EVENTS;
use crate::handle::ScriptTool;

/// A user script stored in the runtime database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptSource {
    pub name: String,
    pub source: String,
}

/// Read-only session info injected into every script's `chaos` table.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
    pub provider: String,
    /// User-layer scripts, already read from the runtime database. Loaded in
    /// name order before project scripts.
    pub user_scripts: Vec<ScriptSource>,
    /// Whether `<cwd>/.chaos/scripts` may run. Project scripts are executable
    /// code shipped by a repository, so only trusted projects enable them.
    pub project_scripts_enabled: bool,
}

/// Shared mutable state collected from script registration calls.
/// The engine reads this after loading each script.
#[derive(Debug, Default)]
pub struct ScriptRegistrations {
    /// Hook event name → list of Lua function registry keys.
    pub hooks: HashMap<String, Vec<RegistryKey>>,
    /// Tool name → (spec, handler registry key).
    pub tools: HashMap<String, (ScriptTool, RegistryKey)>,
    /// Optional status-line renderer function.
    pub statusline_renderer: Option<RegistryKey>,
}

impl ScriptRegistrations {
    pub fn new() -> Self {
        Self::default()
    }
}

const CALL: &str = r#"
local yield = coroutine.yield
return function(name, args)
  local ok, value = yield(name, args)
  if ok then return value end
  error(value, 2)
end
"#;

/// Build the `chaos` table as a plain Lua table with functions and fields.
///
/// Uses plain functions (not methods) so `chaos.on(...)` dot-syntax works.
/// The colon form `chaos:on(...)` would also work but is not the documented API.
pub fn create_chaos_table(
    lua: &Lua,
    info: &Arc<SessionInfo>,
    registrations: &Arc<Mutex<ScriptRegistrations>>,
    script_name: &str,
) -> LuaResult<Table> {
    let chaos = lua.create_table()?;

    // Read-only session fields.
    chaos.set("session_id", info.session_id.as_str())?;
    chaos.set("cwd", info.cwd.as_str())?;
    chaos.set("provider", info.provider.as_str())?;

    // chaos.log sub-table.
    chaos.set("log", create_log_table(lua, script_name)?)?;

    // chaos.on(event_name, handler_fn)
    let regs = registrations.clone();
    chaos.set(
        "on",
        lua.create_function(move |lua, (event, handler): (String, Function)| {
            if !HOOK_EVENTS.iter().any(|(name, _)| *name == event) {
                let known: Vec<_> = HOOK_EVENTS.iter().map(|(name, _)| *name).collect();
                return Err(mlua::Error::runtime(format!(
                    "unknown event '{event}'; expected one of {}",
                    known.join(", ")
                )));
            }
            let key = lua.create_registry_value(handler)?;
            let mut guard = regs
                .lock()
                .map_err(|e| mlua::Error::runtime(format!("lock poisoned: {e}")))?;
            guard.hooks.entry(event).or_default().push(key);
            Ok(())
        })?,
    )?;

    // chaos.tool({ name, description, input_schema, handler })
    let regs = registrations.clone();
    chaos.set(
        "tool",
        lua.create_function(move |lua, spec: Table| {
            let name: String = spec.get("name")?;
            let description: String = spec.get("description")?;
            let input_schema: Value = spec.get("input_schema")?;
            let calls: Option<Vec<String>> = spec.get("calls")?;
            let handler: Function = spec.get("handler")?;

            let schema_json = json_from_lua_value(lua, &input_schema)?;
            let handler_key = lua.create_registry_value(handler)?;

            let tool = ScriptTool {
                name: name.clone(),
                description,
                input_schema: schema_json,
                calls: calls.unwrap_or_default(),
            };

            let mut guard = regs
                .lock()
                .map_err(|e| mlua::Error::runtime(format!("lock poisoned: {e}")))?;
            guard.tools.insert(name, (tool, handler_key));
            Ok(())
        })?,
    )?;

    // chaos.call(tool_name, args): suspends the handler until the host has
    // run the call, so nothing here ever touches the outside world.
    chaos.set("call", lua.load(CALL).eval::<Function>()?)?;

    // chaos.statusline(handler_fn)
    let regs = registrations.clone();
    chaos.set(
        "statusline",
        lua.create_function(move |lua, handler: Function| {
            let key = lua.create_registry_value(handler)?;
            let mut guard = regs
                .lock()
                .map_err(|e| mlua::Error::runtime(format!("lock poisoned: {e}")))?;
            guard.statusline_renderer = Some(key);
            Ok(())
        })?,
    )?;

    Ok(chaos)
}

/// Create the `chaos.log` sub-table that bridges to `tracing`.
pub fn create_log_table(lua: &Lua, script_name: &str) -> LuaResult<Table> {
    let log_table = lua.create_table()?;
    let name = script_name.to_owned();

    let name_info = name.clone();
    log_table.set(
        "info",
        lua.create_function(move |_lua, msg: String| {
            tracing::info!(script = %name_info, "{msg}");
            Ok(())
        })?,
    )?;

    let name_warn = name.clone();
    log_table.set(
        "warn",
        lua.create_function(move |_lua, msg: String| {
            tracing::warn!(script = %name_warn, "{msg}");
            Ok(())
        })?,
    )?;

    let name_debug = name;
    log_table.set(
        "debug",
        lua.create_function(move |_lua, msg: String| {
            tracing::debug!(script = %name_debug, "{msg}");
            Ok(())
        })?,
    )?;

    Ok(log_table)
}

/// Convert a Lua value to serde_json::Value (best effort).
pub fn json_from_lua_value(lua: &Lua, value: &Value) -> LuaResult<JsonValue> {
    let json: JsonValue = lua.from_value(value.clone())?;
    Ok(json)
}

/// Convert serde_json::Value to a Lua value.
pub fn lua_value_from_json(lua: &Lua, json: &JsonValue) -> LuaResult<Value> {
    // JSON null becomes nil: the default sentinel is truthy in Lua.
    let options = SerializeOptions::new().serialize_unit_to_null(false);
    lua.to_value_with(json, options)
}
