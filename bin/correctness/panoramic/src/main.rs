//! Test runner for running integration tests.

#![deny(warnings)]
#![deny(missing_docs)]

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::{io::IsTerminal, process::ExitCode};

use clap::Parser as _;
use saluki_common::logging::{filter_from_env, parse_filter_directives};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};

use crate::core::backend::HostSlot;
use crate::core::case::{self, CaseError};
use crate::core::participant::Os;
use crate::core::plan::{self, CasePlan};
use crate::core::registry::Registry;
use crate::participant_case::{KindState, ParticipantCase};
use crate::runner::Runner;
use crate::test::RunnerSettings;

mod kind;

mod cli;
mod collector;
use self::cli::{Cli, Command, LogLevel};
use self::collector::{
    consume_run, run_teardown, RunCollector, RunDisplay, RunEnd, EXIT_HARNESS_ERROR, EXIT_NO_TESTS_SELECTED,
};

mod core;

mod events;
use self::events::create_event_channel;

mod interrupts;
use self::interrupts::Interrupts;

mod machine_output;
mod participant_case;
mod participants;
use self::machine_output::RunReport;

mod reporter;
use self::reporter::{OutputFormat, Reporter};

mod revision;
mod runner;
mod steps;
mod test;
mod tui;

#[cfg(not(windows))]
fn default_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

#[cfg(windows)]
fn default_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls_cng_crypto::default_provider()
}

#[tokio::main]
async fn main() -> ExitCode {
    // Install the rustls crypto provider once at startup. reqwest is built without selecting a provider, so the
    // process-wide provider must be installed before any Rustls client configuration is built.
    let _ = default_crypto_provider().install_default();

    let cli = Cli::parse();

    // See if we should use TUI mode.
    //
    // This influences how we configure things since some output gets redirected/rendered differently in TUI mode.
    let (use_tui, is_test_run) = match &cli.command {
        Command::Run(cmd) => (
            !cmd.no_tui && matches!(cmd.output, OutputFormat::Text) && std::io::stdout().is_terminal(),
            true,
        ),
        Command::List(_) | Command::Plan(_) => (false, false),
    };

    if !use_tui {
        initialize_logging(cli.log_level);
        if is_test_run {
            info!("Panoramic starting...");
        }
    }

    let is_plan = matches!(cli.command, Command::Plan(_));
    let result = match cli.command {
        Command::Run(cmd) => run_tests(*cmd, use_tui).await,
        Command::List(cmd) => list_tests(cmd).await,
        Command::Plan(cmd) => plan_case(cmd),
    };

    if !use_tui {
        match result {
            ExitCode::SUCCESS => {
                if is_test_run {
                    info!("Panoramic stopped.")
                }
            }
            // `plan` reports its own errors, and exits 3 for a case it skips.
            _ if is_plan => {}
            _ => error!("Panoramic stopped with errors."),
        }
    }

    result
}

fn initialize_logging(log_level: LogLevel) {
    let default_filter = parse_filter_directives(&log_level.filter_directives())
        .expect("first-party log filter directives should always be valid");

    tracing_subscriber::registry()
        .with(filter_from_env(default_filter))
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal())
                .with_target(false)
                .with_thread_ids(false)
                .compact(),
        )
        .init();
}

/// Splits the `-t` selection into the tests that matched and the names that matched nothing.
fn resolve_selection(requested: &str, discovered: &[Box<dyn test::Test>]) -> (Vec<String>, Vec<String>) {
    let discovered: Vec<String> = discovered.iter().map(|t| t.name()).collect();
    let mut selected = Vec::new();
    let mut unmatched = Vec::new();

    for name in requested.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if discovered.iter().any(|d| d == name) {
            selected.push(name.to_string());
        } else {
            unmatched.push(name.to_string());
        }
    }

    (selected, unmatched)
}

