use super::*;

impl RecallState {
    /// Re-embed what another model indexed with the local one and bind it;
    /// returns how many documents changed.
    pub async fn reindex(
        mount: Option<Vfs>,
        config: RecallConfig,
        cancellation: CancellationToken,
    ) -> Result<u64, RecallError> {
        let Some(Vfs::Postgres(pool)) = mount else {
            return Err(RecallError::InvalidInput(
                "recall requires a PostgreSQL mount",
            ));
        };
        let embedder = LocalEmbedder::load(
            config.model_directory,
            config.embedding_concurrency,
            cancellation.clone(),
        )
        .await?;
        let store = PgRecallStore::new(pool);
        store.migrate().await.map_err(RecallError::Backend)?;
        store.reindex(&embedder, cancellation).await
    }
}
