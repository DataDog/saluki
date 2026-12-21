//! Allocation test for the OTLP JSON decoding.
//!
//! This test checks that decoding a JSON request holds no more heap at its peak than decoding the same request from
//! protobuf. A decoder that buffers the variants of a `oneof` copies them again at each level of nesting, so its peak
//! grows with the depth of an `AnyValue` and not only with the size of the body. The bodies are 2 MiB, and not the
//! receiver's default limit of 20 MiB, to keep the test fast.
//!
//! The global allocator must track every allocation, so this is an integration test without the libtest harness. See
//! `lib/process-memory/tests/no_runtime_allocations.rs`. `libtest-mimic` handles the test runner arguments, so that
//! cargo-nextest can list and run the test.

use libtest_mimic::{Arguments, Failed, Trial};
use otlp_protos::opentelemetry::proto::collector::logs::v1::ExportLogsServiceRequest;
use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use prost::Message;
use serde::de::DeserializeOwned;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

/// The largest size of each body.
const BODY_SIZE: usize = 2 * 1024 * 1024;

/// The deepest nesting of `arrayValue` in a log body that `serde_json` allows with its recursion limit of 128.
const MAX_DEPTH: usize = 39;

fn main() {
    let mut args = Arguments::from_args();
    // With one thread, `libtest_mimic::run` runs the test on the main thread and starts no worker threads. Worker
    // threads allocate in the harness while dhat profiles.
    args.test_threads = Some(1);
    let trials = vec![Trial::test(
        "json_decode_peak_matches_protobuf",
        json_decode_peak_matches_protobuf,
    )];
    libtest_mimic::run(&args, trials).exit();
}

/// Returns `prefix`, then copies of `item` separated by commas up to `BODY_SIZE`, then `suffix`.
fn body(prefix: &str, item: &str, suffix: &str) -> Vec<u8> {
    let mut body = prefix.as_bytes().to_vec();
    body.extend_from_slice(item.as_bytes());
    while body.len() + item.len() + 1 + suffix.len() <= BODY_SIZE {
        body.push(b',');
        body.extend_from_slice(item.as_bytes());
    }
    body.extend_from_slice(suffix.as_bytes());
    body
}

/// Starts a profiler. A failed `dhat` assertion writes its profile, with the allocation stacks.
fn profiler() -> dhat::Profiler {
    dhat::Profiler::builder()
        .testing()
        .file_name(concat!("dhat-heap-", module_path!(), ".json"))
        .trim_backtraces(Some(usize::MAX))
        .build()
}

/// Checks that decoding `json` peaks at no more than 1.5 times the peak of decoding the same request from protobuf.
fn check_json_peak<T: DeserializeOwned + Default + Message>(name: &str, json: &[u8]) {
    let request: T = otlp_protos::serde::from_json_slice(json).expect("the body should decode");
    let protobuf = request.encode_to_vec();
    drop(request);

    let protobuf_peak = {
        let _profiler = profiler();
        drop(T::decode(protobuf.as_slice()));
        dhat::HeapStats::get().max_bytes
    };

    let _profiler = profiler();
    drop(otlp_protos::serde::from_json_slice::<T>(json));
    let json_peak = dhat::HeapStats::get().max_bytes;
    dhat::assert!(
        json_peak <= protobuf_peak + protobuf_peak / 2,
        "{name}: decoding {} bytes of JSON peaked at {json_peak} bytes, and protobuf at {protobuf_peak}",
        json.len()
    );
}

fn json_decode_peak_matches_protobuf() -> Result<(), Failed> {
    let open = r#"{"arrayValue":{"values":["#.repeat(MAX_DEPTH);
    let close = "]}}".repeat(MAX_DEPTH);
    let nested = body(
        &format!(r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{"body":{open}"#),
        r#"{"intValue":1}"#,
        &format!(r#"{close}}}]}}]}}]}}"#),
    );
    check_json_peak::<ExportLogsServiceRequest>("nested arrayValue", &nested);

    let gauge = body(
        r#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"name":"m","gauge":{"dataPoints":["#,
        r#"{"timeUnixNano":"1","asDouble":1.5}"#,
        "]}}]}]}]}",
    );
    check_json_peak::<ExportMetricsServiceRequest>("one large gauge", &gauge);
    Ok(())
}
