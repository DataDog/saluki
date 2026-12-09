//! Participant cases: cases written as participants and a procedure, which the runner runs through the lifecycle.
//!
//! Discovery loads each case directory here. The case is loaded and planned for every OS it declares, so a mistake for
//! any OS is an error on any host, and the plan for the run's subject OS is kept. When that plan has host processes,
//! the case is also planned for each other host slot of the run, and a mistake in any slot is an error. A case that
//! does not declare the subject OS is skipped, and the skip is recorded with its reason.
//!
//! Before the first case, the run checks once what the selected cases need: each realization they use, a Docker daemon
//! for containers and pods, every image they run, pulled once if the daemon lacks it, the courier they get for each
//! container OS, and, for pods, a kind cluster that holds the images. A Windows container needs a Windows runner host.
//! For host processes it checks that the runner host runs the OS the case declares, that every host program outside
//! the participant's own directory can be run, and that no two host slots hold one address. Host processes need no
//! Docker daemon.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::Instant;

use crate::core::backend::{Backends, HostSlot};
use crate::core::case::{self, CaseError};
use crate::core::container::{ContainerBackend, LINUX, WINDOWS};
use crate::core::host::{locate, HostBackend};
use crate::core::lifecycle::{self, CaseRun};
use crate::core::participant::{Enclosure, Os};
use crate::core::plan::{self, CasePlan, Launch};
use crate::core::pod::PodBackend;
use crate::core::registry::Registry;
use crate::core::result::{ErrorKind, TestResult};
use crate::core::wiring;
use crate::events::TestEvent;
use crate::kind::KindLifecycle;
use crate::test::{Test, TestContext};

/// The runtime name of a case that runs participants in pods, which need a kind cluster.
const KIND_RUNTIME: &str = "kubernetes_in_docker";

/// Why a case has no plan for a host slot.
const NO_SUCH_SLOT: &str = "discovery did not plan the case for this host slot";

/// The runtime name of the subject OS `os`, which `list --json` and `run.json` report.
pub(crate) fn runtime_of(os: Os) -> &'static str {
    match os {
        Os::Linux => "linux",
        Os::Macos => "mac",
        Os::Windows => "windows",
    }
}

/// How long pulling one image may take before the first case.
const PULL_TIME: Duration = Duration::from_secs(15 * 60);

/// One `--set NAME=REFERENCE`: the image or host program a case names as `NAME` runs as `REFERENCE`.
#[derive(Clone, Debug)]
pub(crate) struct Replacement {
    pub(crate) name: String,
    pub(crate) reference: String,
}

impl FromStr for Replacement {
    type Err = String;

    /// Parses `name=reference`, splitting at the first `=`.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no `=`, or when either side of it is empty.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once('=') {
            Some((name, reference)) if !name.is_empty() && !reference.is_empty() => Ok(Self {
                name: name.to_string(),
                reference: reference.to_string(),
            }),
            _ => Err(format!("expected <name>=<reference>, got '{}'", s)),
        }
    }
}

/// The run's replacements, by the reference each replaces.
///
/// # Errors
///
/// Returns an error if one reference is replaced twice.
pub(crate) fn replacements(entries: &[Replacement]) -> Result<BTreeMap<String, String>, String> {
    let mut set = BTreeMap::new();
    for entry in entries {
        if set.insert(entry.name.clone(), entry.reference.clone()).is_some() {
            return Err(format!("--set names '{}' twice.", entry.name));
        }
    }
    Ok(set)
}

