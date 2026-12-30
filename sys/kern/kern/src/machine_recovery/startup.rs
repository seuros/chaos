use std::path::Path;
use std::time::Duration;

use tokio_util::task::AbortOnDropHandle;

use super::{Clock, POLL_INTERVAL, Recovery};
use crate::config::Config;
use crate::machine_status::{MachineStatus, ObservationRequest};

type Reading = Result<MachineStatus, String>;

/// Overlap the first read with session initialization, without publishing
/// warnings or touching recovery state before the session is live.
pub(crate) struct StartupProbe {
    request: ObservationRequest,
    clock: Clock,
    result: AbortOnDropHandle<(Duration, Reading)>,
}

impl StartupProbe {
    pub fn start(config: &Config, cwd: &Path) -> Option<Self> {
        if !config.machine_warnings.enabled {
            return None;
        }
        let request = ObservationRequest::new(config, cwd);
        let worker = request.clone();
        Some(Self::spawn(Clock::default(), request, async move {
            worker.observe().await
        }))
    }

    pub fn spawn(
        clock: Clock,
        request: ObservationRequest,
        observe: impl Future<Output = Reading> + Send + 'static,
    ) -> Self {
        let worker_clock = clock.clone();
        let result = AbortOnDropHandle::new(tokio::spawn(async move {
            let observation = observe.await;
            (worker_clock.now(), observation)
        }));
        Self {
            request,
            clock,
            result,
        }
    }

    pub async fn finish(self, request: &ObservationRequest) -> Option<(Duration, Reading)> {
        if self.request != *request {
            return None;
        }
        let (at, observation) = self.result.await.ok()?;
        (self.clock.now().checked_sub(at)? < POLL_INTERVAL).then_some((at, observation))
    }
}

impl Recovery {
    /// Install before sharing the session. Keep the worker's time domain so a
    /// slow startup never makes an old observation appear new.
    pub fn attach_startup_probe(&mut self, probe: StartupProbe) {
        self.clock = probe.clock.clone();
        self.probe = std::sync::Arc::new(tokio::sync::Mutex::new(Some(probe)));
    }
}
