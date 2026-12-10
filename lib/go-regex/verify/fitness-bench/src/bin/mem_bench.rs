use std::borrow::Cow;
use std::fmt::Display;
use std::hint::black_box;
use std::str::FromStr;
use std::sync::Barrier;
#[cfg(feature = "production-allocator")]
use std::time::Instant;

use fitness_bench::{fixtures, Engine, Fixture};
use serde_json::{json, Value};

#[cfg(feature = "production-allocator")]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(not(feature = "production-allocator"))]
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicIsize, Ordering};

    static LIVE: AtomicIsize = AtomicIsize::new(0);
    static PEAK: AtomicIsize = AtomicIsize::new(0);

    pub struct CountingSystem;

    fn update(delta: isize) {
        let live = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
        if delta > 0 {
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
    }

    // SAFETY: Each operation passes its pointer and layout unchanged to `System`; accounting uses atomics only.
    unsafe impl GlobalAlloc for CountingSystem {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                update(layout.size() as isize);
            }
            ptr
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() {
                update(layout.size() as isize);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
            update(-(layout.size() as isize));
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let new_ptr = unsafe { System.realloc(ptr, layout, size) };
            if !new_ptr.is_null() {
                update(size as isize - layout.size() as isize);
            }
            new_ptr
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingSystem = CountingSystem;

    pub fn live() -> isize {
        LIVE.load(Ordering::Relaxed)
    }

    pub fn reset_peak() {
        PEAK.store(live(), Ordering::Relaxed);
    }

    pub fn peak() -> isize {
        PEAK.load(Ordering::Relaxed)
    }
}

const HELP: &str = "\
Usage: mem_bench --mode <preflight|heap|cold|drop|warm> [--engine candidate|incumbent] --rules <1|100|1000> [--workers <1|8>]

Modes are separate fresh processes in run_memory.py. `preflight` checks both engines outside measured processes. `heap`
uses the counting System allocator; `cold`, `drop`, and `warm` use the unwrapped production Jemalloc allocator.

Worker ownership: the main thread compiles each selected rule once, then workers borrow the immutable compiled rule
array; no worker recompiles or clones the rule set. The candidate's matcher scratch is thread-local per worker. The
incumbent regex engine shares compiled regexes and manages its search caches internally. The rule sequence starts
at miss_long_diverse32 and cycles through the fixtures; no extra programs are compiled for cache warming.
Samples are taken while all worker threads and their warmed matcher state remain alive.

The default run_memory.py profile uses both engines, all rule counts, and both worker counts. Its --rules/--workers
flags narrow only the requested dimensions; omitting them never silently selects a reduced profile.";

#[derive(Clone, Copy)]
enum Mode {
    Preflight,
    Heap,
    Cold,
    Drop,
    Warm,
}

struct Options {
    mode: Mode,
    engine: Option<Engine>,
    rules: usize,
    workers: usize,
}

fn usage_error(message: &str) -> ! {
    eprintln!("{message}\n\n{HELP}");
    std::process::exit(2);
}

fn parse_value<T>(flag: &str, value: &str) -> T
where
    T: FromStr,
    T::Err: Display,
{
    value
        .parse()
        .unwrap_or_else(|error| usage_error(&format!("invalid {flag} {value:?}: {error}")))
}

fn parse_options() -> Options {
    let mut mode = None;
    let mut engine = None;
    let mut rules = None;
    let mut workers = 1;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = |args: &mut std::iter::Skip<std::env::Args>, flag: &str| {
            args.next()
                .unwrap_or_else(|| usage_error(&format!("missing value for {flag}")))
        };
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{HELP}");
                std::process::exit(0);
            }
            "--mode" => {
                mode = Some(match value(&mut args, "--mode").as_str() {
                    "preflight" => Mode::Preflight,
                    "heap" => Mode::Heap,
                    "cold" => Mode::Cold,
                    "drop" => Mode::Drop,
                    "warm" => Mode::Warm,
                    other => usage_error(&format!("unknown mode {other:?}")),
                });
            }
            "--engine" => {
                let raw = value(&mut args, "--engine");
                engine = Some(parse_value("--engine", &raw));
            }
            "--rules" => rules = Some(parse_value("--rules", &value(&mut args, "--rules"))),
            "--workers" => workers = parse_value("--workers", &value(&mut args, "--workers")),
            other => usage_error(&format!("unknown argument {other:?}")),
        }
    }
    let mode = mode.unwrap_or_else(|| usage_error("--mode is required"));
    let rules = rules.unwrap_or_else(|| usage_error("--rules is required"));
    if !matches!(rules, 1 | 100 | 1000) {
        usage_error("--rules must be 1, 100, or 1000");
    }
    if !matches!(workers, 1 | 8) {
        usage_error("--workers must be 1 or 8");
    }
    if !matches!(mode, Mode::Preflight) && engine.is_none() {
        usage_error("--engine is required except in preflight mode");
    }
    Options {
        mode,
        engine,
        rules,
        workers,
    }
}

