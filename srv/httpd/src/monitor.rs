use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rama::futures::async_stream::stream_fn;
use rama::http::Body;
use rama::http::HeaderValue;
use rama::http::Response;
use rama::http::StatusCode;
use rama::http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use rama::http::headers::{DatastarRequest, HeaderMapExt};
use rama::http::service::web::response::{DatastarScript, IntoResponse, Sse};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::ServerState;
use crate::api::json_response;
use crate::protocol::ApiErrorResponse;
use board::{Board, Change};
use stream::{dashboard, patch, summary_from, tick, view};
pub(crate) use view::phone_page;
use view::{Widget, replace};

mod board;
mod follow;
mod servers;
mod stream;
mod view;
mod widgets;

const MONITOR_EVENT_CAPACITY: usize = 256;
const CHANGE_CAPACITY: usize = 1024;
const TICK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MonitorEvent {
    pub at_ms: u128,
    pub kind: MonitorEventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MonitorEventKind {
    ServerStarted,
    TriggerAccepted,
    ProcessStarted,
    TriggerCompleted,
    TriggerFailed,
    TriggerTimedOut,
    ProcessCleanedUp,
}

pub(crate) struct MonitorState {
    access: Access,
    pub(crate) mcp: servers::McpWatch,
    started_at: Instant,
    tx: broadcast::Sender<MonitorEvent>,
    board: Arc<Mutex<Board>>,
    changes: broadcast::Sender<Change>,
}

impl std::fmt::Debug for MonitorState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonitorState").finish_non_exhaustive()
    }
}

impl MonitorState {
    pub(crate) fn new(access: Access, logins: Arc<chaos_kern::mcp_admin::Logins>) -> Self {
        let (tx, _rx) = broadcast::channel(MONITOR_EVENT_CAPACITY);
        let (changes, _rx) = broadcast::channel(CHANGE_CAPACITY);
        Self {
            access,
            mcp: servers::McpWatch::new(logins),
            started_at: Instant::now(),
            tx,
            board: Arc::default(),
            changes,
        }
    }

    pub(crate) fn publish(
        &self,
        kind: MonitorEventKind,
        conversation_id: Option<String>,
        process_id: Option<String>,
        detail: Option<String>,
    ) {
        let _ = self.tx.send(MonitorEvent {
            at_ms: self.started_at.elapsed().as_millis(),
            kind,
            conversation_id,
            process_id,
            detail,
        });
    }

    fn subscribe(&self) -> broadcast::Receiver<MonitorEvent> {
        self.tx.subscribe()
    }

    fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }
}

/// Who may watch. The read-only monitor is open unless the operator sets
/// a viewer token. This includes the on-demand MCP instructions panel.
#[derive(Debug, Clone, Default)]
pub(crate) struct Access {
    pub token: Option<Arc<str>>,
    /// Bound to loopback: only loopback Host names are served, so a web page
    /// that rebinds its own name to 127.0.0.1 cannot read the pane.
    pub loopback_bind: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Open,
    NeedsToken,
    WrongHost,
}

/// The optional viewer token. Sharing it must never share more than the pane.
pub(crate) fn viewer_token(
    serve_cli: &crate::cli::ServeCli,
    bearer: &str,
    recovery: Option<&str>,
) -> anyhow::Result<Option<Arc<str>>> {
    let Some(token) = serve_cli.monitor_token.as_deref() else {
        return Ok(None);
    };
    #[cfg(feature = "mcpd")]
    let operator = serve_cli.operator_token.as_deref();
    #[cfg(not(feature = "mcpd"))]
    let operator: Option<&str> = None;
    let reused = token == bearer || Some(token) == recovery || Some(token) == operator;
    if token.trim().is_empty() || reused {
        anyhow::bail!(
            "monitor token must be nonempty and differ from the bearer, recovery and \
             operator tokens"
        );
    }
    Ok(Some(Arc::from(token)))
}

/// The event stream, for whoever `admission` lets in.
pub(crate) fn events(state: Arc<ServerState>, request: &rama::http::Request) -> Response {
    match admission(&state, request) {
        Admission::Open => events_response(state, host_param(request)),
        Admission::NeedsToken => token_required(),
        Admission::WrongHost => wrong_host(),
    }
}

fn token_required() -> Response {
    challenge(json_response(
        StatusCode::UNAUTHORIZED,
        &ApiErrorResponse::error("monitor token required"),
    ))
}

fn wrong_host() -> Response {
    json_response(
        StatusCode::FORBIDDEN,
        &ApiErrorResponse::error("a loopback resident serves its monitor to loopback names only"),
    )
}

fn challenge(mut response: Response) -> Response {
    if response.status().is_server_error() {
        return response;
    }
    *response.status_mut() = StatusCode::UNAUTHORIZED;
    response
        .headers_mut()
        .insert("www-authenticate", HeaderValue::from_static("Bearer"));
    response
}

/// Whether this request may watch the pane.
pub(crate) fn admission(state: &ServerState, request: &rama::http::Request) -> Admission {
    let access = &state.monitor.access;
    if access.loopback_bind
        && !request
            .headers()
            .get(rama::http::header::HOST)
            .and_then(|host| host.to_str().ok())
            .is_some_and(loopback_host)
    {
        return Admission::WrongHost;
    }
    let Some(token) = &access.token else {
        return Admission::Open;
    };
    let header = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    // The bearer can do everything the viewer token can.
    let admitted = crate::auth::validate_bearer(header, token).is_ok()
        || crate::auth::validate_bearer(header, &state.bearer_token).is_ok();
    if admitted {
        Admission::Open
    } else {
        Admission::NeedsToken
    }
}

