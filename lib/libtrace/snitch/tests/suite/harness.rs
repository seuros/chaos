#![allow(dead_code)]

use chaos_ipc::ProcessId;
use chaos_ipc::product::CHAOS_VERSION;
use chaos_ipc::protocol::SessionSource;
use chaos_snitch::SessionTelemetry;
use chaos_snitch::TelemetryAuthMode;
use chaos_snitch::metrics::MetricsClient;
use chaos_snitch::metrics::MetricsConfig;
use chaos_snitch::metrics::Result;
use chaos_test_fixtures::TEST_MODEL;
use rama::telemetry::opentelemetry::KeyValue;
use rama::telemetry::opentelemetry::sdk::metrics::InMemoryMetricExporter;
use rama::telemetry::opentelemetry::sdk::metrics::data::AggregatedMetrics;
use rama::telemetry::opentelemetry::sdk::metrics::data::Metric;
use rama::telemetry::opentelemetry::sdk::metrics::data::MetricData;
use rama::telemetry::opentelemetry::sdk::metrics::data::ResourceMetrics;
use std::collections::BTreeMap;

pub(crate) fn test_session_telemetry() -> SessionTelemetry {
    SessionTelemetry::new(
        ProcessId::new(),
        TEST_MODEL,
        TEST_MODEL,
        Some(TelemetryAuthMode::ApiKey),
        "test_originator".to_string(),
        true,
        "tty".to_string(),
        SessionSource::Cli,
    )
}

pub(crate) fn build_metrics_with_defaults(
    default_tags: &[(&str, &str)],
) -> Result<(MetricsClient, InMemoryMetricExporter)> {
    build_metrics(default_tags, false)
}

pub(crate) fn build_runtime_metrics_with_defaults(
    default_tags: &[(&str, &str)],
) -> Result<(MetricsClient, InMemoryMetricExporter)> {
    build_metrics(default_tags, true)
}

fn build_metrics(
    default_tags: &[(&str, &str)],
    runtime_reader: bool,
) -> Result<(MetricsClient, InMemoryMetricExporter)> {
    let exporter = InMemoryMetricExporter::default();
    let mut config = MetricsConfig::in_memory("test", "chaos-cli", CHAOS_VERSION, exporter.clone());
    if runtime_reader {
        config = config.with_runtime_reader();
    }
    for (key, value) in default_tags {
        config = config.with_tag(*key, *value)?;
    }
    let metrics = MetricsClient::new(config)?;
    Ok((metrics, exporter))
}

pub(crate) fn latest_metrics(exporter: &InMemoryMetricExporter) -> ResourceMetrics {
    let Ok(metrics) = exporter.get_finished_metrics() else {
        panic!("finished metrics error");
    };
    let Some(metrics) = metrics.into_iter().last() else {
        panic!("metrics export missing");
    };
    metrics
}

pub(crate) fn find_metric<'a>(
    resource_metrics: &'a ResourceMetrics,
    name: &str,
) -> Option<&'a Metric> {
    for scope_metrics in resource_metrics.scope_metrics() {
        for metric in scope_metrics.metrics() {
            if metric.name() == name {
                return Some(metric);
            }
        }
    }
    None
}

fn expect_metric<'a>(resource_metrics: &'a ResourceMetrics, name: &str) -> &'a Metric {
    find_metric(resource_metrics, name).unwrap_or_else(|| panic!("metric {name} missing"))
}

pub(crate) fn attr_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

pub(crate) fn attributes_to_map<'a>(
    attributes: impl Iterator<Item = &'a KeyValue>,
) -> BTreeMap<String, String> {
    attributes
        .map(|kv| (kv.key.as_str().to_string(), kv.value.as_str().to_string()))
        .collect()
}

pub(crate) fn histogram_data(
    resource_metrics: &ResourceMetrics,
    name: &str,
) -> (Vec<f64>, Vec<u64>, f64, u64) {
    let metric = expect_metric(resource_metrics, name);
    match metric.data() {
        AggregatedMetrics::F64(data) => match data {
            MetricData::Histogram(histogram) => {
                let points: Vec<_> = histogram.data_points().collect();
                assert_eq!(points.len(), 1);
                let point = points[0];
                let bounds = point.bounds().collect();
                let bucket_counts = point.bucket_counts().collect();
                (bounds, bucket_counts, point.sum(), point.count())
            }
            _ => panic!("unexpected histogram aggregation"),
        },
        _ => panic!("unexpected metric data type"),
    }
}

pub(crate) fn counter_value_and_attributes(
    resource_metrics: &ResourceMetrics,
    name: &str,
) -> (u64, BTreeMap<String, String>) {
    let metric = expect_metric(resource_metrics, name);
    match metric.data() {
        AggregatedMetrics::U64(data) => match data {
            MetricData::Sum(sum) => {
                let points: Vec<_> = sum.data_points().collect();
                assert_eq!(points.len(), 1);
                let point = points[0];
                (point.value(), attributes_to_map(point.attributes()))
            }
            _ => panic!("unexpected counter aggregation"),
        },
        _ => panic!("unexpected counter data type"),
    }
}

pub(crate) fn counter_attributes(
    resource_metrics: &ResourceMetrics,
    name: &str,
) -> BTreeMap<String, String> {
    counter_value_and_attributes(resource_metrics, name).1
}

pub(crate) fn counter_value(resource_metrics: &ResourceMetrics, name: &str) -> u64 {
    counter_value_and_attributes(resource_metrics, name).0
}

pub(crate) fn histogram_attributes(
    resource_metrics: &ResourceMetrics,
    name: &str,
) -> BTreeMap<String, String> {
    let metric = expect_metric(resource_metrics, name);
    match metric.data() {
        AggregatedMetrics::F64(data) => match data {
            MetricData::Histogram(histogram) => {
                let points: Vec<_> = histogram.data_points().collect();
                assert_eq!(points.len(), 1);
                attributes_to_map(points[0].attributes())
            }
            _ => panic!("unexpected histogram aggregation"),
        },
        _ => panic!("unexpected metric data type"),
    }
}