#[derive(Clone)]
enum Program {
    Candidate(go_regex::Regex),
    Incumbent(regex::Regex),
}

impl Program {
    fn compile(engine: Engine, pattern: &str) -> Self {
        match engine {
            Engine::Candidate => Self::Candidate(
                go_regex::Regex::new(pattern).unwrap_or_else(|error| panic!("candidate rejected {pattern:?}: {error}")),
            ),
            Engine::Incumbent => Self::Incumbent(
                regex::Regex::new(pattern).unwrap_or_else(|error| panic!("incumbent rejected {pattern:?}: {error}")),
            ),
        }
    }

    fn is_match(&self, input: &str) -> bool {
        match self {
            Self::Candidate(regex) => regex.is_match(input),
            Self::Incumbent(regex) => regex.is_match(input),
        }
    }

    fn replace_all<'h>(&self, input: &'h str, replacement: &str) -> Cow<'h, str> {
        match self {
            Self::Candidate(regex) => regex.replace_all(input, replacement),
            Self::Incumbent(regex) => regex.replace_all(input, replacement),
        }
    }
}

struct CompiledRule {
    fixture_index: usize,
    program: Program,
}

fn selected_fixture_indices(fixtures: &[Fixture], rule_count: usize) -> Vec<usize> {
    let start = fixtures
        .iter()
        .position(|fixture| fixture.name == "miss_long_diverse32")
        .unwrap();
    (start..start + rule_count)
        .map(|index| index % fixtures.len())
        .collect()
}

fn compile_rules(engine: Engine, fixture_indices: &[usize], fixtures: &[Fixture]) -> Vec<CompiledRule> {
    fixture_indices
        .iter()
        .map(|&fixture_index| CompiledRule {
            fixture_index,
            program: Program::compile(engine, &fixtures[fixture_index].pattern),
        })
        .collect()
}

fn exercise_rule(rule: &CompiledRule, fixtures: &[Fixture]) -> u64 {
    let fixture = &fixtures[rule.fixture_index];
    let mut digest = 0_u64;
    for input in &fixture.inputs {
        digest = digest.wrapping_add(u64::from(black_box(rule.program.is_match(input))));
        if let Some(replacement) = fixture.replacement {
            digest = digest.wrapping_add(black_box(rule.program.replace_all(input, replacement)).len() as u64);
        }
    }
    black_box(digest)
}

fn exercise_worker(rules: &[CompiledRule], fixtures: &[Fixture]) -> u64 {
    let digest = rules
        .iter()
        .fold(0_u64, |sum, rule| sum.wrapping_add(exercise_rule(rule, fixtures)));
    black_box(digest)
}

fn run_workers<B, T>(
    workers: usize, task: impl Fn() + Sync, before: impl FnOnce() -> B, sample: impl FnOnce() -> T,
) -> (B, T) {
    let begin = Barrier::new(workers + 1);
    let finished = Barrier::new(workers + 1);
    let hold = Barrier::new(workers + 1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                begin.wait();
                begin.wait();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&task));
                finished.wait();
                hold.wait();
                if let Err(payload) = result {
                    std::panic::resume_unwind(payload);
                }
            });
        }
        begin.wait();
        let before = before();
        begin.wait();
        finished.wait();
        let sample = sample();
        hold.wait();
        (before, sample)
    })
}