async fn run_tests(cmd: cli::RunCommand, use_tui: bool) -> ExitCode {
    if cmd.test_dirs.is_empty() {
        let msg = "No test directories specified. Use -d <path> to specify one or more directories.";
        if use_tui {
            eprintln!("{}", msg);
        } else {
            error!("{}", msg);
        }
        return ExitCode::from(2);
    }

    let set = match participant_case::replacements(&cmd.set) {
        Ok(set) => set,
        Err(e) => {
            if use_tui {
                eprintln!("{}", e);
            } else {
                error!("{}", e);
            }
            return ExitCode::from(2);
        }
    };
    let host_slots = cmd.host_slots();
    let test_cases = match participant_case::discover(&cmd.test_dirs, cmd.subject_os, &set, host_slots) {
        Ok(tests) => tests,
        Err(e) => {
            if use_tui {
                eprintln!("Failed to discover tests: {}", e);
            } else {
                error!("Failed to discover tests: {}", e);
            }
            return ExitCode::from(2);
        }
    };

    if test_cases.is_empty() {
        let dirs_str: Vec<_> = cmd.test_dirs.iter().map(|d| d.display().to_string()).collect();
        let msg = format!("No test cases found in: {}", dirs_str.join(", "));
        if use_tui {
            eprintln!("{}", msg);
        } else {
            error!("{}", msg);
        }
        return ExitCode::from(2);
    }

    // Resolve the `-t` selection before doing any work: a name that matches nothing, or a
    // selection that leaves nothing to run, is an error rather than a green run of zero tests.
    let selected_tests = match cmd.tests.as_deref() {
        Some(requested) => {
            let (selected, unmatched) = resolve_selection(requested, &test_cases);
            if !unmatched.is_empty() {
                let msg = format!(
                    "No test matches: {}. Run 'panoramic list' to see the tests in scope for subject OS {}.",
                    unmatched.join(", "),
                    cmd.subject_os
                );
                if use_tui {
                    eprintln!("{}", msg);
                } else {
                    error!("{}", msg);
                }
                return ExitCode::from(EXIT_NO_TESTS_SELECTED);
            }
            if selected.is_empty() {
                let msg = "No tests selected. Drop -t, or name at least one test.";
                if use_tui {
                    eprintln!("{}", msg);
                } else {
                    error!("{}", msg);
                }
                return ExitCode::from(EXIT_NO_TESTS_SELECTED);
            }
            Some(selected)
        }
        None => None,
    };
    // Register only the selected tests so the runner and `run.json` share one selection.
    let test_cases: Vec<Box<dyn test::Test>> = match selected_tests {
        Some(names) => test_cases.into_iter().filter(|t| names.contains(&t.name())).collect(),
        None => test_cases,
    };

    // Read the revision before the run writes files, which can be inside the checkout.
    let checkout = cmd.test_dirs.first().map_or(Path::new("."), |dir| dir.as_path());
    let revision = revision::resolve(cmd.revision.as_deref(), cmd.ci_commit_sha.as_deref(), checkout).await;

    // Create log directory.
    let log_dir = match cmd
        .log_dir()
        .and_then(|log_dir| std::path::absolute(log_dir).map_err(|e| e.to_string()))
    {
        Ok(path) => path,
        Err(e) => {
            if use_tui {
                eprintln!("Failed to resolve log directory: {}", e);
            } else {
                error!("Failed to resolve log directory: {}", e);
            }
            return ExitCode::from(2);
        }
    };
    if let Err(e) = std::fs::create_dir_all(&log_dir) {
        if use_tui {
            eprintln!("Failed to create log directory: {}", e);
        } else {
            error!("Failed to create log directory: {}", e);
        }
        return ExitCode::from(2);
    }

    // Install interrupt handlers before starting background work, which includes the kind setup of the checks.
    let mut interrupts = Interrupts::install();

    // Once, before the first case and outside any case's timeout: what the selected participant cases need.
    let cases: Vec<&ParticipantCase> = test_cases.iter().filter_map(|test| test.participant_case()).collect();
    // Created before the checks, so the display shows the progress of the kind setup they run.
    let (tx, rx) = create_event_channel();
    let kind = participant_case::KindSetup {
        cluster: cmd.kind_cluster_name.clone(),
        timeout: cmd.kind_setup_timeout,
        events: tx.clone(),
    };
    let mut kind_state = KindState::default();
    let checked = tokio::select! {
        biased;

        Some(source) = interrupts.recv() => {
            Err(vec![format!("Received {} during the checks before the first case.", source)])
        }
        checked = participant_case::check_before_the_first_case(&cases, kind, &mut kind_state) => checked,
    };
    let settings = match checked {
        Ok(backends) => RunnerSettings { backends },
        Err(errors) => {
            for e in errors {
                if use_tui {
                    eprintln!("{}", e);
                } else {
                    error!("{}", e);
                }
            }
            if participant_case::uses_pods(cases.iter().filter_map(|case| case.plan(None).ok())) {
                let teardown = tear_down_unused_kind(kind_state, &cmd.kind_cluster_name, cmd.no_delete_kind_cluster);
                tokio::select! {
                    biased;

                    Some(source) = interrupts.recv() => warn!(
                        "Received {}; abandoned kind cluster teardown. If cluster '{}' is still running, delete it \
                         with 'kind delete cluster --name {}'.",
                        source, cmd.kind_cluster_name, cmd.kind_cluster_name
                    ),
                    () = teardown => {}
                }
            }
            return ExitCode::from(EXIT_HARNESS_ERROR);
        }
    };

    let mut report = RunReport::new(
        revision,
        cmd.test_dirs.clone(),
        participant_case::runtime_of(cmd.subject_os).to_string(),
        cmd.parallelism.get(),
        host_slots.get(),
        log_dir.clone(),
        test_cases.iter().map(|t| t.name()).collect(),
    );
    report.set = set;
    let mut collector = RunCollector::start(report, cmd.fail_fast);

    // Inject runtime config and build the test registry.
    let mut registry = Runner::new(log_dir.clone(), settings);
    for tc in test_cases {
        registry.register(tc).expect("failure to register test");
    }

    // The consume loop cancels this on the first interrupt.
    let cancel_all = CancellationToken::new();

    // Build run args.
    let args = runner::RunArgs::new(cancel_all.clone(), tx)
        .with_parallelism(cmd.parallelism)
        .with_host_slots(host_slots)
        .with_fail_fast(cmd.fail_fast);

    // Spawn the test runner task (same code path for both modes).
    let runner_handle = tokio::spawn(async move { registry.run_tests(args).await });

    let mut display_error = None;
    let display = if use_tui {
        match tui::Tui::new(&log_dir) {
            Ok(tui) => Some(RunDisplay::Tui(tui)),
            Err(e) => {
                display_error = Some(e);
                None
            }
        }
    } else {
        info!(
            "Starting test run with parallelism of {} and {} host slot(s)...",
            cmd.parallelism, host_slots
        );
        info!("Logs will be written to '{}'.", log_dir.display());
        if cmd.fail_fast {
            info!("Fail-fast mode enabled; will stop on first failure.");
        }
        Some(RunDisplay::Plain(Reporter::new(
            cmd.output,
            cmd.verbose,
            Some(log_dir.clone()),
        )))
    };

    let consumed = consume_run(rx, runner_handle, &mut collector, display, &mut interrupts, &cancel_all).await;
    let display_error = display_error.or(consumed.display_error);
    if let Some(e) = &display_error {
        eprintln!("The TUI failed: {}", e);
    }

    // Tear down the kind cluster unless the caller asked to keep it.
    if let KindState::Ready(lifecycle) = kind_state {
        // The TUI has shut down by now, so its notices go to stderr directly.
        let notice = |message: String| {
            if use_tui {
                eprintln!("{}", message);
            } else {
                warn!("{}", message);
            }
        };
        let cluster_name = &cmd.kind_cluster_name;

        if consumed.end == RunEnd::Abandoned {
            notice(format!(
                "Skipping kind cluster teardown after a second interrupt. Cluster '{}' may still be running; \
                 delete it with 'kind delete cluster --name {}'.",
                cluster_name, cluster_name
            ));
        } else if cmd.no_delete_kind_cluster {
            info!(
                "Skipping kind cluster teardown (--no-delete-kind-cluster). \
                 Cluster '{}' is still running.",
                cluster_name
            );
        } else if let Some(source) = run_teardown(lifecycle.teardown(), &mut collector, &mut interrupts).await {
            notice(format!(
                "Received {}; abandoned kind cluster teardown. A 'kind delete' already started may still \
                 finish. If cluster '{}' is still running, delete it with 'kind delete cluster --name {}'.",
                source, cluster_name, cluster_name
            ));
        }
    }

    // Print after teardown so the report includes an interrupt during teardown.
    let mut json_output_failed = false;
    if matches!(cmd.output, OutputFormat::Json) {
        match serde_json::to_string_pretty(collector.report()) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                error!("Failed to serialize the machine-readable run report: {}", e);
                json_output_failed = true;
            }
        }
    }

    // Report output failures as harness errors, even when the tests passed.
    if json_output_failed || display_error.is_some() {
        return ExitCode::from(EXIT_HARNESS_ERROR);
    }

    collector::exit_code(collector.report())
}

