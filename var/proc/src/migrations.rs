use sqlx::migrate::Migrator;

pub(crate) static STATE_MIGRATOR: Migrator = sqlx::migrate!("./db/migrate/sqlite");
pub(crate) static POSTGRES_STATE_MIGRATOR: Migrator = sqlx::migrate!("./db/migrate/postgres");

#[cfg(test)]
fn prior_migrations(
    migrator: &'static Migrator,
    version: i64,
) -> &'static [sqlx::migrate::Migration] {
    let count = migrator
        .migrations
        .partition_point(|step| step.version < version);
    &migrator.migrations[..count]
}

#[cfg(test)]
async fn sqlite_before(version: i64) -> anyhow::Result<sqlx::SqliteConnection> {
    use sqlx::Connection as _;
    let mut connection = sqlx::SqliteConnection::connect("sqlite::memory:").await?;
    Migrator {
        migrations: std::borrow::Cow::Borrowed(prior_migrations(&STATE_MIGRATOR, version)),
        ..Migrator::DEFAULT
    }
    .run(&mut connection)
    .await?;
    Ok(connection)
}

#[cfg(test)]
async fn postgres_schema_before(
    tx: &mut sqlx::PgConnection,
    prefix: &str,
    version: i64,
) -> anyhow::Result<()> {
    let schema = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {schema}; SET LOCAL search_path = {schema};"
    )))
    .execute(&mut *tx)
    .await?;
    for step in prior_migrations(&POSTGRES_STATE_MIGRATOR, version) {
        sqlx::raw_sql(step.sql.as_str()).execute(&mut *tx).await?;
    }
    Ok(())
}

#[cfg(test)]
async fn postgres_upgrade_step(tx: &mut sqlx::PgConnection, version: i64) -> anyhow::Result<()> {
    let upgrade = POSTGRES_STATE_MIGRATOR
        .migrations
        .iter()
        .find(|step| step.version == version)
        .expect("upgrade migration");
    sqlx::raw_sql(upgrade.sql.as_str()).execute(tx).await?;
    Ok(())
}

#[cfg(test)]
mod turn_model_provider_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod execution_backend_tests;

#[cfg(test)]
mod journal_payload_tests;

#[cfg(test)]
mod spool_saga_settlement_tests;

#[cfg(test)]
mod execution_delivery_state_tests;
