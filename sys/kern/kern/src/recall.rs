//! PostgreSQL-gated recall, shared per mounted database, prepared only on first enable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use chaos_recall::{RecallConfig, RecallService, RecallState};
use chaos_vfs::{ChaosVfs, Vfs};
use rama::futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::chaos::{Session, TurnContext};
use preparation::{Attempt, Preparation, TIMEOUT};

mod assets;
mod preparation;
mod preview;
mod status;
pub(crate) use preview::inject;
pub(crate) use status::resource_json;

type Initialized = Result<Arc<RecallService>, String>;
type Loader = Arc<
    dyn Fn(assets::DownloadRoute, CancellationToken) -> BoxFuture<'static, Initialized>
        + Send
        + Sync,
>;

/// One recall runtime per mounted PostgreSQL backend, keyed by mount identity.
type Runtimes = Mutex<HashMap<usize, Arc<RecallRuntime>>>;

static RUNTIMES: LazyLock<Runtimes> = LazyLock::new(Runtimes::default);

pub(crate) struct RecallRuntime {
    preparation: Preparation<Arc<RecallService>>,
    loader: Loader,
}

impl RecallRuntime {
    fn new(loader: Loader) -> Self {
        Self {
            preparation: Preparation::new(TIMEOUT),
            loader,
        }
    }

    pub(crate) fn ready_service(&self) -> Option<Arc<RecallService>> {
        self.preparation.ready()
    }

    fn start(&self, route: assets::DownloadRoute) -> Attempt<Arc<RecallService>> {
        let loader = self.loader.clone();
        self.preparation
            .start(move |cancellation| loader(route, cancellation))
    }

    /// Load an already cached model in the background so the first turn finds it
    /// ready. Homes that never fetched the model stay untouched.
    pub(crate) fn warm(&self, home: &Path) {
        if assets::is_cached(&cache_root(home)) {
            self.start(cached_route());
        }
    }

    /// The service, waiting for a cached model but never for a download.
    async fn cached(&self, home: &Path) -> Option<Initialized> {
        if let Some(service) = self.ready_service() {
            return Some(Ok(service));
        }
        if !assets::is_cached(&cache_root(home)) {
            return None;
        }
        Some(self.prepare(cached_route()).await)
    }

    async fn prepare(&self, route: assets::DownloadRoute) -> Initialized {
        let loader = self.loader.clone();
        self.preparation
            .prepare(move |cancellation| loader(route, cancellation))
            .await
    }
}

/// Recall for the backend serving `storage_home`; loads nothing by itself.
pub(crate) fn for_session(chaos_home: PathBuf, storage_home: &Path) -> Option<Arc<RecallRuntime>> {
    for_mount(
        chaos_vfs::root_for(storage_home).ok(),
        chaos_home,
        &RUNTIMES,
    )
}

fn for_mount(
    mount: Option<&'static ChaosVfs>,
    chaos_home: PathBuf,
    cache: &Runtimes,
) -> Option<Arc<RecallRuntime>> {
    let mount = mount?;
    let pool @ Vfs::Postgres(_) = mount.pool() else {
        return None;
    };
    let key = std::ptr::from_ref(mount) as usize;
    Some(
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_insert_with(|| Arc::new(runtime_for_mount(pool, chaos_home)))
            .clone(),
    )
}

fn runtime_for_mount(mount: Vfs, chaos_home: PathBuf) -> RecallRuntime {
    RecallRuntime::new(Arc::new(move |route, cancellation| {
        let mount = mount.clone();
        let cache = cache_root(&chaos_home);
        Box::pin(async move {
            let directory = assets::ensure(cache, route, cancellation.clone()).await?;
            if cancellation.is_cancelled() {
                return Err("Recall preparation cancelled".into());
            }
            tracing::info!("recall loading local model and binding PostgreSQL index");
            match RecallState::from_mount(Some(mount), RecallConfig::new(directory), cancellation)
                .await
                .map_err(|error| error.to_string())?
            {
                RecallState::Ready(service) => Ok(Arc::new(service)),
                RecallState::Disabled => Err("Recall requires a PostgreSQL VFS mount".into()),
            }
        })
    }))
}

fn cached_route() -> assets::DownloadRoute {
    Err("the cached model needs no download".into())
}

fn cache_root(home: &Path) -> PathBuf {
    home.join("models").join("recall")
}

pub(crate) async fn prefetch(home: &Path, offline: bool) -> Result<PathBuf, String> {
    let route = if offline {
        Err("offline verification cannot download it; run `chaos recall prefetch` online".into())
    } else {
        operator_egress(home)
    };
    let cache = cache_root(home);
    Preparation::new(TIMEOUT)
        .prepare(move |cancellation| assets::ensure(cache, route, cancellation))
        .await
}

