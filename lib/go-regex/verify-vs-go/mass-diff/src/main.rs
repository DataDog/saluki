use std::ffi::c_char;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

extern "C" {
    fn go_regex_eval(
        pat_ptr: *const c_char,
        pat_len: c_int,
        input_ptr: *const c_char,
        input_len: c_int,
        repl_ptr: *const c_char,
        repl_len: c_int,
        out_len: *mut c_int,
    ) -> *mut c_char;
    fn go_regex_free(ptr: *mut c_char);
}

enum GoEval {
    Err(String),
    Ok {
        num_subexp: usize,
        names: Vec<String>,
        matches: Vec<Vec<i32>>,
        replaced: String,
    },
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> u32 {
    let v = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    v
}

fn read_str(bytes: &[u8], pos: &mut usize) -> String {
    let len = read_u32(bytes, pos) as usize;
    let s = std::str::from_utf8(&bytes[*pos..*pos + len])
        .unwrap()
        .to_string();
    *pos += len;
    s
}

fn eval_go(pat: &str, input: &str, repl: &str) -> GoEval {
    let mut out_len: c_int = 0;
    let ptr = unsafe {
        go_regex_eval(
            pat.as_ptr().cast(),
            pat.len() as c_int,
            input.as_ptr().cast(),
            input.len() as c_int,
            repl.as_ptr().cast(),
            repl.len() as c_int,
            &mut out_len,
        )
    };
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), out_len as usize) };
    let mut pos = 1;
    let res = if bytes[0] == 0 {
        GoEval::Err(read_str(bytes, &mut pos))
    } else {
        let num_subexp = read_u32(bytes, &mut pos) as usize;
        let n_names = read_u32(bytes, &mut pos) as usize;
        let mut names = Vec::with_capacity(n_names);
        for _ in 0..n_names {
            names.push(read_str(bytes, &mut pos));
        }
        let n_matches = read_u32(bytes, &mut pos) as usize;
        let mut matches = Vec::with_capacity(n_matches);
        for _ in 0..n_matches {
            let n_idx = read_u32(bytes, &mut pos) as usize;
            let mut m = Vec::with_capacity(n_idx);
            for _ in 0..n_idx {
                m.push(read_u32(bytes, &mut pos) as i32);
            }
            matches.push(m);
        }
        let replaced = read_str(bytes, &mut pos);
        GoEval::Ok {
            num_subexp,
            names,
            matches,
            replaced,
        }
    };
    unsafe { go_regex_free(ptr) };
    res
}

fn compare_one(pat: &str, input: &str, repl: &str) -> (bool, Option<String>) {
    let go = eval_go(pat, input, repl);
    let rust = go_regex::Regex::new(pat);
    match (go, rust) {
        (GoEval::Err(_), Err(_)) => (false, None),
        (GoEval::Err(ge), Ok(_)) => (
            false,
            Some(format!(
                "COMPILE_SPLIT pat={pat:?} go=ERR({ge}) lib/go-regex=OK"
            )),
        ),
        (GoEval::Ok { .. }, Err(re)) => (
            false,
            Some(format!(
                "COMPILE_SPLIT pat={pat:?} go=OK lib/go-regex=ERR({re})"
            )),
        ),
        (
            GoEval::Ok {
                num_subexp,
                names,
                matches,
                replaced,
            },
            Ok(re),
        ) => {
            if re.num_subexp() != num_subexp {
                return (
                    true,
                    Some(format!(
                        "SUBEXP_DIFF pat={pat:?} go={num_subexp} lib/go-regex={}",
                        re.num_subexp()
                    )),
                );
            }
            if re.subexp_names() != names.as_slice() {
                return (
                    true,
                    Some(format!(
                        "NAMES_DIFF pat={pat:?} go={names:?} lib/go-regex={:?}",
                        re.subexp_names()
                    )),
                );
            }
            let slots = num_subexp + 1;
            let r_matches: Vec<Vec<i32>> = re
                .captures_iter(input)
                .map(|caps| {
                    let mut row = Vec::with_capacity(slots * 2);
                    for i in 0..slots {
                        match caps.get(i) {
                            Some(m) => {
                                row.push(m.start() as i32);
                                row.push(m.end() as i32);
                            }
                            None => {
                                row.push(-1);
                                row.push(-1);
                            }
                        }
                    }
                    row
                })
                .collect();
            if r_matches != matches {
                return (
                    true,
                    Some(format!(
                        "MATCH_DIFF pat={pat:?} in={input:?} go={matches:?} lib/go-regex={r_matches:?}"
                    )),
                );
            }
            let r_rep = re.replace_all(input, repl);
            if r_rep.as_ref() != replaced.as_str() {
                return (
                    true,
                    Some(format!(
                        "REPLACE_DIFF pat={pat:?} in={input:?} rep={repl:?} go={replaced:?} lib/go-regex={r_rep:?}"
                    )),
                );
            }
            (true, None)
        }
    }
}

