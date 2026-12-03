//! Parser tests for the saved Agent configuration format.
//!
//! Small inline recordings exercise [`crate::read`], checking accepted values and rejected format
//! violations without running the Go recorder. Tests of the checked-in recordings against the
//! schema and recorder inputs live in `corpus_checks`.

use crate::*;

const HEADER: &str = r#"{"agent_commit":"281d921619d52ce7b99aef40607285992c9c2e89","container_image":"i","containerized":false,"features":[],"format":2,"go_version":"go1.26.7","goarch":"arm64","goos":"linux","inputs_digest":"sha256:0000000000000000000000000000000000000000000000000000000000000000","type":"header"}"#;

const BASELINE: &str = r#"{"case":"baseline-default","group":"baseline","inputs":{},"origin":"datadog.yaml","type":"case","why":[]}
{"key":"a","reads":{"snapshot":{"getters":["GetInt"],"go_type":"int"}},"snapshot":{"source":"default","value":1},"type":"key"}
{"key":"b","reads":{"snapshot":{"getters":["GetString"],"go_type":"string"}},"snapshot":{"source":"default","value":"x"},"type":"key"}
{"key":"c","reads":{"snapshot":{"getters":["GetBool"],"go_type":"bool"}},"snapshot":{"source":"default","value":true},"type":"key"}"#;

fn corpus(lines: &str) -> Vec<u8> {
    format!("{HEADER}\n{BASELINE}\n{lines}\n").into_bytes()
}

fn ok(lines: &str) -> Corpus {
    read(&corpus(lines)).unwrap_or_else(|v| panic!("{v:#?}"))
}

/// The rules broken, the first one being the line's own; later ones are knock-on effects.
fn rules(lines: &str) -> Vec<Rule> {
    read(&corpus(lines))
        .expect_err("violations")
        .iter()
        .map(|v| v.rule)
        .collect()
}

fn first(rules: Vec<Rule>) -> Rule {
    rules[0]
}

fn started<'a>(c: &'a Corpus, name: &str) -> &'a Started {
    match &c.case(name).expect("case").outcome {
        Outcome::Started(s) => s,
        Outcome::StartupError(e) => panic!("startup error {e}"),
    }
}

const CASE: &str =
    r#"{"case":"z","group":"behavior","inputs":{"yaml":"a: 2\n"},"origin":"datadog.yaml","type":"case","why":["w"]}"#;

fn key(extra_read: &str) -> String {
    format!(
        r#"{{"key":"a","reads":{{"snapshot":{{"getters":[{extra_read}],"go_type":"int"}}}},"snapshot":{{"source":"file","value":"v"}},"type":"key"}}"#
    )
}

