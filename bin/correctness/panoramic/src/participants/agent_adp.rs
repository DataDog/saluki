//! `agent-adp`: the Datadog Agent and ADP in one participant, in one of three shapes. In a Linux container or pod they
//! run as the Agent image runs them under s6. On macOS they are two host programs. In a Windows container an
//! entrypoint of the harness's starts them, in [`windows`].
//!
//! Its default environment, the rules that withdraw it, and the host view are the Agent's, in [`super::datadog_agent`],
//! with the entries that only ADP reads.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use self::dogstatsd::{Capture, Replay, Stats};
use super::datadog_agent::{
    self, ListenAt, Listener, With, ADP_SOCKETS_FILE, DATADOG_YAML, DATADOG_YAML_HOST_PATH, DATADOG_YAML_PATH,
    DOGSTATSD_FORWARD, EVERY_OS, IMAGE, INTAKE, NOT_WINDOWS, SHARED_ENV_INTAKE,
};
use super::datadog_agent::{program_command, AGENT_COMMAND};
use super::workload::{AdpWorkloadExternalData, AdpWorkloadTags};
use crate::core::handle::{Handle, HandleError};
use crate::core::participant::{Enclosure, Os, ParticipantType, SpecContext};
use crate::core::spec::{
    CollectFile, CommandSpec, Evidence, FileSource, FileSpec, Keep, ParticipantSpec, Program, Protocol, Wiring,
};
use crate::core::step::{Operation, Uses};
use crate::core::template::Template;

mod dogstatsd;
mod own_ip;
mod windows;

const LISTENERS: &[Listener] = &[
    Listener {
        name: "dogstatsd_udp",
        protocol: Protocol::Udp,
        address: ListenAt::Port(18125),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "apm_tcp",
        protocol: Protocol::Http,
        address: ListenAt::Port(48126),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "api",
        protocol: Protocol::Http,
        address: ListenAt::Port(15100),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "agent_otlp_grpc",
        protocol: Protocol::Grpc,
        address: ListenAt::Port(datadog_agent::AGENT_OTLP_GRPC_PORT),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "agent_otlp_http",
        protocol: Protocol::Http,
        address: ListenAt::Port(datadog_agent::AGENT_OTLP_HTTP_PORT),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "otlp_grpc",
        protocol: Protocol::Grpc,
        address: ListenAt::Port(16317),
        on: EVERY_OS,
        opt_in: Some((
            "DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_GRPC_ENDPOINT",
            "0.0.0.0:{{ self.endpoints.otlp_grpc.port }}",
        )),
    },
    Listener {
        name: "otlp_http",
        protocol: Protocol::Http,
        address: ListenAt::Port(16318),
        on: EVERY_OS,
        opt_in: Some((
            "DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT",
            "0.0.0.0:{{ self.endpoints.otlp_http.port }}",
        )),
    },
    Listener {
        name: "dogstatsd_tcp",
        protocol: Protocol::Tcp,
        address: ListenAt::Port(9126),
        on: EVERY_OS,
        opt_in: Some(("DD_DOGSTATSD_TCP_PORT", "{{ self.endpoints.dogstatsd_tcp.port }}")),
    },
    Listener {
        name: "dogstatsd_uds",
        protocol: Protocol::UnixDatagram,
        address: ListenAt::Socket("{{ self.dir }}/dogstatsd_uds.sock"),
        on: NOT_WINDOWS,
        opt_in: Some(("DD_DOGSTATSD_SOCKET", "{{ self.endpoints.dogstatsd_uds.path }}")),
    },
    Listener {
        name: "dogstatsd_uds_stream",
        protocol: Protocol::UnixStream,
        address: ListenAt::Socket("{{ self.dir }}/dogstatsd_uds_stream.sock"),
        on: NOT_WINDOWS,
        opt_in: Some((
            "DD_DOGSTATSD_STREAM_SOCKET",
            "{{ self.endpoints.dogstatsd_uds_stream.path }}",
        )),
    },
    Listener {
        name: "apm_uds",
        protocol: Protocol::UnixStream,
        address: ListenAt::Socket("{{ self.dir }}/apm_uds.sock"),
        on: &[Os::Linux],
        opt_in: Some(("DD_APM_RECEIVER_SOCKET", "{{ self.endpoints.apm_uds.path }}")),
    },
    Listener {
        name: "dogstatsd_pipe",
        protocol: Protocol::NamedPipe,
        address: ListenAt::Pipe("panoramic-dogstatsd"),
        on: &[Os::Windows],
        opt_in: Some(("DD_DOGSTATSD_PIPE_NAME", "{{ self.endpoints.dogstatsd_pipe.name }}")),
    },
];

