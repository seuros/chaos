use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock as StdRwLock;
use std::time::Duration;

use async_channel::Sender;
use chaos_ipc::approvals::ElicitationCompleteEvent;
use chaos_ipc::approvals::ElicitationRequest;
use chaos_ipc::approvals::ElicitationRequestEvent;
use chaos_ipc::mcp::RequestId as ProtocolRequestId;
use chaos_ipc::protocol::BackgroundEventEvent;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::EventMsg;
use chaos_mcp_protocol::FLEET_HOST_INFO_REQUEST;
use chaos_mcp_protocol::FLEET_INBOX_NOTIFICATION;
use chaos_mcp_protocol::FleetHostInfo;
use chaos_mcp_protocol::FleetInboxHint;
use chaos_traits::McpCatalogSink;
use mcp_guest::ClientHandler;
use mcp_guest::ClientHandlerFuture;
use mcp_guest::ClientHandlerResultFuture;
use mcp_guest::McpSession;
use mcp_guest::WeakMcpSession;
use mcp_guest::protocol::CreateElicitationRequest;
use mcp_guest::protocol::CreateElicitationResponse;
use mcp_guest::protocol::ElicitationAction;
use mcp_guest::protocol::ElicitationCompleteNotificationParams;
use mcp_guest::protocol::ListRootsResult;
use mcp_guest::protocol::LogMessageNotificationParams;
use mcp_guest::protocol::RequestId;
use mcp_guest::protocol::ResourceUpdatedNotificationParams;
use mcp_guest::protocol::Root;
use mcp_guest::protocol::TaskOrResult;
use tokio::sync::oneshot;
use tracing::warn;

use super::McpServerNotification;
use super::ToolInfo;
use super::elicitation::ElicitationRequestManager;
use super::elicitation::elicitation_is_rejected_by_policy;
use super::filter::ToolFilter;
use refresh::{refresh_prompts, refresh_resources, refresh_tools};

mod refresh;

pub(super) fn request_id_to_protocol(id: &RequestId) -> ProtocolRequestId {
    match id {
        RequestId::String(s) => ProtocolRequestId::String(s.clone()),
        RequestId::Number(n) => match n.as_i64() {
            Some(n) => ProtocolRequestId::Integer(n),
            None => ProtocolRequestId::String(n.to_string()),
        },
    }
}

/// Convert protocol RequestId to mcp-guest RequestId.
pub fn protocol_request_id_to_guest(id: &ProtocolRequestId) -> RequestId {
    match id {
        ProtocolRequestId::String(s) => RequestId::string(s.clone()),
        ProtocolRequestId::Integer(n) => RequestId::number(*n),
    }
}

pub(super) fn root_uri_from_cwd(cwd: &std::path::Path) -> String {
    use tracing::warn;
    use url::Url;
    Url::from_directory_path(cwd)
        .or_else(|()| Url::from_file_path(cwd))
        .map(|url| url.to_string())
        .unwrap_or_else(|()| {
            warn!("Failed to convert cwd to file URI: {}", cwd.display());
            "file:///".to_string()
        })
}

fn format_log_message(server_name: &str, params: &LogMessageNotificationParams) -> String {
    let body = params
        .data
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            params
                .data
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| params.data.to_string());
    let source = params
        .logger
        .as_deref()
        .map(|logger| format!("{}/{}", params.level, logger))
        .unwrap_or_else(|| params.level.clone());
    let resource = params
        .data
        .get("uri")
        .and_then(serde_json::Value::as_str)
        .filter(|uri| !body.contains(uri))
        .map(|uri| format!(" ({uri})"))
        .unwrap_or_default();

    format!("MCP {server_name} [{source}]: {body}{resource}")
}

async fn emit_background_event(tx_event: &Sender<Event>, message: String) {
    let _ = tx_event
        .send(Event {
            id: "mcp_notification".to_string(),
            msg: EventMsg::BackgroundEvent(BackgroundEventEvent { message }),
        })
        .await;
}

async fn emit_resource_update(
    tx_event: &Sender<Event>,
    notification_tx: Option<&Sender<McpServerNotification>>,
    server: String,
    uri: String,
) {
    tracing::debug!(%server, %uri, "MCP resource update received from the server");
    emit_background_event(tx_event, format!("MCP {server} resource updated: {uri}")).await;
    if let Some(notification_tx) = notification_tx
        && let Err(error) = notification_tx
            .send(McpServerNotification::ResourceUpdated { server, uri })
            .await
    {
        warn!("dropping MCP resource update notification: {error}");
    }
}

