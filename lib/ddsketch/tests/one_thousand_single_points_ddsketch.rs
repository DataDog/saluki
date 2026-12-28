//! Allocation test for sketch insertion.
//!
//! `libtest-mimic` runs the test on the main thread, so no harness thread allocates while dhat profiles.

use libtest_mimic::Failed;

mod common;
use self::common::{insert_single_and_serialize, make_points, run_allocation_test};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() {
    run_allocation_test(
        "test_one_thousand_single_points_ddsketch",
        test_one_thousand_single_points_ddsketch,
    );
}

fn test_one_thousand_single_points_ddsketch() -> Result<(), Failed> {
    let points = make_points(1000);

    let _profiler = dhat::Profiler::builder()
        .testing()
        .file_name(concat!("dhat-heap-", module_path!(), ".json"))
        .trim_backtraces(Some(usize::MAX))
        .build();
    insert_single_and_serialize(&points);
    let stats = dhat::HeapStats::get();

    dhat::assert_eq!(stats.total_blocks, 20);
    dhat::assert_eq!(stats.total_bytes, 8096);
    dhat::assert_eq!(stats.max_blocks, 3);
    dhat::assert_eq!(stats.max_bytes, 4096);
    dhat::assert_eq!(stats.curr_blocks, 0);
    dhat::assert_eq!(stats.curr_bytes, 0);
    Ok(())
}