/// ADP's line once its DogStatsD UDP listener is bound, whatever interface it binds.
const DOGSTATSD_UDP_STARTED: &str = r#":{{ self.endpoints.dogstatsd_udp.port }}" | DogStatsD listener started."#;

/// The command line of ADP, the same in a container and in a pod.
const ADP_COMMAND: &str = "/opt/datadog-agent/embedded/bin/agent-data-plane";

/// ADP as `make build-adp-host` builds it. A run replaces it with `--set`.
const ADP_PROGRAM: &str = "target/release/agent-data-plane";

/// The Agent as `make provision-macos-test-env` installs it. A run replaces it with `--set`.
const AGENT_PROGRAM: &str = "/tmp/saluki-dda/datadog-agent/bin/agent/agent";

/// ADP's loader needs a `datadog.yaml` to exist. A case configures ADP through `env`, so it is empty.
const EMPTY_DATADOG_YAML: FileSource = FileSource::Bytes {
    label: "empty datadog.yaml",
    bytes: b"",
};

/// What every realization of `agent-adp` offers.
const OPERATIONS: [&dyn Operation; 7] = [
    &ConfigDump,
    &ConfigSet,
    &Capture,
    &Replay,
    &Stats,
    &AdpWorkloadTags,
    &AdpWorkloadExternalData,
];

/// The most of a command's output an error quotes: the last bytes of its standard output and error.
const MAX_QUOTED_OUTPUT_BYTES: usize = 1024;

pub(crate) struct AgentAdp;

impl ParticipantType for AgentAdp {
    fn name(&self) -> &'static str {
        "agent-adp"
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
        match cx.realization.enclosure {
            Enclosure::HostProcessGroup => return host_processes(cx),
            Enclosure::WindowsContainer => return windows::spec(cx),
            Enclosure::LinuxContainer | Enclosure::KubernetesPod => {}
        }
        let log_dir = cx
            .realization
            .enclosure
            .facts()
            .log_dir(cx.name)
            .ok_or_else(|| format!("{} has no log directory for {}", cx.realization.enclosure, cx.name))?;
        let processes = vec![
            datadog_agent::supervised_process("adp", "data-plane", "adp.log")?,
            datadog_agent::supervised_process("agent", "agent", "agent.log")?,
        ];
        let ready = Evidence::Output {
            pattern: Template::parse(DOGSTATSD_UDP_STARTED)?,
            process: "adp".to_string(),
        };
        let mut spec = ParticipantSpec {
            image: Some(IMAGE.to_string()),
            // No command: the image's own entrypoint starts s6, which `start_s6` selects.
            files: datadog_agent::s6_overlay(&["data-plane", "agent"]),
            collect: Some(vec![CollectFile {
                path: format!("{log_dir}/{ADP_SOCKETS_FILE}"),
                name: ADP_SOCKETS_FILE.to_string(),
                keep: Keep::OnFailure,
            }]),
            ready: BTreeMap::from([("dogstatsd_udp".to_string(), ready)]),
            processes: Some(processes),
            aliases: BTreeMap::from([(DATADOG_YAML, DATADOG_YAML_PATH)]),
            consumes: BTreeMap::from([("intake", INTAKE), ("dogstatsd_forward", DOGSTATSD_FORWARD)]),
            commands: BTreeMap::from([
                ("adp".to_string(), program_command(ADP_COMMAND)?),
                ("agent".to_string(), program_command(AGENT_COMMAND)?),
            ]),
            operations: &OPERATIONS,
            ..ParticipantSpec::default()
        };
        let with: With = cx.with()?;
        spec.files.extend(own_ip::files(cx, with.own_ip.as_ref())?);
        if !with.trace_agent {
            spec.files.insert(TRACE_SERVICE_DOWN.to_string(), trace_service_down());
        }
        add_endpoints(cx, &mut spec)?;
        datadog_agent::set_defaults(cx, true, &mut spec)?;
        datadog_agent::start_s6(&mut spec)?;
        let enabled = |key| cx.case.env.get(key).is_some_and(|value| value.text() == "true");
        if enabled("DD_DATA_PLANE_ENABLED") && enabled("DD_DATA_PLANE_OTLP_ENABLED") {
            // With ADP's OTLP on, the Agent moves its OTLP listeners or starts none.
            for endpoint in ["agent_otlp_grpc", "agent_otlp_http"] {
                let wiring = Wiring {
                    withdrawn: None,
                    write: "DD_DATA_PLANE_OTLP_ENABLED: \"false\"".to_string(),
                    overridden: Some(
                        "With DD_DATA_PLANE_OTLP_ENABLED set, the Agent moves its OTLP listeners off these ports or \
                         starts none, so no other participant reaches them."
                            .to_string(),
                    ),
                };
                spec.wiring.insert(endpoint.to_string(), wiring);
            }
        }
        Ok(spec)
    }
}

