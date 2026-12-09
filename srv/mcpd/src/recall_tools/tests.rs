use mcp_host::{AUTHENTICATED_PRINCIPAL_KEY, AuthenticatedPrincipal, HTTP_BEARER_PRINCIPAL_SOURCE};

use super::*;
use crate::operator::OPERATOR_PRINCIPAL;

async fn reindex_as(principal: &str) -> String {
    let home = tempfile::tempdir().unwrap();
    chaos_kern::test_support::bootstrap_sqlite(home.path()).unwrap();
    let server = RecallOperator {
        home: home.path().to_path_buf(),
    };
    let session = Session::new();
    session.set_state(
        AUTHENTICATED_PRINCIPAL_KEY,
        AuthenticatedPrincipal::new(HTTP_BEARER_PRINCIPAL_SOURCE, principal).into(),
    );
    let (tx, _rx) = NotificationSender::bounded(16);
    let logger = McpLogger::new(tx, "recall-test");
    let ctx = ExecutionContext::new(json!({}), &session, &logger);
    reindex_handler(&server, ctx).await.unwrap_err().to_string()
}

#[tokio::test]
async fn reindex_is_for_the_operator_and_needs_postgres() {
    let refused = reindex_as("someone-else").await;
    assert!(refused.contains("requires the operator token"), "{refused}");
    let sqlite = reindex_as(OPERATOR_PRINCIPAL).await;
    assert!(sqlite.contains("PostgreSQL"), "{sqlite}");
}
