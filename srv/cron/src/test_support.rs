use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use chaos_abi::SpoolBackend;
use chaos_abi::SpoolError;
use chaos_abi::SpoolItem;
use chaos_abi::SpoolPhase;
use chaos_abi::SpoolStatusReport;
use chaos_abi::TurnRequest;
use chaos_vfs::ChaosVfs;
use chaos_vfs::MountConfig;

pub(crate) type SpoolFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, SpoolError>> + Send + 'a>>;

pub(crate) async fn sqlite_provider() -> (tempfile::TempDir, ChaosVfs) {
    let tmp = tempfile::tempdir().expect("tmp");
    let provider = ChaosVfs::from_config(MountConfig::sqlite_home(tmp.path()))
        .await
        .expect("provider");
    (tmp, provider)
}

pub(crate) struct RecordingBackend {
    batch_id: &'static str,
    pub(crate) submitted: Mutex<Vec<Vec<String>>>,
    pub(crate) cancelled: Mutex<Vec<String>>,
}

impl RecordingBackend {
    pub(crate) fn new() -> Self {
        Self::with_batch_id("mock-batch-42")
    }

    pub(crate) fn with_batch_id(batch_id: &'static str) -> Self {
        Self {
            batch_id,
            submitted: Mutex::new(Vec::new()),
            cancelled: Mutex::new(Vec::new()),
        }
    }
}

impl SpoolBackend for RecordingBackend {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn submit(&self, items: Vec<(String, TurnRequest)>) -> SpoolFuture<'_, String> {
        let ids: Vec<String> = items.into_iter().map(|(id, _)| id).collect();
        self.submitted.lock().expect("poison").push(ids);
        let batch_id = self.batch_id;
        Box::pin(async move { Ok(batch_id.into()) })
    }

    fn poll(&self, _batch_id: &str) -> SpoolFuture<'_, SpoolStatusReport> {
        Box::pin(async {
            Ok(SpoolStatusReport {
                phase: SpoolPhase::InProgress,
                raw_provider_status: "mock".into(),
            })
        })
    }

    fn fetch_results(&self, _batch_id: &str) -> SpoolFuture<'_, Vec<SpoolItem>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn cancel(&self, batch_id: &str) -> SpoolFuture<'_, ()> {
        self.cancelled
            .lock()
            .expect("poison")
            .push(batch_id.to_string());
        Box::pin(async { Ok(()) })
    }
}
