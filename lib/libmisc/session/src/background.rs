//! Caller lifetime policy. Scheduling and task counts remain kernel-owned.

use std::time::Duration;

use chaos_ipc::background_tasks::{ProcessActivity, WakePolicy};
use chaos_ipc::protocol::{Event, EventMsg, TurnAbortReason};
use chaos_kern::{Process, TurnSubmission};
use tokio::sync::watch;
use tokio::time::Instant;

mod lifecycle;
use lifecycle::{
    BackgroundWaitLifecycle, BackgroundWaitLifecycleEvent, BackgroundWaitLifecycleState,
    DynamicBackgroundWaitLifecycle, WaitData,
};

pub const DEFAULT_BACKGROUND_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub enum WaitEvent {
    Event(Box<Event>),
    Complete,
    Stopped(String),
}

/// Reduces the kernel activity subscription and ordinary event stream. It
/// forwards every turn event, including intermediate completion turns.
pub struct BackgroundWait {
    lifecycle: DynamicBackgroundWaitLifecycle<()>,
    submission: Option<TurnSubmission>,
}

impl BackgroundWait {
    /// Ignore queued terminals from earlier turns until this submission completes.
    pub fn with_submission(mut self, submission: TurnSubmission) -> Self {
        self.submission = Some(submission);
        self
    }

