#![expect(dead_code, reason = "each test binary uses a different subset of these helpers")]

use datadog_protos::metrics::Dogsketch;
use ddsketch::DDSketch;
use libtest_mimic::{Arguments, Failed, Trial};
use rand::SeedableRng;
use rand_distr::{Distribution, Pareto};

/// Runs `test` as the only test of the binary, on the main thread.
///
/// With one test thread, `libtest-mimic` starts no worker thread, and it prints the result after the test returns.
pub fn run_allocation_test(name: &'static str, test: fn() -> Result<(), Failed>) -> ! {
    let mut args = Arguments::from_args();
    args.test_threads = Some(1);
    libtest_mimic::run(&args, vec![Trial::test(name, test)]).exit()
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
