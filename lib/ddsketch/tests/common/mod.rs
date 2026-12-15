#![allow(dead_code)]

use datadog_protos::metrics::Dogsketch;
use ddsketch::DDSketch;
use rand::SeedableRng;
use rand_distr::{Distribution, Pareto};

/// Runs an allocation test from the `main` function of a test binary without the libtest harness.
///
/// The global allocator counts the allocations of all threads. The libtest harness runs a test on a second thread,
/// and the main thread of the harness allocates while the test runs. Without the harness, the test runs on the main
/// thread, and only the code under test allocates while the profiler runs.
///
/// cargo-nextest lists the tests of a binary with `--list --format terse`, and runs one test with `--exact <name>`.
/// This function implements that protocol for the single test `name`, so that `make test` runs the test.
pub fn run_allocation_test(name: &str, test: impl FnOnce()) {
    // These libtest options take a value in the next argument. The value isn't a test name filter.
    const OPTIONS_WITH_VALUE: &[&str] = &["--format", "--skip", "--test-threads", "--color", "--logfile", "-Z"];

    let (list, run) = {
        let mut list = false;
        let mut ignored = false;
        let mut exact = false;
        let mut filters = Vec::new();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--list" => list = true,
                "--ignored" => ignored = true,
                "--exact" => exact = true,
                option if OPTIONS_WITH_VALUE.contains(&option) => {
                    args.next();
                }
                option if option.starts_with('-') => {}
                _ => filters.push(arg),
            }
        }

        let selected = filters.is_empty()
            || filters.iter().any(|filter| {
                if exact {
                    filter == name
                } else {
                    name.contains(filter.as_str())
                }
            });

        // The test isn't ignored, so it doesn't run when only ignored tests are selected.
        (list, selected && !ignored)
    };

    if list {
        if run {
            println!("{name}: test");
        }
    } else if run {
        test();
    }
}

pub fn insert_single_and_serialize(ns: &[f64]) {
    let mut sketch = DDSketch::default();
    for i in ns {
        sketch.insert(*i);
    }

    let mut dogsketch = Dogsketch::new();
    sketch.merge_to_dogsketch(&mut dogsketch);
}

pub fn insert_many_and_serialize(ns: &[f64]) {
    let mut sketch = DDSketch::default();
    sketch.insert_many(ns);

    let mut dogsketch = Dogsketch::new();
    sketch.merge_to_dogsketch(&mut dogsketch);
}

pub fn make_points(size: usize) -> Vec<f64> {
    // Generate a set of samples that roughly correspond to the latency of a
    // typical web service, in microseconds, with a gamma distribution: big hump
    // at the beginning with a long tail.  We limit this so the samples
    // represent latencies that bottom out at 15 milliseconds and tail off all
    // the way up to 10 seconds.
    let distribution = Pareto::new(1.0, 1.0).expect("pareto distribution should be valid");
    let seed = 0xC0FFEE;

    let mut rng = rand::rngs::SmallRng::seed_from_u64(seed);
    distribution
        .sample_iter(&mut rng)
        // Scale by 10,000 to get microseconds.
        .map(|n| n * 10_000.0)
        .filter(|n| *n > 15_000.0 && *n < 10_000_000.0)
        .take(size)
        .collect::<Vec<_>>()
}
