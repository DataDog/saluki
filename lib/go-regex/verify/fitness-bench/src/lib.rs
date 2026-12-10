use std::{fmt, str::FromStr};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Engine {
    Candidate,
    Incumbent,
}

impl FromStr for Engine {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "candidate" => Ok(Self::Candidate),
            "incumbent" => Ok(Self::Incumbent),
            _ => Err(format!("unknown engine {value:?}; expected candidate or incumbent")),
        }
    }
}

impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Candidate => "candidate",
            Self::Incumbent => "incumbent",
        })
    }
}

pub struct Fixture {
    pub name: &'static str,
    pub pattern: String,
    pub inputs: Vec<String>,
    pub replacement: Option<&'static str>,
    pub expected_match: bool,
}

const LINE_BYTES: usize = 4096;
const TIMESTAMP: &str = r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}";
const SECRET: &str =
    r#"(?i)(\b(?:session[_-]?secret|api[_-]?key|access[_-]?token)[ \t]*[:=][ \t]*["']?)[A-Za-z0-9_+/.=-]{1,512}"#;
const COOKIE: &str = r#"(?i)\b(?:set-cookie|cookie)[ \t]*:[ \t]*(?:session|auth|sid)=[^;\r\n]{1,512}"#;
const PREFIX: &str = r"^.{1000}(?:id|ID):";
const ERRORS: &[&str] = &[
    "access was denied while applying the update",
    "broken pipe in request handler",
    "checksum verification failed for downloaded archive",
    "deadline exceeded while waiting for the response",
    "error loading configuration from the environment",
    "file descriptor table was exhausted",
    "gateway refused requests from this upstream",
    "handshake did not complete before timeout",
    "invalid credentials for service account",
    "job could not be enqueued on the remote worker",
    "key rotation has not been completed",
    "lookup for upstream address failed",
    "message could not be delivered to the destination",
    "network connection closed unexpectedly",
    "operation cancelled before transaction commit",
    "permission missing for this resource",
    "queue limit reached while sending events",
    "resource version changed during reconciliation",
    "socket closed before reading the response",
    "temporary failure resolving the destination",
    "upstream returned a malformed response",
    "validation failed for the submitted request",
];

fn long_line(seed: usize, head: &str, tail: &str) -> String {
    let source = ["inventory", "reconciler", "dispatcher", "frontend"][seed % 4];
    let records = ["connection ready", "snapshot cached", "request read", "trace sampled"];
    let mut line = String::with_capacity(LINE_BYTES);
    line.push_str(head);
    for record in 0.. {
        let chunk = format!(
            " service={source} request={:08x} event={} status=ok;",
            (record * 643 + seed * 7919) % 0xfffffff,
            records[(seed + record) % records.len()]
        );
        let remaining = LINE_BYTES - line.len() - tail.len();
        if remaining <= chunk.len() {
            line.push_str(&chunk[..remaining]);
            line.push_str(tail);
            return line;
        }
        line.push_str(&chunk);
    }
    unreachable!()
}
fn single(name: &'static str, pattern: &str, input: String, expected_match: bool) -> Fixture {
    Fixture {
        name,
        pattern: pattern.into(),
        inputs: vec![input],
        replacement: None,
        expected_match,
    }
}

