//! The monitor and model share the first reading, regardless of who runs first.
use std::sync::Arc;

use super::{MachineStatus, ObservationRequest, Session};
use crate::machine_recovery::{POLL_INTERVAL, WarningSnapshot};

impl Session {
    pub(crate) fn start_machine_recovery_monitor(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let cancel = self.services.internal_task_store.observer_cancel.clone();
        tokio::spawn(async move {
            let mut startup = true;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = async {
                        let Some(session) = weak.upgrade() else { return };
                        if !session.get_config().await.machine_warnings.enabled {
                            session.cancel_machine_recovery_wait().await;
                        } else if startup {
                            // The observation itself reports errors to recovery.
                            let _ = session.machine_warning().await;
                        } else {
                            // Never skip a scheduled sample or extend the recovery gap.
                            let _ = session.refresh_machine_recovery().await;
                        }
                    } => {}
                }
                if weak.strong_count() == 0 {
                    break;
                }
                startup = false;
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
            }
        });
    }

    pub(crate) async fn machine_warning(&self) -> Result<Option<String>, String> {
        self.machine_warning_with_observer(|request| async move { request.observe().await })
            .await
    }

    pub(super) async fn machine_warning_with_observer<F, Fut>(
        &self,
        observe: F,
    ) -> Result<Option<String>, String>
    where
        F: FnOnce(ObservationRequest) -> Fut,
        Fut: Future<Output = Result<MachineStatus, String>>,
    {
        // A recent reading need not queue behind a slow diagnostic probe.
        if let Some(snapshot) = self.recent_machine_warning().await {
            return Ok(snapshot.instruction);
        }
        self.with_machine_probe(|startup| async {
            // Another caller may have published while we waited for the probe.
            if let Some(snapshot) = self.recent_machine_warning().await {
                return Ok(snapshot.instruction);
            }
            let status = self.observe_machine_recovery(startup, observe).await?;
            Ok(status.warning_instruction)
        })
        .await
    }

    async fn recent_machine_warning(&self) -> Option<WarningSnapshot> {
        let state = self.state.lock().await;
        let request = state.session_configuration.machine_observation_request();
        state.machine_recovery.recent_warning(&request).cloned()
    }
}
