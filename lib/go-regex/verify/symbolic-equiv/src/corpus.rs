pub const PATTERNS: &[&str] = &[
    "",
    "é界😀",
    r"\A(?:é|界|😀)\z",
    r"\A[\x{D800}-\x{DFFF}]\z",
    r"[^\x{D800}-\x{DFFF}]",
    r"(?i)k",
    r"(?i)ſ",
    r"(?i)[a-z]",
    r"(?i)[^a-z]",
    r"(?i)[^K]",
    r"(?i)[^ſK]",
    r"(?i)[^\p{Lu}]",
    r"(?i)\W",
    r"(?i)[[:^word:]]",
    r"(?i)[[:upper:]]",
    r"[\x00-\x7f]|é",
    r"\p{L}",
    r"\p{Nd}",
    r"\p{Greek}",
    r"\p{Cyrillic}",
    r"(?i)\x{a7ce}",
    r"[^\p{L}\p{N}]",
    r"\A[[:word:]]*\z",
    r"\b",
    r"\B",
    r"\b(\w+)\b",
    r"\B(é)\B",
    r"\bK\b|\BK\B",
    r"(?:\b|\B)(a*)",
    r"\A\B\z",
    r"^a$",
    r"(?m)^a$",
    r"(?m)^(a*)$",
    r"(?m)^$",
    r"(?m)^a\z|\A(a)$",
    r"^.$",
    r"(?s)^.$",
    r"(?s:(.))(?-s:(.))",
    r"(?im-s)^(foo|bar)\b$",
    r"(?isU)\A(.*?)(.*)\z",
    r"a\Q\E+",
    r"a+\Q\E?b",
    r"a+\Q\E{0,1}b",
    r"\Qab\E+\Q\E?c",
    r"a+\Q\E*",
    r"(?U)(a+)\Q\E?b",
    r"a*(?i)*b",
    r"\Q(?i)[a-z]{2}\E",
    r"\Q[unclosed",
    r"(a){0}",
    r"(a)(b){0}(c)",
    r"((a)|(b)){0}",
    r"((a){0})+",
    r"((a){0}){0}",
    r"(?P<x>a){0}(?P<x>b)",
    r"((a)+|(b)c){0}",
    r"(a){0,0}(b)?",
    r"(a|ab)",
    r"(ab|a)",
    r"(?:|a)b?",
    r"(a|)",
    r"((a)?b)*",
    r"(a?)*",
    r"(a*)*",
    r"((a)?)*?",
    r"((a)|(b))*",
    r"((ab)?){1,3}",
    r"(?U)(a+)(a*)",
    r"(?U)(a+?)(a*)",
    r"(?U)(a*?)(?-U:(a+))",
    r"(?U)(a{1,3})(a?)",
    r"(?:é|界)*",
    r"(é*)|界",
    r"(?m)(^é?$|界)",
    // ADP logs_config.processing_rules fixtures from bin/agent-data-plane/src/cli/run.rs.
    r"[[]",
    r"[\w-\.]",
    r"^{",
    r"\Q[\w]{...}\E",
    r"\033\[3[0-9]m",
    r"\<ERROR\>",
    r"(?P<1>a)(?P<x>hi)|(?P<x>bye)(b){0}",
    r"\d{4}-\d{2}-\d{2}",
    r"^\d{4}-\d{2}-\d{2}",
];

// ---------- Closed-loop feedback corpus ----------
/// Default `--feedback-file`, relative to the `symbolic-equiv` crate directory the `Makefile` runs from.
pub const DEFAULT_FEEDBACK_FILE: &str = "../corpus-feedback.jsonl";
const KINDS: &[&str] = &["semantic", "perf"];
const ORIGINS: &[&str] = &["diff-verify", "smallcheck", "perf-fuzz", "symbolic-equiv", "session-seed"];

/// One line of `corpus-feedback.jsonl`; entries are unique by `(pattern, input, replacement)`.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackEntry {
    pub pattern: String,
    pub input: String,
    pub replacement: String,
    pub kind: String,
    pub origin: String,
    pub note: String,
}

type Key = (String, String, String);

impl FeedbackEntry {
    fn key(&self) -> Key {
        (self.pattern.clone(), self.input.clone(), self.replacement.clone())
    }
}

/// The closed-loop corpus shared with diff-verify and the go-regex regression tests.
pub struct Feedback {
    pub path: std::path::PathBuf,
    pub entries: Vec<FeedbackEntry>,
    keys: std::collections::HashSet<Key>,
    /// The file is non-empty and its last line lacks a newline.
    unterminated: bool,
}

impl Feedback {
    /// Loads the corpus; a missing file is an empty corpus that the first appended witness creates.
    pub fn load(path: std::path::PathBuf) -> Result<Self, String> {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(format!("read feedback corpus {}: {err}", path.display())),
        };
        let mut feedback = Self {
            unterminated: !text.is_empty() && !text.ends_with('\n'),
            path,
            entries: Vec::new(),
            keys: Default::default(),
        };
        for (line_no, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let at = format!("{}:{}", feedback.path.display(), line_no + 1);
            let entry: FeedbackEntry =
                serde_json::from_str(line).map_err(|err| format!("{at}: invalid feedback entry: {err}"))?;
            if !KINDS.contains(&entry.kind.as_str()) || !ORIGINS.contains(&entry.origin.as_str()) {
                return Err(format!("{at}: unknown kind {:?} or origin {:?}", entry.kind, entry.origin));
            }
            if !feedback.keys.insert(entry.key()) {
                return Err(format!("{at}: duplicate (pattern, input, replacement) {:?}", entry.key()));
            }
            feedback.entries.push(entry);
        }
        Ok(feedback)
    }

    /// Distinct patterns in file order.
    pub fn patterns(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.entries.iter().filter(|e| seen.insert(e.pattern.as_str())).map(|e| e.pattern.clone()).collect()
    }

    /// Appends `entry` unless an entry with the same key exists; returns whether it was appended.
    pub fn record(&mut self, entry: FeedbackEntry) -> Result<bool, String> {
        use std::io::Write;
        let key = entry.key();
        if self.keys.contains(&key) {
            return Ok(false);
        }
        let mut line = String::from(if self.unterminated { "\n" } else { "" });
        line.push_str(&serde_json::to_string(&entry).expect("feedback entries serialize"));
        line.push('\n');
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .map_err(|err| format!("append to {}: {err}", self.path.display()))?;
        self.unterminated = false;
        self.keys.insert(key);
        self.entries.push(entry);
        Ok(true)
    }
}
