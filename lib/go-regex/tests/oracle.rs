//! Replays Go-recorded reference oracle fixtures against `go_regex::Regex`.
//!
//! These tests use pre-recorded outputs from Go's `regexp` package and require no Go toolchain at test time.

use go_regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct OracleRequest {
    id: String,
    pattern: String,
    inputs: Vec<String>,
    replacement: String,
}

#[derive(Deserialize)]
struct OracleReference {
    id: String,
    error: Option<serde_json::Value>,
    names: Vec<String>,
    results: Vec<Evaluation>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Evaluation {
    matched: bool,
    captures: Vec<Vec<i64>>,
    output: String,
}

fn evaluate(regex: &Regex, haystack: &str, replacement: &str) -> Evaluation {
    let captures = regex
        .captures_iter(haystack)
        .map(|cap| {
            cap.iter()
                .flat_map(|matched| {
                    matched.map_or([-1, -1], |m| {
                        [
                            i64::try_from(m.start()).expect("offset fits i64"),
                            i64::try_from(m.end()).expect("offset fits i64"),
                        ]
                    })
                })
                .collect()
        })
        .collect();

    Evaluation {
        matched: regex.is_match(haystack),
        captures,
        output: regex.replace_all(haystack, replacement).into_owned(),
    }
}

#[test]
fn recorded_go_oracle_fixtures_match() {
    let requests: Vec<OracleRequest> = include_str!("fixtures/requests.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid request fixture"))
        .collect();
    let references: Vec<OracleReference> = include_str!("fixtures/go-reference.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid reference fixture"))
        .collect();

    assert_eq!(requests.len(), references.len());
    assert_eq!(requests.len(), 26);

    for (req, expected) in requests.iter().zip(&references) {
        assert_eq!(req.id, expected.id);

        let compiled = Regex::new(&req.pattern);

        if expected.error.is_some() {
            assert!(
                compiled.is_err(),
                "{}: accepted invalid Go pattern {:?}",
                req.id,
                req.pattern
            );
            continue;
        }

        let regex = compiled.unwrap_or_else(|err| panic!("{}: failed to compile {:?}: {err}", req.id, req.pattern));

        assert_eq!(
            regex.subexp_names(),
            expected.names.as_slice(),
            "{}: capture names mismatch",
            req.id
        );

        let actual_results: Vec<Evaluation> = req
            .inputs
            .iter()
            .map(|input| evaluate(&regex, input, &req.replacement))
            .collect();
        assert_eq!(
            actual_results, expected.results,
            "{}: evaluation mismatch for pattern {:?}",
            req.id, req.pattern
        );
    }
}

#[test]
fn alternation_capture_priority_matches_go() {
    // Regression test for upstream rust-lang/regex#1400 (fixed in regex >= 1.13.2).
    let regex = Regex::new(".*a(b).*|.*b.*").expect("pattern compiles");
    let caps = regex.captures("ab").expect("pattern matches");
    assert_eq!(caps.get(0).map(|m| m.as_str()), Some("ab"));
    assert_eq!(caps.get(1).map(|m| m.as_str()), Some("b"));
    assert_eq!(regex.replace_all("ab", "${1}X/$0/$$"), "bX/ab/$");
}
