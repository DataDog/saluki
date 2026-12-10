//! Hunt workloads, not compile time: both regexes are compiled and warmed before
//! the in-process screening timer starts. The manifest embeds exact replay inputs.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::{BTreeMap, HashSet},
    env, fs,
    hint::black_box,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicIsize, AtomicUsize, Ordering::Relaxed},
    time::{Duration, Instant},
};

use serde_json::{json, Value};

type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

const THRESHOLD: f64 = 1.5;
const REPLACEMENTS: [&str; 5] = ["[REDACTED]", "<$0>", "<$1>", "<${name}>", ""];
const OPERATIONS: [&str; 3] = ["is_match", "find", "replace_all"];
const FAMILIES: [&str; 5] = ["alternation", "repeat", "class", "overlap", "line"];
const SHAPES: [&str; 5] = [
    "near miss",
    "ASCII rotation",
    "Unicode rotation",
    "dense hits",
    "late hit",
];

struct CountAlloc;
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicIsize = AtomicIsize::new(0);
// Zero disables counting, so normal replacement samples do not pay an
// atomic read-modify-write on each allocation from either engine.
fn count(bytes: usize) {
    if ALLOCATED.load(Relaxed) != 0 {
        ALLOCATED.fetch_add(bytes, Relaxed);
        LIVE.fetch_add(bytes as isize, Relaxed);
    }
}
#[global_allocator]
static ALLOCATOR: CountAlloc = CountAlloc;

