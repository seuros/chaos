use super::*;
use crate::runtime::test_support::drop_postgres_test_schema;
use crate::runtime::test_support::postgres_test_schema;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn recovery_checkpoints_postgres_contract() -> anyhow::Result<()> {
    let (pool, admin, schema) = postgres_test_schema("recovery_test", 1, 2).await?;
    let result = async {
        crate::migrations::POSTGRES_STATE_MIGRATOR
            .run(&pool)
            .await?;
        let home = tempfile::tempdir()?;
        let db =
            RuntimeDbHandle::from_postgres_pool(home.path().into(), "test".into(), pool.clone());
        let process = super::tests::owner(&db, home.path()).await?;
        super::tests::contract(&db, process).await?;
        let other = super::tests::owner(&db, home.path()).await?;
        super::tests::concurrent_saves(&db, other).await
    }
    .await;
    drop_postgres_test_schema(pool, admin, &schema).await?;
    result
}