/// The marker that keeps s6 from starting the image's trace service. The service pre-binds the APM port when APM is
/// enabled.
const TRACE_SERVICE_DOWN: &str = "/etc/services.d/trace/down";

fn trace_service_down() -> FileSpec {
    FileSpec {
        source: FileSource::Bytes {
            label: "s6 trace down",
            bytes: b"",
        },
        mode: None,
        supervises: false,
    }
}

/// Adds the endpoints the realization's OS has. A case that gives the HTTP receiver a certificate makes it serve TLS.
fn add_endpoints(cx: &SpecContext<'_>, spec: &mut ParticipantSpec) -> Result<(), String> {
    datadog_agent::add_endpoints(cx, LISTENERS, spec)?;
    let certificate = datadog_agent::case_sets(
        cx,
        "DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_TLS_CERT_FILE",
        "otlp_config.receiver.protocols.http.tls.cert_file",
    )?;
    if let Some(endpoint) = spec.endpoints.get_mut("otlp_http").filter(|_| certificate) {
        endpoint.tls = true;
    }
    Ok(())
}

/// The spec on macOS: the Agent, then ADP, as two programs in the participant's directory. ADP does not wait for the
/// Agent's IPC credentials.
fn host_processes(cx: &SpecContext<'_>) -> Result<ParticipantSpec, String> {
    let with: With = cx.with()?;
    if with.host_view {
        return Err(
            "with.host_view mounts host paths into a container, and host processes already see the host".to_string(),
        );
    }
    if with.own_ip.is_some() {
        return Err("with.own_ip is built for containers".to_string());
    }
    reject_adp_keys(cx, "On macOS")?;
    let own_dir = Template::parse("{{ self.dir }}")?;
    let mut agent_env = BTreeMap::from([("DD_RUN_PATH".to_string(), own_dir.clone())]);
    // The Agent's darwin guard ignores `data_plane.enabled`, so only the force flag hands over to ADP.
    if cx
        .case
        .env
        .get("DD_DATA_PLANE_ENABLED")
        .is_some_and(|value| value.text() == "true")
    {
        agent_env.insert("DD_DATA_PLANE_FORCE_ENABLE".to_string(), Template::parse("true")?);
    }
    let programs = vec![
        Program {
            name: "agent".to_string(),
            path: AGENT_PROGRAM.to_string(),
            args: vec![Template::parse("run")?, Template::parse("-c")?, own_dir],
            env: agent_env,
        },
        Program {
            name: "adp".to_string(),
            path: ADP_PROGRAM.to_string(),
            args: vec![
                Template::parse("-c")?,
                Template::parse("{{ self.dir }}/datadog.yaml")?,
                Template::parse("run")?,
            ],
            env: BTreeMap::new(),
        },
    ];
    let ready = Evidence::Output {
        pattern: Template::parse(DOGSTATSD_UDP_STARTED)?,
        process: "adp".to_string(),
    };
    let mut spec = ParticipantSpec {
        programs: Some(programs),
        // The Agent streams its own token path to ADP, so both must name the one the harness owns. Otherwise ADP follows
        // the platform default, whose certificate is not the one this Agent serves.
        env: BTreeMap::from([(
            "DD_AUTH_TOKEN_FILE_PATH".to_string(),
            Template::parse("{{ self.dir }}/auth_token")?,
        )]),
        files: BTreeMap::from([(
            DATADOG_YAML_HOST_PATH.to_string(),
            FileSpec {
                source: EMPTY_DATADOG_YAML,
                mode: None,
                supervises: false,
            },
        )]),
        aliases: BTreeMap::from([(DATADOG_YAML, DATADOG_YAML_HOST_PATH)]),
        ready: BTreeMap::from([("dogstatsd_udp".to_string(), ready)]),
        consumes: BTreeMap::from([("intake", SHARED_ENV_INTAKE)]),
        commands: BTreeMap::from([
            (
                "adp".to_string(),
                CommandSpec {
                    program: Some("adp".to_string()),
                    argv: vec![Template::parse("-c")?, Template::parse("{{ self.dir }}/datadog.yaml")?],
                    env: BTreeMap::new(),
                },
            ),
            (
                "agent".to_string(),
                CommandSpec {
                    program: Some("agent".to_string()),
                    argv: vec![Template::parse("-c")?, Template::parse("{{ self.dir }}")?],
                    env: BTreeMap::new(),
                },
            ),
        ]),
        operations: &OPERATIONS,
        ..ParticipantSpec::default()
    };
    add_endpoints(cx, &mut spec)?;
    datadog_agent::set_defaults(cx, true, &mut spec)?;
    Ok(spec)
}