    fn accept_event(&mut self, event: &Event) -> bool {
        if let Some(turn) = &mut self.submission {
            if matches!(
                event.msg,
                EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) | EventMsg::Error(_)
            ) && turn.id != event.id
            {
                return false;
            }
            if let EventMsg::TurnAborted(abort) = &event.msg
                && abort.reason == TurnAbortReason::Replaced
                && let Ok(next) = turn.recovery.try_recv()
            {
                *turn = next;
                return false;
            }
        }
        if matches!(event.msg, EventMsg::TurnComplete(_)) {
            self.submission = None;
            if let Some(waiting) = self.lifecycle.waiting_data_mut() {
                waiting.complete_turn();
            }
        }
        true
    }

    pub fn is_enabled(&self) -> bool {
        !matches!(
            self.lifecycle.current_state(),
            BackgroundWaitLifecycleState::Forwarding
                | BackgroundWaitLifecycleState::ForwardingStopped
        )
    }

    pub fn for_recovery(process: &Process, timeout: Duration) -> Self {
        let mut wait = Self::new(process, true, timeout);
        wait.lifecycle
            .waiting_data_mut()
            .unwrap_or_else(|| unreachable!("recovery owns its wait"))
            .complete_turn();
        wait.lifecycle
            .waiting_data_mut()
            .unwrap_or_else(|| unreachable!("recovery owns its wait"))
            .armed = true;
        wait
    }
    pub fn new(process: &Process, enabled: bool, timeout: Duration) -> Self {
        Self::from_activity(process.subscribe_activity(), enabled, timeout)
    }

    fn from_activity(
        activity: watch::Receiver<ProcessActivity>,
        enabled: bool,
        timeout: Duration,
    ) -> Self {
        let timeout = timeout.clamp(Duration::from_secs(1), Duration::from_secs(86_400));
        let lifecycle = if enabled {
            BackgroundWaitLifecycle::new(())
                .with_waiting_data(WaitData {
                    activity,
                    timeout,
                    deadline: Instant::now() + timeout,
                    completed_turn: false,
                    armed: false,
                })
                .into_dynamic()
        } else {
            DynamicBackgroundWaitLifecycle::new_init_state(
                (),
                BackgroundWaitLifecycleState::Forwarding,
            )
        };
        Self {
            lifecycle,
            submission: None,
        }
    }

    fn terminal(&self) -> Option<WaitEvent> {
        match self.lifecycle.current_state() {
            BackgroundWaitLifecycleState::Complete => Some(WaitEvent::Complete),
            BackgroundWaitLifecycleState::Stopped => self
                .lifecycle
                .stopped_data()
                .cloned()
                .map(WaitEvent::Stopped),
            BackgroundWaitLifecycleState::ForwardingStopped => self
                .lifecycle
                .forwarding_stopped_data()
                .cloned()
                .map(WaitEvent::Stopped),
            _ => None,
        }
    }

    fn finish(&mut self, outcome: WaitEvent) -> WaitEvent {
        let event = match outcome {
            WaitEvent::Complete => BackgroundWaitLifecycleEvent::Finish,
            WaitEvent::Stopped(reason) => BackgroundWaitLifecycleEvent::Stop(Some(reason)),
            WaitEvent::Event(_) => unreachable!("events do not finish a wait"),
        };
        assert!(
            self.lifecycle.handle(event).is_ok(),
            "wait outcome is valid"
        );
        self.terminal()
            .unwrap_or_else(|| unreachable!("wait finished"))
    }

    pub async fn next(&mut self, process: &Process) -> WaitEvent {
        loop {
            if let Some(outcome) = self.terminal() {
                return outcome;
            }
            if let Some(waiting) = self.lifecycle.waiting_data_mut()
                && waiting.activity.borrow().wake_policy == WakePolicy::Enabled
            {
                waiting.armed = true;
            }
            let waiting = self.lifecycle.waiting_data();
            let enabled = waiting.is_some();
            let deadline = waiting
                .map(|data| data.deadline)
                .unwrap_or_else(Instant::now);
            let outcome = if let Some(waiting) = waiting {
                if Instant::now() >= deadline {
                    return self.finish(WaitEvent::Stopped("background wait timed out".into()));
                }
                let mut activity = waiting.activity.borrow().clone();
                if !waiting.armed {
                    activity.wake_policy = WakePolicy::Enabled;
                }
                if self.submission.is_some()
                    && activity
                        .blocked
                        .as_deref()
                        .is_some_and(|reason| reason.starts_with("background journal unavailable:"))
                {
                    None
                } else {
                    disposition(&activity, waiting.completed_turn)
                }
            } else {
                None
            };
            tokio::select! {
                biased;
                event = process.next_event() => {
                    return match event {
                        Ok(event) => {
                            if !self.accept_event(&event) {
                                continue;
                            }
                            if enabled && matches!(event.msg, EventMsg::ExecApprovalRequest(_)
                                | EventMsg::ApplyPatchApprovalRequest(_) | EventMsg::RequestUserInput(_)
                                | EventMsg::RequestPermissions(_) | EventMsg::ElicitationRequest(_)
                                | EventMsg::DynamicToolCallRequest(_))
                            {
                                self.finish(WaitEvent::Stopped("background work requires interactive input".into()));
                            }
                            WaitEvent::Event(Box::new(event))
                        }
                        Err(error) => self.finish(WaitEvent::Stopped(error.to_string())),
                    };
                }
                _ = std::future::ready(()), if outcome.is_some() => {
                    if let Some(outcome) = outcome {
                        return self.finish(outcome);
                    }
                }
                _ = tokio::time::sleep_until(deadline), if enabled => {
                    return self.finish(WaitEvent::Stopped("background wait timed out".into()));
                }
                changed = async {
                    match self.lifecycle.waiting_data_mut() {
                        Some(waiting) => waiting.activity.changed().await,
                        None => std::future::pending().await,
                    }
                }, if enabled => {
                    if changed.is_err() {
                        return self.finish(WaitEvent::Stopped("kernel activity subscription closed".into()));
                    }
                }
            }
        }
    }
}

fn disposition(activity: &ProcessActivity, completed_turn: bool) -> Option<WaitEvent> {
    if let Some(reason) = &activity.blocked {
        return Some(WaitEvent::Stopped(reason.clone()));
    }
    if activity.wake_policy != WakePolicy::Enabled {
        return Some(WaitEvent::Stopped(
            "background wake-ups are suppressed".into(),
        ));
    }
    (completed_turn && activity.is_quiescent()).then_some(WaitEvent::Complete)
}

#[cfg(test)]
mod tests;
