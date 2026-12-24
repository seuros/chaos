//! Lua sandbox — strips dangerous globals, enforces resource limits.
//!
//! The sandbox removes filesystem, network, and debug access from Lua.
//! Scripts get `string`, `table`, `math`, `utf8`, `coroutine`, and the
//! safe builtins. Nothing else.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use mlua::HookTriggers;
use mlua::Lua;
use mlua::Result as LuaResult;
use mlua::VmState;

/// Maximum memory a Lua VM may allocate (8 MiB).
const MEMORY_LIMIT: usize = 8 * 1024 * 1024;

/// Check the deadline every N VM instructions.
const INSTRUCTION_INTERVAL: u32 = 100_000;

const DEADLINE_EXCEEDED: &str = "script exceeded execution deadline";

/// Globals that get nuked from orbit.
const DANGEROUS_GLOBALS: &[&str] = &[
    "os",
    "io",
    "debug",
    "package",
    "loadfile",
    "dofile",
    "collectgarbage",
    "require",
    "load", // can load arbitrary bytecode
];

/// Shared deadline that the engine resets before each Lua invocation.
#[derive(Clone)]
pub struct Deadline {
    /// Epoch instant (set once at construction).
    epoch: Instant,
    /// Deadline as millis since epoch. The instruction hook reads this.
    deadline_ms: Arc<AtomicU64>,
    /// Set to true when the deadline is exceeded.
    pub killed: Arc<AtomicBool>,
}

impl Deadline {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            deadline_ms: Arc::new(AtomicU64::new(u64::MAX)),
            killed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Reset the deadline to `duration` from now.
    pub fn reset(&self, duration: Duration) {
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        let deadline = now_ms.saturating_add(duration.as_millis() as u64);
        self.deadline_ms.store(deadline, Ordering::Relaxed);
        self.killed.store(false, Ordering::Relaxed);
    }

    /// Check if the deadline has passed.
    fn is_expired(&self) -> bool {
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        now_ms >= self.deadline_ms.load(Ordering::Relaxed)
    }
}

/// Strip dangerous globals and enforce resource limits on a Lua VM.
/// Returns a `Deadline` handle the engine uses to reset the timer
/// before each Lua call.
pub fn apply(lua: &Lua) -> LuaResult<Deadline> {
    strip_globals(lua)?;
    set_memory_limit(lua)?;
    let deadline = set_instruction_limit(lua)?;
    guard_error_traps(lua, &deadline)?;
    Ok(deadline)
}

/// Remove all dangerous globals from the Lua state.
fn strip_globals(lua: &Lua) -> LuaResult<()> {
    let globals = lua.globals();
    for name in DANGEROUS_GLOBALS {
        globals.raw_set(*name, mlua::Value::Nil)?;
    }
    Ok(())
}

/// Cap memory allocation.
fn set_memory_limit(lua: &Lua) -> LuaResult<()> {
    lua.set_memory_limit(MEMORY_LIMIT)?;
    Ok(())
}

/// Install an instruction-count hook. The hook checks a shared deadline
/// that the engine resets before each call.
fn set_instruction_limit(lua: &Lua) -> LuaResult<Deadline> {
    let deadline = Deadline::new();
    let dl = deadline.clone();

    // Global: a plain hook covers only the main thread, not coroutines.
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(INSTRUCTION_INTERVAL),
        move |_lua, _debug| {
            if dl.is_expired() {
                dl.killed.store(true, Ordering::Relaxed);
                Err(mlua::Error::runtime(DEADLINE_EXCEEDED))
            } else {
                Ok(VmState::Continue)
            }
        },
    )?;

    Ok(deadline)
}

/// Make the deadline uncatchable. `pcall`, `xpcall` and `coroutine.resume`
/// would otherwise hand it to the script as an ordinary error to loop on.
fn guard_error_traps(lua: &Lua, deadline: &Deadline) -> LuaResult<()> {
    let killed = deadline.killed.clone();
    let check = lua.create_function(move |_, ()| {
        if killed.load(Ordering::Relaxed) {
            Err(mlua::Error::runtime(DEADLINE_EXCEEDED))
        } else {
            Ok(())
        }
    })?;
    lua.load(
        r#"
local check = ...
local raw_pcall, raw_resume = pcall, coroutine.resume
local function pass(...)
  check()
  return ...
end
function pcall(...)
  return pass(raw_pcall(...))
end
function coroutine.resume(...)
  return pass(raw_resume(...))
end
local function handled(handler, ok, ...)
  if ok then return true, ... end
  return false, handler(...)
end
function xpcall(f, handler, ...)
  return handled(handler, pcall(f, ...))
end
"#,
    )
    .call(check)
}

/// Create a sandboxed environment table for a script.
///
/// Each script gets its own _copies_ of the standard library tables
/// so mutations in one script cannot affect another.
pub fn new_script_env(lua: &Lua) -> LuaResult<mlua::Table> {
    let env = lua.create_table()?;
    let globals = lua.globals();

    // Safe scalar builtins — share references (these are functions, immutable).
    let safe_functions: &[&str] = &[
        "assert", "error", "ipairs", "next", "pairs", "pcall", "print", "select", "tonumber",
        "tostring", "type", "unpack", "xpcall",
    ];
    for name in safe_functions {
        if let Ok(val) = globals.raw_get::<mlua::Value>(*name) {
            env.raw_set(*name, val)?;
        }
    }

    // Safe standard libraries — shallow-copy each table so scripts get
    // independent copies and cannot pollute each other.
    let safe_libs: &[&str] = &["string", "table", "math", "utf8", "coroutine"];
    for name in safe_libs {
        if let Ok(mlua::Value::Table(lib)) = globals.raw_get::<mlua::Value>(*name) {
            let copy = shallow_copy_table(lua, &lib)?;
            env.raw_set(*name, copy)?;
        }
    }

    // Self-reference so scripts can declare locals normally.
    env.raw_set("_ENV", env.clone())?;

    Ok(env)
}

/// Create a shallow copy of a Lua table.
fn shallow_copy_table(lua: &Lua, src: &mlua::Table) -> LuaResult<mlua::Table> {
    let dst = lua.create_table()?;
    for pair in src.pairs::<mlua::Value, mlua::Value>() {
        let (k, v) = pair?;
        dst.raw_set(k, v)?;
    }
    Ok(dst)
}

#[cfg(test)]
mod tests;
