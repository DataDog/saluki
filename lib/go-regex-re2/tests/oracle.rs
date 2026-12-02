use go_regex_re2::{ErrorKind, Regex};
use serde::Deserialize;

#[derive(Deserialize)]
struct Request {
    id: String,
    pattern: String,
    inputs: Vec<String>,
    replacement: String,
    operation: String,
}

#[derive(Deserialize)]
struct ReferenceError {
    #[allow(dead_code)]
    kind: String,
    #[allow(dead_code)]
    message: String,
}

#[derive(Deserialize)]
struct ReferenceInputResult {
    matched: bool,
    captures: Vec<Vec<isize>>,
    output: String,
}

#[derive(Deserialize)]
struct Reference {
    id: String,
    error: Option<ReferenceError>,
    names: Vec<String>,
    results: Vec<ReferenceInputResult>,
}

fn load_jsonl<T: for<'de> Deserialize<'de>>(content: &str) -> Vec<T> {
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("fixture JSONL line should deserialize"))
        .collect()
}

#[test]
fn replay_go_recorded_oracle_fixtures() {
    let requests: Vec<Request> = load_jsonl(include_str!("fixtures/requests.jsonl"));
    let references: Vec<Reference> = load_jsonl(include_str!("fixtures/go-reference.jsonl"));
    assert_eq!(requests.len(), 26);
    assert_eq!(requests.len(), references.len());

    let mut matched_fixtures = 0usize;

    for (req, reference) in requests.iter().zip(references.iter()) {
        assert_eq!(req.id, reference.id);
        assert_eq!(req.operation, "replace_all");

        // Upstream C++ RE2 (without ICU) looks up Unicode script names case-sensitively, whereas Go 1.25+ matches
        // Unicode property names case-insensitively. Keep RE2 unrewritten so the comparison reflects true C++ RE2
        // behavior, assert the documented divergence on fixture-25 (`\p{greek}`), and verify `\p{Greek}` works.
        if req.id == "fixture-25" {
            assert_eq!(req.pattern, r"\p{greek}");
            let err = Regex::new(&req.pattern).expect_err(r"C++ RE2 rejects lowercase Unicode script name \p{greek}");
            assert_eq!(err.kind(), ErrorKind::InvalidSyntax);

            let canonical = Regex::new(r"\p{Greek}").expect(r"C++ RE2 accepts canonical \p{Greek}");
            assert!(canonical.is_match("αβγ").unwrap());
            assert!(!canonical.is_match("abc").unwrap());
            continue;
        }

        match &reference.error {
            Some(_) => {
                let err = Regex::new(&req.pattern).expect_err(&format!(
                    "{} ({:?}): Go rejected pattern, RE2 must also reject it",
                    req.id, req.pattern
                ));
                assert_eq!(
                    err.kind(),
                    ErrorKind::InvalidSyntax,
                    "{} ({:?}): unexpected error kind: {err:?}",
                    req.id,
                    req.pattern
                );
            }
            None => {
                let re = Regex::new(&req.pattern)
                    .unwrap_or_else(|err| panic!("{} ({:?}): RE2 failed to compile: {err}", req.id, req.pattern));
                assert_eq!(
                    re.subexp_names(),
                    reference.names.as_slice(),
                    "{} ({:?}): subexp names mismatch",
                    req.id,
                    req.pattern
                );
                assert_eq!(req.inputs.len(), reference.results.len());

                for (input, expected) in req.inputs.iter().zip(reference.results.iter()) {
                    assert_eq!(
                        re.is_match(input).unwrap(),
                        expected.matched,
                        "{} ({:?}) input={input:?}: is_match mismatch",
                        req.id,
                        req.pattern
                    );

                    let actual_captures: Vec<Vec<isize>> = re
                        .captures_iter(input)
                        .map(|caps| {
                            let caps = caps.expect("oracle fixture captures must lie on UTF-8 boundaries");
                            let mut flat = Vec::with_capacity(caps.len() * 2);
                            for idx in 0..caps.len() {
                                match caps.get(idx) {
                                    Some(matched) => {
                                        flat.push(matched.start() as isize);
                                        flat.push(matched.end() as isize);
                                    }
                                    None => {
                                        flat.push(-1);
                                        flat.push(-1);
                                    }
                                }
                            }
                            flat
                        })
                        .collect();

                    assert_eq!(
                        actual_captures, expected.captures,
                        "{} ({:?}) input={input:?}: captures mismatch",
                        req.id, req.pattern
                    );

                    let actual_output = re
                        .replace_all(input, &req.replacement)
                        .expect("oracle fixture replace_all must succeed");
                    assert_eq!(
                        actual_output.as_ref(),
                        expected.output.as_str(),
                        "{} ({:?}) input={input:?}: replace_all mismatch",
                        req.id,
                        req.pattern
                    );
                }
            }
        }

        matched_fixtures += 1;
    }

    assert_eq!(matched_fixtures, 25);
}

#[test]
fn probe_known_upstream_re2_vs_go_deltas() {
    // Modern RE2 (2025-11-05) supports (?<name>...) in addition to (?P<name>...).
    let named_no_p = Regex::new("(?<n>a)").expect("RE2 supports (?<name>...)");
    assert_eq!(named_no_p.subexp_names(), &["", "n"]);
    assert_eq!(named_no_p.replace_all("a", "[${n}|$n]").unwrap(), "[a|a]");

    // C++ RE2 accepts \C (single byte) whereas Go rejects \C.
    assert!(Regex::new(r"\C").is_ok());

    // C++ RE2 accepts surrogate escapes like \x{D800} (matching Go).
    let surrogate = Regex::new(r"\x{D800}").expect("RE2 accepts surrogate escape");
    assert!(!surrogate.is_match("plain text").unwrap());

    // C++ RE2's ParseInteger overflows at >= 1_000_000_000 and parses the brace clause literally, whereas Go rejects it.
    let overflow = Regex::new("a{99999999999}").expect("RE2 treats overflowing repeat count as literal");
    assert_eq!(
        overflow.find("a{99999999999}").unwrap().map(|m| (m.start(), m.end())),
        Some((0, "a{99999999999}".len()))
    );
    assert!(!overflow.is_match("a").unwrap());

    // C++ RE2 handles separated quantifiers and flags consistently with Go on valid cases.
    assert!(Regex::new(r"a\Q\E+").is_ok());
    assert!(Regex::new("b(?i)+c").is_ok());
    assert!(Regex::new("a+(?i)?b").is_ok());
    assert!(Regex::new(r"a+\Q\E?b").is_ok());
    assert!(Regex::new("a+?(?i)?b").is_ok());
    assert!(Regex::new("a+(?i)*b").is_ok());
    assert!(Regex::new(r"\Q\E*").is_err());
    assert!(Regex::new("(?i)*").is_err());
    assert!(Regex::new("(?R)a").is_err());
    assert!(Regex::new("(?u)a").is_err());
}
