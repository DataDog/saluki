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
    self, ListenAt, Listener, With, DATADOG_YAML, DATADOG_YAML_PATH, DOGSTATSD_FORWARD, EVERY_OS, HOST_DATADOG_YAML,
    IMAGE, INTAKE, NOT_WINDOWS, SHARED_ENV_INTAKE,
};
use crate::core::handle::{Handle, HandleError};
use crate::core::participant::{Enclosure, Os, ParticipantType, SpecContext};
use crate::core::spec::{CommandSpec, Evidence, FileSource, FileSpec, ParticipantSpec, Program, Protocol, Wiring};
use crate::core::step::{Operation, Uses};
use crate::core::template::Template;

mod dogstatsd;
mod own_ip;
mod windows;

const LISTENERS: &[Listener] = &[
    Listener {
        name: "dogstatsd_udp",
        protocol: Protocol::Udp,
        address: ListenAt::Port(48125),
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
        address: ListenAt::Port(45100),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "agent_otlp_grpc",
        protocol: Protocol::Grpc,
        address: ListenAt::Port(44317),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "agent_otlp_http",
        protocol: Protocol::Http,
        address: ListenAt::Port(44318),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "agent_otlp_relocated_grpc",
        protocol: Protocol::Grpc,
        address: ListenAt::Port(4319),
        on: &[Os::Macos],
        opt_in: None,
    },
    Listener {
        name: "agent_otlp_relocated_http",
        protocol: Protocol::Http,
        address: ListenAt::Port(4320),
        on: &[Os::Macos],
        opt_in: None,
    },
    Listener {
        name: "cmd",
        protocol: Protocol::Tcp,
        address: ListenAt::Port(45001),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "expvar",
        protocol: Protocol::Tcp,
        address: ListenAt::Port(45000),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "process_cmd",
        protocol: Protocol::Tcp,
        address: ListenAt::Port(46062),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "agent_ipc",
        protocol: Protocol::Tcp,
        address: ListenAt::Port(45004),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "secure_api",
        protocol: Protocol::Tcp,
        address: ListenAt::Port(45101),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "telemetry",
        protocol: Protocol::Tcp,
        address: ListenAt::Port(45102),
        on: EVERY_OS,
        opt_in: None,
    },
    Listener {
        name: "otlp_grpc",
        protocol: Protocol::Grpc,
        address: ListenAt::Port(46317),
        on: EVERY_OS,
        opt_in: Some((
            "DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_GRPC_ENDPOINT",
            "0.0.0.0:{{ self.endpoints.otlp_grpc.port }}",
        )),
    },
    Listener {
        name: "otlp_http",
        protocol: Protocol::Http,
        address: ListenAt::Port(46318),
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

/// The command lines of ADP and the Agent, the same in a container and in a pod.
const ADP_COMMAND: &str = "/opt/datadog-agent/embedded/bin/agent-data-plane";
const AGENT_COMMAND: &str = "/opt/datadog-agent/bin/agent/agent";

/// ADP as `make build-adp-host` builds it. A run replaces it with `--set`.
const ADP_PROGRAM: &str = "target/release/agent-data-plane";

/// The Agent as `make provision-macos-test-env` installs it. A run replaces it with `--set`.
const AGENT_PROGRAM: &str = "/tmp/saluki-dda/datadog-agent/bin/agent/agent";

/// ADP's loader needs a `datadog.yaml` to exist. A case configures ADP through `env`, so it is empty.
const EMPTY_DATADOG_YAML: FileSource = FileSource::Bytes {
    label: "empty datadog.yaml",
    bytes: b"",
};

/// The Agent's settings whose macOS defaults are under `/opt/datadog-agent`, as the variable, the `datadog.yaml` key,
/// and the value in the participant's directory. Under `/opt/datadog-agent`, the Agent reads the checks of an Agent
/// that is installed on the host, and cannot write its log.
const AGENT_PATHS: [(&str, &str, &str); 2] = [
    ("DD_LOG_FILE", "log_file", "{{ self.dir }}/agent.log"),
    ("DD_CONFD_PATH", "confd_path", "{{ self.dir }}/conf.d"),
];

/// A file that makes `conf.d` exist. The Agent skips a file that is not YAML, so `conf.d` holds no checks.
const EMPTY_CONF_D: FileSource = FileSource::Bytes {
    label: "empty conf.d",
    bytes: b"",
};

/// What every realization of `agent-adp` offers.
const OPERATIONS: [&dyn Operation; 5] = [&ConfigDump, &ConfigSet, &Capture, &Replay, &Stats];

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
            // No command: the image's own entrypoint starts s6.
            files: datadog_agent::s6_overlay(&["data-plane", "agent"]),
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
        add_endpoints(cx, &mut spec)?;
        datadog_agent::set_defaults(cx, true, &mut spec)?;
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

/// The spec on macOS: the Agent, then ADP, as two programs in the participant's directory. The Agent also keeps its log
/// and its checks there. ADP does not wait for the Agent's IPC credentials.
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
    // A program's environment masks the participant's, so a setting the case makes withdraws the default.
    for (key, file_key, value) in AGENT_PATHS {
        if !datadog_agent::case_sets(cx, key, file_key)? {
            agent_env.insert(key.to_string(), Template::parse(value)?);
        }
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
        files: [
            (HOST_DATADOG_YAML, EMPTY_DATADOG_YAML),
            ("./conf.d/.placeholder", EMPTY_CONF_D),
        ]
        .into_iter()
        .map(|(destination, source)| {
            let file = FileSpec {
                source,
                mode: None,
                supervises: false,
            };
            (destination.to_string(), file)
        })
        .collect(),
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

/// A command that runs the program at `path` in the participant, with no arguments of its own.
fn program_command(path: &str) -> Result<CommandSpec, String> {
    Ok(CommandSpec {
        program: None,
        argv: vec![Template::parse(path)?],
        env: BTreeMap::new(),
    })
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
    use super::*;
    use crate::core::case::CASE_FILE;
    use crate::core::plan::{Launch, PlannedParticipant};

    /// Fields of `adp` that place the case's `datadog.yaml` where the Agent and ADP read it.
    const PLACES_DATADOG_YAML: &str = "    files: {./datadog.yaml: datadog.yaml}\n";

    /// Plans for macOS a case whose one participant, `adp`, is an `agent-adp` with `extra` as more of its fields. With
    /// `datadog_yaml`, the case directory holds a `datadog.yaml` of that text.
    fn plan_macos(extra: &str, datadog_yaml: Option<&str>) -> PlannedParticipant {
        let config = format!(
            "timeout: 1m\nsubject_os: [macos]\nparticipants:\n  adp:\n    type: agent-adp\n    subject: true\n    \
             realization: {{enclosure: host-process-group}}\n{}procedure: []\n",
            extra
        );
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(CASE_FILE), config).unwrap();
        if let Some(text) = datadog_yaml {
            std::fs::write(dir.join(DATADOG_YAML), text).unwrap();
        }
        let mut plans = crate::load_and_plan(&dir, &BTreeMap::new()).unwrap_or_else(|errors| {
            panic!(
                "the case should plan: {:?}",
                errors.iter().map(ToString::to_string).collect::<Vec<_>>()
            )
        });
        plans.remove(&Os::Macos).unwrap().participants.remove("adp").unwrap()
    }

    /// The environment of program `name` of `adp`, as text.
    fn program_env(adp: &PlannedParticipant, name: &str) -> BTreeMap<String, String> {
        let Launch::Programs(programs) = &adp.launch else {
            panic!("agent-adp on macOS should run programs");
        };
        let program = programs
            .iter()
            .find(|program| program.name == name)
            .unwrap_or_else(|| panic!("agent-adp on macOS should have program '{}'", name));
        program
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.to_string()))
            .collect()
    }

    #[test]
    fn the_macos_agent_keeps_its_log_and_checks_in_its_own_directory() {
        let adp = plan_macos("", None);
        let dir = adp.dir.clone().expect("a host participant should have a directory");

        let agent = program_env(&adp, "agent");
        assert_eq!(agent.get("DD_LOG_FILE"), Some(&format!("{}/agent.log", dir)));
        assert_eq!(agent.get("DD_CONFD_PATH"), Some(&format!("{}/conf.d", dir)));
        let data_plane = program_env(&adp, "adp");
        for (key, _, _) in AGENT_PATHS {
            assert!(!data_plane.contains_key(key) && !adp.env.contains_key(key), "{}", key);
        }
        assert!(
            adp.files.iter().any(|file| file.destination == "./conf.d/.placeholder"),
            "conf.d should be placed"
        );
    }

    #[test]
    fn a_case_that_sets_the_agent_log_file_or_checks_directory_withdraws_the_default() {
        let cases = [
            ("DD_LOG_FILE", "    env: {DD_LOG_FILE: /elsewhere/agent.log}\n", None),
            (
                "DD_LOG_FILE",
                PLACES_DATADOG_YAML,
                Some("log_file: /elsewhere/agent.log\n"),
            ),
            ("DD_CONFD_PATH", "    env: {DD_CONFD_PATH: /elsewhere/conf.d}\n", None),
            (
                "DD_CONFD_PATH",
                PLACES_DATADOG_YAML,
                Some("confd_path: /elsewhere/conf.d\n"),
            ),
        ];
        for (withdrawn, extra, datadog_yaml) in cases {
            let adp = plan_macos(extra, datadog_yaml);

            let agent = program_env(&adp, "agent");
            for (key, _, _) in AGENT_PATHS {
                assert_eq!(agent.contains_key(key), key != withdrawn, "{} with {:?}", key, extra);
            }
            if datadog_yaml.is_none() {
                // With the Agent's own entry gone, the participant's entry reaches it.
                assert!(
                    adp.env[withdrawn].to_string().starts_with("/elsewhere/"),
                    "{}",
                    withdrawn
                );
            }
        }
    }

    #[test]
    fn the_datadog_yaml_of_a_macos_case_withdraws_a_default_of_the_shared_environment() {
        let adp = plan_macos(PLACES_DATADOG_YAML, Some("cmd_port: 7777\n"));

        assert!(!adp.env.contains_key("DD_CMD_PORT"));
        let unwired = adp.endpoints["cmd"].unwired.as_ref().expect("cmd should not be wired");
        assert!(
            unwired.why.starts_with("datadog.yaml sets 'cmd_port'"),
            "{}",
            unwired.why
        );
    }
}
