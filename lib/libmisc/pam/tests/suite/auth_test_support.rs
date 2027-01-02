pub(super) use chaos_auth_test_fixtures::build_tokens;
pub(super) use chaos_auth_test_fixtures::make_jwt;
pub(super) use chaos_auth_test_fixtures::openai_auth;
pub(super) use chaos_auth_test_fixtures::openai_record;

use chaos_kern::auth::AuthCredentialsStoreMode;
use chaos_kern::auth::AuthDotJson;
use chaos_kern::auth::load_auth_dot_json;
use tempfile::TempDir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

pub(super) struct LoginHarness {
    pub(super) chaos_home: TempDir,
    pub(super) mock_server: MockServer,
}

impl LoginHarness {
    pub(super) async fn start() -> Self {
        Self {
            chaos_home: tempfile::tempdir().unwrap(),
            mock_server: MockServer::start().await,
        }
    }

    pub(super) async fn mock_post(&self, endpoint: &str, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(response)
            .mount(&self.mock_server)
            .await;
    }

    pub(super) fn load_auth(&self) -> std::io::Result<Option<AuthDotJson>> {
        load_auth_dot_json(self.chaos_home.path(), AuthCredentialsStoreMode::File)
    }
}
