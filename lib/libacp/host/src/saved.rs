use std::path::{Path, PathBuf};
use std::sync::Arc;

use protocol::Client;
use protocol::v1::ConnectionTo;
use protocol::v1::schema::{LoadSessionRequest, ResumeSessionRequest, SessionId};
use tokio::sync::OwnedSemaphorePermit;

use crate::state::{State, error, invalid};
use crate::{AgentBackend, SessionInfo, protocol};

pub(crate) enum SavedRequest {
    Load(LoadSessionRequest),
    Resume(ResumeSessionRequest),
}

pub(crate) fn validate_paths(cwd: &Path, additional: &[PathBuf]) -> protocol::Result<()> {
    if !cwd.is_absolute() || additional.iter().any(|path| !path.is_absolute()) {
        return Err(invalid("ACP workspace paths must be absolute"));
    }
    Ok(())
}

impl SavedRequest {
    pub fn id(&self) -> &SessionId {
        match self {
            Self::Load(request) => &request.session_id,
            Self::Resume(request) => &request.session_id,
        }
    }
}

pub(crate) fn admit(state: &State, id: &SessionId) -> protocol::Result<OwnedSemaphorePermit> {
    state.ready()?;
    if state.find(id).is_ok() {
        return Err(invalid("ACP session is already open"));
    }
    state
        .session_permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| error("ACP session limit exceeded"))
}

pub(crate) async fn open(
    state: Arc<State>,
    backend: Arc<dyn AgentBackend>,
    request: SavedRequest,
    permit: OwnedSemaphorePermit,
    connection: ConnectionTo<Client>,
) -> protocol::Result<SessionInfo> {
    let id = request.id().clone();
    let replay = matches!(&request, SavedRequest::Load(_));
    let native = match request {
        SavedRequest::Load(request) => backend.load_session(request).await?,
        SavedRequest::Resume(request) => backend.resume_session(request).await?,
    };
    let (_, guard, info) = state.open(native, permit, Some(&id)).await?;
    let context = guard.context(&state, &id, connection);
    if let Err(error) = crate::operations::publish_commands(&info, &context).await {
        guard.slot.invalidate();
        state.shutdown_slot(&guard.slot).await?;
        return Err(error);
    }
    if replay && let Err(error) = guard.slot.native.replay(context).await {
        guard.slot.invalidate();
        state.shutdown_slot(&guard.slot).await?;
        return Err(error);
    }
    drop(guard);
    Ok(info)
}
