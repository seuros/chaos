//! Single-owner preparation. A caller deadline is not permission to detach
//! blocking I/O and start another attempt on top of it.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(super) const TIMEOUT: Duration = Duration::from_secs(300);
type ResultChannel<T> = watch::Receiver<Option<Result<T, String>>>;

pub(super) enum Attempt<T> {
    Ready(T),
    Pending {
        receiver: ResultChannel<T>,
        last_error: Option<String>,
    },
}

pub(super) enum Status {
    Idle,
    Preparing(Option<String>),
    Failed(String),
    Ready,
}

pub(super) struct Preparation<T> {
    state: Arc<Mutex<State<T>>>,
    timeout: Duration,
}

struct State<T> {
    ready: Option<T>,
    running: Option<ResultChannel<T>>,
    last_error: Option<String>,
}

impl<T: Clone + Send + Sync + 'static> Preparation<T> {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                ready: None,
                running: None,
                last_error: None,
            })),
            timeout,
        }
    }

    pub(super) fn ready(&self) -> Option<T> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ready
            .clone()
    }

    pub(super) fn status(&self) -> Status {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.ready.is_some() {
            Status::Ready
        } else if let Some(running) = &state.running {
            let error = running
                .borrow()
                .as_ref()
                .and_then(|result| result.as_ref().err().cloned());
            Status::Preparing(error.or_else(|| state.last_error.clone()))
        } else if let Some(error) = &state.last_error {
            Status::Failed(error.clone())
        } else {
            Status::Idle
        }
    }

    pub(super) fn start<F, Fut>(&self, loader: F) -> Attempt<T>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
    {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ready) = &state.ready {
            return Attempt::Ready(ready.clone());
        }
        let receiver = match &state.running {
            Some(running) => running.clone(),
            None => {
                let (sender, receiver) = watch::channel(None);
                state.running = Some(receiver.clone());
                tokio::spawn(run_attempt(
                    self.state.clone(),
                    sender,
                    self.timeout,
                    loader,
                ));
                receiver
            }
        };
        let last_error = receiver
            .borrow()
            .as_ref()
            .and_then(|result| result.as_ref().err().cloned())
            .or_else(|| state.last_error.clone());
        Attempt::Pending {
            receiver,
            last_error,
        }
    }

    pub(super) async fn prepare<F, Fut>(&self, loader: F) -> Result<T, String>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
    {
        let mut receiver = match self.start(loader) {
            Attempt::Ready(ready) => return Ok(ready),
            Attempt::Pending { receiver, .. } => receiver,
        };
        receiver
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "Recall preparation stopped before becoming ready".to_owned())?
            .clone()
            .ok_or_else(|| "Recall preparation has no result".to_owned())?
    }
}

async fn run_attempt<T, F, Fut>(
    state: Arc<Mutex<State<T>>>,
    sender: watch::Sender<Option<Result<T, String>>>,
    timeout: Duration,
    loader: F,
) where
    T: Clone + Send + Sync + 'static,
    F: FnOnce(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    // The worker, not its callers, owns this attempt and cancellation.
    let cancellation = CancellationToken::new();
    let child_cancel = cancellation.clone();
    let mut worker = tokio::spawn(async move { loader(child_cancel).await });
    let result = tokio::select! {
        biased;
        _ = tokio::time::sleep(timeout) => {
            cancellation.cancel();
            // Bound waiters but retain ownership until the worker drains.
            let error = format!("Recall preparation exceeded {} seconds", timeout.as_secs_f64());
            sender.send_replace(Some(Err(format!("{error}; cleanup is draining"))));
            let _ = worker.await;
            Err(error)
        }
        result = &mut worker => result.unwrap_or_else(|_| {
            Err("Recall preparation worker failed to finish".into())
        }),
    };
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.ready = result.as_ref().ok().cloned();
    state.last_error = result.as_ref().err().cloned();
    sender.send_replace(Some(result));
    state.running = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn startup_is_lazy_and_concurrent_success_is_shared() {
        let runtime = Preparation::new(TIMEOUT);
        assert!(runtime.ready().is_none());
        let calls = Arc::new(AtomicUsize::new(0));
        let loader = || {
            let calls = calls.clone();
            move |_| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok(Arc::new(7))
            }
        };
        let (first, second) = tokio::join!(runtime.prepare(loader()), runtime.prepare(loader()));
        let first = first.unwrap();
        let second = second.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        let cached = runtime
            .prepare(|_| async { panic!("success must not load again") })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &cached));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn background_preparation_continues_without_waiters() {
        let runtime = Preparation::new(TIMEOUT);
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        assert!(matches!(runtime.status(), Status::Idle));
        assert!(matches!(
            runtime.start(|_| async move {
                finish_rx.await.unwrap();
                Ok(7)
            }),
            Attempt::Pending {
                last_error: None,
                ..
            }
        ));
        assert!(matches!(runtime.status(), Status::Preparing(None)));
        assert!(matches!(
            runtime.start(|_| async { panic!("must not start a duplicate worker") }),
            Attempt::Pending { .. }
        ));
        finish_tx.send(()).unwrap();
        assert_eq!(
            runtime
                .prepare(|_| async { panic!("must reuse the same worker or result") })
                .await
                .unwrap(),
            7
        );
        assert!(matches!(runtime.status(), Status::Ready));
    }

    #[tokio::test]
    async fn failure_is_shared_but_later_explicit_retry_succeeds() {
        let runtime = Preparation::<()>::new(TIMEOUT);
        let calls = Arc::new(AtomicUsize::new(0));
        let loader = || {
            let calls = calls.clone();
            move |_| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Err("test failure".into())
            }
        };
        let (first, second) = tokio::join!(runtime.prepare(loader()), runtime.prepare(loader()));
        assert_eq!(first, second);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(runtime.ready().is_none());
        runtime.prepare(|_| async { Ok(()) }).await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_waiter_does_not_cancel_or_duplicate_worker() {
        let runtime = Arc::new(Preparation::new(TIMEOUT));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let first = runtime.clone();
        let waiter = tokio::spawn(async move {
            first
                .prepare(move |_| async {
                    started_tx.send(()).unwrap();
                    finish_rx.await.unwrap();
                    Ok(7)
                })
                .await
        });
        started_rx.await.unwrap();
        waiter.abort();
        let _ = waiter.await;
        let second = runtime.prepare(|_| async { panic!("must join worker") });
        finish_tx.send(()).unwrap();
        assert_eq!(second.await.unwrap(), 7);
    }

    #[tokio::test]
    async fn timeout_retains_ownership_until_cleanup_drains_and_never_publishes_late_success() {
        let runtime = Arc::new(Preparation::new(Duration::from_millis(20)));
        let (draining_tx, draining_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let first = runtime.clone();
        let waiter = tokio::spawn(async move {
            first
                .prepare(move |cancellation| async move {
                    cancellation.cancelled().await;
                    draining_tx.send(()).unwrap();
                    finish_rx.await.unwrap();
                    Ok(7)
                })
                .await
        });
        let error = waiter.await.unwrap().unwrap_err();
        assert!(error.contains("cleanup"));
        draining_rx.await.unwrap();
        assert_eq!(
            runtime
                .prepare(|_| async { panic!("no overlapping attempt") })
                .await
                .unwrap_err(),
            error
        );
        assert!(runtime.ready().is_none());
        finish_tx.send(()).unwrap();
        // Observe actual cleanup rather than assume a fixed scheduling delay.
        loop {
            if runtime.state.lock().unwrap().running.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(runtime.ready().is_none());
        assert_eq!(runtime.prepare(|_| async { Ok(8) }).await.unwrap(), 8);
    }
}