// Count requested bytes, including reallocations. Search is single-threaded.
unsafe impl GlobalAlloc for CountAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        if ALLOCATED.load(Relaxed) != 0 {
            LIVE.fetch_sub(layout.size() as isize, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ALLOCATED.load(Relaxed) != 0 {
            LIVE.fetch_sub(layout.size() as isize, Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[derive(Clone, Copy, Debug)]
struct Genes {
    family: usize,
    shape: usize,
    op: usize,
    count: usize,
    width: usize,
    len: usize,
    flags: usize,
    variant: usize,
    replacement: usize,
    salt: u64,
}

impl Genes {
    fn new(rng: &mut Rng, family: usize, shape: usize, op: usize) -> Self {
        Self {
            family,
            shape,
            op,
            count: 2 + rng.pick(499),
            width: 6 + rng.pick(58),
            len: 4096 + rng.pick(12289),
            flags: rng.pick(8),
            variant: rng.pick(8),
            replacement: rng.pick(REPLACEMENTS.len()),
            salt: rng.next(),
        }
    }

    fn mutate(mut self, rng: &mut Rng) -> Self {
        for _ in 0..1 + rng.pick(3) {
            let (family, shape, op) = (
                rng.pick(FAMILIES.len()),
                rng.pick(SHAPES.len()),
                rng.pick(OPERATIONS.len()),
            );
            let other = Self::new(rng, family, shape, op);
            match rng.pick(10) {
                0 => self.shape = other.shape,
                1 => self.op = other.op,
                2 => {
                    self.count = [
                        2,
                        500,
                        other.count,
                        self.count.saturating_sub(16).max(2),
                        (self.count + 16).min(500),
                    ][rng.pick(5)]
                }
                3 => self.width = other.width,
                4 => self.len = [32, 64, 256, 4096, 16384, other.len][rng.pick(6)],
                5 => self.flags = other.flags,
                6 => self.variant = other.variant,
                7 => self.replacement = other.replacement,
                8 => self.salt = other.salt,
                _ => self.family = other.family,
            }
        }
        self
    }

    fn render(self) -> Case {
        let Self {
            family,
            shape,
            op,
            count,
            width,
            len,
            flags,
            variant,
            replacement,
            salt,
        } = self;
        let mut rng = Rng(salt);
        let stem: String = (0..width).map(|_| (b'a' + rng.pick(26) as u8) as char).collect();
        let good;
        let miss;
        let body = match family {
            0 => {
                let mut branches = Vec::with_capacity(count);
                let variant = if shape == 2 { variant % 6 } else { variant };
                for i in 0..count {
                    let first = (b'a' + (i % 26) as u8) as char;
                    // Vary shared prefixes, residual branch forms, and branch order.
                    let prefix = &stem[..width.min(50)];
                    let key = format!("{first}{prefix}{i:03x}terminal");
                    branches.push(match variant {
                        2 if i % 11 == 1 => format!(r"{key}\p{{Nd}}"),
                        3 if i % 11 == 1 => format!(r"\p{{L}}{{1,2}}{key}"),
                        4 if i % 7 == 1 => format!(r"{key}[0-9]"),
                        5 if i == count - 1 => r"\p{Nd}{7}".to_owned(),
                        6 if i == count - 1 => r"[^a-z]{9}Q".to_owned(),
                        7 if i == count - 1 => r"[0-9][A-Z][0-9]".to_owned(),
                        _ => key,
                    });
                }
                good = branches[0].clone();
                let keep = good.len() * (80 + rng.pick(16)) / 100;
                miss = format!("{}Z", &good[..keep]);
                branches.join("|")
            }
            1 => {
                let max = if count > 480 { 1000 } else { count };
                let min = if variant & 1 == 0 { 0 } else { max / 2 };
                let n = if variant >= 6 { 6 } else { min.max(12) };
                match variant {
                    0 | 1 => {
                        good = format!("begin{}end", "a".repeat(n));
                        miss = format!("begin{}enz", "a".repeat(n));
                        format!("begin[a-c]{{{min},{max}}}end")
                    }
                    2 | 3 => {
                        good = "foo junk bar last".to_owned();
                        miss = "foo junk bar lasx".to_owned();
                        let q = if variant == 2 { "*" } else { "*?" };
                        format!(".{q}foo.{q}bar.{q}last")
                    }
                    4 | 5 => {
                        good = "ababababend".to_owned();
                        miss = "ababababenz".to_owned();
                        let q = if variant == 4 { "+" } else { "+?" };
                        format!("(?:a(?:b)?){q}end")
                    }
                    _ => {
                        good = "startabacabacend".to_owned();
                        miss = "startabacabacenz".to_owned();
                        format!("start(?:a(?:b(?:c)?)?){{{n}}}end")
                    }
                }
            }
            2 => {
                // Go's shorthand classes and word boundaries are ASCII. Only
                // run them on ASCII; exercise Unicode with explicit properties.
                let variant = if shape == 2 { 4 + variant % 3 } else { variant };
                let (pat, hit, near) = match variant {
                    0 => (r"\b\w+\s\d{2}\b", "word 42", "word 4x"),
                    1 => (r"\B[a-z]+:[^0-9\r\n]{2}\b", "sentinel:zz", "sentinel:00"),
                    2 => (r"(?m)^[^!:]{1,32}:\d+$", "info:42", "info:4x"),
                    3 => (r"\b(?:[a-g]|[k-q])+\d+\b", "abcdef42", "abcdef4x"),
                    4 => (r"\p{L}{2,8}\p{Nd}+!", "é漢٣!", "é漢٣?"),
                    5 => (r"[^\p{L}\p{Nd}\n]{2,30}\p{L}+?;", "!!漢;", "!!漢:"),
                    6 => (r"(?:[α-ω]|[一-龥])+\p{Nd}{2,6}Z", "漢α٣٥Z", "漢α٣٥Y"),
                    _ => (r"(?m)^[\w.-]+[ \t]*=[ \t]*\d+$", "svc.id = 42", "svc.id = 4x"),
                };
                good = hit.to_owned();
                miss = near.to_owned();
                pat.to_owned()
            }
            3 => {
                let n = if variant < 2 { 8 + count % 5 } else { count.min(48) };
                let marker = if variant & 1 == 0 { "Z" } else { "終" };
                good = format!("a{}X{marker}", "b".repeat(n));
                miss = format!("a{}XQ", "b".repeat(n));
                let inner = match variant / 2 {
                    0 => format!(r"[ab]{{{n}}}"),
                    1 => format!(r"(?:b|[a-c]){{0,{n}}}"),
                    2 => format!(r"(?:b|\p{{L}}){{{n}}}"),
                    _ => format!(r"[^\n]{{{n}}}"),
                };
                if variant < 2 && matches!(shape, 1 | 2) {
                    format!("[ab]*a{inner}X{marker}")
                } else {
                    format!("a{inner}X{marker}")
                }
            }
            _ => {
                let bound = 1 + count % 96;
                let (pat, hit, near) = match variant {
                    0 => (r"(?m)^[^\r\n]+:ERROR$", "level:ERROR", "level:ERROX"),
                    1 => (r"(?m)^[^\r\n]*?foo.*?bar$", "foo x bar", "foo x bax"),
                    2 => (r"(?m)^[^\n]*[A-Z]Z$", "s QZ", "s QX"),
                    3 => (r"(?m)^.*\p{L}\p{Nd}$", "item é٥", "item é;"),
                    4 => (r"(?m)^.*\bpanic\b.*$", "service panic", "service panix"),
                    5 => (r"(?m)^.*\Btag[0-9]+$", "stag42", "stag4x"),
                    6 => (r"(?m)^\p{L}+\s*#[0-9]+$", "名字#42", "名字#4x"),
                    _ => (r"(?m)^.{N}key:[^\n]*$", "", ""),
                };
                let variant = if shape == 2 && matches!(variant, 4..=6) {
                    1
                } else {
                    variant
                };
                if variant == 1 && shape == 2 {
                    good = "foo x bar".to_owned();
                    miss = "foo x bax".to_owned();
                    r"(?m)^[^\r\n]*?foo.*?bar$".to_owned()
                } else if variant == 7 {
                    good = format!("{}key:ok", "x".repeat(bound));
                    miss = format!("{}kex:ok", "x".repeat(bound));
                    pat.replace("{N}", &format!("{{{bound}}}"))
                } else {
                    good = hit.to_owned();
                    miss = near.to_owned();
                    pat.to_owned()
                }
            }
        };
        let ascii_boundary = matches!(family, 2 | 4) && shape != 2;
        let mut flags = flags;
        if ascii_boundary || family == 4 {
            flags &= !1; // Keep the shared case-folding surface explicit.
        }
        let (left, right) = match (flags >> 1, op) {
            // Go and Rust place their closing anchors at the same boundary.
            (1, _) => ("^", ""),
            (2, _) => ("^", "$"),
            (3, _) => ("(?m)^", ""),
            _ => ("", ""),
        };
        let fold = if flags & 1 == 1 { "(?i)" } else { "" };
        let (open, close) = if op == 2 { ("(?P<name>", ")") } else { ("(?:", ")") };
        let pattern = format!("{fold}{left}{open}{body}{close}{right}");
        assert!(pattern.len() <= 32768, "generator exceeded its pattern budget");
        let sep = if family == 4 || family == 2 || flags > 5 {
            "\n"
        } else {
            " "
        };
        let rotate = |rng: &mut Rng, unicode: bool| -> String {
            (0..64)
                .map(|_| match rng.pick(if unicode { 5 } else { 1 }) {
                    0 => (b'!' + rng.pick(94) as u8) as char,
                    1 => char::from_u32(0x400 + rng.pick(512) as u32).unwrap(),
                    2 => char::from_u32(0x4e00 + rng.pick(2048) as u32).unwrap(),
                    3 => char::from_u32(0x1f300 + rng.pick(512) as u32).unwrap(),
                    _ => char::from_u32(0x660 + rng.pick(10) as u32).unwrap(),
                })
                .collect()
        };
        let mut input = String::with_capacity(len + good.len() + 1);
        while input.len() < len {
            match shape {
                1 | 2 => {
                    input.push_str(&rotate(&mut rng, shape == 2));
                    if family == 3 && rng.pick(4) != 0 {
                        // Many simultaneously live overlapping states, then a varied suffix.
                        for _ in 0..width {
                            input.push(if rng.pick(3) == 0 { 'a' } else { 'b' });
                        }
                    }
                }
                3 if flags & 1 == 1 && input.len() % 2 == 0 => input.push_str(&good.to_ascii_uppercase()),
                3 => input.push_str(&good),
                _ => input.push_str(&miss),
            }
            input.push_str(sep);
        }
        if shape == 4 {
            input.push_str(&good);
        }
        let input_desc = format!(
            "{}; target {len} bytes, {} lines, salt {salt:#018x}, hit {:?}, near miss {:?}",
            SHAPES[shape],
            input.bytes().filter(|&b| b == b'\n').count() + 1,
            good,
            miss
        );
        Case {
            label: format!("{} / {}", FAMILIES[family], SHAPES[shape]),
            op,
            pattern,
            input,
            input_desc,
            replacement: if op == 2 {
                REPLACEMENTS[replacement].to_owned()
            } else {
                String::new()
            },
        }
    }
}

#[derive(Clone)]
struct Case {
    label: String,
    op: usize,
    pattern: String,
    input: String,
    input_desc: String,
    replacement: String,
}

impl Case {
    fn value(&self) -> Value {
        json!({"label": self.label, "operation": OPERATIONS[self.op], "pattern": self.pattern,
            "pattern_bytes": self.pattern.len(), "input_desc": self.input_desc, "input": self.input,
            "input_bytes": self.input.len(), "replacement": self.replacement})
    }
    fn parse(v: &Value) -> Result<Self> {
        let field = |key| v[key].as_str().ok_or_else(|| format!("missing string field {key}"));
        let op = OPERATIONS
            .iter()
            .position(|&op| v["operation"] == op)
            .ok_or("unknown operation")?;
        Ok(Self {
            label: field("label")?.to_owned(),
            op,
            pattern: field("pattern")?.to_owned(),
            input: field("input")?.to_owned(),
            input_desc: field("input_desc")?.to_owned(),
            replacement: field("replacement")?.to_owned(),
        })
    }
    fn key(&self) -> (usize, &str, &str, &str) {
        (self.op, &self.pattern, &self.input, &self.replacement)
    }
}

struct Pair<'a> {
    case: &'a Case,
    candidate: go_regex::Regex,
    baseline: regex::Regex,
}

impl<'a> Pair<'a> {
    fn compile(case: &'a Case, reduction: bool) -> Result<Option<Self>> {
        let (candidate, baseline) = match (go_regex::Regex::new(&case.pattern), regex::Regex::new(&case.pattern)) {
            (Ok(candidate), Ok(baseline)) => (candidate, baseline),
            (candidate, baseline) if reduction && (candidate.is_err() || baseline.is_err()) => return Ok(None),
            (candidate, baseline) => {
                return Err(format!(
                    "compile failed: {}\ncandidate={candidate:?}\nregex 1.13.2={baseline:?}",
                    case.value()
                )
                .into())
            }
        };
        if reduction && case.op == 2 && baseline.find_iter(&case.input).any(|m| m.is_empty()) {
            // Replacement enumeration for adjacent empty matches differs by dialect.
            return Ok(None);
        }
        let input = &case.input;
        let eq = match case.op {
            0 => candidate.is_match(input) == baseline.is_match(input),
            1 => candidate.find(input).map(|m| m.range()) == baseline.find(input).map(|m| m.range()),
            _ => {
                candidate.replace_all(input, &case.replacement)
                    == baseline.replace_all(input, &case.replacement).as_ref()
            }
        };
        if !eq {
            return Err(format!("OUTPUT MISMATCH (before timing): {}", case.value()).into());
        }
        Ok(Some(Self {
            case,
            candidate,
            baseline,
        }))
    }

    #[inline]
    fn batch(&self, candidate: bool, loops: usize) {
        let input = self.case.input.as_str();
        let replacement = self.case.replacement.as_str();
        match (candidate, self.case.op) {
            (true, 0) => {
                for _ in 0..loops {
                    black_box(self.candidate.is_match(black_box(input)));
                }
            }
            (false, 0) => {
                for _ in 0..loops {
                    black_box(self.baseline.is_match(black_box(input)));
                }
            }
            (true, 1) => {
                for _ in 0..loops {
                    black_box(self.candidate.find(black_box(input)));
                }
            }
            (false, 1) => {
                for _ in 0..loops {
                    black_box(self.baseline.find(black_box(input)));
                }
            }
            (true, _) => {
                for _ in 0..loops {
                    black_box(self.candidate.replace_all(black_box(input), black_box(replacement)));
                }
            }
            (false, _) => {
                for _ in 0..loops {
                    black_box(self.baseline.replace_all(black_box(input), black_box(replacement)));
                }
            }
        }
    }
    fn ns(&self, candidate: bool, loops: usize) -> f64 {
        let start = Instant::now();
        self.batch(candidate, loops);
        start.elapsed().as_nanos() as f64 / loops as f64
    }

    fn tier(&self) -> Value {
        use go_regex::verify_tiers::Tier;
        let report = match self.case.op {
            0 => self.candidate.is_match_with_tier_report(&self.case.input, Tier::Auto).1,
            1 => self.candidate.find_with_tier_report(&self.case.input, Tier::Auto).1,
            _ if !self.case.replacement.contains('$') => {
                self.candidate.find_with_tier_report(&self.case.input, Tier::Auto).1
            }
            _ => {
                self.candidate
                    .captures_read_with_tier_report(&self.case.input, &mut [usize::MAX; 4], Tier::Auto)
                    .1
            }
        };
        json!({"first_search": format!("{:?}", report.executed_tier), "first_search_cache_evictions": report.cache_evictions})
    }
}

#[derive(Clone, Copy)]
struct Sample {
    candidate: f64,
    baseline: f64,
    allocated: Option<usize>,
}
impl Sample {
    fn ratio(self) -> f64 {
        self.candidate / self.baseline
    }
    fn value(self) -> Value {
        json!({"candidate_ns": self.candidate, "baseline_ns": self.baseline, "ratio": self.ratio(), "candidate_is_match_max_allocated_bytes_per_call": self.allocated})
    }
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    let mid = values.len() / 2;
    (values[mid] + values[(values.len() - 1) / 2]) / 2.0
}

fn sample(pair: &Pair<'_>, reps: usize) -> Sample {
    // Warm the shared single-program cache before screening. Include enough
    // calls to cover its eviction cooldown, even for the slowest workloads.
    let mut allocated = 0;
    if pair.case.op == 0 {
        for _ in 0..10 {
            ALLOCATED.store(1, Relaxed);
            pair.batch(true, 1);
            allocated = allocated.max(ALLOCATED.swap(0, Relaxed) - 1);
        }
    }
    // Pair::compile has already executed both engines. Incumbent warmup does
    // not need to cycle the candidate's eviction/cooldown state machine.
    let loops = |ns: f64| ((45_000.0 / ns.max(1.0)) as usize).clamp(1, 16000);
    let c = loops(pair.ns(true, 1));
    let b = loops(pair.ns(false, 1));
    let (mut candidate, mut baseline) = ([0.0; 7], [0.0; 7]);
    for i in 0..reps {
        if i % 2 == 0 {
            candidate[i] = pair.ns(true, c);
            baseline[i] = pair.ns(false, b);
        } else {
            baseline[i] = pair.ns(false, b);
            candidate[i] = pair.ns(true, c);
        }
    }
    Sample {
        candidate: median(&mut candidate[..reps]),
        baseline: median(&mut baseline[..reps]),
        allocated: (pair.case.op == 0).then_some(allocated),
    }
}

fn screening(case: &Case, reduction: bool, reps: usize) -> Result<Option<Sample>> {
    Ok(Pair::compile(case, reduction)?.map(|pair| sample(&pair, reps)))
}

fn shrink(original: &Case, initial: Sample) -> Result<(Case, Sample)> {
    let mut best = original.clone();
    let mut score = initial;
    // Keep the same order-of-magnitude cliff rather than reducing a 100×
    // pathology to a noisy ~1.5× overhead on a tiny, unrelated workload.
    let floor = (initial.ratio() * 0.75).max(THRESHOLD);
    let mut budget = 96;
    let mut accept = |case: &Case| -> Result<Option<Sample>> {
        if budget == 0 {
            return Ok(None);
        }
        budget -= 1;
        if screening(case, true, 3)?.is_some_and(|s| s.ratio() >= floor) {
            return Ok(screening(case, true, 7)?.filter(|s| s.ratio() >= floor));
        }
        Ok(None)
    };
    for op in 0..best.op {
        let mut probe = best.clone();
        probe.op = op;
        probe.replacement.clear();
        if let Some(s) = accept(&probe)? {
            best = probe;
            score = s;
            break;
        }
    }
    if !best.replacement.is_empty() {
        for replacement in ["", "x", "$0", "$1"] {
            if replacement.len() >= best.replacement.len() {
                continue;
            }
            let mut probe = best.clone();
            probe.replacement = replacement.to_owned();
            if let Some(s) = accept(&probe)? {
                best = probe;
                score = s;
                break;
            }
        }
    }
    for pattern in [false, true, false] {
        let mut granularity = 2;
        loop {
            let text = if pattern { &best.pattern } else { &best.input };
            let mut bounds: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
            bounds.push(text.len());
            let n = bounds.len() - 1;
            if n == 0 {
                break;
            }
            let chunk = n.div_ceil(granularity);
            let mut changed = false;
            // Also try branch-sized rewrites without requiring raw-byte chunks
            // to preserve grouping and escape syntax.
            let ranges = if pattern && granularity == 2 {
                let branches: Vec<_> = text.match_indices('|').map(|(i, _)| i).collect();
                let mut ranges = Vec::new();
                for group in branches.chunks((branches.len() / 3).max(1)) {
                    if group.len() > 1 {
                        ranges.push((group[0], group[group.len() - 1]));
                    }
                }
                ranges
            } else {
                Vec::new()
            };
            for (a, b) in ranges
                .into_iter()
                .chain((0..n).step_by(chunk).map(|i| (bounds[i], bounds[(i + chunk).min(n)])))
            {
                let mut probe = best.clone();
                if pattern {
                    probe.pattern.replace_range(a..b, "");
                } else {
                    probe.input.replace_range(a..b, "");
                }
                if let Some(s) = accept(&probe)? {
                    best = probe;
                    score = s;
                    granularity = granularity.saturating_sub(1).max(2);
                    changed = true;
                    break;
                }
            }
            if !changed {
                if granularity >= n || granularity >= 16 {
                    break;
                }
                granularity *= 2;
            }
        }
    }
    if best.input != original.input {
        best.input_desc = format!(
            "UTF-8 deletion reduction of {}; {} bytes, {} lines; exact text in input",
            original.label,
            best.input.len(),
            1 + best.input.bytes().filter(|&b| b == b'\n').count()
        );
    }
    Ok((best, score))
}

fn entries(path: &str) -> Result<Vec<Value>> {
    let manifest: Value = serde_json::from_slice(&fs::read(path)?)?;
    Ok(manifest["cases"]
        .as_array()
        .ok_or("manifest has no cases array")?
        .clone())
}

fn save(path: &str, value: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

fn entry(case: &Case, score: Sample, role: &str) -> Result<Value> {
    let mut value = case.value();
    value["screening"] = score.value();
    value["role"] = json!(role);
    value["tier_diagnostic"] = Pair::compile(case, false)?.unwrap().tier();
    Ok(value)
}

fn hunt(seed: u64, evaluations: usize, output: &str, replay: Option<&str>) -> Result<()> {
    let mut rng = Rng(seed);
    let mut elites = [[None::<(Genes, Sample)>; OPERATIONS.len()]; FAMILIES.len()];
    let mut coverage = [[[0; OPERATIONS.len()]; SHAPES.len()]; FAMILIES.len()];
    let mut observed_alloc = 0;
    let mut is_match_evaluations = 0;
    let initial = FAMILIES.len() * SHAPES.len() * OPERATIONS.len();
    let mut distinct = HashSet::new();
    for i in 0..evaluations {
        let (genes, case) = loop {
            let family = i % FAMILIES.len();
            let shape = i / FAMILIES.len() % SHAPES.len();
            let op = i / (FAMILIES.len() * SHAPES.len()) % OPERATIONS.len();
            let genes = if i < initial || rng.pick(4) == 0 {
                Genes::new(&mut rng, family, shape, op)
            } else {
                let (f, o) = (rng.pick(FAMILIES.len()), rng.pick(OPERATIONS.len()));
                elites[f][o].unwrap().0.mutate(&mut rng)
            };
            let case = genes.render();
            use std::hash::{BuildHasher, RandomState};
            // Fixed hash keys for this run only; use no raw-input copy in the set.
            let hash = HASHER.with(|h: &RandomState| h.hash_one(case.key()));
            if distinct.insert(hash) {
                break (genes, case);
            }
        };
        let s = screening(&case, false, 3)?.unwrap();
        coverage[genes.family][genes.shape][genes.op] += 1;
        if let Some(bytes) = s.allocated {
            observed_alloc = observed_alloc.max(bytes);
            is_match_evaluations += 1;
        }
        let elite = &mut elites[genes.family][genes.op];
        if elite.is_none_or(|(_, old)| s.ratio() > old.ratio()) {
            let confirmed = screening(&case, false, 7)?.unwrap();
            if elite.is_none_or(|(_, old)| confirmed.ratio() > old.ratio()) {
                *elite = Some((genes, confirmed));
            }
        }
        if (i + 1) % 100 == 0 {
            eprintln!("screened {}/{} distinct tuples", i + 1, evaluations);
        }
    }
    let mut cases = Vec::new();
    let mut seen = HashSet::new();
    for (genes, _) in elites.iter().flatten().flatten() {
        let case = genes.render();
        let s = screening(&case, false, 7)?.unwrap();
        let index = cases.len();
        seen.insert((
            case.op,
            case.pattern.clone(),
            case.input.clone(),
            case.replacement.clone(),
        ));
        cases.push(entry(&case, s, "frontier")?);
        if s.ratio() > THRESHOLD {
            let (reduced, reduced_score) = shrink(&case, s)?;
            if seen.insert((
                reduced.op,
                reduced.pattern.clone(),
                reduced.input.clone(),
                reduced.replacement.clone(),
            )) {
                let mut value = entry(&reduced, reduced_score, "reduced")?;
                value["reduced_from"] = json!(index);
                cases.push(value);
            }
        }
    }
    if let Some(path) = replay {
        for (i, value) in entries(path)?.iter().enumerate() {
            let case = Case::parse(value)?;
            let s = screening(&case, false, 7)?.unwrap();
            let mut value = entry(&case, s, "replay")?;
            value["replay_index"] = json!(i);
            cases.push(value);
        }
    } else {
        for mut f in fitness_bench::fixtures() {
            let op = match f.name {
                "secret_512_replace_all" => 2,
                "broad_severity_miss_long" | "deep_json_match_long" => 0,
                _ => continue,
            };
            let case = Case {
                label: f.name.to_owned(),
                op,
                pattern: f.pattern,
                input: f.inputs.remove(0),
                input_desc:
                    "4096-byte public synthetic Saluki log line from fitness-bench fixtures; exact text in input"
                        .to_owned(),
                replacement: f.replacement.unwrap_or_default().to_owned(),
            };
            cases.push(entry(&case, screening(&case, false, 7)?.unwrap(), "fixed_replay")?);
        }
    }
    save(
        output,
        &json!({"schema": 1, "baseline": "regex 1.13.2", "seed": seed, "evaluations": evaluations,
        "axes": {"family": FAMILIES, "shape": SHAPES, "operation": OPERATIONS}, "coverage": coverage,
        "is_match_screening_calls_checked": 10 * is_match_evaluations, "is_match_max_allocated_bytes_per_call": observed_alloc,
        "screening_threshold": THRESHOLD, "cases": cases}),
    )?;
    println!("{evaluations} distinct tuples, {is_match_evaluations} is_match tuples (max warm allocation {observed_alloc} B/call), {} replayable entries: {output}", cases.len());
    Ok(())
}

thread_local! {
    static HASHER: std::hash::RandomState = std::hash::RandomState::new();
}

fn worker(manifest: &str, index: usize, engine: &str, loops: usize) -> Result<()> {
    let list = entries(manifest)?;
    let case = Case::parse(list.get(index).ok_or("case index out of range")?)?;
    let pair = Pair::compile(&case, false)?.unwrap();
    pair.batch(true, 10);
    pair.batch(false, 10);
    match engine {
        "candidate" => pair.batch(true, loops),
        "baseline" => pair.batch(false, loops),
        "setup" => (),
        _ => return Err("engine must be candidate, baseline, or setup".into()),
    }
    Ok(())
}

fn command_arg(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn hyperfine(exe: &str, manifest: &str, index: usize, loops: [usize; 2], order: [&str; 3]) -> Result<[f64; 3]> {
    let temporary = env::temp_dir().join(format!("perf-hunter-hyperfine-{}.json", std::process::id()));
    let result = (|| {
        let mut cmd = Command::new("hyperfine");
        cmd.args(["-N", "--runs", "1", "--export-json"]).arg(&temporary);
        for engine in order {
            let loops = match engine {
                "candidate" => loops[0],
                "baseline" => loops[1],
                _ => 0,
            };
            cmd.arg(format!(
                "{} sample {} {index} {engine} {loops}",
                command_arg(exe),
                command_arg(manifest)
            ));
        }
        let out = cmd.output()?;
        if !out.status.success() {
            return Err(format!(
                "Hyperfine failed for {index}: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        let data: Value = serde_json::from_slice(&fs::read(&temporary)?)?;
        let mut times = [0.0; 3];
        for (i, engine) in order.iter().enumerate() {
            times[match *engine {
                "candidate" => 0,
                "baseline" => 1,
                _ => 2,
            }] = data["results"][i]["times"][0]
                .as_f64()
                .ok_or("Hyperfine missing sample time")?;
        }
        Ok(times)
    })();
    let _ = fs::remove_file(temporary);
    result
}

fn bootstrap(samples: &[[f64; 2]]) -> [f64; 2] {
    let mut rng = Rng(0x2729c834);
    let mut ratios = [0.0; 4000];
    let (mut c, mut b) = (vec![0.0; samples.len()], vec![0.0; samples.len()]);
    for ratio in &mut ratios {
        for (c, b) in c.iter_mut().zip(&mut b) {
            [*c, *b] = samples[rng.pick(samples.len())];
        }
        let c = median(&mut c);
        let b = median(&mut b);
        *ratio = if c > 0.0 && b > 0.0 { c / b } else { f64::INFINITY };
    }
    ratios.sort_unstable_by(f64::total_cmp);
    [ratios[100], ratios[3899]]
}

fn confirm(manifest: &str, output: &str, pairs: usize, selected: &[usize]) -> Result<()> {
    let exe = env::current_exe()?;
    let exe = exe.to_str().ok_or("executable path is not UTF-8")?;
    let list = entries(manifest)?;
    let mut results = Vec::new();
    println!("index | op | pattern (exact in manifest) | input shape | replacement | candidate ns/op | regex 1.13.2 ns/op | ratio [95% CI]");
    for (i, v) in list.iter().enumerate() {
        if !selected.is_empty() && !selected.contains(&i) {
            continue;
        }
        let case = Case::parse(v)?;
        let pair = Pair::compile(&case, false)?.unwrap();
        let s = sample(&pair, 5);
        // Keep both batches well above setup noise even at extreme ratios.
        let loops = [s.candidate, s.baseline].map(|ns| ((16_000_000.0 / ns) as usize).clamp(1, 4_000_000));
        let mut raw = Vec::with_capacity(pairs);
        let mut adjusted = Vec::with_capacity(pairs);
        for j in 0..pairs {
            let order = if j % 2 == 0 {
                ["candidate", "setup", "baseline"]
            } else {
                ["baseline", "setup", "candidate"]
            };
            let times = hyperfine(exe, manifest, i, loops, order)?;
            adjusted.push([
                (times[0] - times[2]) * 1e9 / loops[0] as f64,
                (times[1] - times[2]) * 1e9 / loops[1] as f64,
            ]);
            raw.push(times);
        }
        let c = median(&mut adjusted.iter().map(|v| v[0]).collect::<Vec<_>>());
        let b = median(&mut adjusted.iter().map(|v| v[1]).collect::<Vec<_>>());
        let ci = bootstrap(&adjusted);
        let ratio = if c > 0.0 && b > 0.0 { c / b } else { f64::NAN };
        let pattern: String = case.pattern.chars().take(80).collect();
        let status = if !ratio.is_finite() || !ci[1].is_finite() {
            "unresolved_setup_noise"
        } else if ci[0] > THRESHOLD {
            "confirmed"
        } else if ci[1] <= THRESHOLD {
            "below_threshold"
        } else {
            "inconclusive"
        };
        println!(
            "{i:2} | {} | {pattern:?} ({} B) | {} ({} B) | {:?} | {c:.2} | {b:.2} | {ratio:.3} [{:.3}, {:.3}] {status}",
            OPERATIONS[case.op],
            case.pattern.len(),
            case.input_desc,
            case.input.len(),
            case.replacement,
            ci[0],
            ci[1]
        );
        results.push(
            json!({"index": i, "label": case.label, "operation": OPERATIONS[case.op], "status": status,
            "loops": loops, "candidate_ns": c, "baseline_ns": b, "ratio": ratio, "ratio_ci_95": ci,
            "raw_candidate_baseline_setup_seconds": raw}),
        );
        save(
            output,
            &json!({"schema": 1, "manifest": manifest, "pairs": pairs, "results": results}),
        )?;
    }
    Ok(())
}
const GO_BENCH: &str = r#"package main

import (
	"encoding/json"
	"fmt"
	"hash/fnv"
	"io"
	"os"
	"regexp"
	"runtime"
	"runtime/debug"
	"runtime/metrics"
	"sort"
	"strings"
	"time"
	"unicode"
)

type Case struct {
	Operation   string `json:"operation"`
	Pattern     string `json:"pattern"`
	Input       string `json:"input"`
	Replacement string `json:"replacement"`
}

var (
	sinkB bool
	sinkI []int
	sinkS string
	sinkR *regexp.Regexp
)

func main() {
	if runtime.Version() != "go1.26.11" || unicode.Version != "15.0.0" {
		panic(fmt.Sprintf("expected go1.26.11 / Unicode 15.0.0, got %s / %s", runtime.Version(), unicode.Version))
	}
	samples := []metrics.Sample{{Name: "/memory/classes/heap/objects:bytes"}}
	heap := func() uint64 {
		runtime.GC()
		debug.FreeOSMemory()
		metrics.Read(samples)
		return samples[0].Value.Uint64()
	}
	dec := json.NewDecoder(os.Stdin)
	enc := json.NewEncoder(os.Stdout)
	for {
		var c Case
		if err := dec.Decode(&c); err == io.EOF {
			break
		} else if err != nil {
			panic(err)
		}
		// Keep only this tuple's compiled regexp live across its two snapshots.
		sinkI, sinkR, sinkS = nil, nil, ""
		heap0 := heap()
		var ms0, ms1 runtime.MemStats
		runtime.ReadMemStats(&ms0)
		re, err := regexp.Compile(c.Pattern)
		runtime.ReadMemStats(&ms1)
		if err != nil {
			enc.Encode(map[string]any{"error": err.Error()})
			continue
		}
		heap1 := heap()
		if heap1 < heap0 {
			enc.Encode(map[string]any{"invalid": "negative retained heap delta", "heap_before": heap0, "heap_after": heap1})
			continue
		}
		n, start := 0, time.Now()
		for n < 3 || time.Since(start) < 20*time.Millisecond {
			sinkR, _ = regexp.Compile(c.Pattern)
			n++
		}
		compileNs := float64(time.Since(start).Nanoseconds()) / float64(n)
		in, repl := c.Input, c.Replacement
		var run func()
		var digest string
		switch c.Operation {
		case "is_match":
			run = func() { sinkB = re.MatchString(in) }
			digest = fmt.Sprint(re.MatchString(in))
		case "find":
			run = func() { sinkI = re.FindStringIndex(in) }
			digest = "none"
			if loc := re.FindStringIndex(in); loc != nil {
				digest = fmt.Sprintf("%d,%d", loc[0], loc[1])
			}
		default:
			run = func() { sinkS = re.ReplaceAllString(in, repl) }
			out := re.ReplaceAllString(in, repl)
			h := fnv.New64a()
			h.Write([]byte(out))
			digest = fmt.Sprintf("%d:%x", len(out), h.Sum64())
		}
		timed := func(loops int) float64 {
			t := time.Now()
			for i := 0; i < loops; i++ {
				run()
			}
			return float64(time.Since(t).Nanoseconds()) / float64(loops)
		}
		timed(1)
		loops := int(30e6 / max(timed(1), 1))
		loops = min(max(loops, 1), 1000000)
		samples := make([]float64, 5)
		for i := range samples {
			samples[i] = timed(loops)
		}
		sort.Float64s(samples)
		var a0, a1 runtime.MemStats
		runtime.ReadMemStats(&a0)
		for i := 0; i < loops; i++ {
			run()
		}
		runtime.ReadMemStats(&a1)
		enc.Encode(map[string]any{"digest": digest, "compile_ns": compileNs,
			"compile_bytes": ms1.TotalAlloc - ms0.TotalAlloc, "retained_bytes": heap1 - heap0,
			"op_ns": samples[2], "op_bytes": float64(a1.TotalAlloc-a0.TotalAlloc) / float64(loops),
			"op_allocs": float64(a1.Mallocs-a0.Mallocs) / float64(loops)})
		runtime.KeepAlive(re)
	}
	status, _ := os.ReadFile("/proc/self/status")
	for _, line := range strings.Split(string(status), "\n") {
		if strings.HasPrefix(line, "VmHWM:") {
			var kib int
			fmt.Sscan(strings.TrimSpace(strings.TrimPrefix(strings.TrimSuffix(line, "kB"), "VmHWM:")), &kib)
			enc.Encode(map[string]any{"vmhwm_kib": kib})
		}
	}
}
"#;

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

fn vmhwm_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:")?.trim().strip_suffix("kB")?.trim().parse().ok())
        })
        .unwrap_or(0)
}

// Measure the same quantities the Go worker reports, outside the timed loops.
fn rust_metrics(case: &Case) -> Result<Option<Value>> {
    ALLOCATED.store(1, Relaxed);
    LIVE.store(0, Relaxed);
    let compiled = go_regex::Regex::new(&case.pattern);
    let compile_bytes = ALLOCATED.swap(0, Relaxed) - 1;
    let retained = LIVE.load(Relaxed);
    let Ok(re) = compiled else { return Ok(None) };
    let (mut n, start) = (0, Instant::now());
    while n < 3 || start.elapsed().as_millis() < 20 {
        black_box(go_regex::Regex::new(black_box(&case.pattern)).ok());
        n += 1;
    }
    let compile_ns = start.elapsed().as_nanos() as f64 / n as f64;
    let (input, replacement) = (case.input.as_str(), case.replacement.as_str());
    let run = |loops: usize| {
        for _ in 0..loops {
            match case.op {
                0 => {
                    black_box(re.is_match(black_box(input)));
                }
                1 => {
                    black_box(re.find(black_box(input)));
                }
                _ => {
                    black_box(re.replace_all(black_box(input), black_box(replacement)));
                }
            }
        }
    };
    let digest = match case.op {
        0 => re.is_match(input).to_string(),
        1 => re
            .find(input)
            .map_or("none".into(), |m| format!("{},{}", m.start(), m.end())),
        _ => {
            let out = re.replace_all(input, replacement);
            format!("{}:{:x}", out.len(), fnv(out.as_bytes()))
        }
    };
    let timed = |loops: usize| {
        let t = Instant::now();
        run(loops);
        t.elapsed().as_nanos() as f64 / loops as f64
    };
    timed(1);
    let loops = ((30e6 / timed(1).max(1.0)) as usize).clamp(1, 1_000_000);
    let mut samples = [0.0; 5];
    for s in &mut samples {
        *s = timed(loops);
    }
    ALLOCATED.store(1, Relaxed);
    run(loops);
    let op_bytes = (ALLOCATED.swap(0, Relaxed) - 1) as f64 / loops as f64;
    Ok(Some(
        json!({"digest": digest, "compile_ns": compile_ns, "compile_bytes": compile_bytes,
        "retained_bytes": retained, "op_ns": median(&mut samples), "op_bytes": op_bytes}),
    ))
}

enum Sweep {
    Count(usize),
    Time(Duration),
}

fn go_sweep(seed: u64, sweep: Sweep, output: &str, replay: &[String]) -> Result<()> {
    let mut replay_cases = Vec::new();
    for path in replay {
        for v in entries(path)? {
            replay_cases.push(Case::parse(&v)?);
        }
    }
    let dir = env::temp_dir().join(format!("perf-hunter-go-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let result = go_sweep_in(seed, sweep, output, replay_cases, &dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

fn go_sweep_in(seed: u64, sweep: Sweep, output: &str, replay: Vec<Case>, dir: &Path) -> Result<()> {
    let go = env::var("PERF_HUNTER_GO").unwrap_or_else(|_| "go".into());
    fs::write(dir.join("go.mod"), "module gobench\n\ngo 1.26\n")?;
    fs::write(dir.join("main.go"), GO_BENCH)?;
    let build = Command::new(&go)
        .args(["build", "-o", "gobench", "."])
        .current_dir(dir)
        .env("GOTOOLCHAIN", "go1.26.11")
        .env("GOWORK", "off")
        .env("GOFLAGS", "-mod=mod")
        .output()?;
    if !build.status.success() {
        return Err(format!("Go build failed: {}", String::from_utf8_lossy(&build.stderr)).into());
    }
    let version = "go1.26.11";
    let mut worker = Command::new(dir.join("gobench"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = worker.stdin.take().unwrap();
    let mut responses = BufReader::new(worker.stdout.take().unwrap()).lines();
    let mut read = || -> Result<Value> {
        let line = responses.next().ok_or("Go worker stopped before reporting a result")??;
        Ok(serde_json::from_str(&line)?)
    };
    let mut rng = Rng(seed);
    let generated = (0..).map(|i| {
        Genes::new(
            &mut rng,
            i % FAMILIES.len(),
            i / FAMILIES.len() % SHAPES.len(),
            i / (FAMILIES.len() * SHAPES.len()) % OPERATIONS.len(),
        )
        .render()
    });
    let start = Instant::now();
    let timed = matches!(sweep, Sweep::Time(_));
    let cases: Box<dyn Iterator<Item = Case>> = match sweep {
        Sweep::Count(n) => Box::new(generated.take(n).chain(replay)),
        Sweep::Time(limit) => Box::new(
            replay.into_iter().chain(generated).take_while(move |_| start.elapsed() < limit),
        ),
    };
    let measures = [
        ("compile_ns", 1.10),
        ("op_ns", 1.10),
        ("compile_bytes", 1.0),
        ("op_bytes", 1.0),
        ("retained_bytes", 1.0),
    ];
    let mut violations = BTreeMap::new();
    let mut strict_violations = BTreeMap::new();
    let mut is_match_count = 0;
    let mut is_match_max_op_bytes = 0.0_f64;
    let mut rows = Vec::new();
    let mut invalid = Vec::new();
    let mut both_err = 0;
    let measured = (|| -> Result<()> {
        for (i, case) in cases.enumerate() {
            let mut value = case.value();
            serde_json::to_writer(&mut input, &value)?;
            input.write_all(b"\n")?;
            let g = read()?;
            if g.get("invalid").is_some() {
                eprintln!("INVALID Go retained heap at tuple {i}: {g}");
                invalid.push(json!({"case": value, "go": g}));
                continue;
            }
            let r = rust_metrics(&case)?;
            let (Some(r), None) = (&r, g.get("error")) else {
                if r.is_some() != g.get("error").is_none() {
                    return Err(format!(
                        "COMPILE ADMISSION MISMATCH vs Go: {} rust_ok={} go={g}",
                        case.pattern,
                        r.is_some()
                    )
                    .into());
                }
                both_err += 1;
                continue;
            };
            if r["digest"] != g["digest"] {
                return Err(format!(
                    "OUTPUT MISMATCH vs Go at {i}: rust={} go={} case={}",
                    r["digest"],
                    g["digest"],
                    case.value()
                )
                .into());
            }
            if case.op == 0 {
                is_match_count += 1;
                is_match_max_op_bytes = is_match_max_op_bytes.max(r["op_bytes"].as_f64().unwrap());
            }
            let mut flagged = Vec::new();
            for (key, margin) in measures {
                let number = |v: &Value| -> Result<f64> {
                    v[key].as_f64().filter(|&value| value.is_finite() && value >= 0.0)
                        .ok_or_else(|| format!("INVALID measurement {key} at tuple {i}: {v}").into())
                };
                let (rv, gv) = (number(r)?, number(&g)?);
                if rv > gv && rv > 0.0 {
                    *strict_violations.entry(key).or_insert(0) += 1;
                }
                if rv > gv * margin && rv > 0.0 {
                    let ratio = (gv != 0.0).then(|| rv / gv);
                    flagged.push(json!({"measure": key, "rust": rv, "go": gv, "ratio": ratio}));
                    *violations.entry(key).or_insert(0) += 1;
                }
            }
            value.as_object_mut().unwrap().remove("input");
            value["rust"] = r.clone();
            value["go"] = g.clone();
            value["rust_worse_than_go"] = json!(flagged);
            rows.push(value);
        }
        Ok(())
    })();
    drop(input);
    let go_hwm = measured.and_then(|()| read());
    drop(responses);
    let status = worker.wait()?;
    let go_hwm = go_hwm?;
    let go_hwm = go_hwm["vmhwm_kib"].as_u64().ok_or("Go worker produced no VmHWM row")?;
    if !status.success() {
        return Err(format!("Go worker failed: {status}").into());
    }
    let rust_hwm = vmhwm_kib();
    save(
        output,
        &json!({"go": version, "seed": seed, "tuples": rows.len(), "cpu_margin": 1.10,
            "elapsed_seconds": start.elapsed().as_secs_f64(), "invalid": invalid, "both_err": both_err,
            "violations_by_measure": violations, "strict_violations_by_measure": strict_violations,
            "is_match_steady_state": {"tuples": is_match_count, "max_op_bytes": is_match_max_op_bytes},
            "process_vmhwm_kib": {"rust": rust_hwm, "go": go_hwm}, "rows": rows}),
    )?;
    println!("{version} vs Rust: {} comparable tuples, {} invalid, {both_err} both rejected; Rust>Go violations by measure {violations:?}, process VmHWM rust={rust_hwm} KiB go={go_hwm} KiB", rows.len(), invalid.len());
    println!("Strict Rust>Go violations {strict_violations:?}; is_match warmed max allocated bytes/op {is_match_max_op_bytes} ({is_match_count} tuples)");
    if !invalid.is_empty() {
        return Err("INVALID Go retained heap measurements; see sweep output".into());
    }
    if timed && !strict_violations.is_empty() {
        return Err("Rust exceeded Go during resource fuzzing; see sweep output".into());
    }
    if is_match_max_op_bytes != 0.0 {
        return Err("is_match allocated in steady state; see sweep output".into());
    }
    Ok(())
}

fn main() -> Result<()> {
    let a: Vec<_> = env::args().skip(1).collect();
    match a.first().map(String::as_str) {
        Some("hunt") if (4..=5).contains(&a.len()) => hunt(a[1].parse()?, a[2].parse()?, &a[3], a.get(4).map(String::as_str)),
        Some("confirm") if a.len() >= 4 => {
            let pairs = a[3].parse()?;
            if pairs < 8 || pairs % 2 != 0 { return Err("confirm needs an even number of pairs >= 8".into()); }
            let selected = a[4..].iter().map(|i| i.parse()).collect::<std::result::Result<Vec<_>, _>>()?;
            confirm(&a[1], &a[2], pairs, &selected)
        }
        Some("sample") if a.len() == 5 && Path::new(&a[1]).is_file() => worker(&a[1], a[2].parse()?, &a[3], a[4].parse()?),
        Some("go-sweep") if a.len() >= 5 && a[2] == "--fuzz-seconds" => {
            let seconds = a[3].parse()?;
            if seconds == 0 {
                return Err("--fuzz-seconds requires a positive duration".into());
            }
            go_sweep(a[1].parse()?, Sweep::Time(Duration::from_secs(seconds)), &a[4], &a[5..])
        }
        Some("go-sweep") if a.len() >= 4 => go_sweep(a[1].parse()?, Sweep::Count(a[2].parse()?), &a[3], &a[4..]),
        _ => Err("usage: perf_hunter hunt SEED EVALUATIONS MANIFEST [REPLAY_MANIFEST]\n       perf_hunter confirm MANIFEST RESULTS EVEN_PAIRS [INDEX ...]\n       perf_hunter sample MANIFEST INDEX {candidate|baseline|setup} LOOPS\n       perf_hunter go-sweep SEED {COUNT|--fuzz-seconds SECONDS} RESULTS [REPLAY_MANIFEST ...]".into()),
    }
}
