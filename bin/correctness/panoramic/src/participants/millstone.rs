//! `millstone`: the load generator, as two senders in one container that send the same load, one to the comparison
//! and one to the baseline.
//!
//! The case supplies one `millstone.yaml`, whose target refers to the `comparison_target` connection. The baseline
//! sender's file is that text with the connection renamed to `baseline_target`, built before anything resolves, so
//! both senders run from one seed and send byte-identical payloads. A script the participant type places runs both
//! senders, and writes each one's output file and exit record.
//!
//! With `start: on_release`, both senders wait for a start file before they send, and the participant offers the
//! `release` operation, which creates the file. A case releases them once the targets are ready for the payloads.

use std::collections::BTreeMap;

use serde::Deserialize;

use self::release::{Release, START_FILE};
use super::tools;
use crate::core::participant::{Enclosure, Os, ParticipantType, SpecContext, LINUX_CONTAINER_OR_POD};
use crate::core::spec::{
    CollectFile, Consumed, ExitChannel, FileSource, FileSpec, Keep, OutputChannel, ParticipantSpec, ProcessSpec,
    Protocol,
};
use crate::core::step::Operation;
use crate::core::template::Template;

mod release;

/// The name a case writes for the comparison sender's file, and its destination.
const MILLSTONE_YAML: &str = "millstone.yaml";
const COMPARISON_YAML: &str = "/etc/millstone/comparison.yaml";
/// Where the baseline sender's file goes. `senders.sh` names both.
const BASELINE_YAML: &str = "/etc/millstone/baseline.yaml";

const SENDERS: &str = "/etc/millstone/senders.sh";
/// The script that runs both senders. A carriage return breaks it, so a test checks its line endings.
pub(crate) const SENDERS_SCRIPT: &[u8] = include_bytes!("millstone/senders.sh");

/// Where the baseline sender writes its input capture, and the files it writes there.
const CAPTURE_DIR: &str = "/var/lib/millstone/baseline";
const CAPTURE_FILES: [&str; 2] = ["input.jsonl.zst", "input-manifest.json"];

/// A sender's connection. A sender's file refers to it, so it delivers nothing.
pub(super) const TARGET: Consumed = Consumed {
    accepts: &[
        Protocol::Tcp,
        Protocol::Udp,
        Protocol::Http,
        Protocol::Grpc,
        Protocol::UnixDatagram,
        Protocol::UnixStream,
    ],
    required: true,
    env: &[],
};

/// The reference prefix of each connection, as the senders' files write it.
const COMPARISON_TARGET: &str = "self.connections.comparison_target.";
const BASELINE_TARGET: &str = "self.connections.baseline_target.";

/// The variable that names the start file to `senders.sh`. Unset, the senders send at once.
const START_FILE_ENV: &str = "MILLSTONE_START_FILE";

/// The operations of a participant that starts on release.
const ON_RELEASE: &[&dyn Operation] = &[&Release { start_file: START_FILE }];

/// The `with` parameters of `millstone`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct With {
    #[serde(default)]
    start: Start,
}

/// When the senders send.
#[derive(Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Start {
    /// As soon as they start.
    #[default]
    Immediately,
    /// Once a `release` step releases the participant.
    OnRelease,
}

pub(crate) struct Millstone;

impl ParticipantType for Millstone {
    fn name(&self) -> &'static str {
        "millstone"
    }

    fn supports(&self) -> &'static [(Os, Enclosure)] {
        LINUX_CONTAINER_OR_POD
    }

    fn spec(&self, cx: &SpecContext<'_>) -> Result<ParticipantSpec, String> {
        let With { start } = cx.with()?;
        let on_release = start == Start::OnRelease;
        if on_release && (cx.case.command.is_some() || cx.case.args.is_some()) {
            return Err(
                "with start: on_release, the senders wait for a release step, so the case must not set command or args, \
                 which would replace them"
                    .to_string(),
            );
        }
        if on_release && cx.case.files.contains_key(SENDERS) {
            return Err(format!(
                "with start: on_release, the senders wait for a release step, so the case must not replace {}",
                SENDERS
            ));
        }
        if on_release && cx.case.env.contains_key(START_FILE_ENV) {
            return Err(format!(
                "with start: on_release, the participant type sets {} to the file the senders wait for, so the case \
                 must not set it",
                START_FILE_ENV
            ));
        }
        if on_release && cx.case.files.contains_key(START_FILE) {
            return Err(format!(
                "with start: on_release, the senders wait for {} to appear, so the case must not place a file there",
                START_FILE
            ));
        }
        let Some(text) = cx.file_text(MILLSTONE_YAML)? else {
            return Err(format!(
                "millstone sends what the case's {} describes; supply it under that name",
                MILLSTONE_YAML
            ));
        };
        let is_template = matches!(
            cx.case.files.get(MILLSTONE_YAML).map(|file| &file.source),
            Some(FileSource::Case { template: true, .. })
        );
        if !text.contains(COMPARISON_TARGET) {
            return Err(format!(
                "millstone's {} must send to a field of the comparison_target connection, such as {{{{ {}url }}}}, so \
                 the baseline sender can send to baseline_target instead",
                MILLSTONE_YAML, COMPARISON_TARGET
            ));
        }
        if !is_template {
            return Err(format!(
                "millstone's {} refers to its connections, so the case must place it with template: true",
                MILLSTONE_YAML
            ));
        }
        let baseline = FileSpec {
            source: FileSource::Text {
                label: "the case's millstone.yaml, sending to baseline_target",
                text: text.replace(COMPARISON_TARGET, BASELINE_TARGET),
                template: true,
            },
            mode: None,
            supervises: false,
        };
        let senders = FileSpec {
            source: FileSource::Bytes {
                label: "senders",
                bytes: SENDERS_SCRIPT,
            },
            mode: Some(0o755),
            supervises: true,
        };
        let sender = |name: &str| {
            ProcessSpec::new(
                name,
                ExitChannel::Record { file: name.to_string() },
                OutputChannel::File {
                    file: format!("{}.log", name),
                },
            )
        };
        Ok(ParticipantSpec {
            image: Some(tools::LINUX_IMAGE.to_string()),
            command: Some(vec![Template::parse("/bin/sh")?, Template::parse(SENDERS)?]),
            files: BTreeMap::from([(BASELINE_YAML.to_string(), baseline), (SENDERS.to_string(), senders)]),
            processes: Some(vec![sender("comparison")?, sender("baseline")?]),
            // A pod's files are read through the node, and the capture directory is outside `/airlock`.
            collect: (cx.realization.enclosure != Enclosure::KubernetesPod).then(|| {
                CAPTURE_FILES
                    .iter()
                    .map(|name| CollectFile {
                        path: format!("{}/{}", CAPTURE_DIR, name),
                        name: name.to_string(),
                        keep: Keep::OnFailure,
                    })
                    .collect()
            }),
            env: on_release
                .then(|| Ok::<_, String>((START_FILE_ENV.to_string(), Template::parse(START_FILE)?)))
                .transpose()?
                .into_iter()
                .collect(),
            operations: if on_release { ON_RELEASE } else { &[] },
            aliases: BTreeMap::from([(MILLSTONE_YAML, COMPARISON_YAML)]),
            consumes: BTreeMap::from([("comparison_target", TARGET), ("baseline_target", TARGET)]),
            ..ParticipantSpec::default()
        })
    }
}
