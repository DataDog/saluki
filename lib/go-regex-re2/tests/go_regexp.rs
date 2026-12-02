//! Go `regexp` Perl-mode test vectors derived from Go's `src/regexp/all_test.go`, `src/regexp/find_test.go`,
//! `src/regexp/example_test.go`, and `src/regexp/exec_test.go`.

use go_regex_re2::{ErrorKind, Regex};

#[test]
fn go_good_and_bad_compile() {
    let good_re = [
        "",
        ".",
        "^.$",
        "a",
        "a*",
        "a+",
        "a?",
        "a|b",
        "a*|b*",
        "(a*|b)(c*|d)",
        "[a-z]",
        r"[a-abc-c\-\]\[]",
        "[a-z]+",
        "[abc]",
        "[^1234]",
        r"[^\n]",
        r"\!\\",
    ];
    for pat in good_re {
        Regex::new(pat).unwrap_or_else(|err| panic!("goodRe {pat:?} failed to compile: {err}"));
    }

    let bad_re_syntax = [
        "*", "+", "?", "(abc", "abc)", "x[a-z", "[z-a]", r"abc\", "a**", "a*+", r"\x",
    ];
    for pat in bad_re_syntax {
        let err = Regex::new(pat).expect_err(&format!("badRe {pat:?} must fail"));
        assert_eq!(err.kind(), ErrorKind::InvalidSyntax, "badRe {pat:?}: {err}");
    }

    let too_large = r"\pL".repeat(27000);
    let err = Regex::new(&too_large).expect_err("27000x \\pL must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit, "27000x \\pL: {err}");
}

struct FindCase {
    pat: &'static str,
    text: &'static str,
    max: isize,
    matches: &'static [&'static [isize]],
}