fn preflight(fixtures: &[Fixture], rule_count: usize) -> Value {
    let mut checked_inputs = 0;
    let mut checked_fixtures = 0;
    for fixture in fixtures {
        let candidate = Program::compile(Engine::Candidate, &fixture.pattern);
        let incumbent = Program::compile(Engine::Incumbent, &fixture.pattern);
        for input in &fixture.inputs {
            let candidate_match = candidate.is_match(input);
            let incumbent_match = incumbent.is_match(input);
            assert_eq!(
                candidate_match, incumbent_match,
                "match parity failed for {} / {input:?}",
                fixture.name
            );
            assert_eq!(
                candidate_match, fixture.expected_match,
                "fixture expectation failed for {} / {input:?}",
                fixture.name
            );
            if let Some(replacement) = fixture.replacement {
                let candidate_output = candidate.replace_all(input, replacement);
                let incumbent_output = incumbent.replace_all(input, replacement);
                assert_eq!(
                    candidate_output, incumbent_output,
                    "replacement parity failed for {} / {input:?}",
                    fixture.name
                );
            }
            checked_inputs += 1;
        }
        checked_fixtures += 1;
    }
    json!({
        "type": "preflight",
        "rules": rule_count,
        "checked_fixtures": checked_fixtures,
        "checked_inputs": checked_inputs,
        "engines": ["candidate", "incumbent"],
        "status": "pass"
    })
}

fn engine_name(engine: Engine) -> String {
    engine.to_string()
}

#[cfg(feature = "production-allocator")]
fn cold(engine: Engine, rules: usize, workers: usize, fixture_indices: &[usize], fixtures: &[Fixture]) -> Value {
    let started = Instant::now();
    let compiled = compile_rules(engine, fixture_indices, fixtures);
    let compile_ns = started.elapsed().as_nanos();
    let first_input_task = || {
        let digest = compiled.iter().fold(0_u64, |sum, rule| {
            let input = &fixtures[rule.fixture_index].inputs[0];
            sum.wrapping_add(u64::from(black_box(rule.program.is_match(input))))
        });
        black_box(digest);
    };
    let (_, total_ns) = run_workers(workers, first_input_task, || (), || started.elapsed().as_nanos());
    json!({
        "type": "row",
        "mode": "cold",
        "engine": engine_name(engine),
        "allocator": "jemalloc-production",
        "rules": rules,
        "workers": workers,
        "compile_ns": compile_ns,
        "cold_compile_first_match_ns": total_ns,
        "first_match_and_worker_start_ns": total_ns.saturating_sub(compile_ns)
    })
}

