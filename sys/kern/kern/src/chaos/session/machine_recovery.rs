//! Observation producers never spawn model turns; the runner owns wake admission.
use chaos_ipc::background_tasks::{BackgroundTask, TaskSource, TaskState};
use chaos_ipc::models::DeveloperInstructions;
use chaos_ipc::protocol::{Event, EventMsg, WarningEvent};

use super::Session;
use crate::chaos::{SessionConfiguration, TurnContext};
use crate::machine_recovery::{Capacity, Phase, RecoveryStatus, StartupProbe};
use crate::machine_status::{MachineStatus, ObservationRequest};

mod checkpoints;
mod monitor;

impl SessionConfiguration {
    fn machine_observation_request(&self) -> ObservationRequest {
        ObservationRequest::new(&self.original_config_do_not_use, &self.cwd)
    }
}

impl Session {
    pub(crate) async fn cancel_machine_recovery_wait(&self) {
        let id = self.state.lock().await.machine_recovery.cancel_wait();
        if let Some(id) = id {
            self.services
                .internal_task_store
                .cancel_machine_wake(&id)
                .await;
            self.send_event_raw(Event {
                id: "machine-recovery".into(),
                msg: EventMsg::Warning(WarningEvent {
                    message: "Machine recovery wait cancelled.".into(),
                }),
            })
            .await;
        }
    }

    pub(crate) async fn machine_recovery_parked(&self) -> bool {
        self.state.lock().await.machine_recovery.parked()
    }

    pub(crate) async fn discard_machine_wait_request(&self, turn: &TurnContext) {
        let requested =
            self.state.lock().await.machine_recovery.requested_turn() == Some(&turn.sub_id);
        if requested {
            self.cancel_machine_recovery_wait().await;
        }
    }

    pub(crate) async fn machine_recovery_status(&self) -> RecoveryStatus {
        let config = self.get_config().await;
        let state = self.state.lock().await;
        let recovery = &state.machine_recovery;
        recovery.status(&config.machine_warnings, recovery.now())
    }

    pub(crate) async fn machine_recovery_instruction(&self) -> Option<String> {
        let config = self.get_config().await;
        let state = self.state.lock().await;
        let recovery = &state.machine_recovery;
        recovery.instruction(&config.machine_warnings, recovery.now())
    }

    async fn refresh_machine_recovery(&self) -> Result<MachineStatus, String> {
        self.refresh_machine_recovery_with_observer(
            |request| async move { request.observe().await },
        )
        .await
    }

    /// Explicit reads add diagnostics without changing the recovery context.
    pub(crate) async fn machine_resource_observation(&self) -> Result<MachineStatus, String> {
        self.machine_resource_observation_with_observer(
            |request| async move { request.observe().await },
        )
        .await
    }

    async fn machine_resource_observation_with_observer<F, Fut>(
        &self,
        observe: F,
    ) -> Result<MachineStatus, String>
    where
        F: FnOnce(ObservationRequest) -> Fut,
        Fut: Future<Output = Result<MachineStatus, String>>,
    {
        // Only the actual probe opts in. Recovery comparisons retain the base
        // request, so alternating resource/monitor reads cannot reset a wait.
        self.refresh_machine_recovery_with_observer(|request| observe(request.with_indexing()))
            .await
    }

    async fn refresh_machine_recovery_with_observer<F, Fut>(
        &self,
        observe: F,
    ) -> Result<MachineStatus, String>
    where
        F: FnOnce(ObservationRequest) -> Fut,
        Fut: Future<Output = Result<MachineStatus, String>>,
    {
        self.with_machine_probe(|_| self.observe_machine_recovery(None, observe))
            .await
    }

    /// Bound the queue and the probe together. Never hold session state during I/O.
    async fn with_machine_probe<T, Fut>(
        &self,
        probe: impl FnOnce(Option<StartupProbe>) -> Fut,
    ) -> Result<T, String>
    where
        Fut: Future<Output = Result<T, String>>,
    {
        let config = self.get_config().await;
        match tokio::time::timeout(
            std::time::Duration::from_millis(config.machine_warnings.probe_timeout_ms),
            async {
                let serial = self.state.lock().await.machine_recovery.probe.clone();
                let mut guard = serial.lock().await;
                probe(guard.take()).await
            },
        )
        .await
        {
            Ok(observation) => observation,
            Err(_) => {
                let error = "machine observations unavailable: probe timed out".to_string();
                let changed = {
                    let mut state = self.state.lock().await;
                    let previous = state.machine_recovery.phase();
                    let now = state.machine_recovery.now();
                    state.machine_recovery.observe(
                        &Err(error.clone()),
                        &config.machine_warnings,
                        now,
                    );
                    let phase = state.machine_recovery.phase();
                    if previous != phase {
                        crate::activity::machine(
                            self.conversation_id,
                            phase,
                            state.machine_recovery.causes(),
                        );
                    }
                    previous != phase
                };
                if changed {
                    self.send_event_raw(Event {
                        id: "machine-recovery".into(),
                        msg: EventMsg::Warning(WarningEvent {
                            message:
                                "Machine recovery monitoring unavailable; stability window reset."
                                    .into(),
                        }),
                    })
                    .await;
                }
                Err(error)
            }
        }
    }