/// Removes the kind cluster of a run that stopped at the checks before its first case, as a finished run would, or says
/// that setup may have left one.
async fn tear_down_unused_kind(state: KindState, cluster_name: &str, keep: bool) {
    match state {
        KindState::NotStarted => {}
        KindState::Ready(_) if keep => info!(
            "Skipping kind cluster teardown (--no-delete-kind-cluster). Cluster '{}' is still running.",
            cluster_name
        ),
        KindState::Ready(lifecycle) => lifecycle.teardown().await,
        KindState::Started => warn!(
            "Kind cluster setup did not complete successfully. A kind cluster named '{}' may still be running; run \
             'kind delete cluster --name {}' to clean it up.",
            cluster_name, cluster_name
        ),
    }
}

async fn list_tests(cmd: cli::ListCommand) -> ExitCode {
    if cmd.test_dirs.is_empty() {
        error!("No test directories specified. Use -d <path> to specify one or more directories.");
        return ExitCode::from(2);
    }

    if !cmd.json {
        let dirs_str: Vec<_> = cmd.test_dirs.iter().map(|d| d.display().to_string()).collect();
        info!("Discovering test cases from: {}...", dirs_str.join(", "));
    }

    let mut test_cases =
        match participant_case::discover(&cmd.test_dirs, cmd.subject_os, &BTreeMap::new(), NonZeroUsize::MIN) {
            Ok(tests) => tests,
            Err(e) => {
                error!("Failed to discover tests: {}", e);
                return ExitCode::from(2);
            }
        };
    // A case that does not declare the subject OS has no row for it.
    test_cases.retain(|test| test.participant_case().is_none_or(|case| case.plan(None).is_ok()));

    if cmd.json {
        let mut test_map = BTreeMap::new();
        for test in &test_cases {
            test_map.insert(
                test.name(),
                serde_json::json!({
                    "suite": test.suite(),
                    "runtime": test.runtime(),
                    "timeout": test.timeout(),
                }),
            );
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&test_map).expect("Unable to serialize a map of the tests")
        )
    } else {
        if test_cases.is_empty() {
            info!("No test cases found.");
            return ExitCode::SUCCESS;
        }

        info!("Discovered {} test case(s).", test_cases.len());

        println!();
        println!("Available tests ({}):", test_cases.len());
        println!();

        for test_case in &test_cases {
            println!("  {}", test_case.name());
            if let Some(description) = test_case.description() {
                println!("    {}", description);
            }
            println!("    Timeout: {:?}", test_case.timeout());
            println!();
        }
    }
    ExitCode::SUCCESS
}

