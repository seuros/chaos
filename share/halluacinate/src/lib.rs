//! Chaos Halluacinate — sandboxed Lua 5.4 scripting runtime.
//!
//! Stored user scripts load first, then `.chaos/scripts/` of a trusted
//! project, then tools the model defines during the session. Every script
//! runs in its own Lua VM.

pub mod api;
pub mod discovery;
pub mod handle;
pub mod sandbox;
pub mod vm;

pub use api::ScriptSource;
pub use api::SessionInfo;
pub use handle::AuthoredTool;
pub use handle::HalluacinateHandle;
pub use handle::HookVerdict;
pub use handle::PendingCall;
pub use handle::ScriptTool;
pub use handle::StatusLineSpan;
pub use handle::ToolResult;
pub use handle::ToolStep;
pub use vm::spawn;
