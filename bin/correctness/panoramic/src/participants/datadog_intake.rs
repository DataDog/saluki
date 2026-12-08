//! `datadog-intake`: the mock Datadog intake, which records what the Agent and ADP send it.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::time::Instant;

use super::tools;
use crate::core::handle::{Handle, HandleError};
use crate::core::participant::{Enclosure, Os, ParticipantType, SpecContext};
use crate::core::spec::{Address, EndpointSpec, Evidence, ParticipantSpec, Protocol, DEFAULT_PROCESS};
use crate::core::step::{Operation, Uses};
use crate::core::template::Template;

/// The intake's executable, in the tools image or built for the host.
const BINARY: &str = "datadog-intake";

/// The address the listeners bind. A host process runs on the runner's own network, so it binds loopback, which is all
/// ADP and the harness use. A container binds every interface of its case network.
fn bind_host(enclosure: Enclosure) -> &'static str {
    match enclosure {
        Enclosure::HostProcessGroup => "127.0.0.1",
        _ => "0.0.0.0",
    }
}

/// How much of an error answer's body a failed dump quotes, so a large error page does not flood the case record.
const MAX_ERROR_BODY_BYTES: usize = 512;

/// The intake's line once its HTTP listener is bound. Only the process the case started writes it to that process's
/// output, so a host process that waits for it knows it owns the port.
const HTTP_STARTED: &str = "datadog-intake started: listening on";

/// The intake's line once its socket for forwarded DogStatsD packets is bound.
const FORWARD_CAPTURE_STARTED: &str = "DogStatsD forwarding capture started: listening on";

/// The intake's line once its gRPC listener is bound. Only the process the case started writes it to that process's
/// output, so a host process that waits for it knows it owns the port.
const GRPC_STARTED: &str = "datadog-intake gRPC started: listening on";

/// The port of the gRPC listener, when the case turns it on.
const GRPC_PORT: u16 = 2050;

/// The parameters of the intake.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct With {
    /// Whether the intake also accepts gRPC calls, on its `grpc` endpoint. It does not by default, and then it has no
    /// such endpoint, so the cases that never ask for it plan as they always did.
    #[serde(default)]
    grpc: bool,
}

pub(crate) struct DatadogIntake;

impl ParticipantType for DatadogIntake {
    fn name(&self) -> &'static str {
        "datadog-intake"
    }

    fn supports(&self) -> &'static [(Os, Enclosure)] {
        &[
            (Os::Linux, Enclosure::LinuxContainer),
            (Os::Linux, Enclosure::KubernetesPod),
            (Os::Macos, Enclosure::HostProcessGroup),
            (Os::Windows, Enclosure::WindowsContainer),
        ]
    }

    fn spec(&self, cx: &SpecContext<'_>) -> Result<ParticipantSpec, String> {
        let With { grpc } = cx.with()?;
        let endpoint = |protocol, port| EndpointSpec {
            protocol,
            address: Address::Port(port),
            tls: false,
        };
        let host = bind_host(cx.realization.enclosure);
        // A host process listens at a fixed port on the runner, which another process could hold. Only the process the
        // case started writes the line that says its listener is bound, so waiting for it shows that this intake owns
        // the port. A container has its own network, so the intake's own answer is enough.
        let api_ready = match cx.realization.enclosure {
            Enclosure::HostProcessGroup => Evidence::Output {
                pattern: Template::parse(HTTP_STARTED)?,
                process: DEFAULT_PROCESS.to_string(),
            },
            _ => Evidence::Http {
                path: "/ready".to_string(),
            },
        };
        let mut env = BTreeMap::from([
            (
                "INTAKE_HTTP_LISTEN_ADDR".to_string(),
                Template::parse(format!("{}:{{{{ self.endpoints.api.port }}}}", host))?,
            ),
            (
                "INTAKE_DOGSTATSD_LISTEN_ADDR".to_string(),
                Template::parse(format!("{}:{{{{ self.endpoints.dogstatsd_forward.port }}}}", host))?,
            ),
        ]);
        let mut endpoints = BTreeMap::from([
            ("api".to_string(), endpoint(Protocol::Http, 2049)),
            ("dogstatsd_forward".to_string(), endpoint(Protocol::Udp, 9125)),
        ]);
        let mut ready = BTreeMap::from([
            ("api".to_string(), api_ready),
            (
                "dogstatsd_forward".to_string(),
                Evidence::Output {
                    pattern: Template::parse(FORWARD_CAPTURE_STARTED)?,
                    process: DEFAULT_PROCESS.to_string(),
                },
            ),
        ]);
        if grpc {
            // The listener is a gRPC server, so a request to it by HTTP is not an answer. The intake's own line says
            // it is bound, and a container, which has its own network, needs only to accept a connection.
            let grpc_ready = match cx.realization.enclosure {
                Enclosure::HostProcessGroup => Evidence::Output {
                    pattern: Template::parse(GRPC_STARTED)?,
                    process: DEFAULT_PROCESS.to_string(),
                },
                _ => Evidence::Accepts,
            };
            env.insert(
                "INTAKE_GRPC_LISTEN_ADDR".to_string(),
                Template::parse(format!("{}:{{{{ self.endpoints.grpc.port }}}}", host))?,
            );
            endpoints.insert("grpc".to_string(), endpoint(Protocol::Grpc, GRPC_PORT));
            ready.insert("grpc".to_string(), grpc_ready);
        }
        Ok(ParticipantSpec {
            env,
            endpoints,
            ready,
            operations: &[&Dump],
            ..tools::launch(cx, BINARY, &[])?
        })
    }
}

