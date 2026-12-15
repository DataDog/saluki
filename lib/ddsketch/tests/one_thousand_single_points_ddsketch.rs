//! Allocation test for sketch insertion.
//!
//! The global allocator must track every allocation, so this is an integration test without the libtest harness
//! (see `Cargo.toml`). The harness runs the test on a second thread, and its main thread allocates while the test
//! runs. These allocations then count against the code under test. See
//! `lib/process-memory/tests/no_runtime_allocations.rs`.

use crate::common::{insert_single_and_serialize, make_points, run_allocation_test};

mod common;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() {
    run_allocation_test("test_one_thousand_single_points_ddsketch", || {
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
    });
}
