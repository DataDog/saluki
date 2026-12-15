#![allow(dead_code)]

use datadog_protos::metrics::Dogsketch;
use ddsketch::DDSketch;
use rand::SeedableRng;
use rand_distr::{Distribution, Pareto};

/// Runs an allocation test from the `main` function of a test binary without the libtest harness.
///
/// The global allocator counts the allocations of all threads. The libtest harness runs a test on a second thread,
/// and the main thread of the harness allocates while the test runs. `libtest-mimic` gives the binary the libtest
/// command line, which cargo-nextest uses to list and run the test. With one test thread, `libtest-mimic` runs the test
/// on the main thread, so only the code under test allocates while the profiler runs.
pub fn run_allocation_test(name: &str, test: impl FnOnce() + Send + 'static) {
    let mut args = libtest_mimic::Arguments::from_args();
    args.test_threads = Some(1);

    let trial = libtest_mimic::Trial::test(name, move || {
        test();
        Ok(())
    });
    libtest_mimic::run(&args, vec![trial]).exit();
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
