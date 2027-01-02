use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::SandboxState;
use crate::async_breaker::breaker_policy;
use crate::async_breaker::tokio_clock;
use crate::config::types::McpServerConfig;
use crate::config::types::McpServerTransportConfig;
use crate::mcp::auth::compute_auth_statuses;
use crate::protocol::McpServerRefreshConfig;
use breaker_machines::AsyncCircuitBreaker;
use breaker_machines::CircuitError;
use breaker_machines::Policy;
use breaker_machines::PredicateClassifier;
use breaker_machines::Refusal;
use chaos_ipc::api::McpServerElicitationRequest;
use chaos_ipc::api::McpServerElicitationRequestParams;
use chaos_ipc::approvals::ElicitationRequestEvent;
use chaos_ipc::mcp::CallToolResult;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::McpServersRefreshedEvent;
use chaos_ipc::protocol::McpStartupFailure;
use chaos_mcp_runtime::ElicitationResponse;
use chaos_mcp_runtime::ListResourceTemplatesResult;
use chaos_mcp_runtime::ListResourcesResult;
use chaos_mcp_runtime::ListTasksResult;
use chaos_mcp_runtime::McpRequestId as RequestId;
use chaos_mcp_runtime::McpTask;
use chaos_mcp_runtime::McpToolCallResult;
use chaos_mcp_runtime::PaginatedRequestParams;
use chaos_mcp_runtime::ReadResourceRequestParams;
use chaos_mcp_runtime::ReadResourceResult;
use chaos_mcp_runtime::manager::McpConnectionManager;
use tokio::sync::oneshot;
use tracing::warn;

use super::Session;
use super::TurnContext;

const HALF_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const MCP_BREAKER: Policy = breaker_policy(5, Duration::from_secs(60), HALF_OPEN_TIMEOUT, 2);

/// Whether a failed MCP operation should count against the circuit breaker.
///
/// Deterministic server/application errors (`GuestError::Server`, invalid
/// params, protocol violations, …) are not signs of an unhealthy server and
/// must not trip the breaker. Only transient transport/timing failures signal
/// a server that may be unavailable; those are the only failures the breaker
/// exists to shed load against.
///
/// `GuestError::is_retryable()` already encodes this distinction. The error is
/// reachable here because `chaos_mcp_runtime` re-exports `GuestError` and the
/// manager preserves the error type with `anyhow::Error::from` instead of
/// stringifying it.
fn is_transient(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<chaos_mcp_runtime::GuestError>()
        .is_some_and(chaos_mcp_runtime::GuestError::is_retryable)
}

/// Process-wide registry of per-server circuit breakers.
///
/// Initialised lazily on first access; this is intentionally a singleton so
/// all session instances share the same fault-detection state for a given MCP
/// server.
static MCP_CIRCUIT_BREAKERS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, Arc<AsyncCircuitBreaker>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Retrieve (or create) the circuit breaker for `server_name`.
fn mcp_circuit_breaker(server_name: &str) -> Arc<AsyncCircuitBreaker> {
    let mut map = MCP_CIRCUIT_BREAKERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.entry(server_name.to_string())
        .or_insert_with(|| Arc::new(build_mcp_circuit_breaker(server_name)))
        .clone()
}

fn build_mcp_circuit_breaker(server_name: &str) -> AsyncCircuitBreaker {
    AsyncCircuitBreaker::builder(server_name, MCP_BREAKER)
        .clock(tokio_clock())
        .classifier(PredicateClassifier::new(|ctx| {
            ctx.error
                .downcast_ref::<anyhow::Error>()
                .is_some_and(is_transient)
        }))
        .build_async()
}

/// Wraps an async MCP operation with the per-server circuit breaker.
///
/// Fails fast while the breaker is open; once the cooldown elapses a single
/// probe is admitted and its outcome decides whether the circuit closes.
async fn with_circuit_breaker<T, F, Fut>(server: &str, op: F) -> anyhow::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    guarded(&mcp_circuit_breaker(server), server, op).await
}

