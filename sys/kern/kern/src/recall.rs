//! PostgreSQL-gated recall, shared per mounted database, prepared only on first enable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use chaos_recall::{RecallConfig, RecallService, RecallState};
use chaos_vfs::{ChaosVfs, Vfs};
use rama::futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::chaos::{Session, TurnContext};
use preparation::{Preparation, TIMEOUT};

mod assets;
mod preparation;
mod preview;
pub(crate) use preview::inject;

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

    async fn prepare(&self, route: assets::DownloadRoute) -> Initialized {
        let loader = self.loader.clone();
        self.preparation
            .prepare(move |cancellation| loader(route, cancellation))
            .await
    }
}

/// Recall for the backend serving `storage_home`; loads nothing until enabled.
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
        let cache = chaos_home.join("models").join("recall");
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

/// Recall for an operator outside any session. It never downloads: the model
/// must already be cached by a session that enabled recall.
pub(crate) async fn cached_service(
    chaos_home: PathBuf,
    storage_home: &Path,
) -> Result<Arc<RecallService>, String> {
    let runtime = for_session(chaos_home, storage_home)
        .ok_or_else(|| "Recall requires a PostgreSQL VFS mount with pgvector".to_owned())?;
    runtime
        .prepare(Err(
            "operator imports never download it; enable recall in a session first".into(),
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
        chaos_home.join("models").join("recall"),
        Err("reindexing never downloads the model; enable recall in a session first".into()),
        cancellation.clone(),
    )
    .await?;
    RecallState::reindex(Some(mount), RecallConfig::new(directory), cancellation)
        .await
        .map_err(|error| error.to_string())
}

pub(crate) async fn prepare(session: &Session, turn: &TurnContext) -> Result<(), String> {
    let services = &session.services;
    let config = &turn.config;
    let runtime = services
        .recall
        .as_ref()
        .ok_or_else(|| "Recall requires a PostgreSQL VFS mount with pgvector".to_owned())?;
    // Config is the base policy. The actor includes live updates and approved
    // turn/session grants, just as it does for shell and MCP requests.
    let socket_policy = session
        .permission_snapshot(turn)
        .await
        .effective_socket_policy();
    let route = if !socket_policy.is_enabled() {
        Err("network sockets are disabled".into())
    } else if config.permissions.network.is_some() || services.network_proxy.is_some() {
        Err("recall downloads do not yet support managed network proxies".into())
    } else {
        config
            .egress_url
            .as_deref()
            .map(chaos_client::Egress::parse)
            .transpose()
    };
    runtime.prepare(route).await.map(|_| ()).map_err(|error| {
        format!(
            "Recall activation failed: {error}. Check local artifacts and PostgreSQL/pgvector \
         permissions, then retry enable_tools. After a model change, reindex with the \
         recall_reindex operator tool of chaos serve."
        )
    })
}

/// Initially enabled clamp groups activate at their first router build. A
/// failure disables only recall, preserving the session and explicit retry.
pub(crate) async fn prepare_for_router(session: &Session, turn: &TurnContext) -> Option<String> {
    let services = &session.services;
    if !services
        .tool_group_catalog
        .is_group_enabled(session.tool_group_state(), crate::tools::groups::RECALL)
    {
        return None;
    }
    let error = prepare(session, turn).await.err()?;
    let _ = services.tool_group_catalog.set_groups_enabled(
        session.tool_group_state(),
        [crate::tools::groups::RECALL],
        false,
    );
    Some(error)
}

#[cfg(test)]
mod tests;