    async fn observe_machine_recovery<F, Fut>(
        &self,
        startup: Option<StartupProbe>,
        observe: F,
    ) -> Result<MachineStatus, String>
    where
        F: FnOnce(ObservationRequest) -> Fut,
        Fut: Future<Output = Result<MachineStatus, String>>,
    {
        let (config, request, old_wait) = {
            let mut state = self.state.lock().await;
            let settings = &state.session_configuration;
            let config = settings.original_config_do_not_use.clone();
            let request = settings.machine_observation_request();
            let recovery = &mut state.machine_recovery;
            let old_wait = if recovery.context.as_ref() != Some(&request) {
                let old = if recovery.wait_id().is_some() {
                    recovery.cancel_wait()
                } else {
                    None
                };
                recovery.replace_context(request.clone());
                old
            } else {
                None
            };
            (config, request, old_wait)
        };
        if let Some(id) = old_wait {
            self.services
                .internal_task_store
                .cancel_machine_wake(&id)
                .await;
        }
        if !config.machine_warnings.enabled {
            // Explicit resource reads still report observations when automatic
            // warnings/monitoring are disabled.
            return observe(request).await;
        }
        let (observed_at, observation) = if let Some(probe) = startup
            && let Some((at, reading)) = probe.finish(&request).await
        {
            // Initialization may have taken most of the freshness window.
            (Some(at), reading)
        } else {
            (None, observe(request.clone()).await)
        };
        let (notice, wake) = {
            let mut state = self.state.lock().await;
            if state.session_configuration.machine_observation_request() != request {
                return Err("machine observation context changed".into());
            }
            let recovery = &mut state.machine_recovery;
            let previous = recovery.phase();
            let now = observed_at.unwrap_or_else(|| recovery.now());
            recovery.observe(&observation, &config.machine_warnings, now);
            let notice = (previous != recovery.phase()).then_some(match recovery.phase() {
                Phase::Recovered => {
                    "Machine recovery confirmed. \
                                     A registered wait can wake the model to reassess."
                }
                Phase::Stabilizing => {
                    "Machine conditions improving; observing the recovery stability window."
                }
                Phase::Unavailable => {
                    "Machine recovery monitoring unavailable; stability window reset."
                }
                Phase::Blocked => match recovery.blocked_by() {
                    Some(Capacity::Filesystem) => {
                        "Machine recovery target exceeds filesystem capacity; \
                         adjust configuration or storage."
                    }
                    Some(Capacity::Battery) => {
                        "Machine recovery target exceeds battery capacity; \
                         adjust configuration or power."
                    }
                    None => {
                        "Machine recovery target exceeds resource capacity; \
                         adjust configuration or resources."
                    }
                },
                Phase::Warning => "Machine warning active. Recovery pending.",
                Phase::Healthy => "Machine monitoring active.",
            });
            if notice.is_some() {
                crate::activity::machine(self.conversation_id, recovery.phase(), recovery.causes());
            }
            let wake = recovery
                .parked()
                .then(|| recovery.wait_id().map(str::to_owned))
                .flatten();
            (notice, wake)
        };
        if let Some(message) = notice {
            self.send_event_raw(Event {
                id: "machine-recovery".into(),
                msg: EventMsg::Warning(WarningEvent {
                    message: message.into(),
                }),
            })
            .await;
        }
        if let Some(id) = wake {
            // Recheck under the state lock to serialize cancellation with publication.
            let state = self.state.lock().await;
            if state.machine_recovery.wait_id() == Some(id.as_str()) {
                if state.machine_recovery.phase() == Phase::Recovered {
                    let recovery = &state.machine_recovery;
                    let recovery_status = recovery.status(&config.machine_warnings, recovery.now());
                    let warnings = observation
                        .iter()
                        .flat_map(|status| &status.warnings)
                        .map(|warning| {
                            use crate::machine_warnings::MachineWarning;

                            match warning {
                                MachineWarning::LowBattery { charge_percent, .. } => {
                                    serde_json::json!({
                                        "kind": "low_battery",
                                        "charge_percent": charge_percent
                                    })
                                }
                                MachineWarning::LowDiskSpace {
                                    available_bytes,
                                    available_percent,
                                    ..
                                } => {
                                    serde_json::json!({
                                        "kind": "low_disk_space",
                                        "available_bytes": available_bytes,
                                        "available_percent": available_percent
                                    })
                                }
                                MachineWarning::Thermal { state } => {
                                    serde_json::json!({"kind": "thermal", "state": state})
                                }
                                MachineWarning::CpuTemperature {
                                    value, threshold, ..
                                } => {
                                    serde_json::json!({
                                        "kind": "cpu_temperature",
                                        "value": value,
                                        "threshold": threshold
                                    })
                                }
                            }
                        })
                        .collect::<Vec<_>>();
                    self.services
                        .internal_task_store
                        .complete(
                            &id,
                            TaskState::Succeeded,
                            Some("Stable recovery observed; reassess before resuming.".into()),
                            Some(serde_json::json!({
                                "health_summary": {
                                    "phase": "recovered",
                                    "stable_seconds": recovery_status.stable_seconds,
                                    "required_seconds": recovery_status.required_seconds,
                                    "outstanding_warnings": warnings,
                                },
                                "recovery": recovery_status,
                                "observations": observation.as_ref().ok(),
                            })),
                        )
                        .await;
                } else if let Some(mut task) = self.services.internal_task_store.get(&id).await
                    && task.state == TaskState::Succeeded
                    && !task.delivered
                {
                    // Recovery may regress while a ready wake waits behind an
                    // active turn/journal barrier. Withdraw that undelivered
                    // success; later completion must carry fresh observations.
                    task.state = TaskState::Running;
                    task.result = None;
                    task.status_message =
                        Some("Recovery regressed; stability window reset.".into());
                    self.services.internal_task_store.register(task).await;
                }
            }
        }
        observation
    }

