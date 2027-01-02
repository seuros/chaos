use crate::harness::attr_map;
use crate::harness::build_runtime_metrics_with_defaults;
use crate::harness::counter_attributes;
use crate::harness::test_session_telemetry;
use chaos_ipc::product::CHAOS_VERSION;
use chaos_snitch::TelemetryAuthMode;
use chaos_snitch::metrics::Result;
use chaos_test_fixtures::TEST_MODEL;
use pretty_assertions::assert_eq;

#[test]
fn snapshot_collects_metrics_without_shutdown() -> Result<()> {
    let (metrics, exporter) = build_runtime_metrics_with_defaults(&[("service", "chaos-cli")])?;

    metrics.counter(
        "chaos.tool.call",
        1,
        &[("tool", "shell"), ("success", "true")],
    )?;

    let snapshot = metrics.snapshot()?;

    let attrs = counter_attributes(&snapshot, "chaos.tool.call");

    let expected = attr_map(&[
        ("service", "chaos-cli"),
        ("success", "true"),
        ("tool", "shell"),
    ]);
    assert_eq!(attrs, expected);

    let finished = exporter
        .get_finished_metrics()
        .expect("finished metrics should be readable");
    assert!(finished.is_empty(), "expected no periodic exports yet");

    Ok(())
}

#[test]
fn manager_snapshot_metrics_collects_without_shutdown() -> Result<()> {
    let (metrics, _exporter) = build_runtime_metrics_with_defaults(&[("service", "chaos-cli")])?;
    let manager = test_session_telemetry().with_metrics(metrics);

    manager.counter(
        "chaos.tool.call",
        1,
        &[("tool", "shell"), ("success", "true")],
    );

    let snapshot = manager.snapshot_metrics()?;
    let attrs = counter_attributes(&snapshot, "chaos.tool.call");

    let expected = attr_map(&[
        ("app.version", CHAOS_VERSION),
        ("auth_mode", &TelemetryAuthMode::ApiKey.to_string()),
        ("model", TEST_MODEL),
        ("originator", "test_originator"),
        ("service", "chaos-cli"),
        ("session_source", "cli"),
        ("success", "true"),
        ("tool", "shell"),
    ]);
    assert_eq!(attrs, expected);

    Ok(())
}
