use std::assert_matches;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::EmbeddingProvider;
use crate::test_support::Embedder;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL and pgvector"]
async fn postgres_reindex_moves_every_document_to_the_new_model() {
    let fixture = Fixture::ready().await;
    let scope = RecallScope::Project("project".into());
    fixture.store.index(doc(scope.clone(), "a")).await.unwrap();
    fixture.store.index(doc(scope.clone(), "b")).await.unwrap();
    let before = fixture
        .store
        .lexical_search("RecallService", &filter(scope.clone()))
        .await
        .unwrap();
    assert_matches!(
        fixture.store.bind_model(Embedder.fingerprint()).await,
        Err(RecallError::ModelMismatch)
    );

    let count = fixture
        .store
        .reindex(&Embedder, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(count, 2);
    fixture
        .store
        .bind_model(Embedder.fingerprint())
        .await
        .unwrap();
    assert_matches!(
        fixture.store.bind_model(MODEL).await,
        Err(RecallError::ModelMismatch)
    );
    let after = fixture
        .store
        .lexical_search(
            "RecallService",
            &RetrievalFilter {
                model_fingerprint: Embedder.fingerprint().into(),
                ..filter(scope.clone())
            },
        )
        .await
        .unwrap();
    assert_eq!(after.len(), 2);
    assert_eq!(after[0].handle.revision, before[0].handle.revision);
    assert_eq!(
        fixture
            .store
            .reindex(&Embedder, CancellationToken::new())
            .await
            .unwrap(),
        0
    );
    fixture.cleanup().await;
}