#[cfg(feature = "production-allocator")]
fn compile_drop(
    engine: Engine, rules: usize, workers: usize, fixture_indices: &[usize], fixtures: &[Fixture],
) -> Value {
    let started = Instant::now();
    let compiled = compile_rules(engine, fixture_indices, fixtures);
    black_box(&compiled);
    drop(compiled);
    let elapsed_ns = started.elapsed().as_nanos();
    json!({
        "type": "row",
        "mode": "drop",
        "engine": engine_name(engine),
        "allocator": "jemalloc-production",
        "rules": rules,
        "workers": workers,
        "compile_drop_ns": elapsed_ns
    })
}
#[cfg(feature = "production-allocator")]
fn proc_sample() -> (u64, u64) {
    fn field_kib(status: &str, field: &str) -> u64 {
        status
            .lines()
            .find_map(|line| line.strip_prefix(field))
            .unwrap_or_else(|| panic!("missing {field} in /proc/self/status"))
            .split_ascii_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    (field_kib(&status, "VmRSS:"), field_kib(&status, "VmHWM:"))
}

#[cfg(feature = "production-allocator")]
fn warm_production(
    engine: Engine, rules_count: usize, workers: usize, fixture_indices: &[usize], fixtures: &[Fixture],
) -> Value {
    let baseline = proc_sample();
    let rules = compile_rules(engine, fixture_indices, fixtures);
    let compiled = proc_sample();
    let task = || {
        black_box(exercise_worker(&rules, fixtures));
    };
    let (workers_ready, warmed) = run_workers(workers, task, proc_sample, proc_sample);
    json!({
        "type": "row",
        "mode": "warm",
        "engine": engine_name(engine),
        "allocator": "jemalloc-production",
        "rules": rules_count,
        "workers": workers,
        "baseline_vmrss_kib": baseline.0,
        "baseline_vmhwm_kib": baseline.1,
        "compiled_vmrss_kib": compiled.0,
        "compiled_vmhwm_kib": compiled.1,
        "workers_ready_vmrss_kib": workers_ready.0,
        "workers_ready_vmhwm_kib": workers_ready.1,
        "warmed_vmrss_kib": warmed.0,
        "vmhwm_kib": warmed.1,
        "vmhwm_delta_kib": warmed.1.saturating_sub(baseline.1),
        "sampled_with_workers_alive": true
    })
}

#[cfg(not(feature = "production-allocator"))]
fn heap_measurement(
    engine: Engine, rules_count: usize, workers: usize, fixture_indices: &[usize], fixtures: &[Fixture],
) -> Value {
    let baseline = heap::live();
    heap::reset_peak();
    let rules = compile_rules(engine, fixture_indices, fixtures);
    let retained = heap::live() - baseline;
    let peak = heap::peak() - baseline;
    let task = || {
        black_box(exercise_worker(&rules, fixtures));
    };
    let (workers_ready, warmed) = run_workers(workers, task, heap::live, heap::live);
    let warmed_delta = warmed - workers_ready;
    let warmed_total = warmed - baseline;
    drop(rules);
    let after_drop = heap::live() - baseline;
    json!({
        "type": "row",
        "mode": "heap",
        "engine": engine_name(engine),
        "allocator": "counting-system",
        "rules": rules_count,
        "workers": workers,
        "peak_compile_heap_bytes": peak,
        "retained_compiled_heap_bytes": retained,
        "workers_ready_heap_bytes": workers_ready - baseline,
        "warmed_cache_heap_delta_bytes": warmed_delta,
        "warmed_heap_bytes": warmed_total,
        "heap_after_rule_drop_bytes": after_drop,
        "sampled_with_workers_alive": true
    })
}

fn main() {
    let options = parse_options();
    let fixtures = fixtures();
    let fixture_indices = selected_fixture_indices(&fixtures, options.rules);
    let output = match options.mode {
        Mode::Preflight => preflight(&fixtures, options.rules),
        Mode::Heap => {
            #[cfg(feature = "production-allocator")]
            usage_error("heap mode requires the default counting-allocator build");
            #[cfg(not(feature = "production-allocator"))]
            heap_measurement(
                options.engine.expect("engine required"),
                options.rules,
                options.workers,
                &fixture_indices,
                &fixtures,
            )
        }
        Mode::Cold => {
            #[cfg(not(feature = "production-allocator"))]
            usage_error("cold mode requires --features production-allocator");
            #[cfg(feature = "production-allocator")]
            cold(
                options.engine.expect("engine required"),
                options.rules,
                options.workers,
                &fixture_indices,
                &fixtures,
            )
        }
        Mode::Drop => {
            #[cfg(not(feature = "production-allocator"))]
            usage_error("drop mode requires --features production-allocator");
            #[cfg(feature = "production-allocator")]
            compile_drop(
                options.engine.expect("engine required"),
                options.rules,
                options.workers,
                &fixture_indices,
                &fixtures,
            )
        }
        Mode::Warm => {
            #[cfg(not(feature = "production-allocator"))]
            usage_error("warm mode requires --features production-allocator");
            #[cfg(feature = "production-allocator")]
            warm_production(
                options.engine.expect("engine required"),
                options.rules,
                options.workers,
                &fixture_indices,
                &fixtures,
            )
        }
    };
    println!("{output}");
}
