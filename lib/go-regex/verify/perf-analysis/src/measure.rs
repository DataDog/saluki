use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

const TRIALS: usize = 7;

#[derive(Clone, Copy, Default, serde::Deserialize)]
pub struct Alloc {
    pub alloc_calls: u64,
    pub growth_bytes: u64,
    pub request_bytes: u64,
    pub live_bytes: i64,
}

thread_local! {
    static TRACK: Cell<Option<Alloc>> = const { Cell::new(None) };
}

pub struct Allocator;

fn record(old: usize, new: usize, request: bool) {
    let _ = TRACK.try_with(|slot| {
        if let Some(mut stats) = slot.get() {
            if request {
                stats.alloc_calls += 1;
                stats.growth_bytes += new.saturating_sub(old) as u64;
                stats.request_bytes += new as u64;
            }
            stats.live_bytes += new as i64 - old as i64;
            slot.set(Some(stats));
        }
    });
}

// SAFETY: All pointers and layouts go unchanged to System. Tracking does not allocate.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record(0, layout.size(), true);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record(0, layout.size(), true);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        record(layout.size(), 0, false);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            record(layout.size(), size, true);
        }
        ptr
    }
}

pub fn allocations<T>(f: impl FnOnce() -> T) -> (T, Alloc) {
    TRACK.set(Some(Alloc::default()));
    let value = f();
    (value, TRACK.take().unwrap())
}

fn cpu_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: t is valid writable storage for the clock result.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    assert_eq!(status, 0);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn median(mut f: impl FnMut() -> u64) -> u64 {
    let mut trials: [_; TRIALS] = std::array::from_fn(|_| f());
    trials.sort_unstable();
    trials[TRIALS / 2]
}

pub fn stage<S, T>(case: &str, phase: &str, n: usize, setup: impl Fn() -> S, run: impl Fn(S) -> T) -> (T, Alloc) {
    drop(black_box(run(setup())));
    let time = median(|| {
        let mut outputs = Vec::with_capacity(n);
        let mut inputs: Vec<_> = (0..n).map(|_| setup()).collect();
        // Keep compiler results live, and exclude input setup and result destruction.
        let start = cpu_ns();
        for input in inputs.drain(..) {
            outputs.push(black_box(run(black_box(input))));
        }
        let elapsed = cpu_ns() - start;
        black_box(outputs);
        elapsed
    });
    let input = setup();
    let (value, alloc) = allocations(|| run(black_box(input)));
    row(case, "go_regex", phase, time, n, alloc, 1);
    (value, alloc)
}

pub fn hot<'h, T>(case: &str, phase: &str, loops: usize, inputs: &[&'h str], mut run: impl FnMut(&'h str) -> T) {
    let mut loop_inputs = |loops| {
        for _ in 0..loops {
            for &input in inputs {
                black_box(run(black_box(input)));
            }
        }
    };
    loop_inputs(1);
    let time = median(|| {
        let start = cpu_ns();
        loop_inputs(loops);
        cpu_ns() - start
    });
    let (_, alloc) = allocations(|| loop_inputs(loops));
    let ops = loops * inputs.len();
    row(case, "go_regex", phase, time, ops, alloc, ops);
}

pub fn row(case: &str, variant: &str, phase: &str, time: u64, timed_ops: usize, a: Alloc, alloc_ops: usize) {
    let n = alloc_ops as f64;
    let live = if variant == "go" && phase != "compile" {
        String::from("-")
    } else {
        format!("{:.2}", a.live_bytes as f64 / n)
    };
    println!(
        "{case}\t{variant}\t{phase}\t{:.2}\t{:.2}\t{:.2}\t{:.3}\t{live}",
        time as f64 / timed_ops as f64,
        a.growth_bytes as f64 / n,
        a.request_bytes as f64 / n,
        a.alloc_calls as f64 / n,
    );
}
