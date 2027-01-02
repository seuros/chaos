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