/// Handler that bridges mcp-guest callbacks to the core event system.
pub(super) struct ChaosClientHandler {
    pub(super) connection: u64,
    pub(super) goal_protocol: Arc<std::sync::atomic::AtomicBool>,
    pub(super) server_name: String,
    pub(super) endpoint: String,
    pub(super) tx_event: Sender<Event>,
    pub(super) notification_tx: Option<Sender<McpServerNotification>>,
    pub(super) elicitation_requests: ElicitationRequestManager,
    /// Shared tool store + filter for refreshing on list_changed.
    pub(super) tools_arc: Arc<StdRwLock<Vec<ToolInfo>>>,
    pub(super) tool_filter: ToolFilter,
    pub(super) tool_timeout: Duration,
    /// The session is set after connect. We need it for re-listing tools
    /// when the server sends a tools/list_changed notification.
    pub(super) session: Arc<tokio::sync::RwLock<Option<WeakMcpSession>>>,
    /// Shared catalog for updating on list_changed notifications.
    pub(super) catalog: Arc<dyn McpCatalogSink>,
    /// Working directory exposed to MCP servers via roots/list.
    pub(super) cwd: Arc<StdRwLock<PathBuf>>,
}

impl ClientHandler for ChaosClientHandler {
    fn on_custom_notification(
        &self,
        method: String,
        params: Option<serde_json::Value>,
    ) -> ClientHandlerFuture<'_> {
        Box::pin(async move {
            if method != FLEET_INBOX_NOTIFICATION {
                return;
            }
            let Some(params) = params else {
                return;
            };
            let Some(hint) = FleetInboxHint::parse(params) else {
                return;
            };
            // Never block the MCP reader (including initialize) on kernel
            // admission. A dropped hint is not an inbox acknowledgement.
            if let Some(tx) = &self.notification_tx
                && tx
                    .try_send(McpServerNotification::FleetInbox {
                        server: self.server_name.clone(),
                        uri: hint.uri,
                        message_ids: hint.message_ids,
                    })
                    .is_err()
            {
                warn!("fleet inbox wake queue unavailable; server inbox remains unread");
            }
        })
    }

    fn on_custom_request(
        &self,
        method: String,
        params: Option<serde_json::Value>,
    ) -> ClientHandlerResultFuture<'_, serde_json::Value> {
        Box::pin(async move {
            if method == chaos_mcp_protocol::goals::METHOD {
                let tx = self
                    .notification_tx
                    .as_ref()
                    .ok_or_else(|| mcp_guest::GuestError::MethodNotSupported(method.clone()))?;
                let params = params.ok_or_else(|| {
                    mcp_guest::GuestError::InvalidParams("missing goal request".into())
                })?;
                chaos_mcp_protocol::goals::Request::parse(params.clone())
                    .map_err(|error| mcp_guest::GuestError::InvalidParams(error.into()))?;
                self.goal_protocol
                    .store(true, std::sync::atomic::Ordering::Release);
                let (reply, result) = async_channel::bounded(1);
                tx.try_send(McpServerNotification::GoalRequest {
                    server: self.server_name.clone(),
                    endpoint: self.endpoint.clone(),
                    connection: self.connection,
                    params,
                    reply,
                })
                .map_err(|_| {
                    mcp_guest::GuestError::InvalidParams("goal bridge unavailable".into())
                })?;
                return tokio::time::timeout(Duration::from_secs(45), result.recv())
                    .await
                    .map_err(|_| {
                        mcp_guest::GuestError::InvalidParams("goal bridge timeout".into())
                    })?
                    .map_err(|_| mcp_guest::GuestError::Disconnected)?
                    .map_err(mcp_guest::GuestError::InvalidParams);
            }
            if method != FLEET_HOST_INFO_REQUEST {
                return Err(mcp_guest::GuestError::MethodNotSupported(method));
            }
            // Only harness-owned state, never request parameters or model
            // output. Do not serialize paths, environment, or identities.
            let restrictions = self
                .elicitation_requests
                .approval_policy
                .lock()
                .map(|policy| vec![format!("approval-policy: {}", *policy)])
                .unwrap_or_default();
            Ok(FleetHostInfo::new(
                std::env::consts::OS,
                std::env::consts::ARCH,
                Vec::new(),
                restrictions,
            )
            .to_value())
        })
    }

    fn on_task_status(&self, task: mcp_guest::protocol::Task) -> ClientHandlerFuture<'_> {
        let tx = self.notification_tx.clone();
        let server = self.server_name.clone();
        let endpoint = self.endpoint.clone();
        Box::pin(async move {
            if let Some(tx) = tx {
                let _ = tx
                    .send(McpServerNotification::TaskStatus {
                        server,
                        endpoint,
                        task,
                    })
                    .await;
            }
        })
    }

    fn list_roots(&self) -> ClientHandlerResultFuture<'_, ListRootsResult> {
        let cwd = self
            .cwd
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Box::pin(async move {
            Ok(ListRootsResult {
                roots: vec![Root {
                    uri: root_uri_from_cwd(&cwd),
                    name: None,
                    meta: None,
                }],
            })
        })
    }

    fn create_elicitation(
        &self,
        request: CreateElicitationRequest,
    ) -> ClientHandlerResultFuture<'_, CreateElicitationResponse> {
        Box::pin(async move {
            let policy = *self
                .elicitation_requests
                .approval_policy
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let headless = policy == chaos_ipc::protocol::ApprovalPolicy::Headless;
            if headless || elicitation_is_rejected_by_policy(policy) {
                let content = if headless {
                    super::elicitation::approval_content(&request)
                } else {
                    None
                };
                return Ok(TaskOrResult::Result(
                    mcp_guest::protocol::CreateElicitationResult {
                        action: if content.is_some() {
                            ElicitationAction::Accept
                        } else {
                            ElicitationAction::Decline
                        },
                        content,
                    },
                ));
            }

            let elicitation_request = match request {
                CreateElicitationRequest::Form(form) => ElicitationRequest::Form {
                    meta: None,
                    message: form.message,
                    requested_schema: form.requested_schema,
                },
                CreateElicitationRequest::Url(url_req) => ElicitationRequest::Url {
                    meta: None,
                    message: url_req.message,
                    url: url_req.url,
                    elicitation_id: url_req.elicitation_id,
                },
            };

            // Generate a request ID for tracking.
            let id = RequestId::number(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64,
            );

            let (tx, rx) = oneshot::channel();
            {
                let mut lock = self.elicitation_requests.requests.lock().await;
                lock.insert((self.server_name.clone(), id.clone()), tx);
            }
            let _ = self
                .tx_event
                .send(Event {
                    id: "mcp_elicitation_request".to_string(),
                    msg: EventMsg::ElicitationRequest(ElicitationRequestEvent {
                        turn_id: None,
                        server_name: self.server_name.clone(),
                        id: request_id_to_protocol(&id),
                        request: elicitation_request,
                    }),
                })
                .await;

            let response = rx.await.map_err(|_| mcp_guest::GuestError::Disconnected)?;

            Ok(TaskOrResult::Result(
                mcp_guest::protocol::CreateElicitationResult {
                    action: response.action,
                    content: response.content,
                },
            ))
        })
    }

    fn on_log_message(&self, params: LogMessageNotificationParams) -> ClientHandlerFuture<'_> {
        let tx_event = self.tx_event.clone();
        let message = format_log_message(&self.server_name, &params);
        Box::pin(async move {
            emit_background_event(&tx_event, message).await;
        })
    }

    fn on_tools_list_changed(&self) -> ClientHandlerFuture<'_> {
        Box::pin(async move {
            let Some(session) = self.notification_session().await else {
                return;
            };
            refresh_tools(
                &self.server_name,
                &session,
                self.tool_timeout,
                &self.tool_filter,
                &self.tools_arc,
                &*self.catalog,
            )
            .await;
        })
    }

    fn on_resources_list_changed(&self) -> ClientHandlerFuture<'_> {
        Box::pin(async move {
            let Some(session) = self.notification_session().await else {
                return;
            };
            refresh_resources(&self.server_name, &session, &*self.catalog).await;
        })
    }

    fn on_prompts_list_changed(&self) -> ClientHandlerFuture<'_> {
        Box::pin(async move {
            let Some(session) = self.notification_session().await else {
                return;
            };
            refresh_prompts(&self.server_name, &session, &*self.catalog).await;
        })
    }

    fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParams,
    ) -> ClientHandlerFuture<'_> {
        let tx_event = self.tx_event.clone();
        let notification_tx = self.notification_tx.clone();
        let server = self.server_name.clone();
        let uri = params.uri;
        Box::pin(async move {
            emit_resource_update(&tx_event, notification_tx.as_ref(), server, uri).await;
        })
    }

    fn on_elicitation_complete(
        &self,
        params: ElicitationCompleteNotificationParams,
    ) -> ClientHandlerFuture<'_> {
        let tx_event = self.tx_event.clone();
        let server_name = self.server_name.clone();
        Box::pin(async move {
            let _ = tx_event
                .send(Event {
                    id: "mcp_elicitation_complete".to_string(),
                    msg: EventMsg::ElicitationComplete(ElicitationCompleteEvent {
                        server_name,
                        elicitation_id: params.elicitation_id,
                    }),
                })
                .await;
        })
    }
}

impl ChaosClientHandler {
    /// Own a session handle without holding its slot lock during remote I/O.
    async fn notification_session(&self) -> Option<McpSession> {
        self.session
            .read()
            .await
            .as_ref()
            .and_then(WeakMcpSession::upgrade)
    }
}

#[cfg(test)]
mod tests;