fn loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    matches!(name, "127.0.0.1" | "localhost" | "::1")
}

pub(crate) fn page_response(state: &ServerState, request: &rama::http::Request) -> Response {
    let open = admission(state, request) == Admission::Open;
    render_page(view::page(
        open,
        host_param(request).as_deref(),
        state.mobile.is_some(),
    ))
}

/// Unlike the dashboard shell, the settings page contains resident data.
pub(crate) fn settings_response(state: &ServerState, request: &rama::http::Request) -> Response {
    match admission(state, request) {
        Admission::Open => {
            // After sign-in only replace <main>, preserving Atlas's live theme controls.
            let fragment = request.headers().typed_get::<DatastarRequest>().is_some();
            render_page(view::settings_page(state, fragment))
        }
        Admission::NeedsToken => {
            challenge(render_page(view::settings_login(state.mobile.is_some())))
        }
        Admission::WrongHost => wrong_host(),
    }
}

/// Fetch server text only when a viewer expands the panel, not on every tick.
pub(crate) fn instructions_response(
    state: &ServerState,
    request: &rama::http::Request,
) -> Response {
    match admission(state, request) {
        Admission::Open => {
            let instructions = chaos_kern::mcp_admin::server_instructions(&state.config.chaos_home);
            render_page(widgets::McpInstructions::from(instructions).render())
        }
        Admission::NeedsToken => token_required(),
        Admission::WrongHost => wrong_host(),
    }
}

fn render_page(result: Result<String, minijinja::Error>) -> Response {
    match result {
        Ok(html) => html_response(html),
        Err(error) => {
            chaos_snitch::tracing::error!(%error, "monitor page does not render");
            let mut response = Response::new(Body::from("monitor unavailable"));
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            response
        }
    }
}

fn html_response(html: String) -> Response {
    let mut response = Response::new(Body::from(html));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Public like the page: it is the same for every resident of this build.
pub(crate) fn stylesheet_response(if_none_match: Option<&HeaderValue>) -> Response {
    let sheet = &*view::STYLESHEET;
    let etag = format!("\"{}\"", sheet.version);
    let mut response = if if_none_match.is_some_and(|tag| tag.as_bytes() == etag.as_bytes()) {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
    } else {
        Response::new(Body::from(sheet.css.clone()))
    };
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        headers.insert(ETAG, etag);
    }
    response
}

pub(crate) const STYLESHEET_PATH: &str = "/monitor/app.css";

/// The switch in `<head>` and the fonts referenced relative to app.css, with their OFL notices.
pub(crate) fn theme_asset_response(
    path: &str,
    if_none_match: Option<&HeaderValue>,
) -> Option<Response> {
    use atlas_monkey::assets;

    let filename = path.strip_prefix("/monitor/")?;
    let asset = [
        &assets::THEME_TOGGLE,
        &assets::GEIST,
        &assets::GEIST_LICENSE,
        &assets::GEIST_MONO,
        &assets::GEIST_MONO_LICENSE,
        &assets::INTER,
        &assets::INTER_LICENSE,
    ]
    .into_iter()
    .find(|asset| asset.filename == filename)?;
    let mut response = asset.response();
    if if_none_match.is_some_and(|tag| response.headers().get(ETAG) == Some(tag)) {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        *response.body_mut() = Body::empty();
    }
    Some(response)
}

pub(crate) const IF_NONE_MATCH_HEADER: rama::http::HeaderName = IF_NONE_MATCH;

pub(crate) fn events_response(state: Arc<ServerState>, host: Option<String>) -> Response {
    let mut monitor = state.monitor.subscribe();
    let mut changes = state.monitor.changes.subscribe();

    let stream = stream_fn(async move |mut yielder| {
        yielder.yield_item(dashboard(&state, &host)).await;
        let mut clock = tokio::time::interval(TICK);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        clock.tick().await;
        loop {
            let patches = tokio::select! {
                _ = clock.tick() => tick(&state, &host),
                event = monitor.recv() => match event {
                    Ok(_) => match view(&state, &host) {
                        Ok(board) => vec![replace(&summary_from(&state, &board, &host))],
                        Err(error) => vec![Err(error)],
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => vec![dashboard(&state, &host)],
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                change = changes.recv() => match change {
                    Ok(change) => patch(&state, &change, &host),
                    Err(broadcast::error::RecvError::Lagged(_)) => vec![dashboard(&state, &host)],
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            for patch in patches {
                yielder.yield_item(patch).await;
            }
        }
    });

    let mut response = Sse::new(stream).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// `?host=` from a request, when it names a machine plainly enough to put in
/// a page: letters, digits, `.`, `-` and `_`, at most 64 of them.
fn host_param(request: &rama::http::Request) -> Option<String> {
    let query = request.uri().query()?.as_encoded_str();
    let value = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("host="))?;
    let plain = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    plain.then(|| value.to_string())
}

pub(crate) fn datastar_script_response() -> Response {
    DatastarScript::default().into_response()
}

fn board(state: &ServerState) -> Result<std::sync::MutexGuard<'_, Board>, rama::error::BoxError> {
    state
        .monitor
        .board
        .lock()
        .map_err(|_| "monitor board poisoned".into())
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

#[cfg(test)]
mod tests;