    /// Invoked after all tool results in one sample have entered the journal.
    pub(crate) async fn finish_machine_wait_request(&self, turn: &TurnContext, tool_count: usize) {
        let requested =
            self.state.lock().await.machine_recovery.requested_turn() == Some(&turn.sub_id);
        if !requested {
            return;
        }
        if tool_count != 1 {
            self.cancel_machine_recovery_wait().await;
            let item = DeveloperInstructions::new(
                "Finish checkpointing and checking background work, \
                 then call wait_for_machine_recovery alone to activate the wait.",
            )
            .into();
            self.record_conversation_items(turn, &[item]).await;
            return;
        }
        let mut state = self.state.lock().await;
        if let Some(id) = state.machine_recovery.park_wait(&turn.sub_id) {
            let now = jiff::Timestamp::now().to_string();
            // Outstanding work keeps non-interactive clients from declaring the
            // parked session quiescent before the monitor has a result.
            self.services
                .internal_task_store
                .register(BackgroundTask {
                    id,
                    source: Some(TaskSource::MachineRecovery),
                    state: TaskState::Running,
                    status_message: Some("Waiting for stable machine recovery.".into()),
                    created_at: now.clone(),
                    updated_at: now,
                    result: None,
                    origin_call_id: None,
                    origin_turn_id: Some(turn.sub_id.clone()),
                    execution_id: None,
                    ready: true,
                    notify: true,
                    delivered: false,
                })
                .await;
            drop(state);
            self.send_event_raw(Event {
                id: "machine-recovery".into(),
                msg: EventMsg::Warning(WarningEvent {
                    message: "Recovery wake registered. Model work is parked; \
                              existing processes remain under operator control. \
                              Operator input cancels this live-session wait."
                        .into(),
                }),
            })
            .await;
        }
    }

    /// The runner calls this before admitting any automatic completion turn.
    pub(crate) async fn machine_recovery_allows_wake(&self) -> bool {
        {
            let state = self.state.lock().await;
            if !state.machine_recovery.parked() {
                return true;
            }
            if state.machine_recovery.phase() != Phase::Recovered {
                return false;
            }
        }
        if self.refresh_machine_recovery().await.is_err() {
            return false;
        }
        let state = self.state.lock().await;
        state.machine_recovery.parked() && state.machine_recovery.phase() == Phase::Recovered
    }
}

#[cfg(test)]
mod tests;
