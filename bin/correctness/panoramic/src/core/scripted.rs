//! One participant, `app`, for the failing-check tests of steps and operations: a process `main` observed through its
//! container, a supervised process `job` with an exit record, a UDP endpoint `statsd`, and operations that answer with
//! what a file holds: `dump` with [`DUMP_FILE`], `config_dump` with [`CONFIG_FILE`], `config_set` with
//! [`CONFIG_SET_FILE`], `dogstatsd_capture`, `dogstatsd_replay` and `dogstatsd_stats` with [`CAPTURE_FILE`],
//! [`REPLAY_FILE`] and [`STATS_FILE`], the workload operations with [`WORKLOAD_TAGS_FILE`] and
//! [`WORKLOAD_EXTERNAL_DATA_FILE`], and `release` with [`RELEASE_FILE`]. A second participant, `peer`, offers the same
//! operations, for steps that read two.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::time::Instant;

use crate::core::backends::{Exec, Realized};
use crate::core::case::{self, CASE_FILE};
use crate::core::handle::{Handle, HandleError};
use crate::core::observe::{Kept, Observation};
use crate::core::participant::Os;
use crate::core::plan;
use crate::core::reference::Values;
use crate::core::registry::Registry;
use crate::core::step::{Operation, StepContext, StepFactory, StepFields, StepReport, Uses};

/// The file whose contents `app`'s `dump` answers with.
pub(crate) const DUMP_FILE: &str = "/scripted/dump.json";

/// The file whose contents `app`'s `config_dump` answers with.
pub(crate) const CONFIG_FILE: &str = "/scripted/config.json";

/// The file whose contents `app`'s `config_set` answers with.
pub(crate) const CONFIG_SET_FILE: &str = "/scripted/config_set.json";

