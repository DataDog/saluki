//! Allocation test for `Querier`.
//!
//! This is an integration test because the global allocator must be overridden to track all
//! allocations made, and doing so in normal unit tests could interfere with other tests.
//!
//! The binary is built with `harness = false` (see `Cargo.toml`) so that the libtest harness's
//! own runtime machinery (mpmc channel `Context`, `SyncWaker` mutex initialization, and other
//! lazy one-shot allocations performed by `test::run_tests`) cannot race with the dhat profiler
//! and be attributed to the code under test. See issue #625 for the original flake investigation.
//!
//! `libtest-mimic` handles the test runner arguments, so that cargo-nextest can list and run the test.

#[cfg(not(target_os = "aix"))]
use dhat::{HeapStats, Profiler};
use libtest_mimic::Arguments;
#[cfg(not(target_os = "aix"))]
use libtest_mimic::{Failed, Trial};
#[cfg(not(target_os = "aix"))]
use process_memory::Querier;

#[cfg(not(target_os = "aix"))]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() {
    let mut args = Arguments::from_args();
    // With one thread, `libtest_mimic::run` runs the test on the main thread and starts no worker threads. Worker
    // threads allocate in the harness while dhat profiles.
    args.test_threads = Some(1);
    // `dhat` isn't a dependency on AIX, so the binary has no test there.
    #[cfg(not(target_os = "aix"))]
    let trials = vec![Trial::test(
        "resident_set_size_does_not_allocate",
        resident_set_size_does_not_allocate,
    )];
    #[cfg(target_os = "aix")]
    let trials = Vec::new();
    libtest_mimic::run(&args, trials).exit();
}

#[cfg(not(target_os = "aix"))]
fn resident_set_size_does_not_allocate() -> Result<(), Failed> {
    // This test ensures that after initially creating `Querier`, calls to `resident_set_size` make no runtime
    // allocations.
    //
    // This invariant should hold on platforms that run this allocation profiler test.
    let mut querier = Querier::default();

    let _profiler = Profiler::builder()
        .testing()
        .file_name(concat!("dhat-heap-", module_path!(), ".json"))
        .trim_backtraces(Some(usize::MAX))
        .build();
    for _ in 0..3 {
        let rss = querier.resident_set_size();
        dhat::assert!(rss.is_some(), "resident set size should be available");
    }
    let stats = HeapStats::get();

    dhat::assert_eq!(stats.total_blocks, 0);
    dhat::assert_eq!(stats.total_bytes, 0);
    dhat::assert_eq!(stats.max_blocks, 0);
    dhat::assert_eq!(stats.max_bytes, 0);
    dhat::assert_eq!(stats.curr_blocks, 0);
    dhat::assert_eq!(stats.curr_bytes, 0);
    Ok(())
}