#[test]
fn canonical_form() {
    let good = key(r#"{"getter":"GetInt","result":2}"#);
    ok(&format!("{CASE}\n{good}"));
    // Whitespace between tokens.
    assert_eq!(
        first(rules(&format!("{CASE}\n{}", good.replacen(":", ": ", 1)))),
        Rule::Canonical
    );
    // Member order at depth.
    let unsorted = good.replace(r#"{"source":"file","value":"v"}"#, r#"{"value":"v","source":"file"}"#);
    assert_eq!(first(rules(&format!("{CASE}\n{unsorted}"))), Rule::Canonical);
    // Go escapes U+2028 outside `value`; protojson does not, and `value` keeps its escaping.
    let why = |w: &str| CASE.replace(r#"["w"]"#, &format!("[\"{w}\"]"));
    ok(&format!("{}\n{good}", why("\\u2028")));
    assert_eq!(first(rules(&format!("{}\n{good}", why("\u{2028}")))), Rule::Canonical);
    assert_eq!(first(rules(&format!("{}\n{good}", why("\\u0041")))), Rule::Canonical);
    let raw_value = good.replace(r#""value":"v""#, "\"value\":\"\u{2028}\"");
    ok(&format!("{CASE}\n{raw_value}"));
    // A record's `type` is matched after decoding, so their escaping is
    // checked on its own.
    let type_escaped = |line: &str, ty: &str| line.replace(&format!(r#""type":"{ty}""#), r#""type":"\u0068eader""#);
    let header = type_escaped(HEADER, "header");
    let violations = read(format!("{header}\n{BASELINE}\n").as_bytes()).expect_err("violations");
    assert_eq!(violations[0].rule, Rule::Canonical);
    let case_type = CASE.replace(r#""type":"case""#, r#""type":"\u0063ase""#);
    assert_eq!(first(rules(&format!("{case_type}\n{good}"))), Rule::Canonical);
    let key_type = good.replace(r#""type":"key""#, r#""type":"\u006bey""#);
    assert_eq!(first(rules(&format!("{CASE}\n{key_type}"))), Rule::Canonical);
}

#[test]
fn shape_and_nulls() {
    let good = key(r#"{"getter":"GetInt","result":2}"#);
    let null_opt = CASE.replace(r#""group""#, r#""features":null,"group""#);
    assert_eq!(first(rules(&format!("{null_opt}\n{good}"))), Rule::Shape);
    let unknown = CASE.replace(r#""why":["w"]}"#, r#""why":["w"],"zz":1}"#);
    assert_eq!(first(rules(&format!("{unknown}\n{good}"))), Rule::Shape);
    let bad_source = good.replace(r#""source":"file""#, r#""source":"nope""#);
    assert_eq!(first(rules(&format!("{CASE}\n{bad_source}"))), Rule::Shape);
    let bad_group = CASE.replace(r#""behavior""#, r#""other""#);
    assert!(rules(&format!("{bad_group}\n{good}")).contains(&Rule::Shape));
    // A header with no case lines.
    let empty = read(format!("{HEADER}\n").as_bytes()).expect_err("empty");
    assert_eq!(empty[0].rule, Rule::File);
}

#[test]
fn keys_reconstructed_when_omitted() {
    let c = ok(&format!("{CASE}\n{}", key(r#"{"getter":"GetInt","result":2}"#)));
    let keys = &c.case("z").unwrap().inputs.keys;
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].key, "a");
    assert!(keys[0].getters.is_none());
    // Written though nothing needs it.
    let written = CASE.replace(r#""yaml""#, r#""keys":[{"key":"a"}],"yaml""#);
    assert_eq!(
        first(rules(&format!(
            "{written}\n{}",
            key(r#"{"getter":"GetInt","result":2}"#)
        ))),
        Rule::Reconstruction
    );
}

const UPD_CASE: &str = r#"{"case":"z","group":"behavior","inputs":{"updates":[{"key":"a","source":"remote-config","value":3}]},"origin":"datadog.yaml","type":"case","updates":[{"seq_delta":1}],"why":["w"]}"#;

fn upd_key(events: &str, final_source: &str) -> String {
    format!(
        r#"{{"events":[{events}],"key":"a","reads":{{"final":{{"getters":["GetInt"],"go_type":"int"{final_source}}},"snapshot":{{"getters":["GetInt"],"go_type":"int"}}}},"snapshot":{{"source":"default","value":1}},"type":"key"}}"#
    )
}

#[test]
fn event_update_and_read_source_reconstructed() {
    let c = ok(&format!(
        "{UPD_CASE}\n{}",
        upd_key(r#"{"seq":1,"source":"remote-config","value":3}"#, "")
    ));
    let line = &started(&c, "z").keys[0];
    assert_eq!(line.events[0].update, 0);
    assert_eq!(line.events[0].seq.get(), 1);
    assert_eq!(line.reads.snapshot.source, Source::Default);
    assert_eq!(line.reads.final_.as_ref().unwrap().source, Source::RemoteConfig);
    // `update` written though it is implied.
    assert_eq!(
        first(rules(&format!(
            "{UPD_CASE}\n{}",
            upd_key(r#"{"seq":1,"source":"remote-config","update":0,"value":3}"#, "")
        ))),
        Rule::Reconstruction
    );
    // `source` written though it equals the last event's.
    assert_eq!(
        first(rules(&format!(
            "{UPD_CASE}\n{}",
            upd_key(
                r#"{"seq":1,"source":"remote-config","value":3}"#,
                r#","source":"remote-config""#
            )
        ))),
        Rule::Reconstruction
    );
    // seq 0 is not an event.
    assert_eq!(
        first(rules(&format!(
            "{UPD_CASE}\n{}",
            upd_key(r#"{"seq":0,"source":"remote-config"}"#, "")
        ))),
        Rule::Shape
    );
}

#[test]
fn startup_failure() {
    let failed = r#"{"case":"z","group":"behavior","inputs":{"keys":[{"key":"a"}],"updates":[{"key":"a","source":"remote-config","value":3}]},"startup_error":"bad","type":"case","why":["w"]}"#;
    let c = ok(failed);
    let case = c.case("z").unwrap();
    assert!(matches!(&case.outcome, Outcome::StartupError(e) if e == "bad"));
    assert_eq!(case.inputs.updates.len(), 1);
    assert!(c.first_snapshot("z").is_none());
    let with_updates = failed.replace(r#""type""#, r#""type":"case","updates":[{"seq_delta":1}],"x""#);
    assert!(!rules(&with_updates).is_empty());
    let with_updates = failed.replace(r#","type":"case","#, r#","type":"case","updates":[{"seq_delta":1}],"#);
    assert_eq!(first(rules(&with_updates)), Rule::Consistency);
}

fn result(getter: &str, json: &str) -> Result<GetterResult, Vec<Violation>> {
    let line = key(&format!(r#"{{"getter":"{getter}","result":{json}}}"#));
    read(&corpus(&format!("{CASE}\n{line}"))).map(|c| started(&c, "z").keys[0].reads.snapshot.getters[0].result.clone())
}

#[test]
fn getter_result_shapes() {
    assert!(matches!(
        result("GetInt", "2"),
        Ok(GetterResult::Int(Number { value: 2, .. }))
    ));
    assert!(result("GetInt32", "2147483648").is_err());
    assert!(result("GetSizeInBytes", "-1").is_err());
    assert!(matches!(
        result("GetDuration", "10000000000"),
        Ok(GetterResult::Duration(_))
    ));
    let Ok(GetterResult::Float64(GoFloat::Finite(f))) = result("GetFloat64", "1.0") else {
        panic!("float")
    };
    assert_eq!(f.token, "1.0");
    assert!(result("GetFloat64", "1").is_err(), "an integer token is not a float");
    assert!(matches!(
        result("GetFloat64", r#"{"$float":"NaN"}"#),
        Ok(GetterResult::Float64(GoFloat::NaN))
    ));
    assert!(result("GetFloat64", r#"{"$float":"nan"}"#).is_err());
    assert!(matches!(
        result("GetStringSlice", "null"),
        Ok(GetterResult::StringSlice(None))
    ));
    assert!(result("GetStringSlice", "[1]").is_err());
    assert!(result("GetStringMapStringSlice", "null").is_err());
    assert!(matches!(
        result("GetStringMapStringSlice", r#"{"k":null}"#),
        Ok(GetterResult::StringMapStringSlice(_))
    ));
    assert!(result("GetStringMapString", r#"{"k":1}"#).is_err());
    let Ok(GetterResult::Get(GoValue::List(items))) = result("Get", r#"[1,1.0,{"$float":"-Inf"}]"#) else {
        panic!("generic")
    };
    assert!(matches!(items[0], GoValue::Int(_)));
    assert!(matches!(items[1], GoValue::Float(GoFloat::Finite(_))));
    assert!(matches!(items[2], GoValue::Float(GoFloat::NegInf)));
    let err = result("GetBool", "\"yes\"").unwrap_err();
    assert_eq!(err[0].rule, Rule::GetterResult);
}

#[test]
fn section_read_result_is_an_object() {
    let Ok(GetterResult::Section(section)) = result("ReadConfigSection", r#"{"protocols":{"grpc":null,"n":1}}"#) else {
        panic!("section")
    };
    let GoValue::Map(protocols) = &section["protocols"] else {
        panic!("nested map")
    };
    assert_eq!(protocols["grpc"], GoValue::Null);
    assert!(matches!(protocols["n"], GoValue::Int(_)));
    assert!(matches!(result("ReadConfigSection", "{}"), Ok(GetterResult::Section(m)) if m.is_empty()));
    for not_a_map in ["null", "[]", "1", r#"{"$float":"NaN"}"#] {
        let err = result("ReadConfigSection", not_a_map).unwrap_err();
        assert_eq!(err[0].rule, Rule::GetterResult, "{not_a_map}");
    }
}

#[test]
fn is_configured_result_is_a_bool() {
    assert!(matches!(
        result("IsConfigured", "true"),
        Ok(GetterResult::IsConfigured(true))
    ));
    assert!(matches!(
        result("IsConfigured", "false"),
        Ok(GetterResult::IsConfigured(false))
    ));
    for not_a_bool in ["null", "1", r#""x""#, "[]", "{}"] {
        let err = result("IsConfigured", not_a_bool).unwrap_err();
        assert_eq!(err[0].rule, Rule::GetterResult, "{not_a_bool}");
    }
}

#[test]
fn baseline_case_is_required_and_unique() {
    // No case of group baseline at all.
    let good = key(r#"{"getter":"GetInt","result":2}"#);
    let no_baseline = format!("{HEADER}\n{CASE}\n{good}\n").into_bytes();
    let errs = read(&no_baseline).expect_err("no baseline case");
    assert!(
        errs.iter()
            .any(|v| v.rule == Rule::Consistency && v.message.contains("no case of group baseline")),
        "{errs:#?}"
    );

    // Two cases of group baseline.
    let second = BASELINE.replace("baseline-default", "other-baseline");
    let two_baselines = format!("{HEADER}\n{BASELINE}\n{second}\n").into_bytes();
    let errs = read(&two_baselines).expect_err("two baseline cases");
    assert!(
        errs.iter()
            .any(|v| v.rule == Rule::Consistency && v.message.contains("2 cases of group baseline")),
        "{errs:#?}"
    );

    // A misnamed lone baseline case.
    let renamed = BASELINE.replace("baseline-default", "baseline-other");
    let bytes = format!("{HEADER}\n{renamed}\n").into_bytes();
    let errs = read(&bytes).expect_err("misnamed baseline case");
    assert!(
        errs.iter()
            .any(|v| v.rule == Rule::Consistency && v.message.contains("not \"baseline-default\"")),
        "{errs:#?}"
    );

    // The ordinary case, exactly one case named baseline-default of group baseline, is fine: every
    // other test in this module builds on `corpus()`, which includes it.
}

#[test]
fn streamed_source_may_be_empty_but_others_may_not() {
    // record.md §5.1: a streamed setting's `source` is legally `""`.
    let empty_snapshot_source =
        key(r#"{"getter":"GetInt","result":2}"#).replace(r#""source":"file""#, r#""source":"""#);
    // The read's source must be written: unlike the streamed source it cannot be `""`, and this
    // read has a different source from the stream.
    let with_read_source = empty_snapshot_source.replace(r#""go_type":"int""#, r#""go_type":"int","source":"unknown""#);
    ok(&format!("{CASE}\n{with_read_source}"));

    // `unset_source` stays omitted when `""`; writing it explicitly is still a violation.
    let empty_unset_source =
        key(r#"{"getter":"GetInt","result":2}"#).replace(r#""source":"file""#, r#""source":"file","unset_source":"""#);
    assert_eq!(first(rules(&format!("{CASE}\n{empty_unset_source}"))), Rule::Shape);

    // A read's source (`GetSource(key).String()`) must never be `""`.
    let empty_read_source =
        key(r#"{"getter":"GetInt","result":2}"#).replace(r#""go_type":"int""#, r#""go_type":"int","source":"""#);
    assert_eq!(first(rules(&format!("{CASE}\n{empty_read_source}"))), Rule::Shape);

    // An update's source cannot be `""`: it is not in `Source::UPDATE`.
    let empty_update_source = UPD_CASE.replace(r#""source":"remote-config""#, r#""source":"""#);
    assert_eq!(first(rules(&empty_update_source)), Rule::Shape);
}

#[test]
fn getters_override_rejects_a_repeated_getter() {
    let dup = CASE.replace(
        r#""yaml""#,
        r#""keys":[{"getters":["GetInt","GetInt"],"key":"a"}],"yaml""#,
    );
    let line = key(r#"{"getter":"GetInt","result":2}"#);
    assert_eq!(first(rules(&format!("{dup}\n{line}"))), Rule::Shape);

    // A non-repeating override is unaffected.
    let ok_override = CASE.replace(
        r#""yaml""#,
        r#""keys":[{"getters":["GetInt","GetString"],"key":"a"}],"yaml""#,
    );
    let line = r#"{"key":"a","reads":{"snapshot":{"getters":[{"getter":"GetInt","result":2},{"getter":"GetString","result":"2"}],"go_type":"int"}},"snapshot":{"source":"file","value":"v"},"type":"key"}"#;
    ok(&format!("{ok_override}\n{line}"));
}

#[test]
fn case_keys_are_non_empty_and_lowercase() {
    let line = key(r#"{"getter":"GetInt","result":2}"#);
    for bad in ["", "A"] {
        let keys = CASE.replace(r#""yaml""#, &format!(r#""keys":[{{"key":"{bad}"}}],"yaml""#));
        assert_eq!(
            first(rules(&format!("{keys}\n{line}"))),
            Rule::Shape,
            "inputs.keys {bad:?}"
        );
        let key_line = line.replace(r#""key":"a""#, &format!(r#""key":"{bad}""#));
        assert_eq!(
            first(rules(&format!("{CASE}\n{key_line}"))),
            Rule::Shape,
            "key line {bad:?}"
        );
    }
}

/// A `Case` for origin and line tests, with only the members those tests vary.
fn case(name: &str, group: Group) -> Case {
    Case {
        name: name.to_string(),
        group,
        why: vec![],
        inputs: Inputs {
            env: None,
            yaml: None,
            fleet_policy: None,
            cli: vec![],
            updates: vec![],
            keys: vec![],
        },
        input_line: 0,
        construction_warnings: vec![],
        outcome: Outcome::StartupError(String::new()),
    }
}

#[test]
fn check_origin_strips_batch_and_part_suffixes() {
    // The groups whose checks keep the case name.
    for (name, group) in [
        ("baseline-default", Group::Baseline),
        ("update-shadowed-set", Group::Behavior),
        ("unknown-yaml-top-c", Group::Unknown),
        ("unknown-env-top-c--config_recorder_unknown", Group::Unknown),
    ] {
        assert_eq!(case(name, group).check_origin(), name);
    }
    // Depth keeps the variant, drops the bisection part's `--<key>` suffix (case.md §3.2.1).
    for name in ["depth-yaml-empty-list", "depth-yaml-empty-list--api_key"] {
        assert_eq!(
            case(name, Group::Depth).check_origin(),
            "depth-yaml-empty-list",
            "{name}"
        );
    }
    // The batched groups keep `<group>-<source>`, dropping the section batch (case.md §3.2) and
    // any `--<key>` suffix: the read's own `key` names the exact setting.
    for (name, group, want) in [
        ("breadth-yaml-apm-config", Group::Breadth, "breadth-yaml"),
        ("breadth-env-top-e--ends", Group::Breadth, "breadth-env"),
        ("unsupported-env-top-g", Group::Unsupported, "unsupported-env"),
        ("excluded-yaml-top-o", Group::Excluded, "excluded-yaml"),
    ] {
        assert_eq!(case(name, group).check_origin(), want, "{name}");
    }
}

#[test]
fn case_input_line_is_the_corpus_line_of_the_inputs() {
    // `corpus()` is the header (line 1) and the baseline's case and key lines (lines 2-5), so
    // CASE's case line — the line holding `inputs` — is line 6 and its key line is 7.
    let c = ok(&format!("{CASE}\n{}", key(r#"{"getter":"GetInt","result":2}"#)));
    assert_eq!(c.case("z").unwrap().input_line, 6);

    // A case that failed to start has no key lines; its inputs are still on its case line.
    let failed = r#"{"case":"z","group":"behavior","inputs":{"keys":[{"key":"a"}]},"startup_error":"bad","type":"case","why":["w"]}"#;
    let c = ok(failed);
    assert_eq!(c.case("z").unwrap().input_line, 6);
}

#[test]
fn first_snapshot_layers() {
    // Side effects: `b` changes, `c` is absent. Key line: `a` is null.
    let case = r#"{"case":"z","group":"behavior","inputs":{"yaml":"a: 2\n"},"origin":"datadog.yaml","side_effects":[{"key":"b","source":"file","value":"y"},{"absent":true,"key":"c"}],"type":"case","why":["w"]}"#;
    let line = r#"{"key":"a","reads":{"snapshot":{"getters":[{"getter":"Get","result":null}],"go_type":"<nil>","source":"unknown"}},"snapshot":null,"type":"key"}"#;
    let c = ok(&format!("{case}\n{line}"));
    let snap = c.first_snapshot("z").unwrap();
    assert_eq!(snap.keys().copied().collect::<Vec<_>>(), ["b"]);
    assert_eq!(snap["b"].source, Source::File);
    let base = c.first_snapshot("baseline-default").unwrap();
    assert_eq!(base.len(), 3);
}

#[test]
fn surface_is_the_baseline_key_lines() {
    // Keys recorded outside the baseline do not expand the surface.
    let line = key(r#"{"getter":"GetInt","result":2}"#).replace(r#""key":"a""#, r#""key":"d""#);
    let c = ok(&format!("{CASE}\n{line}"));
    assert_eq!(c.surface().unwrap().into_iter().collect::<Vec<_>>(), ["a", "b", "c"]);

    // A baseline that did not start has no surface, rather than an empty one.
    let header_and_failed = format!(
        "{HEADER}\n{}\n",
        r#"{"case":"baseline-default","group":"baseline","inputs":{"keys":[{"key":"a"}]},"startup_error":"bad","type":"case","why":[]}"#
    );
    let failed = read(header_and_failed.as_bytes()).unwrap_or_else(|v| panic!("{v:#?}"));
    assert!(failed.surface().is_none());
}

/// A key line whose snapshot value is `value` and whose snapshot read is `getters`.
fn bare_key(value: &str, getters: &str) -> String {
    format!(
        r#"{{"key":"a","reads":{{"snapshot":{{"getters":[{getters}],"go_type":"x"}}}},"snapshot":{{"source":"file","value":{value}}},"type":"key"}}"#
    )
}

#[test]
fn bare_getter_name_takes_the_streamed_value() {
    let c = ok(&format!("{CASE}\n{}", bare_key("2", r#""GetInt""#)));
    let getter = &started(&c, "z").keys[0].reads.snapshot.getters[0];
    assert_eq!(getter.getter, Getter::GetInt);
    assert!(matches!(&getter.result, GetterResult::Int(Number { value: 2, token }) if token == "2"));
    assert!(getter.warnings.is_empty());

    // The result keeps the streamed number's text, so an integer stays an integer and a float a float.
    let c = ok(&format!("{CASE}\n{}", bare_key("1.5", r#""GetFloat64""#)));
    let getter = &started(&c, "z").keys[0].reads.snapshot.getters[0];
    assert!(matches!(&getter.result, GetterResult::Float64(GoFloat::Finite(f)) if f.token == "1.5"));
    // A float getter cannot take an integer token.
    assert_eq!(
        first(rules(&format!("{CASE}\n{}", bare_key("1", r#""GetFloat64""#)))),
        Rule::GetterResult
    );
}

#[test]
fn explicit_getter_result_must_differ_from_the_streamed_value() {
    // Same token: the writer writes a bare name.
    let same = bare_key("2", r#"{"getter":"GetInt","result":2}"#);
    assert_eq!(first(rules(&format!("{CASE}\n{same}"))), Rule::Reconstruction);
    // Same value, other number text: the result is a float and the stream's value an integer. Explicit.
    ok(&format!(
        "{CASE}\n{}",
        bare_key("1", r#"{"getter":"GetFloat64","result":1.0}"#)
    ));
    // A warning keeps the result explicit even when it repeats the value.
    let warned = r#"{"getter":"GetInt","result":2,"warnings":[{"level":"WARN","message":"w"}]}"#;
    ok(&format!("{CASE}\n{}", bare_key("2", warned)));
    // Streamed `value` has protojson escaping (U+2028 literal); a result has Go's (`\u2028`). Not equal.
    let go = r#"{"getter":"GetString","result":"\u2028"}"#;
    ok(&format!("{CASE}\n{}", bare_key("\"\u{2028}\"", go)));
    // A bare name cannot take a value with protojson-only escaping: it would not be a Go result.
    assert_eq!(
        first(rules(&format!(
            "{CASE}\n{}",
            bare_key("\"\u{2028}\"", r#""GetString""#)
        ))),
        Rule::Canonical
    );
}

#[test]
fn bare_getter_name_needs_a_streamed_value() {
    let null_snapshot = r#"{"key":"a","reads":{"snapshot":{"getters":["Get"],"go_type":"<nil>","source":"unknown"}},"snapshot":null,"type":"key"}"#;
    assert_eq!(first(rules(&format!("{CASE}\n{null_snapshot}"))), Rule::Reconstruction);
    let no_value = r#"{"key":"a","reads":{"snapshot":{"getters":["Get"],"go_type":"<nil>"}},"snapshot":{"source":"file"},"type":"key"}"#;
    assert_eq!(first(rules(&format!("{CASE}\n{no_value}"))), Rule::Reconstruction);
}

#[test]
fn final_bare_name_takes_the_last_event_value() {
    let c = ok(&format!(
        "{UPD_CASE}\n{}",
        upd_key(r#"{"seq":1,"source":"remote-config","value":3}"#, "")
    ));
    let line = &started(&c, "z").keys[0];
    let snap = &line.reads.snapshot.getters[0].result;
    let fin = &line.reads.final_.as_ref().unwrap().getters[0].result;
    assert!(matches!(snap, GetterResult::Int(Number { value: 1, .. })));
    assert!(matches!(fin, GetterResult::Int(Number { value: 3, .. })));
    // The final read repeating the snapshot's value, not the event's, is an explicit result.
    let explicit = upd_key(r#"{"seq":1,"source":"remote-config","value":3}"#, "").replace(
        r#""final":{"getters":["GetInt"]"#,
        r#""final":{"getters":[{"getter":"GetInt","result":3}]"#,
    );
    assert_eq!(first(rules(&format!("{UPD_CASE}\n{explicit}"))), Rule::Reconstruction);
}

#[test]
fn key_lines_follow_their_case_line_in_order() {
    let line = |k: &str| bare_key("2", r#""GetInt""#).replace(r#""key":"a""#, &format!(r#""key":"{k}""#));
    // A `case` member on a key line is unknown.
    let with_case = bare_key("2", r#""GetInt""#).replace(r#"{"key""#, r#"{"case":"z","key""#);
    assert_eq!(first(rules(&format!("{CASE}\n{with_case}"))), Rule::Shape);
    // Key lines sort by key within their case.
    let two = CASE.replace(
        r#""yaml":"a: 2\n""#,
        r#""keys":[{"key":"b"},{"key":"a"}],"yaml":"a: 2\n""#,
    );
    assert_eq!(
        first(rules(&format!("{two}\n{}\n{}", line("b"), line("a")))),
        Rule::Order
    );
    ok(&format!("{CASE}\n{}\n{}", line("a"), line("b")));
    // A key line before any case line belongs to nothing.
    let lines = format!("{HEADER}\n{}\n", line("a"));
    assert_eq!(read(lines.as_bytes()).expect_err("order")[0].rule, Rule::Order);
    // Case lines sort by name.
    let early = CASE.replace(r#""case":"z""#, r#""case":"a""#);
    assert!(rules(&format!("{CASE}\n{}\n{early}\n{}", line("a"), line("a"))).contains(&Rule::Order));
}