/// Loads every case in the direct subdirectories of `dirs` that holds a `config.yaml`, for `subject_os` and a run of
/// `host_slots` host slots, sorted by name.
///
/// A case that does not declare `subject_os` is included and skipped when it runs. A disabled case is loaded and
/// planned all the same, so it cannot rot, and is left out. `set` holds the run's replacements of the images and host
/// programs the cases name.
///
/// # Errors
///
/// Returns an error if a directory cannot be read, a case does not load or plan, `set` replaces an image or host
/// program no case uses, or a run cannot have `host_slots` host slots. A run reports every bad case at once.
pub(crate) fn discover(
    dirs: &[PathBuf], subject_os: Os, set: &BTreeMap<String, String>, host_slots: NonZeroUsize,
) -> Result<Vec<Box<dyn Test>>, GenericError> {
    let slots = (1..host_slots.get())
        .map(HostSlot::numbered)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| generic_error!("A run cannot have {} host slots: {}.", host_slots, e))?;
    let registry = crate::registry();
    let mut tests: Vec<Box<dyn Test>> = Vec::new();
    let mut case_errors = Vec::new();
    let mut replaced = BTreeSet::new();

    for base_path in dirs {
        if !base_path.is_dir() {
            return Err(generic_error!("Test directory does not exist: {}", base_path.display()));
        }

        let entries = std::fs::read_dir(base_path)
            .error_context(format!("Failed to read test directory: {}", base_path.display()))?;
        for entry in entries {
            let path = entry.error_context("Failed to read directory entry")?.path();
            if !path.is_dir() || !path.join(case::CASE_FILE).exists() {
                continue;
            }
            match ParticipantCase::load(&path, subject_os, set, &registry, &slots) {
                Ok((case, _)) if case.disabled => {}
                Ok((case, references)) => {
                    replaced.extend(references.into_iter().filter(|reference| set.contains_key(reference)));
                    tests.push(Box::new(case));
                }
                Err(errors) => case_errors.extend(errors.iter().map(ToString::to_string)),
            }
        }
    }

    // `replaced` holds each `--set` name some discovered case uses. Only when every case loaded: a case that failed may
    // be the one that uses the name, so `replaced` is incomplete then.
    if case_errors.is_empty() {
        case_errors.extend(
            set.keys()
                .filter(|name| !replaced.contains(*name))
                .map(|name| format!("--set names '{}', which no discovered case uses.", name)),
        );
    }
    if !case_errors.is_empty() {
        return Err(generic_error!("{}", case_errors.join("\n")));
    }

    tests.sort_by_key(|test| test.name());
    Ok(tests)
}

/// A participant case, planned for the run's subject OS and host slots.
pub(crate) struct ParticipantCase {
    name: String,
    dir: PathBuf,
    suite: String,
    description: Option<String>,
    timeout: Duration,
    runtime: &'static str,
    /// Discovery leaves the case out.
    pub(crate) disabled: bool,
    /// The plans for the run's subject OS, by host slot, or why the case is skipped. A case without host processes has
    /// one plan.
    plans: Result<Vec<CasePlan>, String>,
}

impl ParticipantCase {
    /// Loads the case in `dir` and plans it in host slot 0 for every OS it declares, with the run's replacements `set`,
    /// then keeps the plan for `subject_os`. When that plan has host processes, it also plans `subject_os` in each of
    /// `slots`, the run's host slots after slot 0. Returns the case with every reference its plans name, as written:
    /// images and host program paths.
    ///
    /// # Errors
    ///
    /// Returns every problem found while loading and planning, on every OS and in every host slot.
    pub(crate) fn load(
        dir: &Path, subject_os: Os, set: &BTreeMap<String, String>, registry: &Registry, slots: &[HostSlot],
    ) -> Result<(Self, BTreeSet<String>), Vec<CaseError>> {
        let case = case::load(dir, registry)?;
        let mut plans = plan::plan_all(&case, registry, set)?;
        let references = references(plans.values());
        let plans = match plans.remove(&subject_os) {
            Some(first) if first.host_slot.is_some() => {
                let mut planned = vec![first];
                let mut errors = Vec::new();
                for slot in slots {
                    match plan::plan_in(&case, subject_os, registry, set, slot) {
                        Ok(plan) => planned.push(plan),
                        Err(mut found) => errors.append(&mut found),
                    }
                }
                if !errors.is_empty() {
                    return Err(errors);
                }
                Ok(planned)
            }
            Some(only) => Ok(vec![only]),
            None => {
                let declared: Vec<String> = case.subject_os.iter().map(ToString::to_string).collect();
                Err(format!(
                    "The case does not declare subject OS {}. It declares {}.",
                    subject_os,
                    declared.join(", ")
                ))
            }
        };
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let participant_case = Self {
            name: case.info.name.clone(),
            suite: suite(&dir),
            dir,
            description: case.info.description.clone(),
            timeout: case.info.timeout.duration,
            runtime: match &plans {
                Ok(plans) if uses_pods(plans) => KIND_RUNTIME,
                _ => runtime_of(subject_os),
            },
            disabled: case.info.disabled,
            plans,
        };
        Ok((participant_case, references))
    }