#[test]
fn go_find_tests() {
    // Ported from Go's `findTests` in `src/regexp/find_test.go`.
    // The 6 invalid-UTF-8 `\xff` / `\xc2\x00` haystack entries cannot exist in Rust `&str` and are omitted.
    let cases: &[FindCase] = &[
        FindCase {
            pat: "",
            text: "",
            max: -1,
            matches: &[&[0, 0]],
        },
        FindCase {
            pat: "^abcdefg",
            text: "abcdefg",
            max: -1,
            matches: &[&[0, 7]],
        },
        FindCase {
            pat: "a+",
            text: "baaab",
            max: -1,
            matches: &[&[1, 4]],
        },
        FindCase {
            pat: "a",
            text: "bababaab",
            max: -1,
            matches: &[&[1, 2], &[3, 4], &[5, 6], &[6, 7]],
        },
        FindCase {
            pat: "a",
            text: "bababaab",
            max: 0,
            matches: &[],
        },
        FindCase {
            pat: "a",
            text: "bababaab",
            max: 1,
            matches: &[&[1, 2]],
        },
        FindCase {
            pat: "a",
            text: "bababaab",
            max: 2,
            matches: &[&[1, 2], &[3, 4]],
        },
        FindCase {
            pat: "a",
            text: "bababaab",
            max: 3,
            matches: &[&[1, 2], &[3, 4], &[5, 6]],
        },
        FindCase {
            pat: "a",
            text: "bababaab",
            max: 4,
            matches: &[&[1, 2], &[3, 4], &[5, 6], &[6, 7]],
        },
        FindCase {
            pat: "a",
            text: "bababaab",
            max: 5,
            matches: &[&[1, 2], &[3, 4], &[5, 6], &[6, 7]],
        },
        FindCase {
            pat: "abcd..",
            text: "abcdef",
            max: -1,
            matches: &[&[0, 6]],
        },
        FindCase {
            pat: "a",
            text: "a",
            max: -1,
            matches: &[&[0, 1]],
        },
        FindCase {
            pat: "x",
            text: "y",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: "b",
            text: "abc",
            max: -1,
            matches: &[&[1, 2]],
        },
        FindCase {
            pat: ".",
            text: "a",
            max: -1,
            matches: &[&[0, 1]],
        },
        FindCase {
            pat: ".*",
            text: "abcdef",
            max: -1,
            matches: &[&[0, 6]],
        },
        FindCase {
            pat: "^",
            text: "abcde",
            max: -1,
            matches: &[&[0, 0]],
        },
        FindCase {
            pat: "$",
            text: "abcde",
            max: -1,
            matches: &[&[5, 5]],
        },
        FindCase {
            pat: "^abcd$",
            text: "abcd",
            max: -1,
            matches: &[&[0, 4]],
        },
        FindCase {
            pat: "^bcd'",
            text: "abcdef",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: "^abcd$",
            text: "abcde",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: "a+",
            text: "baaab",
            max: -1,
            matches: &[&[1, 4]],
        },
        FindCase {
            pat: "a*",
            text: "baaab",
            max: -1,
            matches: &[&[0, 0], &[1, 4], &[5, 5]],
        },
        FindCase {
            pat: "[a-z]+",
            text: "abcd",
            max: -1,
            matches: &[&[0, 4]],
        },
        FindCase {
            pat: "[^a-z]+",
            text: "ab1234cd",
            max: -1,
            matches: &[&[2, 6]],
        },
        FindCase {
            pat: r"[a\-\]z]+",
            text: "az]-bcz",
            max: -1,
            matches: &[&[0, 4], &[6, 7]],
        },
        FindCase {
            pat: r"[^\n]+",
            text: "abcd\n",
            max: -1,
            matches: &[&[0, 4]],
        },
        FindCase {
            pat: "[日本語]+",
            text: "日本語日本語",
            max: -1,
            matches: &[&[0, 18]],
        },
        FindCase {
            pat: "日本語+",
            text: "日本語",
            max: -1,
            matches: &[&[0, 9]],
        },
        FindCase {
            pat: "日本語+",
            text: "日本語語語語",
            max: -1,
            matches: &[&[0, 18]],
        },
        FindCase {
            pat: "()",
            text: "",
            max: -1,
            matches: &[&[0, 0, 0, 0]],
        },
        FindCase {
            pat: "(a)",
            text: "a",
            max: -1,
            matches: &[&[0, 1, 0, 1]],
        },
        FindCase {
            pat: "(.)(.)",
            text: "日a",
            max: -1,
            matches: &[&[0, 4, 0, 3, 3, 4]],
        },
        FindCase {
            pat: "(.*)",
            text: "",
            max: -1,
            matches: &[&[0, 0, 0, 0]],
        },
        FindCase {
            pat: "(.*)",
            text: "abcd",
            max: -1,
            matches: &[&[0, 4, 0, 4]],
        },
        FindCase {
            pat: "(..)(..)",
            text: "abcd",
            max: -1,
            matches: &[&[0, 4, 0, 2, 2, 4]],
        },
        FindCase {
            pat: "(([^xyz]*)(d))",
            text: "abcd",
            max: -1,
            matches: &[&[0, 4, 0, 4, 0, 3, 3, 4]],
        },
        FindCase {
            pat: "((a|b|c)*(d))",
            text: "abcd",
            max: -1,
            matches: &[&[0, 4, 0, 4, 2, 3, 3, 4]],
        },
        FindCase {
            pat: "(((a|b|c)*)(d))",
            text: "abcd",
            max: -1,
            matches: &[&[0, 4, 0, 4, 0, 3, 2, 3, 3, 4]],
        },
        FindCase {
            pat: r"\a\f\n\r\t\v",
            text: "\x07\x0c\n\r\t\x0b",
            max: -1,
            matches: &[&[0, 6]],
        },
        FindCase {
            pat: r"[\a\f\n\r\t\v]+",
            text: "\x07\x0c\n\r\t\x0b",
            max: -1,
            matches: &[&[0, 6]],
        },
        FindCase {
            pat: "a*(|(b))c*",
            text: "aacc",
            max: -1,
            matches: &[&[0, 4, 2, 2, -1, -1]],
        },
        FindCase {
            pat: "(.*).*",
            text: "ab",
            max: -1,
            matches: &[&[0, 2, 0, 2]],
        },
        FindCase {
            pat: "[.]",
            text: ".",
            max: -1,
            matches: &[&[0, 1]],
        },
        FindCase {
            pat: "/$",
            text: "/abc/",
            max: -1,
            matches: &[&[4, 5]],
        },
        FindCase {
            pat: "/$",
            text: "/abc",
            max: -1,
            matches: &[],
        },
        // multiple matches
        FindCase {
            pat: ".",
            text: "abc",
            max: -1,
            matches: &[&[0, 1], &[1, 2], &[2, 3]],
        },
        FindCase {
            pat: "(.)",
            text: "abc",
            max: -1,
            matches: &[&[0, 1, 0, 1], &[1, 2, 1, 2], &[2, 3, 2, 3]],
        },
        FindCase {
            pat: ".(.)",
            text: "abcd",
            max: -1,
            matches: &[&[0, 2, 1, 2], &[2, 4, 3, 4]],
        },
        FindCase {
            pat: "ab*",
            text: "abbaab",
            max: -1,
            matches: &[&[0, 3], &[3, 4], &[4, 6]],
        },
        FindCase {
            pat: "a(b*)",
            text: "abbaab",
            max: -1,
            matches: &[&[0, 3, 1, 3], &[3, 4, 4, 4], &[4, 6, 5, 6]],
        },
        // fixed bugs
        FindCase {
            pat: "ab$",
            text: "cab",
            max: -1,
            matches: &[&[1, 3]],
        },
        FindCase {
            pat: "axxb$",
            text: "axxcb",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: "data",
            text: "daXY data",
            max: -1,
            matches: &[&[5, 9]],
        },
        FindCase {
            pat: "da(.)a$",
            text: "daXY data",
            max: -1,
            matches: &[&[5, 9, 7, 8]],
        },
        FindCase {
            pat: "zx+",
            text: "zzx",
            max: -1,
            matches: &[&[1, 3]],
        },
        FindCase {
            pat: "ab$",
            text: "abcab",
            max: -1,
            matches: &[&[3, 5]],
        },
        FindCase {
            pat: "(aa)*$",
            text: "a",
            max: -1,
            matches: &[&[1, 1, -1, -1]],
        },
        FindCase {
            pat: "(?:.|(?:.a))",
            text: "",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: "(?:A(?:A|a))",
            text: "Aa",
            max: -1,
            matches: &[&[0, 2]],
        },
        FindCase {
            pat: "(?:A|(?:A|a))",
            text: "a",
            max: -1,
            matches: &[&[0, 1]],
        },
        FindCase {
            pat: "(a){0}",
            text: "",
            max: -1,
            matches: &[&[0, 0, -1, -1]],
        },
        FindCase {
            pat: "(?-s)(?:(?:^).)",
            text: "\n",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: "(?s)(?:(?:^).)",
            text: "\n",
            max: -1,
            matches: &[&[0, 1]],
        },
        FindCase {
            pat: "(?:(?:^).)",
            text: "\n",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"\b",
            text: "x",
            max: -1,
            matches: &[&[0, 0], &[1, 1]],
        },
        FindCase {
            pat: r"\b",
            text: "xx",
            max: -1,
            matches: &[&[0, 0], &[2, 2]],
        },
        FindCase {
            pat: r"\b",
            text: "x y",
            max: -1,
            matches: &[&[0, 0], &[1, 1], &[2, 2], &[3, 3]],
        },
        FindCase {
            pat: r"\b",
            text: "xx yy",
            max: -1,
            matches: &[&[0, 0], &[2, 2], &[3, 3], &[5, 5]],
        },
        FindCase {
            pat: r"\B",
            text: "x",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"\B",
            text: "xx",
            max: -1,
            matches: &[&[1, 1]],
        },
        FindCase {
            pat: r"\B",
            text: "x y",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"\B",
            text: "xx yy",
            max: -1,
            matches: &[&[1, 1], &[4, 4]],
        },
        FindCase {
            pat: "(|a)*",
            text: "aa",
            max: -1,
            matches: &[&[0, 0, 0, 0], &[1, 1, 1, 1], &[2, 2, 2, 2]],
        },
        FindCase {
            pat: "0A|0[aA]",
            text: "0a",
            max: -1,
            matches: &[&[0, 2]],
        },
        FindCase {
            pat: "0[aA]|0A",
            text: "0a",
            max: -1,
            matches: &[&[0, 2]],
        },
        // RE2 tests
        FindCase {
            pat: r"[^\S\s]",
            text: "abcd",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"[^\S[:space:]]",
            text: "abcd",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"[^\D\d]",
            text: "abcd",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"[^\D[:digit:]]",
            text: "abcd",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"(?i)\W",
            text: "x",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"(?i)\W",
            text: "k",
            max: -1,
            matches: &[],
        },
        FindCase {
            pat: r"(?i)\W",
            text: "s",
            max: -1,
            matches: &[],
        },
        // backslash-escaped punctuation
        FindCase {
            pat: r#"\!\"\#\$\%\&\'\(\)\*\+\,\-\.\/\:\;\<\=\>\?\@\[\\\]\^\_\{\|\}\~"#,
            text: r##"!"#$%&'()*+,-./:;<=>?@[\]^_{|}~"##,
            max: -1,
            matches: &[&[0, 31]],
        },
        FindCase {
            pat: r#"[\!\"\#\$\%\&\'\(\)\*\+\,\-\.\/\:\;\<\=\>\?\@\[\\\]\^\_\{\|\}\~]+"#,
            text: r##"!"#$%&'()*+,-./:;<=>?@[\]^_{|}~"##,
            max: -1,
            matches: &[&[0, 31]],
        },
        FindCase {
            pat: r"\`",
            text: "`",
            max: -1,
            matches: &[&[0, 1]],
        },
        FindCase {
            pat: r"[\`]+",
            text: "`",
            max: -1,
            matches: &[&[0, 1]],
        },
    ];

    for case in cases {
        let re = Regex::new(case.pat).unwrap_or_else(|err| panic!("compile {:?}: {err}", case.pat));
        let limit = if case.max < 0 { usize::MAX } else { case.max as usize };

        if case.max != 0 {
            assert_eq!(
                re.is_match(case.text).unwrap(),
                !case.matches.is_empty(),
                "is_match({:?}, {:?})",
                case.pat,
                case.text
            );

            let first_find = re
                .find(case.text)
                .unwrap()
                .map(|m| (m.start() as isize, m.end() as isize));
            let want_first = case.matches.first().map(|m| (m[0], m[1]));
            assert_eq!(first_find, want_first, "find({:?}, {:?})", case.pat, case.text);

            let first_caps: Option<Vec<isize>> = re.captures(case.text).unwrap().map(|caps| {
                (0..caps.len())
                    .flat_map(|i| match caps.get(i) {
                        Some(m) => [m.start() as isize, m.end() as isize],
                        None => [-1, -1],
                    })
                    .collect()
            });
            let want_caps = case.matches.first().map(|m| m.to_vec());
            assert_eq!(first_caps, want_caps, "captures({:?}, {:?})", case.pat, case.text);
        }

        let all_find: Vec<(isize, isize)> = re
            .find_iter(case.text)
            .take(limit)
            .map(|m| {
                let m = m.unwrap();
                (m.start() as isize, m.end() as isize)
            })
            .collect();
        let want_all_find: Vec<(isize, isize)> = case.matches.iter().map(|m| (m[0], m[1])).collect();
        assert_eq!(
            all_find, want_all_find,
            "find_iter({:?}, {:?}, max={})",
            case.pat, case.text, case.max
        );

        let all_caps: Vec<Vec<isize>> = re
            .captures_iter(case.text)
            .take(limit)
            .map(|caps| {
                let caps = caps.unwrap();
                (0..caps.len())
                    .flat_map(|i| match caps.get(i) {
                        Some(m) => [m.start() as isize, m.end() as isize],
                        None => [-1, -1],
                    })
                    .collect()
            })
            .collect();
        let want_all_caps: Vec<Vec<isize>> = case.matches.iter().map(|m| m.to_vec()).collect();
        assert_eq!(
            all_caps, want_all_caps,
            "captures_iter({:?}, {:?}, max={})",
            case.pat, case.text, case.max
        );
    }

    // Long set of matches case from findTests (36 single-char matches).
    let re = Regex::new(".").unwrap();
    let long = "qwertyuiopasdfghjklzxcvbnm1234567890";
    let spans: Vec<(usize, usize)> = re
        .find_iter(long)
        .map(|m| {
            let m = m.unwrap();
            (m.start(), m.end())
        })
        .collect();
    let expected: Vec<(usize, usize)> = (0..36).map(|i| (i, i + 1)).collect();
    assert_eq!(spans, expected);
}