fn operator_egress(home: &Path) -> assets::DownloadRoute {
    let bootstrap = crate::user_settings::BootstrapConfig::read(home)
        .map_err(|err| format!("read Recall egress configuration: {err:#}"))?;
    let configured = bootstrap
        .resolved_egress_url(home)
        .map_err(|err| format!("resolve Recall egress configuration: {err:#}"))?;
    crate::config::requirements::resolve_egress_url(
        configured,
        std::env::var_os("CHAOS_EGRESS_URL"),
    )
    .map_err(|err| err.to_string())?
    .as_deref()
    .map(chaos_client::Egress::parse)
    .transpose()
}

/// Recall for an operator outside any session. It never downloads the model.
pub(crate) async fn cached_service(
    chaos_home: PathBuf,
    storage_home: &Path,
) -> Result<Arc<RecallService>, String> {
    let runtime = for_session(chaos_home, storage_home)
        .ok_or_else(|| "Recall requires a PostgreSQL VFS mount with pgvector".to_owned())?;
    runtime
        .prepare(Err(
            "operator imports never download it; run `chaos recall prefetch` online first".into(),
        ))
        .await
}

/// Re-embed Recall under the cached model and bind it, for an operator after a
/// model change. Like [`cached_service`], it never downloads.
pub(crate) async fn reindex(chaos_home: PathBuf, storage_home: &Path) -> Result<u64, String> {
    let mount = chaos_vfs::root_for(storage_home)
        .ok()
        .map(ChaosVfs::pool)
        .filter(|pool| matches!(pool, Vfs::Postgres(_)))
        .ok_or_else(|| "Recall requires a PostgreSQL VFS mount with pgvector".to_owned())?;
    let cancellation = CancellationToken::new();
    let directory = assets::ensure(
        cache_root(&chaos_home),
        Err("reindexing never downloads it; run `chaos recall prefetch` online first".into()),
        cancellation.clone(),
    )
    .await?;
    RecallState::reindex(Some(mount), RecallConfig::new(directory), cancellation)
        .await
        .map_err(|error| error.to_string())
}

pub(crate) async fn activate(session: &Session, turn: &TurnContext) -> Result<(), String> {
    let services = &session.services;
    let config = &turn.config;
    let runtime = services
        .recall
        .as_ref()
        .ok_or_else(|| "Recall requires a PostgreSQL VFS mount with pgvector".to_owned())?;
    if let Some(result) = runtime.cached(&config.chaos_home).await {
        return result.map(|_| ()).map_err(|error| {
            format!(
                "Recall activation failed: {error}. Check local artifacts and PostgreSQL/pgvector \
                 permissions, then retry enable_tools. After a model change, reindex with the \
                 recall_reindex operator tool of chaos serve."
            )
        });
    }
    // A shared worker can outlive the current turn. A turn-only permission
    // must not authorize network access after that turn has finished.
    let socket_policy = session
        .permission_snapshot(turn)
        .await
        .effective_socket_policy();
    let route = if !socket_policy.is_enabled() {
        Err("network sockets are disabled; run `chaos recall prefetch` online first".into())
    } else if !session
        .permission_actor
        .session_snapshot()
        .await
        .map_err(|error| format!("read Recall download permissions: {error}"))?
        .effective_socket_policy()
        .is_enabled()
    {
        Err(
            "background downloads require session-level network access; \
             run `chaos recall prefetch` online first"
                .into(),
        )
    } else if config.permissions.network.is_some() || services.network_proxy.is_some() {
        Err("managed network proxies are unsupported; run `chaos recall prefetch` online".into())
    } else {
        config
            .egress_url
            .as_deref()
            .map(chaos_client::Egress::parse)
            .transpose()
    };
    match runtime.start(route) {
        Attempt::Ready(_) => Ok(()),
        Attempt::Pending { last_error, .. } => {
            let mut message = format!(
                "Recall is not ready. Preparation is running in the background. \
                 Read {} and try again later with enable_tools.",
                crate::builtin_mcp_resources::CHAOS_RECALL_URI
            );
            if let Some(error) = last_error {
                message.push_str(&format!(" Last preparation error: {error}"));
            }
            Err(message)
        }
    }
}

/// Initially enabled Recall loads a cached model at the first router build, or
/// starts downloading it. If it's not ready, disable only Recall, preserving the session and explicit retry.
pub(crate) async fn prepare_for_router(session: &Session, turn: &TurnContext) -> Option<String> {
    let services = &session.services;
    if !services
        .tool_group_catalog
        .is_group_enabled(session.tool_group_state(), crate::tools::groups::RECALL)
    {
        return None;
    }
    let error = activate(session, turn).await.err()?;
    let _ = services.tool_group_catalog.set_groups_enabled(
        session.tool_group_state(),
        [crate::tools::groups::RECALL],
        false,
    );
    Some(error)
}

#[cfg(test)]
mod tests;
