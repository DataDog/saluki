use std::{
    collections::BTreeSet,
    env, fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio},
};

use serde_json::{json, Value};

type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;
const DEFAULT_GO: &str = "1.26.11";
// Keep the full 424-pattern Unicode 17 stress set even when testing admission
// against Core Agent's Unicode 15 Go. Go 1.27.3 adds these 11 script names.
const NEW_SCRIPTS: [&str; 11] = [
    "Beria_Erfe",
    "Garay",
    "Gurung_Khema",
    "Kirat_Rai",
    "Ol_Onal",
    "Sidetic",
    "Sunuwar",
    "Tai_Yo",
    "Todhri",
    "Tolong_Siki",
    "Tulu_Tigalari",
];

struct GoOracle {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl GoOracle {
    fn start(dir: &Path, version: &str) -> Result<Self> {
        let mut child = Command::new("go")
            .args(["run", "."])
            .current_dir(dir)
            .env("GOWORK", "off")
            .env("GOTOOLCHAIN", format!("go{version}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self { child, input, output })
    }

    fn request(&mut self, value: &Value) -> Result<Value> {
        serde_json::to_writer(&mut self.input, value)?;
        writeln!(self.input)?;
        let mut line = String::new();
        if self.output.read_line(&mut line)? == 0 {
            return Err("Go oracle closed stdout without answering".into());
        }
        Ok(serde_json::from_str(&line)?)
    }

    fn finish(mut self) -> Result<()> {
        drop(self.input);
        let status = self.child.wait()?;
        if !status.success() {
            return Err(format!("Go oracle exited with {status}").into());
        }
        Ok(())
    }
}

fn corpus_patterns(path: &Path) -> Result<Vec<String>> {
    fn pattern(value: &Value) -> Result<String> {
        value
            .as_str()
            .or_else(|| value.get("pattern").and_then(Value::as_str))
            .map(str::to_owned)
            .ok_or_else(|| "expected a pattern string or an object with a string `pattern`".into())
    }
    let data = fs::read_to_string(path)?;
    if data.trim_start().starts_with('[') {
        let values: Vec<Value> = serde_json::from_str(&data).map_err(|err| format!("{}: {err}", path.display()))?;
        values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                pattern(value).map_err(|err| format!("{} array item {index}: {err}", path.display()).into())
            })
            .collect()
    } else {
        data.lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty())
            .map(|(index, line)| {
                let value: Value = serde_json::from_str(line)
                    .map_err(|err| format!("{} line {}: {err}", path.display(), index + 1))?;
                pattern(&value).map_err(|err| format!("{} line {}: {err}", path.display(), index + 1).into())
            })
            .collect()
    }
}

#[derive(Default)]
struct Summary {
    checked: usize,
    go_accepted: usize,
    incumbent_accepted: usize,
    candidate_accepted: usize,
    jointly_accepted: usize,
    parity_failures: usize,
}

impl Summary {
    fn check(&mut self, oracle: &mut GoOracle, label: &str, pattern: &str, print: bool) -> Result<()> {
        let go = oracle.request(&json!({"op": "eval", "pattern": pattern}))?["ok"]
            .as_bool()
            .ok_or("Go eval response missing boolean `ok`")?;
        let incumbent = regex::Regex::new(pattern);
        let candidate = go_regex::Regex::new(pattern);
        let joint = go && incumbent.is_ok();
        let failure = joint && candidate.is_err();
        self.checked += 1;
        self.go_accepted += usize::from(go);
        self.incumbent_accepted += usize::from(incumbent.is_ok());
        self.candidate_accepted += usize::from(candidate.is_ok());
        self.jointly_accepted += usize::from(joint);
        self.parity_failures += usize::from(failure);
        if print || failure {
            let incumbent = match incumbent {
                Ok(_) => "accept",
                Err(regex::Error::CompiledTooBig(_)) => "reject(CompiledTooBig)",
                Err(regex::Error::Syntax(_)) => "reject(Syntax)",
                Err(_) => "reject(Other)",
            };
            let candidate = match candidate {
                Ok(_) => "accept".to_owned(),
                Err(err) => format!("reject({:?})", err.kind()),
            };
            println!(
                "{label}: Go={}, incumbent={incumbent}, candidate={candidate}{}",
                if go { "accept" } else { "reject" },
                if failure { "  PARITY FAILURE" } else { "" }
            );
        }
        Ok(())
    }
}

