use std::sync::Arc;

use mcp_host::{AuthenticatedPrincipal, HTTP_BEARER_PRINCIPAL_SOURCE};

use super::*;
use crate::operator::OPERATOR_PRINCIPAL;
use crate::operator::testing::call;

async fn reindex_as(principal: &str) -> String {
    let home = tempfile::tempdir().unwrap();
    chaos_kern::test_support::bootstrap_sqlite(home.path()).unwrap();
    let server = Arc::new(RecallOperator {
        home: home.path().to_path_buf(),
    });
    let caller = Some(AuthenticatedPrincipal::new(
        HTTP_BEARER_PRINCIPAL_SOURCE,
        principal,
    ));
    call(&server, &caller, reindex_handler, json!({}))
        .await
        .unwrap_err()
}

#[tokio::test]
async fn reindex_is_for_the_operator_and_needs_postgres() {
    let refused = reindex_as("someone-else").await;
    assert!(refused.contains("requires the operator token"), "{refused}");
    let sqlite = reindex_as(OPERATOR_PRINCIPAL).await;
    assert!(sqlite.contains("PostgreSQL"), "{sqlite}");
}
