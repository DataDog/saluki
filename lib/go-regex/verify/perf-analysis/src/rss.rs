use std::fs;
use std::hint::black_box;
use std::sync::{Arc, Barrier};
use std::thread;

use go_regex::Regex;
use serde::{Deserialize, Serialize};

const ROUNDS: usize = 3;
const LOOPS: usize = 64;

#[derive(Serialize)]
struct Rule {
    pattern: &'static str,
    // Null denotes a match-only rule.
    replacement: Option<&'static str>,
}

#[derive(Serialize)]
struct Workload {
    rules: Vec<Rule>,
    logs: Vec<String>,
    workers: usize,
    rounds: usize,
    loops: usize,
}

impl Workload {
    fn new(workers: usize) -> Self {
        let rules = [
            (r"DEBUG healthcheck", None),
            (r"TRACE scheduler", None),
            (r"status=204", None),
            (r"probe=alive", None),
            (r"\b(?:\d{4}[- ]?){3}\d{4}\b", Some("[card]")),
            (r"\b(?:\d{4}-){3}\d{4}\b", Some("[card]")),
            (r"\b(?:\d{4} ){3}\d{4}\b", Some("[card]")),
            (r"\b(?:\d{4}\.){3}\d{4}\b", Some("[card]")),
            (r"(token|api_key|password)=([A-Za-z0-9_]+)", Some("$1=REDACTED")),
            (
                r"(secret|auth_token|refresh_token)=([A-Za-z0-9_]+)",
                Some("$1=REDACTED"),
            ),
            (r"(session|session_id|cookie)=([A-Za-z0-9_]+)", Some("$1=REDACTED")),
            (
                r"(credential|access_key|private_key)=([A-Za-z0-9_]+)",
                Some("$1=REDACTED"),
            ),
            (r"(?P<k>user_id)=(?P<v>\d+)", Some("${k}=***")),
            (r"(?P<k>account_id)=(?P<v>\d+)", Some("${k}=***")),
            (r"(?P<k>tenant_id)=(?P<v>\d+)", Some("${k}=***")),
            (r"(?P<k>customer_id)=(?P<v>\d+)", Some("${k}=***")),
            (r"(?i)(error|warn|fatal)\s+\p{L}+", Some("[$1]")),
            (r"(?i)(info|notice|trace)\s+\p{L}+", Some("[$1]")),
            (r"(?i)(alert|critical|emergency)\s+\p{L}+", Some("[$1]")),
            (r"(?i)(backend|frontend|worker)\s+\p{L}+", Some("[$1]")),
        ]
        .into_iter()
        .map(|(pattern, replacement)| Rule { pattern, replacement })
        .collect();
        let payload = "payload=ok ".repeat(160);
        let logs = [
            ("DEBUG healthcheck status=204", "probe=alive account_id=99 cookie=ff"),
            (
                "Error conexión service=payments",
                "card=4111-2222-3333-4444 token=ab user_id=42",
            ),
            (
                "NOTICE démarrage service=web",
                "card=4111 2222 3333 4444 secret=ab tenant_id=17",
            ),
            (
                "TRACE scheduler Worker 服务",
                "card=4111.2222.3333.4444 access_key=xy customer_id=11",
            ),
            ("CRITICAL превышение service=queue", "elapsed_ms=93 message=retry"),
            ("DEBUG request finished", "status=200 path=/v1/health"),
        ]
        .into_iter()
        .map(|(head, tail)| format!("2026-12-04T12:00:00Z {head} {payload}{tail}"))
        .collect();
        Self {
            rules,
            logs,
            workers,
            rounds: ROUNDS,
            loops: LOOPS,
        }
    }
}

#[derive(Deserialize)]
struct Sample {
    phase: String,
    vmrss: i64,
    vmhwm: i64,
    smaps_rss: i64,
}

impl Sample {
    fn take(phase: &str) -> Self {
        fn kib(proc_text: &str, field: &str) -> i64 {
            let rest = proc_text.lines().find_map(|line| line.strip_prefix(field)).unwrap();
            rest.split_ascii_whitespace().next().unwrap().parse().unwrap()
        }
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let smaps = fs::read_to_string("/proc/self/smaps_rollup").unwrap();
        Self {
            phase: phase.into(),
            vmrss: kib(&status, "VmRSS:"),
            vmhwm: kib(&status, "VmHWM:"),
            smaps_rss: kib(&smaps, "Rss:"),
        }
    }
}

#[derive(Deserialize)]
struct Output {
    samples: Vec<Sample>,
    digest: u64,
}

fn rust_run(work: &Workload) -> Output {
    let mut samples = Vec::with_capacity(3 + work.rounds);
    samples.push(Sample::take("baseline"));
    let rules: Arc<[_]> = work.rules.iter().map(|r| Regex::new(r.pattern).unwrap()).collect();
    samples.push(Sample::take("compiled"));
    let sync = Barrier::new(work.workers + 1);
    let digest = thread::scope(|scope| {
        let handles: Vec<_> = (0..work.workers)
            .map(|_| {
                let rules = Arc::clone(&rules);
                let sync = &sync;
                scope.spawn(move || {
                    let mut digest = 0;
                    sync.wait();
                    for _ in 0..work.rounds {
                        sync.wait();
                        for _ in 0..work.loops {
                            for hay in &work.logs {
                                for (rule, re) in work.rules.iter().zip(rules.iter()) {
                                    digest += match rule.replacement {
                                        Some(repl) => black_box(re.replace_all(hay, repl)).len() as u64,
                                        None => u64::from(black_box(re.is_match(hay))),
                                    };
                                }
                            }
                        }
                        sync.wait();
                    }
                    sync.wait();
                    digest
                })
            })
            .collect();
        sync.wait();
        samples.push(Sample::take("workers_ready"));
        for round in 1..=work.rounds {
            sync.wait();
            sync.wait();
            samples.push(Sample::take(&format!("warm_{round}")));
        }
        sync.wait();
        handles.into_iter().map(|h| h.join().unwrap()).sum()
    });
    Output { samples, digest }
}

pub fn run(mut args: impl Iterator<Item = String>) {
    let engine = args
        .next()
        .expect("usage: perf-analysis rss <rust|go> <1|8> [go-driver]");
    let workers = args.next().expect("worker count").parse().unwrap();
    assert!(matches!(workers, 1 | 8), "use one or eight workers");
    let work = Workload::new(workers);
    let output: Output = match engine.as_str() {
        "rust" => rust_run(&work),
        "go" => super::go_json(args.next().as_deref().unwrap_or(super::GO_DRIVER), &["rss"], &work),
        _ => panic!("unknown engine: {engine}"),
    };
    let base = &output.samples[0];
    println!(
        "# engine={engine} workers={workers} rules={} logs={} rounds={ROUNDS} loops/round={LOOPS} digest={}",
        work.rules.len(),
        work.logs.len(),
        output.digest
    );
    println!("phase\tVmRSS_KiB\tVmHWM_KiB\tsmaps_Rss_KiB\tVmRSS_delta_KiB\tVmHWM_delta_KiB\tsmaps_Rss_delta_KiB");
    for s in &output.samples {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            s.phase,
            s.vmrss,
            s.vmhwm,
            s.smaps_rss,
            s.vmrss - base.vmrss,
            s.vmhwm - base.vmhwm,
            s.smaps_rss - base.smaps_rss
        );
    }
}