async fn guarded<T, F, Fut>(breaker: &AsyncCircuitBreaker, server: &str, op: F) -> anyhow::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    match breaker.call(op).await {
        Ok(value) => Ok(value),
        Err(CircuitError::Execution(error)) => Err(error),
        Err(CircuitError::Refused {
            refusal: Refusal::Open | Refusal::Busy | Refusal::Full,
            ..
        }) => {
            anyhow::bail!(
                "MCP server '{server}' circuit open — too many recent failures, backing off"
            )
        }
        Err(rejected) => Err(anyhow::anyhow!(
            "MCP server '{server}' call rejected: {rejected}"
        )),
    }
}

#[cfg(test)]
mod tests;

/// Generates a `Session` method that delegates an async MCP call through the
/// per-server circuit breaker.
///
/// Syntax:
/// ```text
/// mcp_delegate!(vis fn name(server [, arg: Ty]*) -> Ret => manager_method);
/// ```
/// where `manager_method` is the method name on `McpConnectionManager` (may
/// differ from the outer name when the public name has a prefix).
macro_rules! mcp_delegate {
    (
        $vis:vis fn $name:ident (
            server $(, $arg:ident : $arg_ty:ty)*
        ) -> $ret:ty => $mgr_method:ident
    ) => {
        $vis async fn $name(
            &self,
            server: &str,
            $($arg: $arg_ty),*
        ) -> anyhow::Result<$ret> {
            let registry = self.services.mcp_registry.clone();
            let breaker_server = server.to_string();
            let dispatch_server = breaker_server.clone();
            with_circuit_breaker(&breaker_server, move || async move {
                registry
                    .execute(&dispatch_server, move |manager, server| async move {
                        manager.$mgr_method(&server, $($arg),*).await
                    })
                    .await
            })
            .await
        }
    };
}

pub(crate) fn mcp_catalog_tools(
    mcp_tools: &HashMap<String, chaos_mcp_runtime::manager::ToolInfo>,
) -> Vec<(String, chaos_traits::catalog::CatalogTool)> {
    mcp_tools
        .values()
        .map(|tool_info| {
            (
                tool_info.server_name.clone(),
                chaos_mcp_runtime::catalog_conv::mcp_tool_info_to_catalog_tool(tool_info),
            )
        })
        .collect()
}

impl Session {
    mcp_delegate!(
        pub fn list_resources(server, params: Option<PaginatedRequestParams>)
        -> ListResourcesResult => list_resources
    );
    mcp_delegate!(
        pub fn list_resource_templates(server, params: Option<PaginatedRequestParams>)
        -> ListResourceTemplatesResult => list_resource_templates
    );
    mcp_delegate!(
        pub fn read_resource(server, params: ReadResourceRequestParams)
        -> ReadResourceResult => read_resource
    );
    mcp_delegate!(pub fn list_mcp_tasks(server) -> ListTasksResult => list_tasks);

    /// `wake` is recorded in the same registry job as the subscription, so it cannot be lost to a
    /// caller that is cancelled after the server has already said yes.
    pub async fn subscribe_resource(
        &self,
        server: &str,
        uri: String,
        wake: bool,
    ) -> anyhow::Result<()> {
        let registry = self.services.mcp_registry.clone();
        let dispatch_registry = registry.clone();
        let desired_registry = registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let revoke_uri = uri.clone();
        with_circuit_breaker(&breaker_server, move || async move {
            dispatch_registry
                .execute(&dispatch_server, move |manager, server| async move {
                    manager.subscribe_resource(&server, uri.clone()).await?;
                    desired_registry.record_resource_subscription(&server, &uri, Some(wake));
                    Ok(())
                })
                .await
        })
        .await?;
        if !wake {
            // Subscribing without wake demotes an earlier wake; a queued one must not outlive it.
            self.revoke_mcp_wake(server, &revoke_uri).await;
        }
        Ok(())
    }

