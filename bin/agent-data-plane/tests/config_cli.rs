//! Tests for the `config` subcommands of Agent Data Plane.

use std::{convert::Infallible, fs, path::Path, process::Output, time::Duration};

use datadog_agent_commons::ipc::tls::build_ipc_server_tls_config;
use http::Response;
use http_body_util::Full;
use hyper::body::Bytes;
use rcgen::{generate_simple_self_signed, CertifiedKey};
use saluki_api::{extract::Request, routing::Router};
use saluki_core::runtime::{
    state::{DataspaceUpdate, Identifier, IdentifierFilter},
    test_util::TestSupervisor,
};
use saluki_io::net::{server::http::HttpServer, BoundListenAddress, ListenAddress};
use tokio::{process::Command, time::timeout};
use tower::util::service_fn;

const PROCESS_TIMEOUT: Duration = Duration::from_secs(15);
const SERVER_TIMEOUT: Duration = Duration::from_secs(5);

/// Server identifier for the stand-in privileged API server.
///
/// `HttpServer` asserts its bound listen address under `http-server-<server ID>`, which is how this test finds out
/// which ephemeral port the server landed on.
const SERVER_ID: &str = "privileged-api";

/// Runs `agent-data-plane -c <config_path> <args>`, without the `DD_` variables of the test environment.
async fn run_cli(config_path: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-data-plane"));
    command.arg("-c").arg(config_path).args(args).kill_on_drop(true);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("DD_") {
            command.env_remove(name);
        }
    }
    timeout(PROCESS_TIMEOUT, command.output())
        .await
        .expect("agent-data-plane command should exit before timeout")
        .expect("agent-data-plane command should launch")
}

/// Runs `agent-data-plane <args>` against a stand-in privileged API server that answers every request with
/// `response_body`. Returns the output of the command, which must succeed, and the path of the request.
async fn run_request(args: &[&str], response_body: &'static str) -> (Output, String) {
    let (output, request_path) = run_request_with_any_status(args, response_body).await;
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (output, request_path)
}

/// Runs `agent-data-plane <args>` as [`run_request`] does, but returns the output whether the command succeeds or not.
async fn run_request_with_any_status(args: &[&str], response_body: &'static str) -> (Output, String) {
    let _ = saluki_tls::initialize_default_crypto_provider();
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(["localhost".to_owned()])
        .expect("self-signed localhost certificate should be generated");
    let temp_dir = tempfile::tempdir().expect("temporary test directory should be created");
    let cert_path = temp_dir.path().join("ipc-cert.pem");
    fs::write(&cert_path, format!("{}{}", cert.pem(), signing_key.serialize_pem()))
        .expect("certificate and private key should be written");

    let server_tls_config = build_ipc_server_tls_config(&cert_path)
        .await
        .expect("production IPC server TLS config should build");
    let (request_tx, mut request_rx) = tokio::sync::mpsc::channel(1);
    let service = service_fn(move |request: Request| {
        let request_tx = request_tx.clone();
        async move {
            request_tx
                .send(request.uri().path().to_string())
                .await
                .expect("test should receive the request path");
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(response_body.as_bytes()))))
        }
    });

    // Run the server under a supervisor of its own, since that is the only way it can run, and read the port it bound
    // to out of the dataspace it shares with the supervisor.
    let server = HttpServer::from_listen_address(ListenAddress::tcp_loopback(0))
        .with_routes(Router::new().fallback_service(service))
        .with_tls_config(server_tls_config)
        .with_server_id(SERVER_ID)
        .into_supervisor();
    let supervisor = TestSupervisor::start_with("config-cli-test", |supervisor| {
        supervisor.add_worker(server);
    })
    .await;
    let mut bound_addrs = supervisor
        .dataspace()
        .subscribe::<BoundListenAddress>(IdentifierFilter::exact(Identifier::from(format!(
            "http-server-{SERVER_ID}"
        ))));
    let listen_addr = match timeout(SERVER_TIMEOUT, bound_addrs.recv()).await {
        Ok(Some(DataspaceUpdate::Asserted(_, addr @ BoundListenAddress::Tcp(_)))) => addr,
        update => panic!("expected a bound TCP address for the privileged API server, got {update:?}"),
    };

    let config_path = temp_dir.path().join("datadog.yaml");
    let config = serde_json::json!({
        "disable_file_logging": true,
        "ipc_cert_file_path": cert_path,
        // A level below the minimum makes bootstrap log a warning, so a command that left console logs on would write
        // it to stdout.
        "metrics_level": "warn",
        "data_plane": { "secure_api_listen_address": listen_addr.to_string() },
    });
    fs::write(
        &config_path,
        serde_json::to_vec(&config).expect("test config should serialize"),
    )
    .expect("test config should be written");

    let output = run_cli(&config_path, args).await;
    let request_path = timeout(SERVER_TIMEOUT, request_rx.recv())
        .await
        .expect("request should arrive before timeout")
        .expect("server should report the request");

    timeout(SERVER_TIMEOUT, supervisor.shutdown())
        .await
        .expect("privileged API server should shut down before timeout")
        .expect("privileged API server should stop cleanly");

    (output, request_path)
}

