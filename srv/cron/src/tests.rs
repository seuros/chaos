use super::catalog_tool_infos;
use crate::Schedule;

pub(crate) const TEST_DATABASE_URL_ENV: &str = "TEST_DATABASE_URL";

pub(crate) fn daily_schedule_json() -> String {
    Schedule::Interval { seconds: 86_400 }.to_json()
}

pub(crate) fn postgres_test_url() -> Option<String> {
    std::env::var(TEST_DATABASE_URL_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[test]
fn spool_submit_hidden_without_backends_and_listed_with_them() {
    let names = |infos: Vec<mcp_host::prelude::ToolInfo>| {
        infos.into_iter().map(|t| t.name).collect::<Vec<_>>()
    };
    let without = names(catalog_tool_infos(false));
    assert!(!without.contains(&"spool_submit".to_string()));
    assert!(without.contains(&"cron_create".to_string()));
    let with = names(catalog_tool_infos(true));
    assert!(with.contains(&"spool_submit".to_string()));
}