    pub async fn unsubscribe_resource(&self, server: &str, uri: String) -> anyhow::Result<()> {
        let registry = self.services.mcp_registry.clone();
        let dispatch_registry = registry.clone();
        let desired_registry = registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let revoke_uri = uri.clone();
        with_circuit_breaker(&breaker_server, move || async move {
            dispatch_registry
                .execute(&dispatch_server, move |manager, server| async move {
                    manager.unsubscribe_resource(&server, uri.clone()).await?;
                    desired_registry.record_resource_subscription(&server, &uri, None);
                    Ok(())
                })
                .await
        })
        .await?;
        self.revoke_mcp_wake(server, &revoke_uri).await;
        Ok(())
    }

    pub async fn call_tool_async(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        ttl: Option<u64>,
    ) -> anyhow::Result<McpTask> {
        let registry = self.services.mcp_registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let tool = tool.to_string();
        with_circuit_breaker(&breaker_server, move || async move {
            registry
                .execute(&dispatch_server, move |manager, server| async move {
                    manager
                        .call_tool_async(&server, &tool, arguments, meta, ttl)
                        .await
                })
                .await
        })
        .await
    }

    pub(crate) async fn get_mcp_task(
        &self,
        server: &str,
        task_id: &str,
    ) -> anyhow::Result<McpTask> {
        self.owned_mcp_task(server, task_id).await?;
        let registry = self.services.mcp_registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let task_id = task_id.to_string();
        with_circuit_breaker(&breaker_server, move || async move {
            let manager = registry
                .execute(&dispatch_server, |manager, _| async move { Ok(manager) })
                .await?;
            tokio::time::timeout(
                Duration::from_secs(30),
                manager.get_task(&dispatch_server, &task_id),
            )
            .await
            .map_err(anyhow::Error::from)?
        })
        .await
    }

    pub async fn get_mcp_task_result(
        &self,
        server: &str,
        task_id: &str,
    ) -> anyhow::Result<McpToolCallResult> {
        if let Some(task) = self.owned_mcp_task(server, task_id).await?
            && let Some(result) = task.result
        {
            if result.get("truncated").and_then(serde_json::Value::as_bool) == Some(true) {
                return serde_json::from_value(serde_json::json!({
                    "content": [{"type": "text", "text": serde_json::to_string(&result)?}],
                    "isError": false,
                }))
                .map_err(anyhow::Error::from);
            }
            return serde_json::from_value(result).map_err(anyhow::Error::from);
        }
        let registry = self.services.mcp_registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let task_id = task_id.to_string();
        with_circuit_breaker(&breaker_server, move || async move {
            // Admission is serialized, observation is not. A slow remote
            // tasks/result cannot hold the server actor hostage to cancellation
            // or permission/configuration changes.
            let manager = registry
                .execute(&dispatch_server, |manager, _| async move { Ok(manager) })
                .await?;
            tokio::time::timeout(
                Duration::from_secs(30),
                manager.get_task_result(&dispatch_server, &task_id),
            )
            .await
            .map_err(anyhow::Error::from)?
        })
        .await
    }