struct XorShift64(u64);
impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

fn run_parallel<F>(label: &str, total: u64, n_threads: usize, gen_and_check: F)
where
    F: Fn(u64) -> (bool, Option<String>) + Send + Sync + 'static,
{
    let t0 = Instant::now();
    eprintln!("  [mass-diff] running: {label} ({total} patterns on {n_threads} threads)...");
    let f = Arc::new(gen_and_check);
    let valid = Arc::new(AtomicU64::new(0));
    let diffs = Arc::new(AtomicU64::new(0));
    let samples = Arc::new(Mutex::new(Vec::<String>::new()));

    let chunk = (total + n_threads as u64 - 1) / n_threads as u64;
    let mut handles = Vec::new();
    for t in 0..n_threads {
        let start = t as u64 * chunk;
        let end = (start + chunk).min(total);
        if start >= end {
            continue;
        }
        let f = Arc::clone(&f);
        let valid = Arc::clone(&valid);
        let diffs = Arc::clone(&diffs);
        let samples = Arc::clone(&samples);
        handles.push(thread::spawn(move || {
            let mut local_valid = 0u64;
            let mut local_diffs = 0u64;
            for idx in start..end {
                let (v, d) = f(idx);
                if v {
                    local_valid += 1;
                }
                if let Some(msg) = d {
                    local_diffs += 1;
                    let mut s = samples.lock().unwrap();
                    if s.len() < 15 {
                        s.push(msg);
                    }
                }
            }
            valid.fetch_add(local_valid, Ordering::Relaxed);
            diffs.fetch_add(local_diffs, Ordering::Relaxed);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let v = valid.load(Ordering::Relaxed);
    let d = diffs.load(Ordering::Relaxed);
    let inv = total - v - d;
    eprintln!(
        "  [mass-diff] done: {label} -> valid={v} invalid={inv} diffs={d} ({:.1}s)",
        t0.elapsed().as_secs_f64()
    );
    println!("SUMMARY\t{label}\t{total}\t{v}\t{inv}\t{d}");
    for s in samples.lock().unwrap().iter() {
        println!("DIFF\t{label}\t{s}");
    }
}

fn main() {
    let n_threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    // Rich UTF-8 + ASCII haystack (includes ASCII, whitespace, CRLF, punctuation, Kelvin sign, long s, U+FFFD, U+A7CE/CF, astral)
    let hay = "aaAb0_ -zZ\t\n\x0b\x0c\r[]^\\{}$\u{017f}\u{212a}\u{fffd}\u{00e9}\u{a7ce}\u{a7cf}\u{10437}";
    let repl = "<$0|$1|$x>";

    // 1. 100% of ALL 1-, 2-, and 3-byte ASCII regexes in existence: 128 + 16,384 + 2,097,152 = 2,113,664
    let total_123: u64 = 128 + 128 * 128 + 128 * 128 * 128;
    run_parallel(
        "All 1..3-byte ASCII regexes (128+128^2+128^3)",
        total_123,
        n_threads,
        move |idx| {
            let mut buf = [0u8; 3];
            let pat = if idx < 128 {
                buf[0] = idx as u8;
                std::str::from_utf8(&buf[..1]).unwrap()
            } else if idx < 128 + 16384 {
                let k = idx - 128;
                buf[0] = (k / 128) as u8;
                buf[1] = (k % 128) as u8;
                std::str::from_utf8(&buf[..2]).unwrap()
            } else {
                let k = idx - 128 - 16384;
                buf[0] = (k / 16384) as u8;
                buf[1] = ((k / 128) % 128) as u8;
                buf[2] = (k % 128) as u8;
                std::str::from_utf8(&buf[..3]).unwrap()
            };
            compare_one(pat, hay, repl)
        },
    );

    // 2. 100% of ALL 4-byte regexes over all 64 Go-syntax ASCII bytes: 64^4 = 16,777,216
    const SYN64: &[u8; 64] = b"\\.+*?()|[]{}^$-:,<>_=!0123456789abdfnrtvwxzimspABDEGPQSUWZ&~\x00\t\n\r";
    let total_syn4: u64 = 64 * 64 * 64 * 64;
    run_parallel(
        "All 4-byte 64-char ASCII syntax strings (64^4)",
        total_syn4,
        n_threads,
        move |idx| {
            let buf = [
                SYN64[((idx >> 18) & 63) as usize],
                SYN64[((idx >> 12) & 63) as usize],
                SYN64[((idx >> 6) & 63) as usize],
                SYN64[(idx & 63) as usize],
            ];
            let pat = std::str::from_utf8(&buf).unwrap();
            compare_one(pat, hay, repl)
        },
    );

    // 3. 100% of ALL 5-byte regexes over 32 core Go metacharacters: 32^5 = 33,554,432
    const META32: &[u8; 32] = b"ab()[]{}\\?*+^$|-:<>PQEiUmsdw01,&";
    let total_meta5: u64 = 32 * 32 * 32 * 32 * 32;
    run_parallel(
        "All 5-byte regex-meta strings (32^5)",
        total_meta5,
        n_threads,
        move |idx| {
            let buf = [
                META32[((idx >> 20) & 31) as usize],
                META32[((idx >> 15) & 31) as usize],
                META32[((idx >> 10) & 31) as usize],
                META32[((idx >> 5) & 31) as usize],
                META32[(idx & 31) as usize],
            ];
            let pat = std::str::from_utf8(&buf).unwrap();
            compare_one(pat, hay, repl)
        },
    );

    // 4. 100% of ALL 6-byte core-syntax strings: 16^6 = 16,777,216
    const CORE16: &[u8; 16] = b"a.*+?()|[]{}\\^$:";
    let total_core6: u64 = 16 * 16 * 16 * 16 * 16 * 16;
    run_parallel(
        "All 6-byte core-syntax strings (16^6)",
        total_core6,
        n_threads,
        move |idx| {
            let buf = [
                CORE16[((idx >> 20) & 15) as usize],
                CORE16[((idx >> 16) & 15) as usize],
                CORE16[((idx >> 12) & 15) as usize],
                CORE16[((idx >> 8) & 15) as usize],
                CORE16[((idx >> 4) & 15) as usize],
                CORE16[(idx & 15) as usize],
            ];
            let pat = std::str::from_utf8(&buf).unwrap();
            compare_one(pat, hay, repl)
        },
    );

    // 5. 10,000,000 deeper multi-token pure-ASCII Go patterns (up to ~80 bytes)
    const TOKS: &[&str] = &[
        "a", "b", "A", "k", "s", "0", "1", "_", "-", ".", "|", "^", "$",
        "(", ")", "(?:", "(?P<x>", "(?<x>", "(?P<1>", "(?P<_>",
        "(?i)", "(?-i)", "(?U)", "(?-U)", "(?m)", "(?-m)", "(?s)", "(?-s)",
        "(?iU:", "(?-i:", "(?m:", "(?s:",
        "[", "]", "[^", "[:alpha:]", "[:digit:]", "[:^word:]", "[:space:]",
        "[:lower:]", "[:upper:]", "[:ascii:]", "[:xdigit:]", "[:punct:]",
        "{0}", "{1}", "{0,1}", "{1,2}", "{0,0}", "{,2}", "{01}", "{2,}",
        "*", "+", "?", "*?", "+?", "??",
        "\\d", "\\D", "\\w", "\\W", "\\s", "\\S", "\\b", "\\B", "\\A", "\\z",
        "\\Q", "\\E", "\\Q\\E", "\\Qa\\E", "\\Q[\\E",
        "\\a", "\\f", "\\n", "\\r", "\\t", "\\v",
        "\\0", "\\77", "\\377", "\\400", "\\x41", "\\x{41}", "\\x{0}", "\\x{7f}",
        "\\\\", "\\-", "\\]", "--", "&&", "~~",
    ];
    const REPLS: &[&str] = &[
        "<$0|$1|$x>",
        "$$$1${1}${x}$1x$0$99",
        "$",
        "${}$_$_1$1_",
    ];
    run_parallel(
        "10,000,000 deeper pure-ASCII token patterns",
        10_000_000,
        n_threads,
        move |idx| {
            let mut rng = XorShift64(idx.wrapping_mul(0x9E3779B97F4A7C15) ^ 0xBF58476D1CE4E5B9);
            let n = 3 + rng.pick(10);
            let mut pat = String::with_capacity(64);
            for _ in 0..n {
                pat.push_str(TOKS[rng.pick(TOKS.len())]);
            }
            let r = REPLS[(idx as usize) % REPLS.len()];
            compare_one(&pat, hay, r)
        },
    );
}
