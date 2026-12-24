//! Halluacinate engine — owns the Lua VM, runs on a dedicated thread.
//!
//! The engine receives `ScriptRequest` messages via an mpsc channel and
//! dispatches them to the sandboxed scripts, each in its own VM.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use chaos_snitch::tracing;
use mlua::Function;
use mlua::IntoLuaMulti;
use mlua::Lua;
use mlua::MultiValue;
use mlua::Thread;
use mlua::Value;
use mlua::chunk::ChunkMode;
use mlua::thread::ThreadStatus;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use crate::api::ScriptRegistrations;
use crate::api::ScriptSource;
use crate::api::SessionInfo;
use crate::api::{self};
use crate::discovery;
use crate::handle::AuthoredTool;
use crate::handle::HOOK_EVENTS;
use crate::handle::HalluacinateHandle;
use crate::handle::HookVerdict;
use crate::handle::Loaded;
use crate::handle::PendingCall;
use crate::handle::ScriptRequest;
use crate::handle::ScriptTool;
use crate::handle::StatusLineSpan;
use crate::handle::ToolResult;
use crate::handle::ToolStep;
use crate::sandbox::Deadline;
use crate::sandbox::{self};

const DEFAULT_STATUSLINE_SCRIPT_NAME: &str = "__chaos_default_statusline__";
const DEFAULT_STATUSLINE_SCRIPT: &str = include_str!("../scripts/default_statusline.lua");

/// Lua time one invocation may use. Time spent waiting on `chaos.call` is free.
const INVOCATION_DEADLINE: Duration = Duration::from_secs(10);

/// Generous deadline for initial script loading (multiple scripts).
const LOAD_DEADLINE: Duration = Duration::from_secs(30);

/// Channel buffer size.
const CHANNEL_BUFFER: usize = 64;

/// Tool calls one invocation may make.
const MAX_CALLS: usize = 128;

/// Every authored tool owns a VM, so their number bounds their memory.
const MAX_AUTHORED_TOOLS: usize = 32;

const MAX_AUTHORED_SOURCE: usize = 64 * 1024;

/// One loaded script in its own VM.
struct Script {
    lua: Lua,
    /// Shared deadline handle — reset before each Lua call.
    deadline: Deadline,
    registrations: ScriptRegistrations,
    /// Set for tools the model defined in this session.
    authored: Option<AuthoredTool>,
}

impl Script {
    fn load(
        info: &Arc<SessionInfo>,
        name: &str,
        source: &str,
        limit: Duration,
    ) -> anyhow::Result<Self> {
        let lua = Lua::new();
        let deadline = sandbox::apply(&lua)?;
        deadline.reset(limit);
        let env = sandbox::new_script_env(&lua)?;
        let registrations = Arc::new(Mutex::new(ScriptRegistrations::new()));
        env.set(
            "chaos",
            api::create_chaos_table(&lua, info, &registrations, name)?,
        )?;
        // Text only: hand-made bytecode can break out of the VM.
        lua.load(source)
            .set_name(name)
            .set_mode(ChunkMode::Text)
            .set_environment(env)
            .exec()?;
        let registrations = std::mem::take(
            &mut *registrations
                .lock()
                .map_err(|e| anyhow::anyhow!("lock poisoned: {e}"))?,
        );
        Ok(Self {
            lua,
            deadline,
            registrations,
            authored: None,
        })
    }

    fn is_authored(&self, name: &str) -> bool {
        self.authored.as_ref().is_some_and(|a| a.tool.name == name)
    }
}

/// A tool invocation in progress. Holds its VM, so replacing the script
/// does not disturb it.
struct Invocation {
    lua: Lua,
    deadline: Deadline,
    thread: Thread,
    tool: String,
    allowed: Vec<String>,
    budget: Duration,
    calls: usize,
}