    pub async fn cancel_mcp_task(&self, server: &str, task_id: &str) -> anyhow::Result<McpTask> {
        let owned = self.owned_mcp_task(server, task_id).await?;
        let registry = self.services.mcp_registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let task_id = task_id.to_string();
        let task = with_circuit_breaker(&breaker_server, move || async move {
            registry
                .execute(&dispatch_server, move |manager, server| async move {
                    manager.cancel_task(&server, &task_id).await
                })
                .await
        })
        .await?;
        if let Some(record) = owned {
            self.services
                .internal_task_store
                .complete(
                    &record.id,
                    crate::internal_tasks::native_status(task.status),
                    task.status_message.clone(),
                    None,
                )
                .await;
        }
        Ok(task)
    }

    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
    ) -> anyhow::Result<CallToolResult> {
        let registry = self.services.mcp_registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let tool = tool.to_string();
        with_circuit_breaker(&breaker_server, move || async move {
            registry
                .execute(&dispatch_server, move |manager, server| async move {
                    manager.call_tool(&server, &tool, arguments, meta).await
                })
                .await
        })
        .await
    }

    /// Host-only MCP path for attaching attested reviewer provenance.
    pub(crate) async fn call_tool_with_review_provenance(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        provenance: chaos_mcp_runtime::TrustedReviewProvenance,
    ) -> anyhow::Result<CallToolResult> {
        let registry = self.services.mcp_registry.clone();
        let breaker_server = server.to_string();
        let dispatch_server = breaker_server.clone();
        let tool = tool.to_string();
        with_circuit_breaker(&breaker_server, move || async move {
            registry
                .execute(&dispatch_server, move |manager, server| async move {
                    manager
                        .call_tool_with_review_provenance(
                            &server, &tool, arguments, meta, provenance,
                        )
                        .await
                })
                .await
        })
        .await
    }

    pub(crate) async fn parse_mcp_tool_name(
        &self,
        name: &str,
        namespace: &Option<String>,
    ) -> Option<(String, String)> {
        let tool_name = if let Some(namespace) = namespace {
            if name.starts_with(namespace.as_str()) {
                name
            } else {
                &format!("{namespace}{name}")
            }
        } else {
            name
        };
        self.services
            .mcp_registry
            .current_manager()
            .parse_tool_name(tool_name)
            .await
    }

    pub async fn request_mcp_server_elicitation(
        &self,
        turn_context: &TurnContext,
        request_id: RequestId,
        params: McpServerElicitationRequestParams,
    ) -> Option<ElicitationResponse> {
        let server_name = params.server_name.clone();
        let request = match params.request {
            McpServerElicitationRequest::Form {
                meta,
                message,
                requested_schema,
            } => {
                let requested_schema = match serde_json::to_value(requested_schema) {
                    Ok(requested_schema) => requested_schema,
                    Err(err) => {
                        warn!(
                            "failed to serialize MCP elicitation schema for \
                             server_name: {server_name}, \
                             request_id: {request_id}: {err:#}"
                        );
                        return None;
                    }
                };
                chaos_ipc::approvals::ElicitationRequest::Form {
                    meta,
                    message,
                    requested_schema,
                }
            }
            McpServerElicitationRequest::Url {
                meta,
                message,
                url,
                elicitation_id,
            } => chaos_ipc::approvals::ElicitationRequest::Url {
                meta,
                message,
                url,
                elicitation_id,
            },
        };

        let (tx_response, rx_response) = oneshot::channel();
        let prev_entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    ts.insert_pending_elicitation(
                        server_name.clone(),
                        request_id.clone(),
                        tx_response,
                    )
                }
                None => None,
            }
        };
        if prev_entry.is_some() {
            warn!(
                "Overwriting existing pending elicitation for \
                 server_name: {server_name}, request_id: {request_id}"
            );
        }
        let id = match &request_id {
            RequestId::String(value) => chaos_ipc::mcp::RequestId::String(value.clone()),
            RequestId::Number(value) => match value.as_i64() {
                Some(value) => chaos_ipc::mcp::RequestId::Integer(value),
                None => chaos_ipc::mcp::RequestId::String(value.to_string()),
            },
        };
        let ask_id = crate::activity::elicitation_ask_id(&server_name, &id);
        let event = EventMsg::ElicitationRequest(ElicitationRequestEvent {
            turn_id: params.turn_id,
            server_name,
            id,
            request,
        });
        self.send_event(turn_context, event).await;
        let response = rx_response.await.ok();
        crate::activity::resolved(self.conversation_id, ask_id);
        response
    }

    pub async fn resolve_elicitation(
        &self,
        server_name: String,
        id: RequestId,
        response: ElicitationResponse,
    ) -> anyhow::Result<()> {
        let entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    ts.remove_pending_elicitation(&server_name, &id)
                }
                None => None,
            }
        };
        if let Some(tx_response) = entry {
            tx_response
                .send(response)
                .map_err(|e| anyhow::anyhow!("failed to send elicitation response: {e:?}"))?;
            return Ok(());
        }

        self.services
            .mcp_registry
            .resolve_elicitation(server_name, id, response)
            .await
    }

    /// Catch up with an operator change to this home's MCP servers.
    pub(crate) async fn apply_mcp_change(self: &Arc<Self>, change: &crate::mcp_admin::McpChange) {
        match change {
            crate::mcp_admin::McpChange::Credentials(server) => {
                if !self
                    .services
                    .mcp_registry
                    .configs_snapshot()
                    .contains_key(server)
                {
                    return;
                }
                let result = self
                    .with_turn(async |turn| self.reset_mcp_server(turn, server).await)
                    .await;
                if let Err(error) = result {
                    warn!(
                        "failed to reconnect MCP server `{server}` after new credentials: {error:#}"
                    );
                }
            }
            crate::mcp_admin::McpChange::Registry => {
                self.with_turn(async |turn| self.reload_project_mcp_layer_and_refresh(turn).await)
                    .await;
            }
        }
    }

    /// Reconnect servers that are waiting on a login made outside this
    /// session, such as `chaos mcp login` in another terminal, once the vault
    /// holds credentials for them. Credentials already tried are not retried.
    pub(crate) async fn reconnect_new_logins(self: &Arc<Self>, turn_context: &TurnContext) {
        let registry = &self.services.mcp_registry;
        let awaiting = registry.current_manager().servers_awaiting_login().await;
        if awaiting.is_empty() {
            return;
        }
        let configs = registry.configs_snapshot();
        let chaos_home = self.get_config().await.chaos_home.clone();
        for server in awaiting {
            let Some(McpServerTransportConfig::StreamableHttp { url, .. }) =
                configs.get(&server).map(|config| &config.transport)
            else {
                continue;
            };
            let Ok(Some(stored)) = chaos_concierge::oauth::load(&chaos_home, &server, url) else {
                continue;
            };
            let token = stored.tokens.access_token;
            {
                let mut tried = self
                    .services
                    .mcp_logins_tried
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if tried.get(&server) == Some(&token) {
                    continue;
                }
                tried.insert(server.clone(), token);
            }
            if let Err(error) = self.reset_mcp_server(turn_context, &server).await {
                warn!("failed to reconnect MCP server `{server}` after a login: {error:#}");
            }
        }
    }

    pub(crate) async fn reset_mcp_server(
        self: &Arc<Self>,
        turn_context: &TurnContext,
        server: &str,
    ) -> anyhow::Result<()> {
        let session = Arc::clone(self);
        let turn_context = turn_context.clone();
        let server = server.to_string();
        let (reply, response) = oneshot::channel();
        self.services
            .mcp_refresh
            .enqueue(async move {
                let registry = &session.services.mcp_registry;
                let previous_revision = registry.revision();
                let result = registry.reset_server(&server).await;
                let revision = registry.revision();
                let (ready, failed) = match &result {
                    Ok(()) => (vec![server.clone()], Vec::new()),
                    Err(error) => (
                        Vec::new(),
                        vec![McpStartupFailure {
                            server: server.clone(),
                            error: format!("{error:#}"),
                        }],
                    ),
                };
                let applied = revision != previous_revision;
                session
                    .send_event(
                        &turn_context,
                        EventMsg::McpServersRefreshed(McpServersRefreshedEvent {
                            revision,
                            applied,
                            added: Vec::new(),
                            updated: if applied { vec![server] } else { Vec::new() },
                            removed: Vec::new(),
                            ready,
                            failed,
                        }),
                    )
                    .await;
                // Reset remains serialized and completes even if its caller was cancelled.
                let _ = reply.send(result);
            })
            .await
            .map_err(|error| anyhow::anyhow!("failed to enqueue MCP reset: {error}"))?;
        response
            .await
            .map_err(|error| anyhow::anyhow!("MCP reset dropped its result: {error}"))?
    }

    pub(super) async fn refresh_mcp_servers_inner(
        &self,
        turn_context: &TurnContext,
        mcp_servers: HashMap<String, McpServerConfig>,
    ) -> anyhow::Result<McpServersRefreshedEvent> {
        let config = self.get_config().await;
        let auth_statuses = compute_auth_statuses(mcp_servers.iter(), &config.chaos_home).await;
        let permission_snapshot = self.permission_snapshot(turn_context).await;
        let sandbox_state = SandboxState {
            vfs_policy: permission_snapshot.effective_vfs_policy(),
            socket_policy: permission_snapshot.effective_socket_policy(),
            alcatraz_exe: turn_context.alcatraz_exe.clone(),
            sandbox_cwd: turn_context.cwd.clone(),
        };
        let approval_policy =
            chaos_sysctl::Constrained::allow_any(permission_snapshot.approval_policy);
        let client_identities = self
            .services
            .mcp_registry
            .client_identities_for(mcp_servers.keys().cloned());

        let mcp_catalog_gate = Arc::new(crate::catalog::McpCatalogGate::staging(Arc::clone(
            &self.services.catalog,
        )));
        let (refreshed_manager, cancel_token) = McpConnectionManager::new(
            &mcp_servers,
            &client_identities,
            auth_statuses,
            &approval_policy,
            self.mcp_tx_event(),
            Some(self.mcp_notification_tx.clone()),
            sandbox_state,
            config.chaos_home.clone(),
            Arc::clone(&mcp_catalog_gate) as Arc<dyn chaos_traits::McpCatalogSink>,
        )
        .await;
        let mut ready = Vec::new();
        let mut failed = Vec::new();
        for (server_name, server_config) in mcp_servers.iter().filter(|(_, cfg)| cfg.enabled) {
            let timeout = server_config
                .startup_timeout_sec
                .unwrap_or(chaos_mcp_runtime::manager::DEFAULT_STARTUP_TIMEOUT);
            if refreshed_manager
                .wait_for_server_ready(server_name, timeout)
                .await
            {
                ready.push(server_name.clone());
            } else {
                failed.push(McpStartupFailure {
                    server: server_name.clone(),
                    error: "server did not become ready during staged refresh".to_string(),
                });
            }
        }
        ready.sort();
        failed.sort_by(|a, b| a.server.cmp(&b.server));

        // Optional servers may already be offline. They must not veto unrelated
        // additions/removals and leave the previous tool surface active.
        if failed.iter().any(|failure| {
            mcp_servers
                .get(&failure.server)
                .is_some_and(|config| config.required)
        }) {
            cancel_token.cancel();
            refreshed_manager.shutdown().await.map_err(|error| {
                anyhow::anyhow!("failed to clean up rejected MCP refresh generation: {error:#}")
            })?;
            return Ok(McpServersRefreshedEvent {
                revision: self.services.mcp_registry.revision(),
                applied: false,
                added: Vec::new(),
                updated: Vec::new(),
                removed: Vec::new(),
                ready,
                failed,
            });
        }
        let mcp_tools = refreshed_manager.list_all_tools().await;
        let catalog_tools = mcp_catalog_tools(&mcp_tools);
        let diff = self
            .services
            .mcp_registry
            .reconcile(
                refreshed_manager,
                mcp_servers,
                cancel_token,
                mcp_catalog_gate,
                catalog_tools,
            )
            .await?;
        Ok(McpServersRefreshedEvent {
            revision: diff.revision,
            applied: true,
            added: diff.added,
            updated: diff.updated,
            removed: diff.removed,
            ready,
            failed,
        })
    }

    pub(super) async fn refresh_mcp_servers_now(
        &self,
        turn_context: &TurnContext,
        refresh_config: McpServerRefreshConfig,
    ) -> anyhow::Result<McpServersRefreshedEvent> {
        let McpServerRefreshConfig { mcp_servers } = refresh_config;

        let mcp_servers =
            match serde_json::from_value::<HashMap<String, McpServerConfig>>(mcp_servers) {
                Ok(servers) => servers,
                Err(err) => {
                    return Err(anyhow::anyhow!(
                        "failed to parse MCP server refresh config: {err}"
                    ));
                }
            };
        self.refresh_mcp_servers_inner(turn_context, mcp_servers)
            .await
    }

    pub(super) async fn cancel_mcp_startup(&self) {
        self.services
            .mcp_registry
            .cancel()
            .await
            .unwrap_or_else(|_| {
                panic!("MCP registry actor stopped while cancelling startup");
            });
    }
}