    /// The plan that runs in host slot `slot`. `None` stands for slot 0, which is also the only plan of a case without
    /// host processes.
    ///
    /// # Errors
    ///
    /// Returns why the case is skipped, or that discovery did not plan the case for `slot`.
    pub(crate) fn plan(&self, slot: Option<usize>) -> Result<&CasePlan, &str> {
        let plans = self.plans.as_ref().map_err(String::as_str)?;
        plans.get(slot.unwrap_or(0)).ok_or(NO_SUCH_SLOT)
    }

    /// Every plan of the case, by host slot, or none for a case that is skipped.
    pub(crate) fn plans(&self) -> &[CasePlan] {
        self.plans.as_deref().unwrap_or_default()
    }
}

/// Every image and host program path `plans` name, as written: what `--set` may replace.
pub(crate) fn references<'a>(plans: impl IntoIterator<Item = &'a CasePlan>) -> BTreeSet<String> {
    plans
        .into_iter()
        .flat_map(|plan| plan.participants.values())
        .flat_map(|participant| match &participant.launch {
            Launch::Image { image, .. } => vec![image.written.clone()],
            Launch::Programs(programs) => programs.iter().map(|program| program.path.written.clone()).collect(),
        })
        .collect()
}

/// The suite of the case in `dir`: the name of the directory above its cases directory, as `correctness` for
/// `test/correctness/cases/x`, or the name of the cases directory when there is none above it.
fn suite(dir: &Path) -> String {
    let cases = dir.parent();
    cases
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .or_else(|| cases.and_then(Path::file_name))
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[async_trait]
impl Test for ParticipantCase {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn suite(&self) -> String {
        self.suite.clone()
    }

    fn description(&self) -> Option<String> {
        self.description.clone()
    }

    fn case_path(&self) -> PathBuf {
        self.dir.clone()
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn runtime(&self) -> String {
        self.runtime.to_string()
    }

    fn runs_host_processes(&self) -> bool {
        self.plan(None).is_ok_and(|plan| plan.host_slot.is_some())
    }

    fn participant_case(&self) -> Option<&ParticipantCase> {
        Some(self)
    }

    async fn run(&self, tctx: TestContext) -> TestResult {
        if let Err(reason) = self.plan(None) {
            return TestResult::skipped(&self.name, reason);
        }
        let plan = match self.plan(tctx.host_slot) {
            Ok(plan) => plan,
            Err(why) => {
                let slot = tctx.host_slot.unwrap_or_default();
                let message = format!("The case cannot run in host slot {}: {}.", slot, why);
                return TestResult::errored(&self.name, ErrorKind::Internal, message, Duration::ZERO, Vec::new());
            }
        };
        let cancel = tctx.test_cancel_token();
        let run = CaseRun {
            backends: &tctx.settings.backends,
            ledger: &tctx.ledger,
            tasks: &tctx.tasks,
            cancel: &cancel,
            deadline: tctx.deadline,
            log_dir: tctx.log_dir(),
            phases: &tctx.phases,
            record: &tctx.record,
        };
        lifecycle::run(plan, &run).await
    }
}

/// What the checks before the first case need to set up a kind cluster.
pub(crate) struct KindSetup {
    /// The cluster's name.
    pub(crate) cluster: String,
    /// How long setup may take: creating the cluster, pulling the images, and loading them.
    pub(crate) timeout: Duration,
    /// Where setup reports its progress, for the run's display.
    pub(crate) events: UnboundedSender<TestEvent>,
}

/// How far the checks before the first case got with the kind cluster.
#[derive(Default)]
pub(crate) enum KindState {
    /// Setup never started, so the checks did not touch kind.
    #[default]
    NotStarted,
    /// Setup started and did not finish, so a cluster may exist.
    Started,
    /// Setup finished, and the cluster holds the images.
    Ready(KindLifecycle),
}

/// Whether any of `plans` runs a participant in a pod, which needs a kind cluster.
pub(crate) fn uses_pods<'a>(plans: impl IntoIterator<Item = &'a CasePlan>) -> bool {
    plans.into_iter().any(|plan| {
        plan.participants
            .values()
            .any(|planned| planned.realization.enclosure == Enclosure::KubernetesPod)
    })
}

/// Checks, once and before the first case, what the selected participant cases need: each realization their
/// participants use, every image, pulled if the Docker daemon lacks it, the courier of each container OS, and, for
/// pods, a kind cluster that holds the images. A Windows container needs a Windows runner host. For host processes, the
/// runner host must run the OS the participant declares, every program that is not under the participant's own
/// directory must be found, and no two host slots may hold one address. `selected` holds each case that runs.
///
/// A kind cluster is made if it is missing, and a run with any pod sets it up once here, outside every case's timeout.
/// `kind_state` records how far setup got: `Ready` holds the cluster once setup succeeds, so the caller can remove it
/// even when connecting to it fails, and `Started` means setup began and a cluster may be left over. Setup that outlasts
/// `kind.timeout` fails and stops its commands.
///
/// Returns the backend of each realization the cases use.
///
/// # Errors
///
/// Returns every problem found:
///
/// - a realization the runner host cannot provide
/// - an image that cannot be pulled, with the cases that use it
/// - a host program that cannot be found, with the cases that use it
/// - an address that two host slots hold, with the cases and endpoints that hold it
/// - a missing courier
/// - a kind cluster that cannot be set up, with the cases that need it
pub(crate) async fn check_before_the_first_case(
    selected: &[&ParticipantCase], kind: KindSetup, kind_state: &mut KindState,
) -> Result<Backends, Vec<String>> {
    let mut errors = Vec::new();
    let mut container_images: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut pod_images: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut pod_cases = Vec::new();
    let mut containers = false;
    let mut windows = false;
    let mut hosts = false;
    let mut host_programs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for case in selected {
        let Ok(plan) = case.plan(None) else {
            continue;
        };
        let name = case.name.as_str();
        for (participant, planned) in &plan.participants {
            let images = match planned.realization.enclosure {
                Enclosure::LinuxContainer => {
                    containers = true;
                    &mut container_images
                }
                Enclosure::WindowsContainer => {
                    if Os::host() != Os::Windows {
                        errors.push(format!(
                            "Case '{}' runs participant '{}' as a Windows container, and the runner host runs {}.",
                            name,
                            participant,
                            Os::host()
                        ));
                        continue;
                    }
                    windows = true;
                    &mut container_images
                }
                Enclosure::KubernetesPod => {
                    pod_cases.push(name);
                    &mut pod_images
                }
                Enclosure::HostProcessGroup => {
                    hosts = true;
                    let host = Os::host();
                    // Stopping a tree of host processes on Windows needs a Job object, which nothing builds yet.
                    if !cfg!(unix) {
                        errors.push(format!(
                            "Case '{}' runs participant '{}' as host processes, and the runner host {} cannot stop them: \
                             that backend is not built.",
                            name, participant, host
                        ));
                    } else if planned.realization.os != host {
                        errors.push(format!(
                            "Case '{}' runs participant '{}' as host processes on {}, and the runner host runs {}.",
                            name, participant, planned.realization.os, host
                        ));
                    } else if let Launch::Programs(programs) = &planned.launch {
                        for program in programs.iter().filter(|program| !program.path.used().starts_with("./")) {
                            host_programs
                                .entry(program.path.used().to_string())
                                .or_default()
                                .push(format!("{} (participant '{}')", name, participant));
                        }
                    }
                    continue;
                }
            };
            if let Launch::Image { image, .. } = &planned.launch {
                images.entry(image.used()).or_default().push(name);
            }
        }
    }
    pod_cases.dedup();
    let pods = !pod_cases.is_empty();
    errors.extend(wiring::check_host_slots(selected.iter().flat_map(|case| case.plans())));
    for (path, cases) in host_programs {
        if let Err(why) = locate(&path, Path::new("")) {
            errors.push(format!(
                "A host program cannot be run, and {} use it: {}",
                cases.join(", "),
                why
            ));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut backends = Backends::default();
    if hosts {
        backends.insert(Enclosure::HostProcessGroup, Arc::new(HostBackend));
    }
    if !(containers || windows || pods) {
        return Ok(backends);
    }

    let docker = match airlock::docker::connect() {
        Ok(docker) => docker,
        Err(e) => {
            return Err(vec![format!(
                "Linux and Windows containers and pods need a Docker daemon: {:#}",
                e
            )])
        }
    };
    if let Err(e) = docker.ping().await {
        return Err(vec![format!(
            "Linux and Windows containers and pods need a Docker daemon: {}",
            e
        )]);
    }
    for (image, mut cases) in container_images {
        cases.dedup();
        if let Err(e) = airlock::image::ensure_image(&docker, image, Instant::now() + PULL_TIME).await {
            errors.push(format!(
                "Image '{}' cannot be pulled, and cases {} use it: {:#}",
                image,
                cases.join(", "),
                e
            ));
        }
    }
    // The repository root is the directory panoramic runs in, as in every Make target and CI job.
    let mut courier = Vec::new();
    if containers || pods {
        let path = LINUX.courier_binary();
        match std::fs::read(&path) {
            Ok(bytes) => courier = bytes,
            Err(e) => errors.push(format!(
                "Containers and pods need the courier at {}, relative to the directory panoramic runs in, which `make build-courier` builds: {}",
                path.display(),
                e
            )),
        }
    }
    let mut windows_courier = Vec::new();
    if windows {
        let path = WINDOWS.courier_binary();
        match std::fs::read(&path) {
            Ok(bytes) => windows_courier = bytes,
            Err(e) => errors.push(format!(
                "Windows containers need the courier at {}, relative to the directory panoramic runs in, which \
                 ci/tooling/windows-integration-tests.ps1 builds: {}",
                path.display(),
                e
            )),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    if containers {
        let backend = ContainerBackend::new(docker.clone(), &LINUX, courier.clone().into());
        backends.insert(Enclosure::LinuxContainer, Arc::new(backend));
    }
    if windows {
        let backend = ContainerBackend::new(docker.clone(), &WINDOWS, windows_courier.into());
        backends.insert(Enclosure::WindowsContainer, Arc::new(backend));
    }
    if pods {
        let images = pod_images.keys().map(|image| image.to_string()).collect();
        let KindSetup {
            cluster,
            timeout,
            events,
        } = kind;
        *kind_state = KindState::Started;
        let ensured = tokio::time::timeout(timeout, KindLifecycle::ensure(cluster.clone(), images, events))
            .await
            .unwrap_or_else(|_| Err(generic_error!("Setup took longer than {:?}.", timeout)));
        match ensured {
            Ok(ready) => *kind_state = KindState::Ready(ready),
            Err(e) => {
                return Err(vec![format!(
                    "Kind cluster '{}' cannot be set up for cases {}: {:#}",
                    cluster,
                    pod_cases.join(", "),
                    e
                )])
            }
        }
        match PodBackend::connect(&cluster, docker, courier.into()).await {
            Ok(backend) => backends.insert(Enclosure::KubernetesPod, Arc::new(backend)),
            Err(e) => {
                return Err(vec![format!(
                    "Kind cluster '{}' cannot run cases {}: {:#}",
                    cluster,
                    pod_cases.join(", "),
                    e
                )])
            }
        }
    }
    Ok(backends)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::backend::MAX_HOST_SLOTS;

    const CASE: &str = "timeout: 1m\nsubject_os: [linux]\nparticipants:\n  app:\n    subject: true\n    image: alpine:3.20\nprocedure: []\n";
    const HOST_CASE: &str = r#"
timeout: 1m
subject_os: [linux]
participants:
  app:
    subject: true
    realization: {enclosure: host-process-group}
    programs:
      - {name: main, path: sh}
procedure: []
"#;

    /// A directory of cases, each written as `(name, config.yaml)`.
    fn cases(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir should be creatable");
        for (name, config) in files {
            let case = dir.path().join(name);
            std::fs::create_dir(&case).expect("the case directory should be creatable");
            std::fs::write(case.join(case::CASE_FILE), config).expect("the case file should be writable");
        }
        dir
    }

    #[test]
    fn a_suite_is_the_directory_above_the_cases_directory_or_the_cases_directory_itself() {
        for (dir, suite) in [
            ("repo/test/correctness/cases/dsd-plain", "correctness"),
            ("repo/test/integration/cases/adp-cmd-host", "integration"),
            ("cases/some-case", "cases"),
        ] {
            assert_eq!(super::suite(Path::new(dir)), suite, "{dir}");
        }
    }

    fn names(tests: &[Box<dyn Test>]) -> Vec<String> {
        tests.iter().map(|test| test.name()).collect()
    }

    #[test]
    fn discovery_sorts_cases_and_leaves_out_disabled_ones_and_directories_without_a_case_file() {
        let dir = cases(&[
            ("b", CASE),
            ("a", CASE),
            ("off", &format!("disabled: true\n{CASE}")),
            ("shared", ""),
        ]);
        std::fs::remove_file(dir.path().join("shared").join(case::CASE_FILE)).unwrap();

        let tests = discover(
            &[dir.path().to_path_buf()],
            Os::Linux,
            &BTreeMap::new(),
            NonZeroUsize::MIN,
        )
        .unwrap();

        assert_eq!(names(&tests), ["a", "b"]);
    }

    #[test]
    fn discovery_reports_every_bad_case_and_a_set_name_no_case_uses() {
        let bad = cases(&[("one", "type: integration\n"), ("two", "nonsense: 1\n")]);
        let error = discover(
            &[bad.path().to_path_buf()],
            Os::Linux,
            &BTreeMap::new(),
            NonZeroUsize::MIN,
        )
        .err()
        .expect("two bad cases should fail discovery")
        .to_string();
        assert!(error.contains("case 'one'") && error.contains("case 'two'"), "{error}");

        let good = cases(&[("a", CASE)]);
        let set = BTreeMap::from([("alpine:3.20".to_string(), "mirror/alpine:3.20".to_string())]);
        assert_eq!(
            discover(&[good.path().to_path_buf()], Os::Linux, &set, NonZeroUsize::MIN)
                .unwrap()
                .len(),
            1
        );

        let set = BTreeMap::from([("postgres:16".to_string(), "mirror/postgres:16".to_string())]);
        let error = discover(&[good.path().to_path_buf()], Os::Linux, &set, NonZeroUsize::MIN)
            .err()
            .expect("a set name no case uses should fail discovery")
            .to_string();
        assert!(
            error.contains("--set names 'postgres:16', which no discovered case uses"),
            "{error}"
        );
    }

    /// Discovers the cases in `dir` for Linux and `host_slots` host slots.
    fn discover_slots(dir: &tempfile::TempDir, host_slots: usize) -> Result<Vec<Box<dyn Test>>, GenericError> {
        let host_slots = NonZeroUsize::new(host_slots).expect("a run should have a host slot");
        discover(&[dir.path().to_path_buf()], Os::Linux, &BTreeMap::new(), host_slots)
    }

    #[test]
    fn discovery_plans_a_case_with_host_processes_for_every_host_slot() {
        let dir = cases(&[("containers", CASE), ("hosts", HOST_CASE)]);
        let tests = discover_slots(&dir, 3).unwrap();
        let case = |name: &str| {
            tests
                .iter()
                .find(|test| test.name() == name)
                .and_then(|test| test.participant_case())
                .expect("the case should be discovered")
        };

        let hosts = case("hosts");
        let roots: Vec<Result<Option<&str>, &str>> = [None, Some(0), Some(1), Some(2), Some(3)]
            .into_iter()
            .map(|slot| {
                hosts
                    .plan(slot)
                    .map(|plan| plan.host_slot.as_ref().map(|slot| slot.root.as_str()))
            })
            .collect();
        assert_eq!(
            roots,
            [
                Ok(Some("/tmp/panoramic")),
                Ok(Some("/tmp/panoramic")),
                Ok(Some("/tmp/panoramic-1")),
                Ok(Some("/tmp/panoramic-2")),
                Err(NO_SUCH_SLOT),
            ]
        );

        let containers = case("containers");
        assert!(containers.plan(None).is_ok_and(|plan| plan.host_slot.is_none()));
        assert_eq!(containers.plan(Some(1)).err(), Some(NO_SUCH_SLOT));
    }

    #[test]
    fn discovery_reports_a_problem_in_any_host_slot_and_more_host_slots_than_a_run_has() {
        // Port 49130 reaches the ephemeral range in slot 3 only.
        let config = HOST_CASE.replace(
            "    programs:",
            "    endpoints: {api: {protocol: tcp, port: 49130}}\n    programs:",
        );
        let dir = cases(&[("hosts", &config)]);
        discover_slots(&dir, 3).expect("slots 0 to 2 should keep the port below the ephemeral range");
        let error = discover_slots(&dir, 4)
            .err()
            .expect("slot 3 should move the port into the ephemeral range")
            .to_string();
        assert!(error.contains("port 49130 is 49160 in host slot 3"), "{error}");

        let error = discover_slots(&dir, MAX_HOST_SLOTS + 1)
            .err()
            .expect("a run should have no more than MAX_HOST_SLOTS host slots")
            .to_string();
        assert!(
            error.contains("A run cannot have 9 host slots: host slot 8 does not exist"),
            "{error}"
        );
    }

    /// What the checks before the first case find about the host slots of `tests`.
    fn host_slot_problems(tests: &[Box<dyn Test>]) -> Vec<String> {
        wiring::check_host_slots(
            tests
                .iter()
                .filter_map(|test| test.participant_case())
                .flat_map(|case| case.plans()),
        )
    }

    /// [`HOST_CASE`] with one endpoint, written as YAML.
    fn host_case_with(endpoint: &str) -> String {
        HOST_CASE.replace(
            "    programs:",
            &format!("    endpoints: {{{}}}\n    programs:", endpoint),
        )
    }

    /// Two cases whose ports meet in a run with two host slots.
    fn cases_10_ports_apart() -> tempfile::TempDir {
        cases(&[
            ("low", &host_case_with("api: {protocol: tcp, port: 9000}")),
            ("high", &host_case_with("api: {protocol: tcp, port: 9010}")),
        ])
    }

    /// The problem of [`cases_10_ports_apart`] in a run with two host slots.
    const PORT_IN_TWO_HOST_SLOTS: &str = "Endpoint 'app.api' of case 'high' holds tcp port 9010 in host slot 0, and \
                                          endpoint 'app.api' of case 'low' holds it in host slot 1.";

    #[test]
    fn two_host_slots_that_hold_one_address_are_a_problem_that_names_both_holders() {
        let dir = cases_10_ports_apart();
        assert_eq!(
            host_slot_problems(&discover_slots(&dir, 1).unwrap()),
            Vec::<String>::new()
        );
        let problems = host_slot_problems(&discover_slots(&dir, 2).unwrap());
        assert_eq!(problems.len(), 1, "{problems:#?}");
        assert!(problems[0].starts_with(PORT_IN_TWO_HOST_SLOTS), "{problems:#?}");
        assert!(
            problems[0].ends_with("Give one of the endpoints another port, or run fewer host slots."),
            "{problems:#?}"
        );

        // A socket path outside the participant's own directory is the same in every slot.
        let dir = cases(&[(
            "fixed",
            &host_case_with("sock: {protocol: unix_stream, path: /tmp/fixed.sock}"),
        )]);
        let problems = host_slot_problems(&discover_slots(&dir, 2).unwrap());
        assert_eq!(problems.len(), 1, "{problems:#?}");
        assert!(
            problems[0].starts_with(
                "Endpoint 'app.sock' of case 'fixed' holds socket path /tmp/fixed.sock in host slot 0, and endpoint \
                 'app.sock' of case 'fixed' holds it in host slot 1."
            ),
            "{problems:#?}"
        );
        assert!(
            problems[0].ends_with("Put the socket path under `{{ self.dir }}`."),
            "{problems:#?}"
        );
    }

    #[tokio::test]
    async fn the_checks_before_the_first_case_stop_a_run_whose_host_slots_hold_one_address() {
        let dir = cases_10_ports_apart();
        let tests = discover_slots(&dir, 2).unwrap();
        let selected: Vec<&ParticipantCase> = tests.iter().filter_map(|test| test.participant_case()).collect();
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let kind = KindSetup {
            cluster: "unused".to_string(),
            timeout: Duration::from_secs(1),
            events,
        };

        let errors = check_before_the_first_case(&selected, kind, &mut KindState::default())
            .await
            .expect_err("two host slots that hold one port should fail the checks");
        assert!(
            errors.iter().any(|error| error.starts_with(PORT_IN_TWO_HOST_SLOTS)),
            "{errors:#?}"
        );
    }

    #[test]
    fn the_macos_cases_of_the_repository_hold_no_address_in_two_host_slots() {
        let suites = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../test");
        let dirs = [suites.join("integration/cases"), suites.join("correctness/cases")];
        let host_slots = NonZeroUsize::new(MAX_HOST_SLOTS).expect("a run should have a host slot");
        let tests = discover(&dirs, Os::Macos, &BTreeMap::new(), host_slots).unwrap();
        let in_every_slot = tests
            .iter()
            .filter_map(|test| test.participant_case())
            .filter(|case| case.plans().len() == MAX_HOST_SLOTS)
            .count();
        assert!(in_every_slot > 0, "no macOS case runs host processes");

        let problems = host_slot_problems(&tests);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }
}
