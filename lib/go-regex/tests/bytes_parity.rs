use std::borrow::Cow;

use go_regex::{Regex, verify_tiers::Tier};

const TIERS: [Tier; 7] = [
    Tier::Auto,
    Tier::PrefilterLazyDfa,
    Tier::LazyDfaOnly,
    Tier::TinyCacheLazyDfa,
    Tier::BitState,
    Tier::OnePass,
    Tier::PikeOnly,
];

#[test]
fn malformed_bytes_have_individual_boundaries() {
    let input = b"\x80\xc0\xaf\xe2\x82\xed\xa0\x80\xff\xc3\xa9\xef\xbf\xbd";
    let dot = Regex::new(".").unwrap();
    let mut expected: Vec<_> = (0..9).map(|at| at..at + 1).collect();
    expected.extend([9..11, 11..14]);
    for tier in TIERS {
        let matches: Vec<_> = dot.find_iter_bytes_with_tier(input, tier).collect();
        assert_eq!(
            matches.iter().map(|m| m.range()).collect::<Vec<_>>(),
            expected,
            "{tier:?}"
        );
        for m in matches {
            assert_eq!(m.as_bytes(), &input[m.start()..m.end()]);
        }
    }

    let rune_error = Regex::new(r"\x{FFFD}+").unwrap();
    let matches: Vec<_> = rune_error.find_iter_bytes(input).map(|m| m.range()).collect();
    assert_eq!(matches, [0..9, 11..14]);
    assert_eq!(Regex::new("�").unwrap().find_bytes(input).unwrap().range(), 0..1);

    let empty = Regex::new("").unwrap();
    let matches: Vec<_> = empty.find_iter_bytes(input).map(|m| m.start()).collect();
    assert_eq!(matches, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 14]);
    assert_eq!(
        empty.replace_all_bytes(b"\xe2\x82\xc3\xa9", b"!"),
        &b"!\xe2!\x82!\xc3\xa9!"[..]
    );
}

#[test]
fn captures_and_replacements_return_original_bytes() {
    let input = b"a\xff\x80!";
    let re = Regex::new(r"\b(a)(?:(?<bad>�+)|(?<other>z))").unwrap();
    let caps = re.captures_bytes(input).unwrap();
    assert_eq!(caps.len(), 4);
    assert_eq!(caps.get_match().as_bytes(), b"a\xff\x80");
    assert_eq!(caps.name("bad").unwrap().as_bytes(), b"\xff\x80");
    assert!(caps.get(3).is_none());
    assert!(caps.get(usize::MAX).is_none());
    assert_eq!(
        re.replace_all_bytes(input, b"$bad\xff/${1}/$$/${bad\xff}/$\x80/$\xc3\xa9"),
        &b"\xff\x80\xff/a/$/${bad\xff}/$\x80/!"[..]
    );
    let no_match = Regex::new("xyz").unwrap();
    assert!(matches!(no_match.replace_all_bytes(input, b"\xff"), Cow::Borrowed(bytes) if bytes == input));

    let large = Regex::new(&format!("{}(?<last>�)", "(a)".repeat(16))).unwrap();
    let replacement = b"${17}:$last";
    assert!(matches!(large.replace_all_bytes(input, replacement), Cow::Borrowed(bytes) if bytes == input));
    let input = b"aaaaaaaaaaaaaaaa\xff aaaaaaaaaaaaaaaa\x80";
    let caps = large.captures_bytes(input).unwrap();
    assert_eq!(caps.len(), 18);
    assert_eq!(caps.get(17).unwrap().as_bytes(), b"\xff");
    assert_eq!(large.replace_all_bytes(input, replacement), &b"\xff:\xff \x80:\x80"[..]);
}

#[test]
fn anchored_surrogate_prefix_checks_raw_input_like_go() {
    let re = Regex::new(r"^\x{D800}\x{FFFD}$").unwrap();
    let valid_prefix = b"\xef\xbf\xbd\xff";
    assert_eq!(re.find_bytes(valid_prefix).unwrap().range(), 0..4);
    assert!(!re.is_match_bytes(b"\xff\xef\xbf\xbd"));
    assert!(!re.is_match_bytes(b"\xff\xff"));
}