#[tokio::test]
async fn source_json_config_emits_compact_scrubbed_stdout_over_production_mtls() {
    let (output, request_path) =
        run_request(&["config", "--json"], r#"{"view":"source","password":"source-secret"}"#).await;

    assert_eq!(request_path, "/config");
    assert_eq!(output.stdout, b"{\"password\":\"********\",\"view\":\"source\"}\n");
    assert!(output.stderr.is_empty(), "stderr was not empty");
}

#[tokio::test]
async fn runtime_json_config_selects_the_runtime_route_and_response() {
    let (output, request_path) = run_request(&["config", "--json", "--runtime"], r#"{"view":"runtime"}"#).await;

    assert_eq!(request_path, "/config/runtime");
    assert_eq!(output.stdout, b"{\"view\":\"runtime\"}\n");
}

#[tokio::test]
async fn workload_json_commands_emit_only_the_json_dump() {
    let tags = r#"[{"entity_id":"container_id://abc","tags":{"low_cardinality":["env:prod"],"orchestrator_cardinality":[],"high_cardinality":[]}}]"#;
    let external_data = r#"[{"pod_uid":"p","container_name":"c","container_id":"container_id://abc"}]"#;
    for (subcommand, dump, route) in [
        ("tags", tags, "/workload/remote_agent/tags/dump"),
        (
            "external-data",
            external_data,
            "/workload/remote_agent/external_data/dump",
        ),
    ] {
        let (output, request_path) = run_request(&["debug", "workload", subcommand, "--json"], dump).await;

        assert_eq!(request_path, route);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{}\n", dump),
            "{}",
            subcommand
        );
        assert!(output.stderr.is_empty(), "{}: stderr was not empty", subcommand);
    }
}

/// A supervision tree with only the root supervisor, as `/runtime/processes` answers it.
const SUPERVISION_TREE: &str = r#"{"captured_at":1700000000000,"resource_tracking_enabled":false,"totals":{"supervisors":1,"workers":0,"running":0,"exited":0,"registered":1,"restarts":0,"live_bytes":0,"cpu_time_nanos":0,"max_depth":1},"root":{"name":"adp-root","kind":"supervisor","process_name":null,"process_id":null,"state":"registered","restart":"permanent","significant":false,"created_at":1700000000000,"started_at":null,"uptime_ms":null,"restart_count":0,"exited_at":null,"resource_group":null,"children":[]}}"#;

#[tokio::test]
async fn show_processes_structured_output_holds_only_the_output() {
    let (output, request_path) = run_request(&["debug", "runtime", "show-processes", "--json"], SUPERVISION_TREE).await;
    assert_eq!(request_path, "/runtime/processes");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{}\n", SUPERVISION_TREE)
    );
    assert!(output.stderr.is_empty(), "stderr was not empty");

    let (output, _) = run_request(
        &["debug", "runtime", "show-processes", "--format", "dot"],
        SUPERVISION_TREE,
    )
    .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("digraph supervision_tree {"), "{}", stdout);
    assert!(output.stderr.is_empty(), "stderr was not empty");
}

#[tokio::test]
async fn a_json_command_reports_a_failed_request_on_stderr() {
    let (output, _) = run_request_with_any_status(&["debug", "workload", "tags", "--json"], "not json").await;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(1), "{}", stderr);
    assert!(output.stdout.is_empty(), "stdout was not empty");
    assert!(stderr.contains("Failed to dump workload tags"), "{}", stderr);
}

#[tokio::test]
async fn json_commands_report_a_failed_api_client_on_stderr() {
    let temp_dir = tempfile::tempdir().expect("temporary test directory should be created");
    // The client waits for a missing certificate to appear, but fails at once on one that does not parse.
    let cert_path = temp_dir.path().join("ipc-cert.pem");
    fs::write(&cert_path, "not a certificate").expect("invalid certificate should be written");
    let config_path = temp_dir.path().join("datadog.yaml");
    let config = serde_json::json!({
        "disable_file_logging": true,
        "ipc_cert_file_path": cert_path,
        "data_plane": { "secure_api_listen_address": "tcp://127.0.0.1:1" },
    });
    fs::write(
        &config_path,
        serde_json::to_vec(&config).expect("test config should serialize"),
    )
    .expect("test config should be written");

    for args in [
        &["config", "--json"][..],
        &["debug", "workload", "tags", "--json"],
        &["debug", "workload", "external-data", "--json"],
        &["debug", "runtime", "show-processes", "--json"],
    ] {
        let output = run_cli(&config_path, args).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{:?}: {}", args, stderr);
        assert!(output.stdout.is_empty(), "{:?}: stdout was not empty", args);
        assert!(
            stderr.contains("Failed to create data plane API client"),
            "{:?}: {}",
            args,
            stderr
        );
    }
}