/// The participant types and steps a participant case may name.
fn registry() -> Registry {
    let mut registry = Registry::default();
    participants::register(&mut registry);
    steps::register(&mut registry);
    registry
}

/// Loads a participant case and plans it for every OS it declares, with the run's replacements `set`.
#[cfg(test)]
fn load_and_plan(dir: &Path, set: &BTreeMap<String, String>) -> Result<BTreeMap<Os, CasePlan>, Vec<CaseError>> {
    let registry = registry();
    let case = case::load(dir, &registry)?;
    plan::plan_all(&case, &registry, set)
}

/// Loads a participant case and plans it for every OS it declares, with the run's replacements `set`, and plans `os`
/// in host `slot`.
fn load_and_plan_in(
    dir: &Path, set: &BTreeMap<String, String>, os: Os, slot: &HostSlot,
) -> Result<BTreeMap<Os, CasePlan>, Vec<CaseError>> {
    let registry = registry();
    let case = case::load(dir, &registry)?;
    let mut plans = plan::plan_all(&case, &registry, set)?;
    // As in discovery, only a plan with host processes is planned again for another host slot.
    let planned_slot = plans.get(&os).and_then(|plan| plan.host_slot.as_ref());
    if planned_slot.is_some_and(|planned| planned != slot) {
        plans.insert(os, plan::plan_in(&case, os, &registry, set, slot)?);
    }
    Ok(plans)
}