#[test]
fn forced_tiers_execute_on_malformed_bytes() {
    let examples: &[(Tier, &str, &[u8], [usize; 4])] = &[
        (Tier::OnePass, r"^(?:(?<bad>�)|a)$", b"\xff", [0, 1, 0, 1]),
        (Tier::BitState, r"(?<bad>�+)z?", b"a\xff\x80z", [1, 4, 1, 3]),
        (Tier::PikeOnly, r"(?<bad>�+)z?", b"a\xff\x80z", [1, 4, 1, 3]),
        (Tier::LazyDfaOnly, r"(?<bad>�+)z?", b"a\xff\x80z", [1, 4, 1, 3]),
        (Tier::TinyCacheLazyDfa, r"(?<bad>.)", b"\xff", [0, 1, 0, 1]),
        (
            Tier::PrefilterLazyDfa,
            r"(?:bad:(�+)|good:é+)",
            b"\x80bad:\xffz",
            [1, 6, 5, 6],
        ),
    ];
    for &(tier, pattern, input, expected) in examples {
        let re = Regex::new(pattern).unwrap();
        let mut slots = [usize::MAX; 4];
        let (matched, report) = re.captures_read_bytes_with_tier_report(input, &mut slots, tier);
        assert_eq!(report.executed_tier, tier, "{pattern:?} on {input:?}");
        assert!(matched, "{tier:?}");
        assert_eq!(slots, expected, "{tier:?}");
    }
}

#[derive(serde::Serialize)]
struct Request<'a> {
    pattern: &'a str,
    input: &'a [u8],
    replacement: &'a [u8],
}

#[derive(serde::Deserialize)]
struct Evaluation {
    matched: bool,
    first: Option<[usize; 2]>,
    all: Option<Vec<[usize; 2]>>,
    submatches: Option<Vec<isize>>,
    replaced: Vec<u8>,
    runes: Vec<(u32, usize)>,
}