/// The Lua engine. Not `Send` — lives on a dedicated OS thread.
pub struct HalluacinateEngine {
    /// In load order; later registrations override earlier ones.
    scripts: Vec<Script>,
    /// Invocations waiting for the host to run a tool call.
    parked: HashMap<u64, (Weak<u64>, Invocation)>,
    next_ticket: u64,
    /// Session info shared with scripts.
    info: Arc<SessionInfo>,
    /// Working directory (for project script discovery).
    cwd: PathBuf,
    /// Stored user scripts, loaded before project scripts.
    user_scripts: Vec<ScriptSource>,
    /// Whether `<cwd>/.chaos/scripts` may run (trusted project).
    project_scripts_enabled: bool,
}

impl HalluacinateEngine {
    /// Create a new engine and load scripts from the standard directories.
    fn new(info: SessionInfo) -> (Self, Loaded) {
        let cwd = PathBuf::from(&info.cwd);
        let mut user_scripts = info.user_scripts.clone();
        user_scripts.sort_by(|a, b| a.name.cmp(&b.name));
        let mut engine = Self {
            scripts: Vec::new(),
            parked: HashMap::new(),
            next_ticket: 0,
            project_scripts_enabled: info.project_scripts_enabled,
            info: Arc::new(info),
            cwd,
            user_scripts,
        };
        let errors = engine.load_scripts();
        let hooks = engine
            .scripts
            .iter()
            .flat_map(|script| script.registrations.hooks.keys().cloned())
            .collect();
        (engine, Loaded { hooks, errors })
    }