/// What the participant's files read as, by path, and how every command run in it exits, with what it writes to
/// standard error. A path not here holds no file; with no exit, a command cannot run. The first reads of a path
/// read as the entries of `first_reads` for that path, in order, and later reads as `files`.
#[derive(Debug, Default)]
pub(crate) struct Scripted {
    pub(crate) files: BTreeMap<&'static str, Result<Vec<u8>, HandleError>>,
    pub(crate) first_reads: std::sync::Mutex<Vec<(&'static str, Vec<u8>)>>,
    pub(crate) exit: Option<(i64, &'static str)>,
    /// The command line of each command run in the participant, in order.
    pub(crate) ran: std::sync::Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl Realized for Scripted {
    async fn exec(
        &self, exec: Exec, _stdout: &mut (dyn AsyncWrite + Send + Unpin), stderr: &mut (dyn AsyncWrite + Send + Unpin),
        _deadline: Instant,
    ) -> Result<i64, HandleError> {
        self.ran.lock().unwrap().push(exec.argv.clone());
        let (code, written) = self
            .exit
            .ok_or_else(|| HandleError::Harness("not scripted".to_string()))?;
        stderr.write_all(written.as_bytes()).await.unwrap();
        Ok(code)
    }

    async fn has_exited(&self) -> bool {
        false
    }

    async fn read_file(&self, path: &str, _deadline: Instant) -> Result<Option<Vec<u8>>, HandleError> {
        let mut first_reads = self.first_reads.lock().unwrap();
        if let Some(index) = first_reads.iter().position(|(first, _)| *first == path) {
            return Ok(Some(first_reads.remove(index).1));
        }
        self.files.get(path).cloned().transpose()
    }

    fn host_port(&self, _endpoint: &str) -> Option<u16> {
        None
    }
}

/// The file whose contents `app`'s `dogstatsd_capture` answers with.
pub(crate) const CAPTURE_FILE: &str = "/scripted/capture.json";

/// The file whose contents `app`'s `dogstatsd_replay` answers with.
pub(crate) const REPLAY_FILE: &str = "/scripted/replay.json";

/// The file whose contents `app`'s `dogstatsd_stats` answers with.
pub(crate) const STATS_FILE: &str = "/scripted/stats.json";

/// The file whose contents `app`'s `workload_tags` answers with.
pub(crate) const WORKLOAD_TAGS_FILE: &str = "/scripted/workload_tags.json";

/// The file whose contents `app`'s `release` answers with.
pub(crate) const RELEASE_FILE: &str = "/scripted/release.json";

/// The file whose contents `app`'s `workload_external_data` answers with.
pub(crate) const WORKLOAD_EXTERNAL_DATA_FILE: &str = "/scripted/workload_external_data.json";

/// An operation that answers with the JSON in `file`, or the error reading it.
#[derive(Debug)]
struct Answers {
    name: &'static str,
    file: &'static str,
}

#[async_trait]
impl Operation for Answers {
    fn name(&self) -> &'static str {
        self.name
    }

    fn uses(&self) -> &'static [Uses] {
        &[]
    }

    async fn run(&self, on: &Handle<'_>, _args: Value, limit: Duration) -> Result<Value, HandleError> {
        let answer = on.read_file(self.file, limit).await?.unwrap_or_default();
        serde_json::from_slice(&answer).map_err(|e| HandleError::Software(e.to_string()))
    }
}

/// Builds the step `factory` makes from `fields`, written as YAML, and runs it against `app`, scripted by
/// `realized` and `observation`, within the step's own budget.
pub(crate) async fn run(
    factory: &dyn StepFactory, fields: &str, realized: &Scripted, observation: &Observation,
) -> StepReport {
    run_with_peer(factory, fields, realized, &Scripted::default(), observation).await
}

/// As [`run`], with `peer` scripted by `peer`, observed as `app` is.
pub(crate) async fn run_with_peer(
    factory: &dyn StepFactory, fields: &str, realized: &Scripted, peer: &Scripted, observation: &Observation,
) -> StepReport {
    let suite = tempfile::tempdir().unwrap();
    let plan = scripted_plan(suite.path());
    let values = Values::of_plan(&plan.participants);
    let handles = BTreeMap::from([
        (
            "app".to_string(),
            Handle::new("app", &plan.participants["app"], realized, &values, observation),
        ),
        (
            "peer".to_string(),
            Handle::new("peer", &plan.participants["peer"], peer, &values, observation),
        ),
    ]);

    let fields = StepFields::of(serde_saphyr::from_str(fields).unwrap());
    let step = factory.build(&fields).unwrap();
    let kept = Kept::new(&suite.path().join("logs"));
    // A step whose budget is what remains of the case gets the case's.
    let budget = step.budget().min(Duration::from_secs(60));
    let cx = StepContext::new(&handles, &values, &kept, Instant::now() + budget);
    step.run(&cx).await
}

/// The plan of the scripted case, made in `suite`: the participants `app` and `peer`, each with the operations that
/// answer with the contents of its files.
fn scripted_plan(suite: &Path) -> plan::CasePlan {
    let dir = suite.join("scripted");
    std::fs::create_dir(&dir).unwrap();
    let config = r#"
timeout: 1m
subject_os: [linux]
participants:
  app:
    subject: true
    image: alpine:3.20
    processes:
      - {name: main, exit: container, output: container}
      - {name: job, exit: {record: job}, output: {file: job.log}}
    endpoints:
      statsd: {protocol: udp, port: 8125}
      api: {protocol: tcp, port: 8080}
  peer:
    image: alpine:3.20
procedure: []
"#;
    std::fs::write(dir.join(CASE_FILE), config).unwrap();
    let registry = Registry::default();
    let case = case::load(&dir, &registry).unwrap();
    let mut plan = plan::plan(&case, Os::Linux, &registry, &BTreeMap::new()).unwrap();
    // A participant with no participant type offers no operation, so the test gives each its operations.
    for planned in plan.participants.values_mut() {
        for operation in [
            &Answers {
                name: "dump",
                file: DUMP_FILE,
            },
            &Answers {
                name: "config_dump",
                file: CONFIG_FILE,
            },
            &Answers {
                name: "config_set",
                file: CONFIG_SET_FILE,
            },
            &Answers {
                name: "dogstatsd_capture",
                file: CAPTURE_FILE,
            },
            &Answers {
                name: "dogstatsd_replay",
                file: REPLAY_FILE,
            },
            &Answers {
                name: "dogstatsd_stats",
                file: STATS_FILE,
            },
            &Answers {
                name: "workload_tags",
                file: WORKLOAD_TAGS_FILE,
            },
            &Answers {
                name: "workload_external_data",
                file: WORKLOAD_EXTERNAL_DATA_FILE,
            },
            &Answers {
                name: "release",
                file: RELEASE_FILE,
            },
        ] {
            planned.operations.insert(operation.name, operation);
        }
    }
    plan
}

/// Runs `operation` on `app`, scripted by `realized` and `observation`, within `limit`.
pub(crate) async fn run_operation(
    operation: &dyn Operation, realized: &Scripted, observation: &Observation, limit: Duration,
) -> Result<Value, HandleError> {
    let suite = tempfile::tempdir().unwrap();
    let plan = scripted_plan(suite.path());
    let values = Values::of_plan(&plan.participants);
    let handle = Handle::new("app", &plan.participants["app"], realized, &values, observation);
    operation.run(&handle, Value::Null, limit).await
}

/// The observation of `app` while it runs, before it writes anything.
pub(crate) fn observation() -> Observation {
    Observation::new(["main", "job"])
}
