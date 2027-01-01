#![deny(clippy::print_stdout, clippy::print_stderr)]

mod tools;

use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::sync::Arc;

use chaos_ipc::product::CHAOS_VERSION;
use mcp_host::prelude::*;

struct TestStdioServer {
    tool_registry: ToolRegistry,
}

const STATE_URI: &str = "test://state";

/// A subscribable resource: `set_mcp_resource_subscription` needs a server that grants it.
struct StateResource;

impl mcp_host::registry::resources::Resource for StateResource {
    fn uri(&self) -> &'static str {
        STATE_URI
    }

    fn name(&self) -> &'static str {
        "state"
    }

    fn is_subscribable(&self) -> bool {
        true
    }

    fn read<'a>(
        &'a self,
        _ctx: mcp_host::prelude::ExecutionContext<'a>,
    ) -> mcp_host::registry::resources::ResourceReadFuture<'a> {
        Box::pin(async move { Ok(vec![self.text_content("state")]) })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    if let Some(pid_file) = std::env::var_os("MCP_TEST_PID_FILE") {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(pid_file)?;
        writeln!(file, "{}", std::process::id())?;
        file.flush()?;
    }

    let mcp_server = Server::builder("test-stdio-server", CHAOS_VERSION)
        .with_tools(true)
        .with_resources(false, true)
        .build();
    mcp_server
        .resource_manager()
        .register(StateResource)
        .map_err(io::Error::other)?;
    // Tests announce a change by creating this file; the server then reports the resource updated.
    if let Some(trigger) = std::env::var_os("MCP_TEST_NOTIFY_FILE") {
        let notifier = mcp_server.clone();
        tokio::spawn(async move {
            // Like a game server at a turn boundary: two updates back to back, every time the
            // trigger appears.
            loop {
                while !std::path::Path::new(&trigger).exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                let _ = std::fs::remove_file(&trigger);
                notifier.notify_resource_updated(STATE_URI);
                notifier.notify_resource_updated(STATE_URI);
            }
        });
    }
    let tool_registry = mcp_server.tool_registry().clone();
    let server = Arc::new(TestStdioServer {
        tool_registry: tool_registry.clone(),
    });
    for tool in tools::router().into_tools(server) {
        if tool.name() == "project_task" {
            tool_registry
                .register_boxed_configured(
                    tool,
                    ToolRegistrationPolicy::new().lifecycle(
                        ToolLifecyclePolicy::new().initial_state(ToolLifecycleState::Disabled),
                    ),
                )
                .map_err(io::Error::other)?;
        } else {
            tool_registry
                .register_boxed(tool)
                .map_err(io::Error::other)?;
        }
    }
    mcp_server
        .run(StdioTransport::new())
        .await
        .map_err(|err| io::Error::other(format!("mcp server error: {err}")))?;
    Ok(())
}