#[test]
fn go_replace_all_and_example_tests() {
    // Ported from Go's replaceTests in src/regexp/all_test.go.
    let cases = [
        // Empty input and/or replacement with empty pattern
        ("", "", "", ""),
        ("", "x", "", "x"),
        ("", "", "abc", "abc"),
        ("", "x", "abc", "xaxbxcx"),
        // Empty input and/or replacement with non-empty pattern
        ("b", "", "", ""),
        ("b", "x", "", ""),
        ("b", "", "abc", "ac"),
        ("b", "x", "abc", "axc"),
        ("y", "", "", ""),
        ("y", "x", "", ""),
        ("y", "", "abc", "abc"),
        ("y", "x", "abc", "abc"),
        // Multibyte characters
        ("[a-c]*", "x", "\u{65e5}", "x\u{65e5}x"),
        ("[^\u{65e5}]", "x", "abc\u{65e5}def", "xxx\u{65e5}xxx"),
        // Start and end of string
        ("^[a-c]*", "x", "abcdabc", "xdabc"),
        ("[a-c]*$", "x", "abcdabc", "abcdx"),
        ("^[a-c]*$", "x", "abcdabc", "abcdabc"),
        ("^[a-c]*", "x", "abc", "x"),
        ("[a-c]*$", "x", "abc", "x"),
        ("^[a-c]*$", "x", "abc", "x"),
        ("^[a-c]*", "x", "dabce", "xdabce"),
        ("[a-c]*$", "x", "dabce", "dabcex"),
        ("^[a-c]*$", "x", "dabce", "dabce"),
        ("^[a-c]*", "x", "", "x"),
        ("[a-c]*$", "x", "", "x"),
        ("^[a-c]*$", "x", "", "x"),
        ("^[a-c]+", "x", "abcdabc", "xdabc"),
        ("[a-c]+$", "x", "abcdabc", "abcdx"),
        ("^[a-c]+$", "x", "abcdabc", "abcdabc"),
        ("^[a-c]+", "x", "abc", "x"),
        ("[a-c]+$", "x", "abc", "x"),
        ("^[a-c]+$", "x", "abc", "x"),
        ("^[a-c]+", "x", "dabce", "dabce"),
        ("[a-c]+$", "x", "dabce", "dabce"),
        ("^[a-c]+$", "x", "dabce", "dabce"),
        ("^[a-c]+", "x", "", ""),
        ("[a-c]+$", "x", "", ""),
        ("^[a-c]+$", "x", "", ""),
        // Other cases
        ("abc", "def", "abcdefg", "defdefg"),
        ("bc", "BC", "abcbcdcdedef", "aBCBCdcdedef"),
        ("abc", "", "abcdabc", "d"),
        ("x", "xXx", "xxxXxxx", "xXxxXxxXxXxXxxXxxXx"),
        ("abc", "d", "", ""),
        ("abc", "d", "abc", "d"),
        (".+", "x", "abc", "x"),
        ("[a-c]*", "x", "def", "xdxexfx"),
        ("[a-c]+", "x", "abcbcdcdedef", "xdxdedef"),
        ("[a-c]*", "x", "abcbcdcdedef", "xdxdxexdxexfx"),
        // Substitutions
        ("a+", "($0)", "banana", "b(a)n(a)n(a)"),
        ("a+", "(${0})", "banana", "b(a)n(a)n(a)"),
        ("a+", "(${0})$0", "banana", "b(a)an(a)an(a)a"),
        ("hello, (.+)", "goodbye, ${1}", "hello, world", "goodbye, world"),
        ("hello, (.+)", "goodbye, $1x", "hello, world", "goodbye, "),
        ("hello, (.+)", "goodbye, ${1}x", "hello, world", "goodbye, worldx"),
        (
            "hello, (.+)",
            "<$0><$1><$2><$3>",
            "hello, world",
            "<hello, world><world><><>",
        ),
        (
            "hello, (?P<noun>.+)",
            "goodbye, $noun!",
            "hello, world",
            "goodbye, world!",
        ),
        (
            "hello, (?P<noun>.+)",
            "goodbye, ${noun}",
            "hello, world",
            "goodbye, world",
        ),
        ("(?P<x>hi)|(?P<x>bye)", "$x$x$x", "hi", "hihihi"),
        ("(?P<x>hi)|(?P<x>bye)", "$x$x$x", "bye", "byebyebye"),
        ("(?P<x>hi)|(?P<x>bye)", "$xyz", "hi", ""),
        ("(?P<x>hi)|(?P<x>bye)", "${x}yz", "hi", "hiyz"),
        ("(?P<x>hi)|(?P<x>bye)", "hello $$x", "hi", "hello $x"),
        ("a+", "${oops", "aaa", "${oops"),
        ("a+", "$$", "aaa", "$"),
        ("a+", "$", "aaa", "$"),
        // Substitution when subexpression isn't found
        ("(x)?", "$1", "123", "123"),
        ("abc", "$1", "123", "123"),
        // Substitutions involving a (x){0}
        ("(a)(b){0}(c)", ".$1|$3.", "xacxacx", "x.a|c.x.a|c.x"),
        ("(a)(((b))){0}c", ".$1.", "xacxacx", "x.a.x.a.x"),
        (
            "((a(b){0}){3}){5}(h)",
            "y caramb$2",
            "say aaaaaaaaaaaaaaaah",
            "say ay caramba",
        ),
        (
            "((a(b){0}){3}){5}h",
            "y caramb$2",
            "say aaaaaaaaaaaaaaaah",
            "say ay caramba",
        ),
    ];

    for (pat, repl, input, want) in cases {
        let re = Regex::new(pat).unwrap_or_else(|err| panic!("compile {pat:?}: {err}"));
        let got = re.replace_all(input, repl).unwrap();
        assert_eq!(got, want, "{pat:?}.replace_all({input:?}, {repl:?}).unwrap()");
    }

    // ExampleRegexp_ReplaceAllString (including digit-leading named capture (?P<1W>x*)) from example_test.go.
    let re = Regex::new("a(x*)b").unwrap();
    assert_eq!(re.replace_all("-ab-axxb-", "T").unwrap(), "-T-T-");
    assert_eq!(re.replace_all("-ab-axxb-", "$1").unwrap(), "--xx-");
    assert_eq!(re.replace_all("-ab-axxb-", "$1W").unwrap(), "---");
    assert_eq!(re.replace_all("-ab-axxb-", "${1}W").unwrap(), "-W-xxW-");

    let re2 = Regex::new("a(?P<1W>x*)b").unwrap();
    assert_eq!(re2.replace_all("-ab-axxb-", "$1W").unwrap(), "--xx-");
    assert_eq!(re2.replace_all("-ab-axxb-", "${1}W").unwrap(), "-W-xxW-");

    // ExampleRegexp_ExpandString from example_test.go.
    let kv = Regex::new(r"(?m)(?P<key>\w+):\s+(?P<value>\w+)$").unwrap();
    let content =
        "\n\t# comment line\n\toption1: value1\n\toption2: value2\n\n\t# another comment line\n\toption3: value3\n";
    let mut expanded = String::new();
    for caps in kv.captures_iter(content) {
        caps.unwrap().expand("$key=$value\n", &mut expanded);
    }
    assert_eq!(expanded, "option1=value1\noption2=value2\noption3=value3\n");
}