fn plan_case(cmd: cli::PlanCommand) -> ExitCode {
    let planned = participant_case::replacements(&cmd.set)
        .map_err(|e| vec![e])
        .and_then(|set| {
            let plans = load_and_plan_in(&cmd.case_dir, &set, cmd.subject_os, &cmd.host_slot)
                .map_err(|errors| errors.iter().map(ToString::to_string).collect::<Vec<_>>())?;
            let references = participant_case::references(plans.values());
            let unused: Vec<String> = set
                .keys()
                .filter(|name| !references.contains(*name))
                .map(|name| format!("--set names '{}', which the case does not use.", name))
                .collect();
            if unused.is_empty() {
                Ok(plans)
            } else {
                Err(unused)
            }
        });
    let plans = match planned {
        Ok(plans) => plans,
        Err(errors) => {
            for error in errors {
                eprintln!("{}", error);
            }
            return ExitCode::from(EXIT_HARNESS_ERROR);
        }
    };
    let Some(plan) = plans.get(&cmd.subject_os) else {
        eprintln!(
            "The case does not declare subject OS {}, so a run skips it. It declares: {}.",
            cmd.subject_os,
            plans.keys().map(ToString::to_string).collect::<Vec<_>>().join(", ")
        );
        return ExitCode::from(EXIT_NO_TESTS_SELECTED);
    };
    if cmd.text {
        print!("{}", plan);
    } else {
        match serde_json::to_string_pretty(plan) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("Failed to serialize the plan: {}", e);
                return ExitCode::from(EXIT_HARNESS_ERROR);
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::backend::MAX_HOST_SLOTS;

    fn testdata(path: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata").join(path)
    }

    fn case_dirs(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut dirs: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        dirs
    }

    #[test]
    fn every_bad_case_is_rejected_for_its_subject_os_with_its_message() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Expected {
            subject_os: Os,
            error: String,
        }

        let dir = testdata("bad");
        let expected: BTreeMap<String, Expected> =
            serde_saphyr::from_str(&std::fs::read_to_string(dir.join("expected.yaml")).unwrap()).unwrap();
        let cases: Vec<String> = case_dirs(&dir)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(cases, expected.keys().cloned().collect::<Vec<_>>());

        let mut failures = Vec::new();
        for (name, expected) in &expected {
            let errors = match load_and_plan(&dir.join(name), &BTreeMap::new()) {
                Ok(_) => {
                    failures.push(format!("{}: planned without an error", name));
                    continue;
                }
                Err(errors) => errors,
            };
            let found = errors.iter().any(|error| {
                error.subject_os.is_none_or(|os| os == expected.subject_os)
                    && error.to_string().contains(&expected.error)
            });
            if !found {
                let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
                failures.push(format!(
                    "{}: no error for {} holds '{}':\n  {}",
                    name,
                    expected.subject_os,
                    expected.error,
                    errors.join("\n  ")
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn example_cases_plan_for_every_os_they_declare() {
        for dir in case_dirs(&testdata("examples")) {
            let plans = load_and_plan(&dir, &BTreeMap::new()).unwrap_or_else(|errors| {
                let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
                panic!("{}", errors.join("\n"))
            });
            assert!(!plans.is_empty(), "{} planned for no OS", dir.display());
        }
    }

    /// The directory of each case of the integration and correctness suites.
    fn real_case_dirs() -> Vec<std::path::PathBuf> {
        let cases = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../test");
        ["integration", "correctness"]
            .into_iter()
            .flat_map(|suite| case_dirs(&cases.join(suite).join("cases")))
            // A directory with no case file holds files that cases share.
            .filter(|dir| dir.join(case::CASE_FILE).exists())
            .collect()
    }

    #[test]
    fn every_real_participant_case_plans_for_every_os_it_declares() {
        let mut failures = Vec::new();
        for dir in real_case_dirs() {
            if let Err(errors) = load_and_plan(&dir, &BTreeMap::new()) {
                failures.extend(errors.iter().map(ToString::to_string));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn every_real_participant_case_plans_in_the_last_host_slot() {
        // The last slot moves each port the furthest and has the longest state directory.
        let slot = HostSlot::numbered(MAX_HOST_SLOTS - 1).unwrap();
        let registry = registry();
        let mut failures = Vec::new();
        let mut with_host_processes = 0;
        for dir in real_case_dirs() {
            let case = match case::load(&dir, &registry) {
                Ok(case) => case,
                Err(errors) => {
                    failures.extend(errors.iter().map(ToString::to_string));
                    continue;
                }
            };
            for &os in &case.subject_os {
                match plan::plan_in(&case, os, &registry, &BTreeMap::new(), &slot) {
                    Ok(plan) => with_host_processes += usize::from(plan.host_slot.is_some()),
                    Err(errors) => failures.extend(errors.iter().map(ToString::to_string)),
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert!(with_host_processes > 0, "no real case runs host processes");
    }

    #[test]
    fn plan_plans_only_the_selected_os_in_the_host_slot() {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(case::CASE_FILE),
            r#"
timeout: 1m
subject_os: [linux, macos]
participants:
  app:
    subject: true
    realization: {enclosure: host-process-group}
    programs:
      - {name: main, path: sh}
procedure: []
"#,
        )
        .unwrap();

        let slot = HostSlot::numbered(3).unwrap();
        let plans = load_and_plan_in(&dir, &BTreeMap::new(), Os::Linux, &slot).unwrap_or_else(|errors| {
            let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
            panic!("{}", errors.join("\n"))
        });
        let slots: Vec<(Os, Option<usize>)> = plans
            .iter()
            .map(|(os, plan)| (*os, plan.host_slot.as_ref().map(|slot| slot.index)))
            .collect();
        assert_eq!(slots, [(Os::Linux, Some(3)), (Os::Macos, Some(0))]);
    }

    #[test]
    fn two_plans_of_one_example_serialize_to_the_same_json() {
        for dir in case_dirs(&testdata("examples")) {
            let dump = || serde_json::to_string_pretty(&load_and_plan(&dir, &BTreeMap::new()).unwrap()).unwrap();
            assert_eq!(dump(), dump(), "{}", dir.display());
        }
    }

    #[test]
    fn log_level_scopes_the_selected_level_to_first_party_crates() {
        let directives = parse_filter_directives(&LogLevel::Debug.filter_directives())
            .expect("valid directives")
            .to_string();

        // Parsing reorders directives, so check membership rather than the whole string.
        assert!(
            directives.contains("panoramic=debug"),
            "directives were '{}'",
            directives
        );
        assert!(directives.contains("airlock=debug"), "directives were '{}'", directives);
        assert!(directives.contains("off"), "directives were '{}'", directives);
        assert!(!directives.contains("hyper"), "directives were '{}'", directives);
    }

    #[test]
    fn selection_reports_names_that_match_nothing() {
        let discovered: Vec<Box<dyn test::Test>> = Vec::new();
        let (selected, unmatched) = resolve_selection("no-such-test", &discovered);
        assert!(selected.is_empty());
        assert_eq!(unmatched, vec!["no-such-test".to_string()]);

        // An empty or whitespace-only selection matches nothing and names nothing, which the caller
        // treats as "no test selected" rather than a green run.
        let (selected, unmatched) = resolve_selection(" , ", &discovered);
        assert!(selected.is_empty());
        assert!(unmatched.is_empty());
    }
}
