use std::borrow::Cow;

use regex::Replacer as _;

use super::GoReplacement;
use crate::Regex;

#[test]
fn go_example_regexp_expand_string() {
    // ExampleRegexp_ExpandString from Go's `src/regexp/example_test.go`.
    let kv = Regex::new(r"(?m)(?P<key>\w+):\s+(?P<value>\w+)$").unwrap();
    let content =
        "\n\t# comment line\n\toption1: value1\n\toption2: value2\n\n\t# another comment line\n\toption3: value3\n";
    let mut repl = GoReplacement::new("$key=$value\n", kv.subexp_names());
    let mut expanded = String::new();
    for caps in kv.captures_iter(content) {
        repl.replace_append(&caps, &mut expanded);
    }
    assert_eq!(expanded, "option1=value1\noption2=value2\noption3=value3\n");
}

#[test]
fn go_replacement_template_semantics() {
    let cases = [
        ("(a)", "[$01]", "a", "[]"),
        ("(a)", "[${01}]", "a", "[]"),
        ("(a)", "[$00]", "a", "[]"),
        ("(a)", "[${00}]", "a", "[]"),
        ("(a)", "[${}]", "a", "[${}]"),
        ("(a)", "[${ 1}]", "a", "[${ 1}]"),
        ("(a)", "[${a-b}]", "a", "[${a-b}]"),
        ("(a)", "[${1]", "a", "[${1]"),
        ("(a)", "[$é]", "a", "[]"),
        ("(a)", "$1²", "a", "a²"),
        ("(a)", "[$1\u{0661}]", "a", "[]"),
        ("(a)", "[${1}\u{0661}]", "a", "[a\u{0661}]"),
        ("(a)", "[$$1]", "a", "[$1]"),
        ("(a)", "[$]", "a", "[$]"),
        ("(a)", "[$-]", "a", "[$-]"),
        ("(a)", "[$1x]", "a", "[]"),
        ("(a)", "[${1}x]", "a", "[ax]"),
        ("(a)", "[$0|${0}]", "a", "[a|a]"),
        ("(a)", "[$1|${1}]", "a", "[a|a]"),
        ("(a)", "[$1-]", "a", "[a-]"),
        ("(a)", "[$10]", "a", "[]"),
        ("(a)", "[$99999999]", "a", "[]"),
        ("(a)", "[$100000000]", "a", "[]"),
        ("(a)(b)?", "[$2]", "a", "[]"),
        ("(?P<n>a)", "[${n}|$n]", "a", "[a|a]"),
        ("(?<n>a)", "[${n}|$n]", "a", "[a|a]"),
        ("(?P<n_1>a)", "[${n_1}|$n_1]", "a", "[a|a]"),
        ("(a)", "plain text", "a", "plain text"),
    ];

    for (pattern, template, input, expected) in cases {
        let regex = Regex::new(pattern).unwrap();
        assert_eq!(
            regex.replace_all(input, template),
            expected,
            "pattern={pattern:?}, template={template:?}, input={input:?}"
        );
    }

    // No-match returns Cow::Borrowed without allocation.
    let regex = Regex::new("secret").unwrap();
    assert!(matches!(
        regex.replace_all("clean message", "***"),
        Cow::Borrowed("clean message")
    ));
}

#[test]
fn replacement_missing_duplicate_and_digit_leading_names() {
    // An unmatched or missing named reference expands to empty, and an oversized numeric group index
    // (>= 10_000_000) is out of range (empty).
    let re = Regex::new("(?P<word>[a-z]+)").expect("valid named capture");
    let missing_out = re.replace_all("hello", "${word}:${missing}:$10000000:$999999999");
    assert_eq!(missing_out, "hello:::");

    // A duplicate name resolves to the first participating group with that name.
    let dup = Regex::new("(?P<x>a)|(?P<x>b)").expect("duplicate names are valid Go");
    assert_eq!(dup.replace_all("b", "$x"), "b");
    assert_eq!(dup.replace_all("a", "${x}"), "a");

    // A digit-leading name resolves by name, not as a numeric index.
    let digit = Regex::new("(?P<1x>a)(b)").expect("digit-leading names are valid Go");
    assert_eq!(digit.replace_all("ab", "$1x-${1x}-$2"), "a-a-b");
}

#[test]
fn numeric_references_at_the_group_name_boundary() {
    // Go reads at most nine digits as a group index. `$999999999` is an out-of-range index and expands to empty,
    // while ten digits make Go read the reference as a group name.
    let re = Regex::new("(?P<999999999>a)").unwrap();
    assert_eq!(re.replace_all("a", "$999999999/${999999999}/$0"), "//a");

    let re = Regex::new("(?P<1000000000>a)").unwrap();
    assert_eq!(re.replace_all("a", "$1000000000/${1000000000}/$0"), "a/a/a");
}
