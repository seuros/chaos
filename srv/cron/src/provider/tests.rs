use super::BackendCronStorage;
use super::CreateJobParams;
use super::CronScope;
use super::CronStorage;
use crate::tests::TEST_DATABASE_URL_ENV;
use crate::tests::daily_schedule_json;
use crate::tests::postgres_test_url;
use chaos_vfs::ChaosVfs;
use chaos_vfs::MountConfig;
use chaos_vfs::Vfs;

impl std::fmt::Debug for BackendCronStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Postgres(_) => "Postgres(..)",
            Self::Sqlite(_) => "Sqlite(..)",
        })
    }
}

#[tokio::test]
async fn backend_cron_storage_selects_sqlite_provider() {
    let temp_dir = tempfile::tempdir().expect("create temp dir");

    let vfs = ChaosVfs::from_config(MountConfig::sqlite_home(temp_dir.path()))
        .await
        .expect("open sqlite home");

    let storage = BackendCronStorage::from_provider(&vfs);
    std::assert_matches!(
        storage,
        BackendCronStorage::Sqlite(_),
        "a sqlite mount should resolve to sqlite storage"
    );

    let jobs = storage.list(None, None).await.expect("list cron jobs");
    assert!(jobs.is_empty(), "a fresh mount should see no cron jobs");
    assert!(
        tokio::fs::try_exists(&chaos_proc::runtime_db_path(temp_dir.path()))
            .await
            .expect("stat runtime db"),
        "expected shared runtime db file to be created"
    );
}

#[tokio::test]
async fn postgres_backend_cron_storage_selects_postgres_provider() {
    let Some(database_url) = postgres_test_url() else {
        eprintln!("skipping postgres cron provider validation; {TEST_DATABASE_URL_ENV} is not set");
        return;
    };

    let vfs = ChaosVfs::from_config(MountConfig::postgres_url(database_url))
        .await
        .expect("open postgres mount");
    std::assert_matches!(
        vfs.pool(),
        Vfs::Postgres(_),
        "a postgres mount should hand back a postgres pool"
    );

    let storage = BackendCronStorage::from_provider(&vfs);
    std::assert_matches!(
        storage,
        BackendCronStorage::Postgres(_),
        "a postgres mount should resolve to postgres storage"
    );

    // The table is shared, so the round trip runs under a path this test
    // owns rather than asserting on everything the database holds.
    let project_path = format!("/tmp/chaos-postgres/provider/{}", std::process::id());
    let job = storage
        .create(&CreateJobParams::shell(
            "postgres-provider-job".to_string(),
            daily_schedule_json(),
            "echo hi".to_string(),
            CronScope::Project,
            Some(project_path.clone()),
            None,
        ))
        .await
        .expect("create cron job through the postgres provider");

    let jobs = storage
        .list(None, Some(&project_path))
        .await
        .expect("list cron jobs");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, job.id);

    storage.delete(&job.id).await.expect("delete cron job");
}
