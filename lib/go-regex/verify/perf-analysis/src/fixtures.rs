#[derive(serde::Serialize)]
pub struct Case<'a> {
    #[serde(rename = "Name")]
    pub name: &'static str,
    #[serde(rename = "Pattern")]
    pub pattern: &'a str,
    #[serde(rename = "Inputs")]
    pub inputs: Vec<&'a str>,
    #[serde(rename = "Repl")]
    pub repl: &'static str,
    #[serde(rename = "CompileOps")]
    pub compile_ops: usize,
    #[serde(rename = "Loops")]
    pub loops: usize,
}

pub struct Haystacks {
    big_log: String,
    big_nonmatch: String,
    many_matches: String,
    deep_pattern: String,
}

impl Haystacks {
    pub fn new() -> Self {
        Self {
            big_log: format!(
                "2026-12-04T12:00:00Z INFO service=payments host=prod-01 user_id=987654321 {} card=4111-2222-3333-4444 token=secret_abcdef1234567890 ip=10.24.19.88",
                "payload=ok ".repeat(400)
            ),
            big_nonmatch: "2026-12-04T12:00:00Z DEBUG healthcheck status=200 ok ".repeat(200),
            many_matches: "a1b2c3d4e5 ".repeat(200),
            deep_pattern: format!("{}abc{}", "(".repeat(200), ")".repeat(200)),
        }
    }

    pub fn cases(&self) -> Vec<Case<'_>> {
        let big_log = self.big_log.as_str();
        let big_nonmatch = self.big_nonmatch.as_str();
        let case = |name, pattern, inputs, repl, loops| Case {
            name,
            pattern,
            inputs,
            repl,
            compile_ops: 128,
            loops,
        };
        vec![
            case(
                "adp_exclude_literal",
                r"DEBUG healthcheck",
                vec![
                    "2026-12-04 INFO request completed in 12ms",
                    "2026-12-04 DEBUG healthcheck ok",
                    big_log,
                    big_nonmatch,
                ],
                "",
                2_000,
            ),
            case(
                "adp_mask_credit_card",
                r"\b(?:\d{4}[- ]?){3}\d{4}\b",
                vec![
                    "user paid with 4111-2222-3333-4444 today",
                    "no card here at all, just a normal log line",
                    big_log,
                    big_nonmatch,
                ],
                "XXXX-XXXX-XXXX-XXXX",
                500,
            ),
            case(
                "adp_mask_capture_secret",
                r"(token|api_key|password)=([A-Za-z0-9_]+)",
                vec![
                    "auth failed token=secret_abcdef1234567890 retry=1",
                    "normal request path=/v1/items status=200",
                    big_log,
                ],
                "$1=REDACTED",
                2_000,
            ),
            case(
                "adp_mask_named_capture",
                r"(?P<k>user_id)=(?P<v>\d+)",
                vec!["event user_id=12345 action=login", big_log],
                "${k}=***",
                2_000,
            ),
            case(
                "adp_case_insensitive_unicode",
                r"(?i)(error|warn|fatal)\s+\p{L}+",
                vec![
                    "2026-12-04 Error connection refused",
                    "2026-12-04 INFO all systems nominal",
                    big_log,
                ],
                "[$1]",
                750,
            ),
            case(
                "adv_high_repeat_1000",
                r"a{1000}",
                vec!["aaaaaaaaaa", big_nonmatch],
                "X",
                500,
            ),
            case(
                "adv_zero_count_captures",
                r"((a)(b)(c)(d)(e)){0}token=([a-z0-9_]+)",
                vec!["token=abc_123", big_log],
                "token=REDACTED",
                2_000,
            ),
            case(
                "adv_many_matches_replace",
                r"([a-z])(\d)",
                vec![self.many_matches.as_str()],
                "$2:$1",
                200,
            ),
            case(
                "adv_deep_nesting_200",
                &self.deep_pattern,
                vec!["xyz abc def", "no match here"],
                "$1",
                2_000,
            ),
            case(
                "probe_one_pass_prefix",
                r"^user=([a-z]+);id=([0-9]+)$",
                vec!["user=alice;id=12345", "user=bob;id=invalid", big_nonmatch],
                "user=$1;id=***",
                2_000,
            ),
            case(
                "probe_reverse_inner",
                r"\w+@\w+",
                vec!["mail jane@example end", "mail missing at invalid.org", big_nonmatch],
                "<redacted>",
                500,
            ),
        ]
    }
}
