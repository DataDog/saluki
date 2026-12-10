use std::{
    alloc::{GlobalAlloc, Layout, System},
    env,
    hint::black_box,
    process::ExitCode,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    time::Instant,
};

use fitness_bench::{fixtures, Engine, Fixture};
use serde_json::json;

struct CountingAllocator;
static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if COUNTING.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

fn verify(fixture: &Fixture) -> Result<(), String> {
    let candidate = go_regex::Regex::new(&fixture.pattern).map_err(|err| err.to_string())?;
    let incumbent = regex::Regex::new(&fixture.pattern).map_err(|err| err.to_string())?;
    let template = fixture.replacement.unwrap_or("[${0}]");
    for (index, input) in fixture.inputs.iter().enumerate() {
        let matched = candidate.is_match(input);
        let span = candidate.find(input).map(|m| m.range());
        let candidate_spans: Vec<Vec<_>> = candidate
            .captures_iter(input)
            .map(|captures| captures.iter().map(|m| m.map(|m| m.range())).collect())
            .collect();
        let incumbent_spans: Vec<Vec<_>> = incumbent
            .captures_iter(input)
            .map(|captures| captures.iter().map(|m| m.map(|m| m.range())).collect())
            .collect();
        if matched != fixture.expected_match
            || matched != incumbent.is_match(input)
            || span != incumbent.find(input).map(|m| m.range())
            || matched != span.is_some()
            || candidate_spans != incumbent_spans
            || candidate.replace_all(input, template) != incumbent.replace_all(input, template)
        {
            return Err(format!("output mismatch for {} input {index}", fixture.name));
        }
    }
    Ok(())
}

fn measure(
    fixture: &Fixture, iters: usize, calibrate: bool, check_alloc: bool, mut operation: impl FnMut(&str),
) -> Result<(), String> {
    for input in &fixture.inputs {
        operation(black_box(input));
    }
    let start = calibrate.then(Instant::now);
    if check_alloc {
        COUNTING.store(true, Relaxed);
    }
    // Alternate through the entire input set on every pass. The same setup
    // and warmup run in zero-iteration control processes.
    for _ in 0..(iters / fixture.inputs.len()) {
        for input in &fixture.inputs {
            operation(black_box(input));
        }
    }
    if check_alloc {
        COUNTING.store(false, Relaxed);
        let allocations = ALLOCS.load(Relaxed);
        println!("{}", json!({"allocations": allocations, "operations": iters}));
        if allocations != 0 {
            return Err(format!(
                "{}: warmed is_match incurred {allocations} allocation calls in {iters} operations",
                fixture.name
            ));
        }
    }
    if let Some(start) = start {
        println!("{}", start.elapsed().as_nanos());
    }
    Ok(())
}

const USAGE: &str = "bench_driver --list | --verify [--fixture NAME] | \
    --engine candidate|incumbent --fixture NAME [--iters N] [--setup-only|--calibrate|--check-zero-alloc]";

fn run() -> Result<(), String> {
    let (mut name, mut engine, mut iters) = (None, None, None);
    let (mut setup_only, mut verify_only, mut list, mut calibrate, mut check_alloc) =
        (false, false, false, false, false);
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fixture" => name = Some(args.next().ok_or("--fixture requires NAME")?),
            "--engine" => {
                engine = Some(
                    args.next()
                        .ok_or("--engine requires candidate or incumbent")?
                        .parse::<Engine>()?,
                )
            }
            "--iters" => {
                iters = Some(
                    args.next()
                        .ok_or("--iters requires N")?
                        .parse::<usize>()
                        .map_err(|err| err.to_string())?,
                )
            }
            "--setup-only" => setup_only = true,
            "--verify" => verify_only = true,
            "--list" => list = true,
            "--calibrate" => calibrate = true,
            "--check-zero-alloc" => check_alloc = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
        }
    }
    let all = fixtures();
    if list {
        let metadata: Vec<_> = all
            .iter()
            .map(|fixture| {
                json!({
                    "name": fixture.name, "input_count": fixture.inputs.len(),
                    "pattern_bytes": fixture.pattern.len(), "input_bytes": fixture.inputs[0].len(),
                    "operation": if fixture.replacement.is_some() { "replace_all" } else { "is_match" },
                })
            })
            .collect();
        println!("{}", json!(metadata));
        return Ok(());
    }
    let fixture = name
        .as_deref()
        .map(|name| {
            all.iter()
                .find(|fixture| fixture.name == name)
                .ok_or_else(|| format!("unknown fixture {name:?}; use --list"))
        })
        .transpose()?;
    if verify_only {
        for fixture in all
            .iter()
            .filter(|current| fixture.is_none_or(|fixture| fixture.name == current.name))
        {
            verify(fixture).map_err(|err| format!("{}: {err}", fixture.name))?;
        }
        return Ok(());
    }
    let fixture = fixture.ok_or("--fixture required")?;
    let iters = if setup_only {
        0
    } else {
        iters.unwrap_or(fixture.inputs.len() * 64)
    };
    if iters % fixture.inputs.len() != 0 || (!setup_only && iters == 0) {
        return Err(format!(
            "--iters must be a positive multiple of {} (or use --setup-only)",
            fixture.inputs.len()
        ));
    }
    if check_alloc && (fixture.replacement.is_some() || setup_only || calibrate) {
        return Err("--check-zero-alloc needs an is_match workload with measured operations".into());
    }
    let engine = engine.ok_or("--engine required")?;
    match engine {
        Engine::Candidate => {
            let re = go_regex::Regex::new(&fixture.pattern).map_err(|err| err.to_string())?;
            if let Some(template) = fixture.replacement {
                measure(fixture, iters, calibrate, check_alloc, |input| {
                    black_box(re.replace_all(input, template));
                })
            } else {
                measure(fixture, iters, calibrate, check_alloc, |input| {
                    black_box(re.is_match(input));
                })
            }
        }
        Engine::Incumbent => {
            let re = regex::Regex::new(&fixture.pattern).map_err(|err| err.to_string())?;
            if let Some(template) = fixture.replacement {
                measure(fixture, iters, calibrate, check_alloc, |input| {
                    black_box(re.replace_all(input, template));
                })
            } else {
                measure(fixture, iters, calibrate, check_alloc, |input| {
                    black_box(re.is_match(input));
                })
            }
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("bench_driver: {err}");
            ExitCode::FAILURE
        }
    }
}
