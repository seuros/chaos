use crate::harness::attr_map;
use crate::harness::build_metrics_with_defaults;
use crate::harness::counter_attributes;
use crate::harness::latest_metrics;
use crate::harness::test_session_telemetry;
use chaos_ipc::ProcessId;
use chaos_ipc::product::CHAOS_VERSION;
use chaos_ipc::protocol::SessionSource;
use chaos_snitch::SessionTelemetry;
use chaos_snitch::TelemetryAuthMode;
use chaos_snitch::metrics::Result;
use chaos_test_fixtures::TEST_MODEL;
use pretty_assertions::assert_eq;

// Ensures SessionTelemetry attaches metadata tags when forwarding metrics.
#[test]
fn manager_attaches_metadata_tags_to_metrics() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[("service", "chaos-cli")])?;
    let manager = test_session_telemetry().with_metrics(metrics);

    manager.counter("chaos.session_started", 1, &[("source", "tui")]);
    manager.shutdown_metrics()?;

    let resource_metrics = latest_metrics(&exporter);
    let attrs = counter_attributes(&resource_metrics, "chaos.session_started");

    let expected = attr_map(&[
        ("app.version", CHAOS_VERSION),
        ("auth_mode", &TelemetryAuthMode::ApiKey.to_string()),
        ("model", TEST_MODEL),
        ("originator", "test_originator"),
        ("service", "chaos-cli"),
        ("session_source", "cli"),
        ("source", "tui"),
    ]);
    assert_eq!(attrs, expected);

    Ok(())
}

// Ensures metadata tagging can be disabled when recording via SessionTelemetry.
#[test]
fn manager_allows_disabling_metadata_tags() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[])?;
    let manager = test_session_telemetry().with_metrics_without_metadata_tags(metrics);

    manager.counter("chaos.session_started", 1, &[("source", "tui")]);
    manager.shutdown_metrics()?;

    let resource_metrics = latest_metrics(&exporter);
    let attrs = counter_attributes(&resource_metrics, "chaos.session_started");

    let expected = attr_map(&[("source", "tui")]);
    assert_eq!(attrs, expected);

    Ok(())
}

#[test]
fn manager_attaches_optional_service_name_tag() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[])?;
    let manager = SessionTelemetry::new(
        ProcessId::new(),
        TEST_MODEL,
        TEST_MODEL,
        None,
        "test_originator".to_string(),
        false,
        "tty".to_string(),
        SessionSource::Cli,
    )
    .with_metrics_service_name("my_app_server_client")
    .with_metrics(metrics);

    manager.counter("chaos.session_started", 1, &[]);
    manager.shutdown_metrics()?;

    let resource_metrics = latest_metrics(&exporter);
    let attrs = counter_attributes(&resource_metrics, "chaos.session_started");

    assert_eq!(
        attrs.get("service_name"),
        Some(&"my_app_server_client".to_string())
    );

    Ok(())
}