fn run() -> Result<bool> {
    let verify_dir = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut corpora = vec![verify_dir.join("corpus-feedback.jsonl")];
    let mut quick = false;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--corpus") => corpora.push(PathBuf::from(args.next().ok_or("--corpus requires a path")?)),
            Some("--quick") => quick = true,
            Some("-h" | "--help") => {
                println!("admission_check [--quick] [--corpus PATH]...\n    --quick: run assertion sweeps and corpora only\n    --corpus: JSON array or JSONL of pattern strings/objects with a `pattern` field\n    GO_REGEX_GO_VERSION defaults to {DEFAULT_GO}");
                return Ok(true);
            }
            _ => return Err(format!("unknown argument {arg:?}").into()),
        }
    }
    let go_version = env::var("GO_REGEX_GO_VERSION")
        .ok()
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| DEFAULT_GO.to_owned());
    let mut oracle = GoOracle::start(&verify_dir.join("go-oracle"), &go_version)?;
    let unicode = oracle.request(&json!({"op": "unicode_tables"}))?;
    if unicode["go_version"].as_str() != Some(&format!("go{go_version}")) {
        return Err(format!("expected Go {go_version}, got {}", unicode["go_version"]).into());
    }
    println!(
        "go={} unicode={} incumbent=regex 1.13.2",
        unicode["go_version"], unicode["unicode_version"]
    );

    let mut summary = Summary::default();
    for assertion in ["^", r"\b"] {
        for n in [3354, 3355, 3356] {
            let pattern = format!("(?:{}){{1000}}", assertion.repeat(n));
            summary.check(&mut oracle, &format!("{assertion} x {n} x 1000"), &pattern, true)?;
        }
    }
    if !quick {
        // Prior observed incumbent and candidate first rejections, plus the
        // documented input byte budget. Probe neighbors rather than assume the cuts.
        for boundary in [327_674, 616_808, 1_048_576] {
            for n in boundary - 1..=boundary + 1 {
                summary.check(&mut oracle, &format!("a x {n}"), &"a".repeat(n), true)?;
            }
        }
        let mut names = BTreeSet::from(NEW_SCRIPTS);
        for table in ["categories", "scripts"] {
            for property in unicode[table]
                .as_array()
                .ok_or("Go oracle missing Unicode property list")?
            {
                names.insert(
                    property["name"]
                        .as_str()
                        .ok_or("Go oracle missing Unicode property name")?,
                );
            }
        }
        if names.len() < 212 {
            return Err(format!("expected at least 212 categories/scripts, got {}", names.len()).into());
        }
        println!(
            "checking {} repeated Unicode property patterns (+ and - forms)",
            names.len() * 2
        );
        for property in names {
            for form in ['p', 'P'] {
                let pattern = format!(r"\{form}{{{property}}}{{1000}}");
                summary.check(&mut oracle, &pattern, &pattern, false)?;
            }
        }
    }
    for path in corpora {
        let patterns = corpus_patterns(&path)?;
        println!("checking {} patterns from {}", patterns.len(), path.display());
        for (index, pattern) in patterns.iter().enumerate() {
            summary.check(
                &mut oracle,
                &format!("{} item {}", path.display(), index + 1),
                pattern,
                false,
            )?;
        }
    }
    oracle.finish()?;
    println!(
        "{}",
        json!({
            "checked": summary.checked, "go_accepted": summary.go_accepted,
            "incumbent_accepted": summary.incumbent_accepted, "candidate_accepted": summary.candidate_accepted,
            "jointly_accepted": summary.jointly_accepted, "parity_failures": summary.parity_failures,
        })
    );
    Ok(summary.parity_failures == 0)
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("admission_check: {err}");
            ExitCode::from(2)
        }
    }
}