/// Rejects each `ADP_DD_` key the case's `env` sets, where `place` ("On macOS") has no image that gives the key to ADP
/// alone.
fn reject_adp_keys(cx: &SpecContext<'_>, place: &str) -> Result<(), String> {
    match cx.case.env.keys().find(|key| key.starts_with("ADP_DD_")) {
        Some(key) => Err(format!(
            "{key} is set. {place} ADP and the Agent read the same environment: write the DD_ form instead"
        )),
        None => Ok(()),
    }
}

/// Which of ADP's two configuration views `config_dump` answers with.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum View {
    /// The configuration as ADP read it from its sources.
    Source,
    /// The configuration ADP runs with, after Remote Configuration changed it.
    Runtime,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigDumpArgs {
    view: View,
}

/// `config_dump`: ADP's configuration, as JSON, from its `config --json` command. Its argument is `{view: source |
/// runtime}`.
#[derive(Debug)]
struct ConfigDump;

#[async_trait]
impl Operation for ConfigDump {
    fn name(&self) -> &'static str {
        "config_dump"
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("adp")]
    }

    async fn run(&self, on: &Handle<'_>, args: Value, limit: Duration) -> Result<Value, HandleError> {
        let ConfigDumpArgs { view } = serde_json::from_value(args)
            .map_err(|e| HandleError::Harness(format!("config_dump takes {{view: source | runtime}}: {}", e)))?;
        let mut argv = vec!["config".to_string(), "--json".to_string()];
        if matches!(view, View::Runtime) {
            argv.push("--runtime".to_string());
        }
        let exited = on.command("adp", &argv, &BTreeMap::new(), limit).await?;
        // The configuration holds the API key, so no message here quotes the command's output.
        if exited.code != 0 {
            return Err(HandleError::Software(format!(
                "agent-data-plane config exited with code {}",
                exited.code
            )));
        }
        serde_json::from_slice(&exited.stdout)
            .map_err(|e| HandleError::Software(format!("the output of agent-data-plane config is not JSON: {}", e)))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigSetArgs {
    key: String,
    value: String,
}

/// `config_set`: sets a key of the Agent's runtime configuration with `agent config set`, which calls the endpoint that
/// changes it. Its argument is `{key, value}`, and it answers `{}`.
#[derive(Debug)]
struct ConfigSet;

#[async_trait]
impl Operation for ConfigSet {
    fn name(&self) -> &'static str {
        "config_set"
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("agent")]
    }

    async fn run(&self, on: &Handle<'_>, args: Value, limit: Duration) -> Result<Value, HandleError> {
        let ConfigSetArgs { key, value } = serde_json::from_value(args)
            .map_err(|e| HandleError::Harness(format!("config_set takes {{key, value}}, both strings: {}", e)))?;
        let argv = ["config".to_string(), "set".to_string(), key, value];
        let exited = on.command("agent", &argv, &BTreeMap::new(), limit).await?;
        if exited.code != 0 {
            // The Agent's answer names the setting, and holds no secret the case did not write.
            let output = [exited.stdout, exited.stderr].concat();
            let tail = &output[output.len().saturating_sub(MAX_QUOTED_OUTPUT_BYTES)..];
            return Err(HandleError::Software(format!(
                "agent config set exited with code {}: {}",
                exited.code,
                String::from_utf8_lossy(tail).trim()
            )));
        }
        Ok(json!({}))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::core::{case::CASE_FILE, wiring::PlannedAddress};

    #[test]
    fn otlp_adp_api_and_dogstatsd_udp_ports_avoid_the_linux_ephemeral_range() {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join(CASE_FILE),
            r#"
timeout: 1m
subject_os: [linux]
participants:
  adp: {type: agent-adp, subject: true}
  agent: {type: agent}
procedure: []
"#,
        )
        .unwrap();
        let plans = crate::load_and_plan(&dir, &BTreeMap::new()).unwrap();
        let adp = &plans[&Os::Linux].participants["adp"];
        let agent = &plans[&Os::Linux].participants["agent"];
        for name in [
            "dogstatsd_udp",
            "api",
            "agent_otlp_grpc",
            "agent_otlp_http",
            "otlp_grpc",
            "otlp_http",
        ] {
            let address = &adp.endpoints[name].address;
            assert!(
                matches!(address, PlannedAddress::Port(port) if (1024..32768).contains(port)),
                "{name}"
            );
        }
        for name in ["agent_otlp_grpc", "agent_otlp_http"] {
            let (PlannedAddress::Port(adp_port), PlannedAddress::Port(agent_port)) =
                (&adp.endpoints[name].address, &agent.endpoints[name].address)
            else {
                panic!("both fixtures should define a port for {name}");
            };
            assert_eq!(adp_port, agent_port, "{name}");
        }
        let secure_api = adp.env["DD_DATA_PLANE_SECURE_API_LISTEN_ADDRESS"].text();
        let port: u16 = secure_api.strip_prefix("tcp://0.0.0.0:").unwrap().parse().unwrap();
        assert!((1024..32768).contains(&port), "secure API port {port}");
    }

    /// Plans a case of one participant of `participant_type` with `extra` as more of its fields, and returns the
    /// destinations of the files it places on each OS in `subject_os`.
    fn files_by_os(
        subject_os: &str, participant_type: &str, extra: &str,
    ) -> Result<BTreeMap<Os, Vec<String>>, Vec<String>> {
        let config = format!(
            "timeout: 1m\nsubject_os: {subject_os}\nparticipants:\n  adp:\n    type: {participant_type}\n    \
             subject: true\n{extra}procedure: []\n"
        );
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(CASE_FILE), config).unwrap();
        let plans = crate::load_and_plan(&dir, &BTreeMap::new())
            .map_err(|errors| errors.iter().map(ToString::to_string).collect::<Vec<_>>())?;
        Ok(plans
            .into_iter()
            .map(|(os, plan)| {
                let files = plan.participants["adp"].files.iter().map(|f| f.destination.clone());
                (os, files.collect())
            })
            .collect())
    }

    /// Plans a case of one `agent-adp` participant with `extra` as more of its fields, and returns the value of
    /// `ENTRYPOINT` it sets on each OS in `subject_os`.
    fn entrypoint_by_os(subject_os: &str, extra: &str) -> BTreeMap<Os, Option<String>> {
        let config = format!(
            "timeout: 1m\nsubject_os: {subject_os}\nparticipants:\n  adp:\n    type: agent-adp\n    subject: true\n\
             {extra}procedure: []\n"
        );
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(CASE_FILE), config).unwrap();
        let plans = crate::load_and_plan(&dir, &BTreeMap::new()).unwrap_or_else(|errors| {
            panic!(
                "the case should plan: {:?}",
                errors.iter().map(ToString::to_string).collect::<Vec<_>>()
            )
        });
        plans
            .into_iter()
            .map(|(os, plan)| {
                let entrypoint = plan.participants["adp"].env.get("ENTRYPOINT").map(ToString::to_string);
                (os, entrypoint)
            })
            .collect()
    }

    #[test]
    fn only_a_linux_agent_adp_starts_s6() {
        for enclosure in [Enclosure::LinuxContainer, Enclosure::KubernetesPod] {
            let extra = format!("    realization: {{enclosure: {enclosure}}}\n");
            let entrypoint = &entrypoint_by_os("[linux]", &extra)[&Os::Linux];
            assert_eq!(entrypoint.as_deref(), Some("s6-all-in-one"), "{enclosure}");
        }
        for (os, entrypoint) in entrypoint_by_os("[linux, macos, windows]", "") {
            let expected = (os == Os::Linux).then_some("s6-all-in-one");
            assert_eq!(entrypoint.as_deref(), expected, "{os:?}");
        }
    }

    #[test]
    fn the_trace_service_stays_up_unless_the_case_takes_it_down() {
        let cases = [
            ("default", "", false),
            ("trace_agent true", "    with: {trace_agent: true}\n", false),
            ("trace_agent false", "    with: {trace_agent: false}\n", true),
        ];
        for (name, extra, down) in cases {
            let files = &files_by_os("[linux]", "agent-adp", extra).unwrap()[&Os::Linux];
            let trace_files: Vec<_> = files
                .iter()
                .filter(|f| f.starts_with("/etc/services.d/trace/"))
                .collect();
            let expected: &[&str] = if down { &[TRACE_SERVICE_DOWN] } else { &[] };
            assert_eq!(trace_files, expected, "{name}");
        }
    }

    #[test]
    fn trace_agent_false_changes_only_the_linux_plan_of_a_mixed_os_case() {
        let files = files_by_os(
            "[linux, macos, windows]",
            "agent-adp",
            "    with: {trace_agent: false}\n",
        )
        .unwrap();
        for (os, placed) in files {
            assert_eq!(
                placed.iter().any(|f| f == TRACE_SERVICE_DOWN),
                os == Os::Linux,
                "{os:?}"
            );
        }
    }

    #[test]
    fn the_baseline_agent_rejects_trace_agent_false() {
        let errors = files_by_os("[linux]", "agent", "    with: {trace_agent: false}\n").unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("with.trace_agent is agent-adp's")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_linux_agent_adp_collects_its_socket_record_on_failure() {
        for enclosure in [Enclosure::LinuxContainer, Enclosure::KubernetesPod] {
            let config = format!(
                r#"
timeout: 1m
subject_os: [linux]
participants:
  dut:
    type: agent-adp
    subject: true
    realization: {{enclosure: {enclosure}}}
    env: {{DD_API_KEY: "test-key"}}
procedure: []
"#
            );
            let suite = tempfile::tempdir().unwrap();
            let dir = suite.path().join("case");
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(CASE_FILE), config).unwrap();
            let plans = crate::load_and_plan(&dir, &BTreeMap::new()).unwrap_or_else(|errors| {
                panic!(
                    "the case should plan on {enclosure}: {:?}",
                    errors.iter().map(ToString::to_string).collect::<Vec<_>>()
                )
            });
            let [record] = plans[&Os::Linux].participants["dut"].collect.as_slice() else {
                panic!("dut should collect exactly one file on {enclosure}");
            };
            assert_eq!(record.path, "/airlock/dut/log/adp-sockets.txt");
            assert_eq!(record.name, "adp-sockets.txt");
            assert!(matches!(record.keep, Keep::OnFailure));
        }
    }
}
