use std::io::Write;
use std::process::Command;
use std::time::Duration;

use opentelemetry_proto::tonic::metrics::v1::metric;

use crate::names::fields::MOUNT;
use crate::recorder::Recorder;
use crate::{Operation, ResponseClass};

/// The variables of OpenTelemetry that change what an SDK builds. The test
/// gives them to a child process, so it needs no `set_var` and no `unsafe`.
const LOUD_ENVIRONMENT: [(&str, &str); 3] = [
    ("OTEL_METRIC_EXPORT_INTERVAL", "100"),
    ("OTEL_SERVICE_NAME", "evil"),
    ("OTEL_RESOURCE_ATTRIBUTES", "x=y"),
];

#[test]
fn the_environment_of_opentelemetry_changes_neither_the_interval_nor_the_resource() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "provider::tests::probe",
            "--nocapture",
        ])
        .envs(LOUD_ENVIRONMENT)
        .output()
        .unwrap();

    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // An interval of 100 ms would give about 20 snapshots in the 1.2 s of the probe.
    assert!(text.contains("snapshots before stop: 0\n"), "{text}");
    assert!(
        text.contains(&format!("resource: service.name,service.version,{MOUNT}\n")),
        "{text}"
    );
    assert!(text.contains("temporality: delta\n"), "{text}");
}

/// The child of the test above. It runs only when that test starts it.
#[test]
#[ignore = "runs only as the child of the environment test"]
fn probe() {
    let (recorder, sink) = Recorder::in_memory();
    for _ in 0..24 {
        recorder.operation(Operation::Search, ResponseClass::Success, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(50));
    }
    let before = sink.take().len();
    recorder.stop();
    let taken = sink.take();
    let resource = taken[0].resource_metrics[0].resource.as_ref().unwrap();
    let mut keys: Vec<String> = resource
        .attributes
        .iter()
        .map(|pair| pair.key.clone())
        .collect();
    keys.sort();
    let delta = taken[0].resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .all(|metric| match &metric.data {
            Some(metric::Data::Sum(sum)) => sum.aggregation_temporality == 1,
            Some(metric::Data::Histogram(histogram)) => histogram.aggregation_temporality == 1,
            _ => false,
        });
    let mut out = std::io::stdout();
    writeln!(out, "snapshots before stop: {before}").unwrap();
    writeln!(out, "resource: {}", keys.join(",")).unwrap();
    writeln!(
        out,
        "temporality: {}",
        if delta { "delta" } else { "other" }
    )
    .unwrap();
}
