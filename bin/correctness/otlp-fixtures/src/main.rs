//! Builds the static OTLP payloads used by some correctness and integration cases.
//!
//! A payload goes in one of two places. A correctness case's sender config, such as its `millstone.yaml`, holds the
//! payload as a `static_base64` string. The config must be named `millstone*.yaml`, must already exist, and must hold a
//! `static_base64: ""` placeholder. A body file, such as the bodies of the `otlp-rcv-http` case, holds the raw bytes of
//! the payload. The file must already exist, and can be empty. After changing a fixture, regenerate the payloads with:
//!
//! ```text
//! make generate-correctness-fixtures
//! ```
//!
//! CI runs the same target and fails if it changes any committed payload.

use std::{path::Path, process::ExitCode};

use base64::Engine as _;
use saluki_error::{generic_error, ErrorContext as _, GenericError};

mod common;
mod exphist;
mod logs;
mod metrics;
mod rcv_gates;
mod rcv_http;
mod routing;
mod traces;

/// Writes `payload` into the `static_base64` payload of the sender config at `target`, a path relative to `root`.
///
/// Returns whether the file changed.
fn write_fixture(root: &Path, target: &str, payload: &[u8]) -> Result<bool, GenericError> {
    let path = root.join(target);
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    if !(name.starts_with("millstone") && name.ends_with(".yaml")) {
        return Err(generic_error!(
            "{}: sender configs must be named `millstone*.yaml` so millstone's config parse test covers them",
            path.display()
        ));
    }
    if !path.is_file() {
        return Err(generic_error!(
            "{}: no such file; create it with a `static_base64: \"\"` placeholder",
            path.display()
        ));
    }
    let config = std::fs::read_to_string(&path).with_error_context(|| format!("reading {}", path.display()))?;
    let expected = base64::engine::general_purpose::STANDARD.encode(payload);

    let prefix = "static_base64: \"";
    let start = config.find(prefix).map(|idx| idx + prefix.len()).ok_or_else(|| {
        generic_error!(
            "{}: no `static_base64` placeholder; add `static_base64: \"\"` to the payload",
            path.display()
        )
    })?;
    let end = start
        + config[start..]
            .find('"')
            .ok_or_else(|| generic_error!("{}: unterminated `static_base64` payload", path.display()))?;

    if config[start..end] == expected {
        return Ok(false);
    }
    let updated = format!("{}{}{}", &config[..start], expected, &config[end..]);
    std::fs::write(&path, updated).with_error_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// Writes `body` as the contents of the body file at `target`, a path relative to `root`.
///
/// Returns whether the file changed.
fn write_body(root: &Path, target: &str, body: &[u8]) -> Result<bool, GenericError> {
    let path = root.join(target);
    if !path.is_file() {
        return Err(generic_error!(
            "{}: no such file; create an empty file for the body",
            path.display()
        ));
    }
    let current = std::fs::read(&path).with_error_context(|| format!("reading {}", path.display()))?;
    if current == body {
        return Ok(false);
    }
    std::fs::write(&path, body).with_error_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// Pairs each body, by the name of its file, with its path relative to the root of the repository.
fn body_targets<N: AsRef<str>>(dir: &str, bodies: Vec<(N, Vec<u8>)>) -> Vec<(String, Vec<u8>)> {
    bodies
        .into_iter()
        .map(|(name, body)| (format!("{}/{}", dir, name.as_ref()), body))
        .collect()
}

/// Builds the encoded request for a fixture.
type FixtureBuilder = fn() -> Vec<u8>;

fn main() -> ExitCode {
    let fixtures: &[(&str, FixtureBuilder)] = &[
        (
            "test/correctness/cases/otlp-logs-attributes/millstone.yaml",
            logs::attributes_fixture,
        ),
        (
            "test/correctness/cases/otlp-logs-enrichment/millstone.yaml",
            logs::enrichment_fixture,
        ),
        (
            "test/correctness/cases/otlp-logs-enrichment-ddtags/millstone.yaml",
            logs::enrichment_fixture,
        ),
        (
            "test/correctness/cases/otlp-logs-severity-body/millstone.yaml",
            logs::severity_body_fixture,
        ),
        (
            "test/correctness/cases/otlp-logs-resource-host/millstone.yaml",
            logs::resource_host_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics/millstone-control.yaml",
            metrics::control_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-as-type-rate/millstone.yaml",
            metrics::sums::as_type_rate_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-configured-tags/millstone.yaml",
            metrics::labels::configured_tags_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-configured-tags-spacing/millstone.yaml",
            metrics::labels::configured_tags_spacing_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-core-resource-attributes/millstone.yaml",
            metrics::labels::core_resource_attributes_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-cumulative-monotonic/millstone.yaml",
            metrics::sums::cumulative_monotonic_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-ec2-host/millstone.yaml",
            metrics::ec2_host_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-fargate/millstone.yaml",
            metrics::fargate_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-gcp-host/millstone.yaml",
            metrics::gcp_host_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-histogram-counters/millstone.yaml",
            metrics::histograms::counters_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-histogram-nobuckets/millstone.yaml",
            metrics::histograms::nobuckets_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-host/millstone.yaml",
            metrics::hosts::host_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-kafka-parity/millstone.yaml",
            metrics::labels::kafka_parity_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-main-adp.yaml",
            metrics::first_value::keep_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-main-agent.yaml",
            metrics::first_value::keep_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-idle-first-adp.yaml",
            metrics::first_value::ttl_idle_first_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-idle-first-agent.yaml",
            metrics::first_value::ttl_idle_first_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-idle-second-adp.yaml",
            metrics::first_value::ttl_idle_second_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-idle-second-agent.yaml",
            metrics::first_value::ttl_idle_second_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-resend-adp.yaml",
            metrics::first_value::ttl_resend_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-keep/millstone-resend-agent.yaml",
            metrics::first_value::ttl_resend_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-cumulative-key/millstone-first-adp.yaml",
            metrics::cumulative_key::first_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-cumulative-key/millstone-first-agent.yaml",
            metrics::cumulative_key::first_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-cumulative-key/millstone-second-adp.yaml",
            metrics::cumulative_key::second_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-cumulative-key/millstone-second-agent.yaml",
            metrics::cumulative_key::second_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-first-value-drop/millstone.yaml",
            metrics::first_value::drop_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-histogram-malformed/millstone-paired-adp.yaml",
            metrics::malformed_histograms::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-histogram-malformed/millstone-paired-agent.yaml",
            metrics::malformed_histograms::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-histogram-malformed/millstone-length-adp.yaml",
            metrics::malformed_histograms::length_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-histogram-malformed/millstone-length-agent.yaml",
            metrics::malformed_histograms::length_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite/millstone-paired-adp.yaml",
            metrics::nonfinite::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite/millstone-paired-agent.yaml",
            metrics::nonfinite::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite/millstone-control-adp.yaml",
            metrics::nonfinite::control_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite/millstone-control-agent.yaml",
            metrics::nonfinite::control_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite-sketch/millstone-paired-adp.yaml",
            metrics::nonfinite::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite-sketch/millstone-paired-agent.yaml",
            metrics::nonfinite::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite-sketch/millstone-control-adp.yaml",
            metrics::nonfinite::control_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-nonfinite-sketch/millstone-control-agent.yaml",
            metrics::nonfinite::control_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-zerobins/millstone-paired-adp.yaml",
            metrics::zerobins::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-zerobins/millstone-paired-agent.yaml",
            metrics::zerobins::paired_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-zerobins/millstone-control-adp.yaml",
            metrics::zerobins::control_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-zerobins/millstone-control-agent.yaml",
            metrics::zerobins::control_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-origin/millstone.yaml",
            metrics::origin::origin_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-origin-v3/millstone.yaml",
            metrics::origin::origin_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-resource-attributes/millstone.yaml",
            metrics::labels::resource_attributes_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-scope-metadata/millstone.yaml",
            metrics::labels::scope_metadata_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-sidecar-ecs-managed/millstone.yaml",
            metrics::aws::deployment_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-sidecar-eks-fargate/millstone.yaml",
            metrics::aws::deployment_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-summary-mode/millstone.yaml",
            metrics::summary_fixture,
        ),
        (
            "test/correctness/cases/otlp-metrics-v3/millstone.yaml",
            metrics::v3_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-conversion/millstone.yaml",
            traces::conversion_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-defaults/millstone.yaml",
            traces::defaults_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-obfuscation/millstone.yaml",
            traces::obfuscation_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-obfuscation-features/millstone.yaml",
            traces::obfuscation_features_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-filters-replacement/millstone.yaml",
            traces::filters_replacement_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-ets-decisions/millstone.yaml",
            traces::ets_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-ottl-filtering/millstone-probes.yaml",
            traces::ottl_filtering_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-ottl-transform/millstone-probes.yaml",
            traces::ottl_transform_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-sampling/millstone.yaml",
            traces::sampling_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-stats/millstone.yaml",
            traces::stats_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-toplevel-off/millstone.yaml",
            traces::toplevel_off_fixture,
        ),
        (
            "test/correctness/cases/otlp-traces-v1/millstone.yaml",
            traces::v1_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-edge-cases/millstone-collision-adp.yaml",
            metrics::edge_cases::collision_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-edge-cases/millstone-malformed-adp.yaml",
            metrics::edge_cases::malformed_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-edge-cases/millstone-control-adp.yaml",
            metrics::edge_cases::control_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-edge-cases/millstone-raw-adp-raw.yaml",
            metrics::edge_cases::raw_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-edge-cases/millstone-control-adp-raw.yaml",
            metrics::edge_cases::control_fixture,
        ),
        (
            "test/integration/cases/otlp-routing-mixed-grpc/millstone-metrics-grpc.yaml",
            || routing::metrics_fixture("mixed-grpc", "grpc"),
        ),
        (
            "test/integration/cases/otlp-routing-mixed-grpc/millstone-traces-grpc.yaml",
            || routing::traces_fixture("mixed-grpc", "grpc", 1),
        ),
        (
            "test/integration/cases/otlp-routing-mixed-grpc/millstone-logs-grpc.yaml",
            || routing::logs_fixture("mixed-grpc", "grpc"),
        ),
        (
            "test/integration/cases/otlp-routing-mixed-http/millstone-metrics-http.yaml",
            || routing::metrics_fixture("mixed-http", "http"),
        ),
        (
            "test/integration/cases/otlp-routing-mixed-http/millstone-traces-http.yaml",
            || routing::traces_fixture("mixed-http", "http", 2),
        ),
        (
            "test/integration/cases/otlp-routing-mixed-http/millstone-logs-http.yaml",
            || routing::logs_fixture("mixed-http", "http"),
        ),
        (
            "test/integration/cases/otlp-routing-internal/millstone-metrics-grpc.yaml",
            || routing::metrics_fixture("internal", "grpc"),
        ),
        (
            "test/integration/cases/otlp-routing-internal/millstone-traces-grpc.yaml",
            || routing::traces_fixture("internal", "grpc", 3),
        ),
        (
            "test/integration/cases/otlp-routing-internal/millstone-logs-grpc.yaml",
            || routing::logs_fixture("internal", "grpc"),
        ),
        (
            "test/integration/cases/otlp-routing-internal/millstone-metrics-http.yaml",
            || routing::metrics_fixture("internal", "http"),
        ),
        (
            "test/integration/cases/otlp-routing-internal/millstone-traces-http.yaml",
            || routing::traces_fixture("internal", "http", 4),
        ),
        (
            "test/integration/cases/otlp-routing-internal/millstone-logs-http.yaml",
            || routing::logs_fixture("internal", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-metrics-split.yaml",
            || routing::metrics_fixture("endpoints-split", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-traces-split.yaml",
            || routing::traces_fixture("endpoints-split", "http", 5),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-metrics-skipmain.yaml",
            || routing::metrics_fixture("endpoints-skipmain", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-traces-skipmain.yaml",
            || routing::traces_fixture("endpoints-skipmain", "http", 6),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-metrics-opw.yaml",
            || routing::metrics_fixture("endpoints-opw", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-traces-opw.yaml",
            || routing::traces_fixture("endpoints-opw", "http", 7),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-metrics-site.yaml",
            || routing::metrics_fixture("endpoints-site", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints/millstone-traces-site.yaml",
            || routing::traces_fixture("endpoints-site", "http", 10),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints-mrf/millstone-metrics-adp.yaml",
            || routing::metrics_fixture("endpoints-mrf-adp", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints-mrf/millstone-traces-adp.yaml",
            || routing::traces_fixture("endpoints-mrf-adp", "http", 8),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints-mrf/millstone-metrics-adp-apm-off.yaml",
            || routing::metrics_fixture("endpoints-mrf-adp-apm-off", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints-mrf/millstone-traces-adp-apm-off.yaml",
            || routing::traces_fixture("endpoints-mrf-adp-apm-off", "http", 10),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints-mrf/millstone-metrics-agent.yaml",
            || routing::metrics_fixture("endpoints-mrf-agent", "http"),
        ),
        (
            "test/integration/cases/otlp-traces-endpoints-mrf/millstone-traces-agent.yaml",
            || routing::traces_fixture("endpoints-mrf-agent", "http", 9),
        ),
        (
            "test/integration/cases/otlp-traces-hazards/millstone-sql-adp.yaml",
            traces::sql_fixture,
        ),
        (
            "test/integration/cases/otlp-traces-hazards/millstone-sql-agent.yaml",
            traces::sql_fixture,
        ),
        (
            "test/integration/cases/otlp-traces-hazards/millstone-control-adp.yaml",
            traces::control_fixture,
        ),
        (
            "test/integration/cases/otlp-traces-hazards/millstone-control-agent.yaml",
            traces::control_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-exphist-extreme/millstone-hazards-adp.yaml",
            exphist::hazards_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-exphist-extreme/millstone-hazards-agent.yaml",
            exphist::hazards_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-exphist-extreme/millstone-control-adp.yaml",
            exphist::control_fixture,
        ),
        (
            "test/integration/cases/otlp-metrics-exphist-extreme/millstone-control-agent.yaml",
            exphist::control_fixture,
        ),
    ];

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut failed = false;
    let mut report = |target: &str, written: Result<bool, GenericError>| match written {
        Ok(true) => println!("updated {}", target),
        Ok(false) => {}
        Err(e) => {
            eprintln!("{:#}", e);
            failed = true;
        }
    };
    for (target, build) in fixtures {
        report(target, write_fixture(&root, target, &build()));
    }
    let bodies = [
        body_targets(rcv_http::BODIES_DIR, rcv_http::bodies()),
        body_targets(rcv_gates::BODIES_DIR, rcv_gates::bodies()),
        body_targets(metrics::container_tags::BODIES_DIR, metrics::container_tags::bodies()),
        body_targets(metrics::telemetry::BODIES_DIR, metrics::telemetry::bodies()),
        body_targets(traces::telemetry::BODIES_DIR, traces::telemetry::bodies()),
    ];
    for (target, body) in bodies.into_iter().flatten() {
        report(&target, write_body(&root, &target, &body));
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: &[u8] = b"fixture payload";
    const ENCODED: &str = "Zml4dHVyZSBwYXlsb2Fk";

    fn root_with(file: &str, contents: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
        root
    }

    #[test]
    fn write_fixture_fills_the_placeholder_in_a_named_file() {
        let root = root_with(
            "cases/case/millstone-traces-grpc.yaml",
            "payload:\n  static_base64: \"\"\nvolume: 1\n",
        );

        assert!(write_fixture(root.path(), "cases/case/millstone-traces-grpc.yaml", PAYLOAD).unwrap());

        let written = std::fs::read_to_string(root.path().join("cases/case/millstone-traces-grpc.yaml")).unwrap();
        assert_eq!(
            written,
            format!("payload:\n  static_base64: \"{}\"\nvolume: 1\n", ENCODED)
        );
    }

    #[test]
    fn write_fixture_replaces_a_stale_payload_and_then_reports_no_change() {
        let root = root_with("millstone.yaml", "static_base64: \"c3RhbGU=\"\n");

        assert!(write_fixture(root.path(), "millstone.yaml", PAYLOAD).unwrap());
        assert!(!write_fixture(root.path(), "millstone.yaml", PAYLOAD).unwrap());

        let written = std::fs::read_to_string(root.path().join("millstone.yaml")).unwrap();
        assert_eq!(written, format!("static_base64: \"{}\"\n", ENCODED));
    }

    #[test]
    fn write_fixture_refuses_a_missing_file() {
        let root = tempfile::tempdir().unwrap();

        let error = write_fixture(root.path(), "cases/case/millstone-missing.yaml", PAYLOAD).unwrap_err();

        let message = format!("{:#}", error);
        assert!(message.contains("cases/case/millstone-missing.yaml"), "{}", message);
        assert!(message.contains("no such file"), "{}", message);
        assert!(!root.path().join("cases").exists());
    }

    #[test]
    fn write_fixture_refuses_a_name_millstone_does_not_test() {
        let root = root_with("cases/case/traces-grpc.yaml", "static_base64: \"\"\n");

        let error = write_fixture(root.path(), "cases/case/traces-grpc.yaml", PAYLOAD).unwrap_err();

        assert!(format!("{:#}", error).contains("millstone*.yaml"));
        assert_eq!(
            std::fs::read_to_string(root.path().join("cases/case/traces-grpc.yaml")).unwrap(),
            "static_base64: \"\"\n"
        );
    }

    #[test]
    fn write_fixture_refuses_a_file_without_a_placeholder() {
        let contents = "volume: 1\n";
        let root = root_with("millstone.yaml", contents);

        let error = write_fixture(root.path(), "millstone.yaml", PAYLOAD).unwrap_err();

        let message = format!("{:#}", error);
        assert!(message.contains("millstone.yaml"), "{}", message);
        assert!(message.contains("no `static_base64` placeholder"), "{}", message);
        assert_eq!(
            std::fs::read_to_string(root.path().join("millstone.yaml")).unwrap(),
            contents
        );
    }

    #[test]
    fn write_body_replaces_the_contents_and_then_reports_no_change() {
        let root = root_with("cases/case/bodies/body.pb", "");

        assert!(write_body(root.path(), "cases/case/bodies/body.pb", b"\x0a\x00").unwrap());
        assert!(!write_body(root.path(), "cases/case/bodies/body.pb", b"\x0a\x00").unwrap());

        assert_eq!(
            std::fs::read(root.path().join("cases/case/bodies/body.pb")).unwrap(),
            b"\x0a\x00"
        );
    }

    #[test]
    fn write_body_replaces_a_stale_body() {
        let root = root_with("body.json", "{\"stale\":true}\n");

        assert!(write_body(root.path(), "body.json", b"{}\n").unwrap());

        assert_eq!(std::fs::read(root.path().join("body.json")).unwrap(), b"{}\n");
    }

    #[test]
    fn write_body_refuses_a_missing_file() {
        let root = tempfile::tempdir().unwrap();

        let error = write_body(root.path(), "cases/case/bodies/body.pb", b"body").unwrap_err();

        let message = format!("{:#}", error);
        assert!(message.contains("cases/case/bodies/body.pb"), "{}", message);
        assert!(message.contains("no such file"), "{}", message);
        assert!(!root.path().join("cases").exists());
    }

    #[test]
    fn write_fixture_refuses_an_unterminated_payload() {
        let contents = "static_base64: \"abc\n";
        let root = root_with("millstone.yaml", contents);

        let error = write_fixture(root.path(), "millstone.yaml", PAYLOAD).unwrap_err();

        assert!(format!("{:#}", error).contains("unterminated"));
        assert_eq!(
            std::fs::read_to_string(root.path().join("millstone.yaml")).unwrap(),
            contents
        );
    }
}