    /// Load the built-in statusline, stored user scripts, then project
    /// scripts. Returns one message per script that failed.
    fn load_scripts(&mut self) -> Vec<String> {
        let started = Instant::now();
        let mut errors = Vec::new();
        let mut load = |name: &str, source: anyhow::Result<&str>| {
            let limit = LOAD_DEADLINE.saturating_sub(started.elapsed());
            match source.and_then(|source| Script::load(&self.info, name, source, limit)) {
                Ok(script) => self.scripts.push(script),
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        };
        load(
            DEFAULT_STATUSLINE_SCRIPT_NAME,
            Ok(DEFAULT_STATUSLINE_SCRIPT),
        );
        for script in &self.user_scripts {
            load(&script.name, Ok(&script.source));
        }
        let project_scripts = if self.project_scripts_enabled {
            discovery::discover_project_scripts(&self.cwd)
        } else {
            Vec::new()
        };
        for path in &project_scripts {
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            let source = std::fs::read_to_string(path);
            load(&name, source.as_deref().map_err(|e| anyhow::anyhow!("{e}")));
        }
        for error in &errors {
            tracing::warn!("failed to load lua script: {error}");
        }
        errors
    }

    /// Run every handler of `event`; one failing does not silence the rest.
    fn dispatch_hook(&self, event: &str, payload: &JsonValue) -> HookVerdict {
        let mut verdict = HookVerdict::default();
        for script in &self.scripts {
            for key in script.registrations.hooks.get(event).into_iter().flatten() {
                script.deadline.reset(INVOCATION_DEADLINE);
                let answer = (|| {
                    let payload = api::lua_value_from_json(&script.lua, payload)?;
                    let handler = script.lua.registry_value::<Function>(key)?;
                    apply_answer(event, handler.call(payload)?, &mut verdict)
                })();
                if let Err(e) = answer {
                    tracing::warn!(event, "lua hook error: {e}");
                    verdict.errors.push(e.to_string());
                }
            }
        }
        verdict
    }

    /// Start a Lua-defined tool as a coroutine, so `chaos.call` can suspend it.
    fn call_tool(&mut self, name: &str, args: &JsonValue) -> ToolStep {
        let Some((script, (tool, key))) = self
            .scripts
            .iter()
            .rev()
            .find_map(|script| Some((script, script.registrations.tools.get(name)?)))
        else {
            return failed(format!("no lua tool named '{name}'"));
        };
        let start = || -> mlua::Result<(Thread, Value)> {
            let handler = script.lua.registry_value::<Function>(key)?;
            Ok((
                script.lua.create_thread(handler)?,
                api::lua_value_from_json(&script.lua, args)?,
            ))
        };
        let (thread, args) = match start() {
            Ok(started) => started,
            Err(e) => return failed(format!("lua tool '{name}' error: {e}")),
        };
        let invocation = Invocation {
            lua: script.lua.clone(),
            deadline: script.deadline.clone(),
            thread,
            tool: name.to_owned(),
            allowed: tool.calls.clone(),
            budget: INVOCATION_DEADLINE,
            calls: 0,
        };
        self.advance(invocation, MultiValue::from_vec(vec![args]))
    }

    fn resume_tool(&mut self, ticket: u64, result: Result<JsonValue, String>) -> ToolStep {
        let Some((_, invocation)) = self.parked.remove(&ticket) else {
            return failed("this lua tool is no longer running".to_owned());
        };
        match call_outcome(&invocation.lua, result) {
            Ok(input) => self.advance(invocation, input),
            Err(e) => failed(format!("lua tool '{}' error: {e}", invocation.tool)),
        }
    }

    /// Run a tool until it returns or asks for a call it is allowed to make.
    fn advance(&mut self, mut run: Invocation, mut input: MultiValue) -> ToolStep {
        loop {
            run.deadline.reset(run.budget);
            let started = Instant::now();
            let resumed = run.thread.resume::<MultiValue>(input);
            run.budget = run.budget.saturating_sub(started.elapsed());
            let mut values = match resumed {
                Ok(values) => values,
                Err(e) => return failed(format!("lua tool '{}' error: {e}", run.tool)),
            };
            let first = values.pop_front().unwrap_or(Value::Nil);
            if run.thread.status() != ThreadStatus::Resumable {
                return match tool_output(&run.lua, first) {
                    Ok(output) => ToolStep::Done(ToolResult {
                        success: true,
                        output,
                    }),
                    Err(e) => failed(format!("lua tool '{}' returned {e}", run.tool)),
                };
            }
            run.calls += 1;
            if run.calls > MAX_CALLS {
                return failed(format!(
                    "lua tool '{}' made more than {MAX_CALLS} calls",
                    run.tool
                ));
            }
            let refusal = match requested_call(&run, first, values.pop_front()) {
                Ok((tool, args)) => {
                    let id = self.next_ticket;
                    self.next_ticket += 1;
                    let ticket = Arc::new(id);
                    self.parked.insert(id, (Arc::downgrade(&ticket), run));
                    return ToolStep::Call(PendingCall { tool, args, ticket });
                }
                Err(refusal) => refusal,
            };
            input = match call_outcome(&run.lua, Err(refusal)) {
                Ok(input) => input,
                Err(e) => return failed(format!("lua tool '{}' error: {e}", run.tool)),
            };
        }
    }

    /// Load a script the model wrote. It may define one tool and nothing else.
    fn define_tool(
        &mut self,
        source: String,
        check: fn(&ScriptTool) -> Result<(), String>,
    ) -> Result<ScriptTool, String> {
        if source.len() > MAX_AUTHORED_SOURCE {
            return Err(format!("script exceeds {MAX_AUTHORED_SOURCE} bytes"));
        }
        let mut script = Script::load(&self.info, "tool", &source, INVOCATION_DEADLINE)
            .map_err(|e| e.to_string())?;
        let registered = &script.registrations;
        if !registered.hooks.is_empty() || registered.statusline_renderer.is_some() {
            return Err("only chaos.tool is available here".to_owned());
        }
        let mut tools = registered.tools.values();
        let (Some((tool, _)), None) = (tools.next(), tools.next()) else {
            return Err("the script must call chaos.tool exactly once".to_owned());
        };
        check(tool)?;
        let tool = tool.clone();
        script.authored = Some(AuthoredTool {
            tool: tool.clone(),
            source,
        });
        self.scripts.retain(|s| !s.is_authored(&tool.name));
        let authored = self.scripts.iter().filter(|s| s.authored.is_some());
        if authored.count() >= MAX_AUTHORED_TOOLS {
            return Err(format!(
                "a session holds at most {MAX_AUTHORED_TOOLS} such tools; redefine one"
            ));
        }
        self.scripts.push(script);
        Ok(tool)
    }

    fn authored_tool(&self, name: &str) -> Option<AuthoredTool> {
        self.scripts
            .iter()
            .find(|script| script.is_authored(name))
            .and_then(|script| script.authored.clone())
    }

    /// List all tools registered by scripts, by name.
    fn list_tools(&self) -> Vec<ScriptTool> {
        self.scripts
            .iter()
            .flat_map(|script| &script.registrations.tools)
            .map(|(name, (tool, _))| (name, tool))
            .collect::<BTreeMap<_, _>>()
            .into_values()
            .cloned()
            .collect()
    }

    /// Render a status line using the registered Lua function.
    fn render_statusline(&self, ctx: &JsonValue) -> Option<Vec<StatusLineSpan>> {
        let (script, key) = self.scripts.iter().rev().find_map(|script| {
            Some((script, script.registrations.statusline_renderer.as_ref()?))
        })?;
        script.deadline.reset(INVOCATION_DEADLINE);
        let func = script.lua.registry_value::<Function>(key).ok()?;
        let lua_ctx = api::lua_value_from_json(&script.lua, ctx).ok()?;
        let result = func.call::<Value>(lua_ctx).ok()?;
        parse_statusline_result(result)
    }

    /// Run the engine recv loop. Blocks until shutdown.
    pub fn run(mut self, mut rx: mpsc::Receiver<ScriptRequest>) {
        while let Some(req) = rx.blocking_recv() {
            self.parked
                .retain(|_, (ticket, _)| ticket.strong_count() > 0);
            match req {
                ScriptRequest::DispatchHook {
                    event,
                    payload,
                    reply,
                } => {
                    let result = self.dispatch_hook(&event, &payload);
                    let _ = reply.send(result);
                }
                ScriptRequest::CallTool { name, args, reply } => {
                    let result = self.call_tool(&name, &args);
                    let _ = reply.send(result);
                }
                ScriptRequest::ResumeTool {
                    ticket,
                    result,
                    reply,
                } => {
                    let _ = reply.send(self.resume_tool(*ticket, result));
                }
                ScriptRequest::DefineTool {
                    source,
                    check,
                    reply,
                } => {
                    let _ = reply.send(self.define_tool(source, check));
                }
                ScriptRequest::AuthoredTool { name, reply } => {
                    let _ = reply.send(self.authored_tool(&name));
                }
                ScriptRequest::ListTools { reply } => {
                    let _ = reply.send(self.list_tools());
                }
                ScriptRequest::RenderStatusLine { ctx, reply } => {
                    let result = self.render_statusline(&ctx);
                    let _ = reply.send(result);
                }
                ScriptRequest::Shutdown => {
                    tracing::info!("halluacinate engine shutting down");
                    break;
                }
            }
        }
    }
}

fn failed(output: String) -> ToolStep {
    ToolStep::Done(ToolResult {
        success: false,
        output,
    })
}

/// Fold one handler's return value into the verdict. Anything unexpected is an
/// error: a misspelled `deny` must not read as consent.
fn apply_answer(event: &str, answer: Value, verdict: &mut HookVerdict) -> mlua::Result<()> {
    let table = match answer {
        Value::Nil => return Ok(()),
        Value::Table(table) => table,
        other => {
            return Err(mlua::Error::runtime(format!(
                "{event} handler returned a {}; return a table or nothing",
                other.type_name()
            )));
        }
    };
    let allowed = HOOK_EVENTS
        .iter()
        .find(|(name, _)| *name == event)
        .map_or(&[][..], |(_, fields)| *fields);
    let mut answers = Vec::new();
    for pair in table.pairs::<String, String>() {
        let (field, text) = pair?;
        if !allowed.contains(&field.as_str()) || text.trim().is_empty() {
            return Err(mlua::Error::runtime(format!(
                "{event} handler returned an unusable '{field}'"
            )));
        }
        answers.push((field, text));
    }
    for (field, text) in answers {
        match field.as_str() {
            "context" => verdict.context.push(text),
            "stop" => {
                verdict.stop.get_or_insert(text);
            }
            "deny" => {
                verdict.deny.get_or_insert(text);
            }
            _ => {
                verdict.resume.get_or_insert(text);
            }
        }
    }
    Ok(())
}

/// What `chaos.call` sees when it wakes up: `true, value` or `false, message`.
fn call_outcome(lua: &Lua, result: Result<JsonValue, String>) -> mlua::Result<MultiValue> {
    match result {
        Ok(value) => (true, api::lua_value_from_json(lua, &value)?),
        Err(message) => (false, Value::String(lua.create_string(message)?)),
    }
    .into_lua_multi(lua)
}

fn requested_call(
    run: &Invocation,
    name: Value,
    args: Option<Value>,
) -> Result<(String, JsonValue), String> {
    let Value::String(name) = name else {
        return Err("chaos.call needs a tool name".to_owned());
    };
    let name = name.to_string_lossy();
    if !run.allowed.contains(&name) {
        return Err(format!("'{name}' is not listed in this tool's `calls`"));
    }
    let args = match args {
        None | Some(Value::Nil) => JsonValue::Object(serde_json::Map::new()),
        Some(args) => api::json_from_lua_value(&run.lua, &args).map_err(|e| e.to_string())?,
    };
    if !args.is_object() {
        return Err("chaos.call arguments must be a table with named fields".to_owned());
    }
    Ok((name, args))
}

fn tool_output(lua: &Lua, value: Value) -> mlua::Result<String> {
    match value {
        Value::Nil => Ok(String::new()),
        Value::String(text) => Ok(text.to_string_lossy()),
        value => Ok(api::json_from_lua_value(lua, &value)?.to_string()),
    }
}

fn parse_statusline_result(value: Value) -> Option<Vec<StatusLineSpan>> {
    let table = match value {
        Value::String(text) => {
            return Some(vec![StatusLineSpan {
                text: text.to_string_lossy(),
                color: None,
                bold: false,
                line_break: false,
            }]);
        }
        Value::Table(t) => t,
        _ => return None,
    };
    let mut spans = Vec::new();
    for pair in table.sequence_values::<Value>() {
        let Ok(Value::Table(entry)) = pair else {
            continue;
        };
        let text: String = entry.get("text").unwrap_or_default();
        let color: Option<String> = entry.get("color").ok().and_then(|v: Value| match v {
            Value::String(s) => Some(s.to_string_lossy()),
            _ => None,
        });
        let bold: bool = entry.get("bold").unwrap_or(false);
        let line_break: bool = entry.get("line_break").unwrap_or(false);
        spans.push(StatusLineSpan {
            text,
            color,
            bold,
            line_break,
        });
    }
    Some(spans)
}

/// Spawn the engine on a blocking thread and return an async handle.
pub fn spawn(info: SessionInfo) -> anyhow::Result<HalluacinateHandle> {
    let (tx, rx) = mpsc::channel(CHANNEL_BUFFER);
    let (engine, loaded) = HalluacinateEngine::new(info);

    std::thread::Builder::new()
        .name("halluacinate".to_owned())
        .spawn(move || engine.run(rx))?;

    Ok(HalluacinateHandle::new(tx, loaded))
}

#[cfg(test)]
mod tests;