struct SubexpCase {
    pat: &'static str,
    num: usize,
    names: &'static [&'static str],
    indices: &'static [(&'static str, Option<usize>)],
}

#[test]
fn go_subexp_parse_and_long_backtrack_tests() {
    // Ported from subexpCases in src/regexp/all_test.go.
    let empty_indices: &[(&str, Option<usize>)] = &[("", None), ("missing", None)];
    let cases = [
        SubexpCase {
            pat: "",
            num: 0,
            names: &[""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: ".*",
            num: 0,
            names: &[""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: "abba",
            num: 0,
            names: &[""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: "ab(b)a",
            num: 1,
            names: &["", ""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: "ab(.*)a",
            num: 1,
            names: &["", ""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: "(.*)ab(.*)a",
            num: 2,
            names: &["", "", ""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: "(.*)(ab)(.*)a",
            num: 3,
            names: &["", "", "", ""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: "(.*)((a)b)(.*)a",
            num: 4,
            names: &["", "", "", "", ""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: r"(.*)(\(ab)(.*)a",
            num: 3,
            names: &["", "", "", ""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: r"(.*)(\(a\)b)(.*)a",
            num: 3,
            names: &["", "", "", ""],
            indices: empty_indices,
        },
        SubexpCase {
            pat: "(?P<foo>.*)(?P<bar>(a)b)(?P<foo>.*)a",
            num: 4,
            names: &["", "foo", "bar", "", "foo"],
            indices: &[("", None), ("missing", None), ("foo", Some(1)), ("bar", Some(2))],
        },
    ];

    for case in cases {
        let re = Regex::new(case.pat).unwrap_or_else(|err| panic!("compile {:?}: {err}", case.pat));
        assert_eq!(re.num_subexp(), case.num, "{:?}: num_subexp", case.pat);
        assert_eq!(re.subexp_names(), case.names, "{:?}: subexp_names", case.pat);
        for &(name, expected_idx) in case.indices {
            assert_eq!(
                re.subexp_index(name),
                expected_idx,
                "{:?}: subexp_index({name:?})",
                case.pat
            );
        }
    }

    // Ported from TestParseAndCompile in src/regexp/all_test.go (issue #12980).
    assert!(!Regex::new("a$").unwrap().is_match("a\nb").unwrap());
    assert!(Regex::new("(?m)a$").unwrap().is_match("a\nb").unwrap());

    // Ported from TestProgramTooLongForBacktrack in src/regexp/exec_test.go.
    let long_regex = Regex::new(
        "(one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|twentyone|twentytwo|twentythree|twentyfour|twentyfive|twentysix|twentyseven|twentyeight|twentynine|thirty|thirtyone|thirtytwo|thirtythree|thirtyfour|thirtyfive|thirtysix|thirtyseven|thirtyeight|thirtynine|forty|fortyone|fortytwo|fortythree|fortyfour|fortyfive|fortysix|fortyseven|fortyeight|fortynine|fifty|fiftyone|fiftytwo|fiftythree|fiftyfour|fiftyfive|fiftysix|fiftyseven|fiftyeight|fiftynine|sixty|sixtyone|sixtytwo|sixtythree|sixtyfour|sixtyfive|sixtysix|sixtyseven|sixtyeight|sixtynine|seventy|seventyone|seventytwo|seventythree|seventyfour|seventyfive|seventysix|seventyeight|seventynine|eighty|eightyone|eightytwo|eightythree|eightyfour|eightyfive|eightysix|eightyseven|eightyeight|eightynine|ninety|ninetyone|ninetytwo|ninetythree|ninetyfour|ninetyfive|ninetysix|ninetyseven|ninetyeight|ninetynine|onehundred)",
    )
    .unwrap();
    assert!(long_regex.is_match("two").unwrap());
    assert!(!long_regex.is_match("xxx").unwrap());
}