pub fn fixtures() -> Vec<Fixture> {
    // Public synthetic patterns only. Use different leading literals, not one
    // common prefix, to exercise multi-literal search on the 26,480-byte case.
    let large_alternation = (0..512)
        .map(|i| {
            let first = (b'a' + (i % 26) as u8) as char;
            let suffix = if i < 369 { "x" } else { "" };
            format!(
                "{first}-deployment-signal-{i:04x}-route-{:08x}-terminalok{suffix}",
                i * 7919
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    assert_eq!(large_alternation.len(), 26_480);
    let errors = ERRORS.join("|");
    let severity_timestamp = (0..16)
        .map(|i| format!(r"(?:\[(?:FATAL|ERROR|CRITICAL)\][ \t]+[0-9]{{4}}/[0-9]{{2}}/[0-9]{{2}}[ T][0-9:]{{8}}[ \t]+worker-{i:02}\b)"))
        .collect::<Vec<_>>()
        .join("|");
    let deep_json = format!(
        r#"\{{[ \t]*"event"[ \t]*:[ \t]*"(?:request|audit|deployment)"[ \t]*,[ \t]*{}"status"[ \t]*:[ \t]*"(?:failed|broken|blocked)"{}[ \t]*\}}"#,
        (0..10)
            .map(|i| format!(r#"[ \t]*"layer{i}"[ \t]*:[ \t]*\{{[ \t]*"(?:label|name)"[ \t]*:[ \t]*"[^"\r\n]{{1,64}}"[ \t]*,[ \t]*"(?:reason|detail)"[ \t]*:[ \t]*"[^"\r\n]{{1,64}}"[ \t]*,[ \t]*"context"[ \t]*:[ \t]*\{{[ \t]*"#))
            .collect::<String>(),
        r"[ \t]*\}[ \t]*\}".repeat(10)
    );
    let json_line = |seed| {
        let fields = (0..10)
            .map(|layer| format!(r#""layer{layer}":{{"label":"worker-{seed}","detail":"context-{layer}","context":{{"#))
            .collect::<String>();
        let json = format!(r#" {{"event":"audit",{fields}"status":"failed"{}}}"#, "}}".repeat(10));
        long_line(seed, "", &json)
    };
    let broad_severity = [
        "log.level",
        "severity",
        "priority",
        "lvl",
        "loglevel",
        "level",
        "status",
        "alert",
    ]
    .iter()
    .map(|key| {
        format!(
            r#"\b{}["']?[ \t]*[:=][ \t]*["']?(?:FATAL|CRITICAL|ERROR|EMERGENCY|ALERT|PANIC|SEVERE)\b"#,
            regex::escape(key)
        )
    })
    .collect::<Vec<_>>()
    .join("|");
    let large_url = (0..192)
        .map(|i| {
            let (scheme, domain) = [("https", "audit"), ("http", "pipeline"), ("wss", "metrics")][i % 3];
            format!(r"{scheme}://{domain}-{i:03}\.example\.test/v2/event/{:05}", i * 59)
        })
        .collect::<Vec<_>>()
        .join("|");
    let prefix_line = long_line(5, &format!("{}id:", "x".repeat(1000)), "");
    let miss = long_line(0, "", "");
    let mut all = vec![
        single("large_alternation_miss_long", &large_alternation, miss.clone(), false),
        single("error_alternation_miss_long", &errors, miss.clone(), false),
        single(
            "severity_timestamp_miss_long",
            &severity_timestamp,
            long_line(2, "[ERROR] 2026/01/15 11:04:15 worker-99", ""),
            false,
        ),
        single("deep_json_match_long", &deep_json, json_line(0), true),
        single("broad_severity_miss_long", &broad_severity, miss.clone(), false),
        single("secret_512_miss_long", SECRET, miss.clone(), false),
        single("cookie_512_miss_long", COOKIE, miss.clone(), false),
        single(
            "url_alternation_miss_long",
            &large_url,
            long_line(1, "", " source=https://audit-000.example.test/v2/event/99999"),
            false,
        ),
        single("prefix_1000_match_long", PREFIX, prefix_line.clone(), true),
        single("literal_miss_long", "ERROR", miss.clone(), false),
        single("ipv4_miss_long", r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b", miss, false),
        single(
            "timestamp_match_long",
            TIMESTAMP,
            long_line(4, "2026-01-15T11:04:15Z", ""),
            true,
        ),
        Fixture {
            name: "miss_long_diverse32",
            pattern: large_alternation,
            inputs: (0..32).map(|seed| long_line(seed, "", "")).collect(),
            replacement: None,
            expected_match: false,
        },
        Fixture {
            name: "match_long_diverse32",
            pattern: deep_json,
            inputs: (0..32).map(json_line).collect(),
            replacement: None,
            expected_match: true,
        },
    ];
    for (name, pattern, input, template) in [
        (
            "secret_512_replace_all",
            SECRET,
            long_line(
                7,
                "",
                &format!(" api_key={} session_secret={}", "s".repeat(512), "t".repeat(489)),
            ),
            "$1[REDACTED]",
        ),
        (
            "cookie_512_replace_all",
            COOKIE,
            long_line(
                12,
                "",
                &format!(
                    " Cookie: session={}; Secure\nSet-Cookie: auth={}; HttpOnly",
                    "a".repeat(512),
                    "b".repeat(410)
                ),
            ),
            "[REDACTED]",
        ),
        ("prefix_1000_replace_all", PREFIX, prefix_line, "[REDACTED]"),
    ] {
        all.push(Fixture {
            replacement: Some(template),
            ..single(name, pattern, input, true)
        });
    }
    all
}
