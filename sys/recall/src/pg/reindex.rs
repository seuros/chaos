use tokio_util::sync::CancellationToken;

use super::*;
use crate::EmbeddingProvider;
use crate::store::normalize_embedding;

impl PgRecallStore {
    /// Re-embed every document indexed under another model and bind
    /// `embedder` as the model, in one transaction. Writes wait for it;
    /// searches keep the old index until it commits.
    #[instrument(skip_all)]
    pub async fn reindex<E: EmbeddingProvider>(
        &self,
        embedder: &E,
        cancellation: CancellationToken,
    ) -> Result<u64, RecallError> {
        let fingerprint = embedder.fingerprint();
        let mut tx = self.pool.begin().await.map_err(database_error)?;
        sqlx::query("SELECT pg_advisory_xact_lock(724310621)")
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
        sqlx::query("LOCK TABLE recall_docs IN EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
        let stale: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT scope_kind, scope_id, id, content FROM recall_docs \
             WHERE model_fingerprint <> $1 ORDER BY scope_kind, scope_id, id",
        )
        .bind(fingerprint)
        .fetch_all(&mut *tx)
        .await
        .map_err(database_error)?;
        let mut count = 0;
        for (kind, scope_id, id, content) in stale {
            let embedding = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(RecallError::Cancelled),
                embedding = embedder.embed(&content, cancellation.clone()) => {
                    normalize_embedding(embedding?)?
                }
            };
            sqlx::query(
                "UPDATE recall_docs SET embedding = $4, model_fingerprint = $5 \
                 WHERE scope_kind = $1 AND scope_id = $2 AND id = $3",
            )
            .bind(kind)
            .bind(scope_id)
            .bind(id)
            .bind(Vector::from(embedding))
            .bind(fingerprint)
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
            count += 1;
        }
        sqlx::query(
            "INSERT INTO recall_model (singleton, fingerprint) VALUES (TRUE, $1) \
             ON CONFLICT (singleton) DO UPDATE SET fingerprint = EXCLUDED.fingerprint",
        )
        .bind(fingerprint)
        .execute(&mut *tx)
        .await
        .map_err(database_error)?;
        tx.commit().await.map_err(database_error)?;
        Ok(count)
    }
}