// Run a single pinned Go oracle process so the matrix compares real byte slices,
// not invalid strings transported through JSON. Set GO_REGEX_GO_VERSION=1.26.11
// to require the live oracle; the fixed regressions also run without Go.
#[test]
fn live_go_byte_parity() {
    use std::{
        fs,
        io::Write,
        process::{Command, Stdio},
    };

    let Some(version) = std::env::var_os("GO_REGEX_GO_VERSION") else {
        return;
    };
    assert_eq!(version, "1.26.11");
    let dir = std::env::temp_dir().join(format!("go-regex-byte-oracle-{}", std::process::id()));
    fs::create_dir(&dir).expect("create isolated Go byte oracle directory");
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    fs::write(dir.join("main.go"), GO_ORACLE).unwrap();

    let byte_values: Vec<_> = (0..=255).collect();
    let patterns = [
        "",
        ".",
        "(?s).+?",
        "a*",
        "a|",
        "�",
        r"^\x{FFFD}{2}$",
        "[^�]+",
        r"[�a]*",
        r"(?m)^.(.*?)$",
        r"\b(?:a+|z)\b",
        r"\B�\B",
        r"(?i)k(.)",
        r"(?i)([éſ])�",
        r"^(?:(?<bad>�)|a)$",
        r"(?<bad>�+?)z?",
        r"(?:bad:(�+)|good:é+)",
        r"^(?P<x>a)?(?P<x>�+)\z",
        r"^\x{D800}\x{FFFD}$",
        r"\x{D800}",
    ];
    let inputs: &[&[u8]] = &[
        b"",
        b"\x80",
        b"\xc0\xaf",
        b"\xe2\x82",
        b"\xed\xa0\x80",
        b"\xff",
        b"\xff\xff",
        b"\xef\xbf\xbd\xff",
        b"\xff\xef\xbf\xbd",
        b"\xf4\x90\x80\x80",
        b"\xf0\x9f\x98\x83\xf0\x9f",
        b"a\xffz\n\xe2\x82\xc3\xa9\n\x80bad:\xff",
        b"\xe2(\xa1\xe0\x9f\x80\xff",
        b"\xe2\x84\xaa\xff\xc3\xa9\x80\xc5\xbf\xc0\xaf",
        b"aa\xffa",
        &byte_values,
    ];
    let replacements: &[&[u8]] = &[b"!", b"$0-$1/${bad}/${x}/$$/${bad\xff}/$\xc3\xa9/$\xff"];
    let mut requests = Vec::new();
    for pattern in patterns {
        for &input in inputs {
            for &replacement in replacements {
                requests.push(Request {
                    pattern,
                    input,
                    replacement,
                });
            }
        }
    }
    let request = serde_json::to_vec(&requests).unwrap();
    let mut go = Command::new("go")
        .args(["run", "main.go"])
        .current_dir(dir)
        .env("GOTOOLCHAIN", "go1.26.11")
        .env("GOWORK", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start pinned Go byte oracle");
    go.stdin.take().unwrap().write_all(&request).unwrap();
    let output = go.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "Go oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<Evaluation> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(requests.len(), expected.len());

    let dot = Regex::new("(?s:.)").unwrap();
    for (req, want) in requests.iter().zip(expected) {
        let input = req.input;
        let re = Regex::new(req.pattern).unwrap();
        let label = || {
            format!(
                "pattern {:?}, input {input:?}, replacement {:?}",
                req.pattern, req.replacement
            )
        };
        assert_eq!(re.is_match_bytes(input), want.matched, "{}", label());
        assert_eq!(
            re.find_bytes(input).map(|m| [m.start(), m.end()]),
            want.first,
            "{}",
            label()
        );
        let caps = re.captures_bytes(input).map(|c| {
            c.iter()
                .flat_map(|m| m.map_or([-1, -1], |m| [m.start() as isize, m.end() as isize]))
                .collect()
        });
        assert_eq!(caps, want.submatches, "{}", label());
        assert_eq!(
            re.replace_all_bytes(input, req.replacement).as_ref(),
            want.replaced,
            "{}",
            label()
        );
        let runes: Vec<_> = dot
            .find_iter_bytes(input)
            .map(|m| {
                let rune = std::str::from_utf8(m.as_bytes()).ok().and_then(|s| s.chars().next());
                (rune.unwrap_or(char::REPLACEMENT_CHARACTER) as u32, m.len())
            })
            .collect();
        assert_eq!(runes, want.runes, "{}", label());

        for tier in TIERS {
            let (matched, _) = re.is_match_bytes_with_tier_report(input, tier);
            assert_eq!(matched, want.matched, "{tier:?}: {}", label());
            let actual: Vec<_> = re
                .find_iter_bytes_with_tier(input, tier)
                .map(|m| [m.start(), m.end()])
                .collect();
            assert_eq!(actual, want.all.as_deref().unwrap_or_default(), "{tier:?}: {}", label());
            let mut slots = vec![usize::MAX; (re.num_subexp() + 1) * 2];
            let (matched, _) = re.captures_read_bytes_with_tier_report(input, &mut slots, tier);
            let actual = matched.then(|| slots.into_iter().map(|slot| slot as isize).collect());
            assert_eq!(actual, want.submatches, "{tier:?}: {}", label());
        }
    }
}

const GO_ORACLE: &str = r#"
package main

import (
    "encoding/json"
    "os"
    "regexp"
    "runtime"
    "unicode/utf8"
)

type request struct {
    Pattern string
    Input []byte
    Replacement []byte
}

type evaluation struct {
    Matched bool `json:"matched"`
    First []int `json:"first"`
    All [][]int `json:"all"`
    Submatches []int `json:"submatches"`
    Replaced []int `json:"replaced"`
    Runes [][2]int `json:"runes"`
}

func main() {
    if runtime.Version() != "go1.26.11" {
        panic("unexpected Go toolchain: " + runtime.Version())
    }
    var requests []request
    if err := json.NewDecoder(os.Stdin).Decode(&requests); err != nil {
        panic(err)
    }
    results := make([]evaluation, 0, len(requests))
    for _, req := range requests {
        re := regexp.MustCompile(req.Pattern)
        matched, err := regexp.Match(req.Pattern, req.Input)
        if err != nil {
            panic(err)
        }
        replaced := re.ReplaceAll(req.Input, req.Replacement)
        result := evaluation{
            Matched: matched, First: re.FindIndex(req.Input), All: re.FindAllIndex(req.Input, -1),
            Submatches: re.FindSubmatchIndex(req.Input), Replaced: make([]int, len(replaced)), Runes: [][2]int{},
        }
        for i, b := range replaced {
            result.Replaced[i] = int(b)
        }
        for rest := req.Input; len(rest) != 0; {
            r, width := utf8.DecodeRune(rest)
            result.Runes = append(result.Runes, [2]int{int(r), width})
            rest = rest[width:]
        }
        results = append(results, result)
    }
    if err := json.NewEncoder(os.Stdout).Encode(results); err != nil {
        panic(err)
    }
}
"#;