/// The intake's own dump endpoint for each key of `dump`'s answer, named as `CollectedData` names its fields.
const DUMP_PATHS: [(&str, &str); 7] = [
    ("events", "/events/dump"),
    ("log_requests", "/logs/dump"),
    ("metrics", "/metrics/dump"),
    ("service_checks", "/service_checks/dump"),
    ("spans", "/traces/dump_spans"),
    ("trace_stats", "/traces/dump_stats"),
    ("dogstatsd_forwarded_packets", "/dogstatsd-forwarding/dump"),
];

/// `dump`: what the intake holds, as an object with a key per [`DUMP_PATHS`] row, each as the intake's own dump
/// endpoint answers it. Its argument is the list of keys to answer, and without one it answers them all.
#[derive(Debug)]
struct Dump;

#[async_trait]
impl Operation for Dump {
    fn name(&self) -> &'static str {
        "dump"
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Request("api")]
    }

    async fn run(&self, on: &Handle<'_>, args: Value, limit: Duration) -> Result<Value, HandleError> {
        let keys: Option<Vec<String>> = serde_json::from_value(args.clone())
            .map_err(|_| HandleError::Harness(format!("dump takes a list of keys, not {}", args)))?;
        if let Some(unknown) = keys
            .iter()
            .flatten()
            .find(|key| !DUMP_PATHS.iter().any(|(known, _)| known == key))
        {
            return Err(HandleError::Harness(format!("dump has no key '{}'", unknown)));
        }
        let asked = |key: &str| keys.as_ref().is_none_or(|keys| keys.iter().any(|asked| asked == key));
        let deadline = Instant::now() + limit;
        let mut dump = Map::new();
        for (key, path) in DUMP_PATHS.into_iter().filter(|(key, _)| asked(key)) {
            let limit = deadline.saturating_duration_since(Instant::now());
            let response = on.http_get("api", path, false, true, limit).await?;
            if response.status != 200 {
                let body = String::from_utf8_lossy(&response.body);
                let shown = &body[..body.floor_char_boundary(MAX_ERROR_BODY_BYTES)];
                let cut = if shown.len() < body.len() { " (truncated)" } else { "" };
                return Err(HandleError::Software(format!(
                    "the intake answered {} with status {}: {}{}",
                    path, response.status, shown, cut
                )));
            }
            let value: Value = serde_json::from_slice(&response.body)
                .map_err(|e| HandleError::Software(format!("the intake's answer to {} is not JSON: {}", path, e)))?;
            dump.insert(key.to_string(), value);
        }
        Ok(Value::Object(dump))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::core::case::CASE_FILE;
    use crate::core::plan::PlannedParticipant;

    /// Plans for Linux a case of one `datadog-intake` participant with `extra` as more of its fields, and calls
    /// `check` with the plan of the participant. The case fails to plan with the errors that `check` is given instead
    /// when `extra` is wrong.
    fn plan_intake(extra: &str) -> Result<BTreeMap<Os, PlannedParticipant>, Vec<String>> {
        let config = format!(
            "timeout: 1m\nsubject_os: [linux]\nparticipants:\n  intake:\n    type: datadog-intake\n    subject: true\n{}\
             procedure: []\n",
            extra
        );
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(CASE_FILE), config).unwrap();
        crate::load_and_plan(&dir, &BTreeMap::new())
            .map(|plans| {
                plans
                    .into_iter()
                    .map(|(os, mut plan)| (os, plan.participants.remove("intake").unwrap()))
                    .collect()
            })
            .map_err(|errors| errors.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn the_intake_has_no_grpc_listener_unless_the_case_asks() {
        let plans = plan_intake("").unwrap();
        let intake = &plans[&Os::Linux];

        assert_eq!(
            intake.endpoints.keys().collect::<Vec<_>>(),
            ["api", "dogstatsd_forward"]
        );
        assert!(!intake.env.contains_key("INTAKE_GRPC_LISTEN_ADDR"));

        // Asking for it to be off is the same as not asking.
        let plans = plan_intake("    with: {grpc: false}\n").unwrap();
        assert!(!plans[&Os::Linux].endpoints.contains_key("grpc"));
    }

    #[test]
    fn the_intake_listens_for_grpc_when_the_case_asks() {
        let plans = plan_intake("    with: {grpc: true}\n").unwrap();
        let intake = &plans[&Os::Linux];

        let grpc = &intake.endpoints["grpc"];
        assert!(matches!(grpc.protocol, Protocol::Grpc));
        assert!(matches!(grpc.evidence, Evidence::Accepts));
        // The listener binds the endpoint's own port, which the harness owns.
        assert!(intake.env.contains_key("INTAKE_GRPC_LISTEN_ADDR"));
        // The other endpoints are as they were.
        assert!(intake.endpoints.contains_key("api"));
        assert!(intake.endpoints.contains_key("dogstatsd_forward"));
    }

    #[test]
    fn the_intake_still_rejects_a_parameter_it_does_not_know() {
        let errors = plan_intake("    with: {tls: true}\n").unwrap_err();

        assert!(errors.iter().any(|error| error.contains("tls")), "{:?}", errors);
    }
}
