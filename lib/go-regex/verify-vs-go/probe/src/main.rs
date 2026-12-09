use regex_syntax::hir::{Class, HirKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead};

#[derive(Deserialize)]
struct Req {
    pattern: String,
    input: String,
    replacement: String,
    #[serde(default)]
    check_multiline: bool,
    #[serde(default)]
    lookup_names: Vec<String>,
    #[serde(default)]
    check_go_replacement: bool,
}

#[derive(Serialize)]
struct Resp {
    ok: bool,
    err: Option<String>,
    is_match: Option<bool>,
    find: Option<Option<(usize, usize)>>,
    find_all: Option<Vec<(usize, usize)>>,
    captures: Option<Option<Vec<Option<(usize, usize)>>>>,
    subexp_names: Option<Vec<String>>,
    replace_all: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multiline_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multiline_err: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multiline_anchored_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subexp_indices: Option<BTreeMap<String, i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    go_replacement_new: Option<String>,
}

fn dump_name_ranges() {
    // Mirrors lib/go-regex/src/replace.rs is_name_char: ASCII alnum/_ or regex-syntax [\p{L}\p{Nd}]
    let hir = regex_syntax::parse(r"[\p{L}\p{Nd}_]").expect("parse unicode name class");
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    if let HirKind::Class(Class::Unicode(u)) = hir.kind() {
        for r in u.iter() {
            ranges.push((r.start() as u32, r.end() as u32));
        }
    }
    println!("{}", serde_json::to_string(&ranges).unwrap());
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--dump-name-ranges") {
        dump_name_ranges();
        return;
    }
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        if line.trim().is_empty() {
            continue;
        }
        let req: Req = serde_json::from_str(&line).unwrap();
        let (multiline_ok, multiline_err, multiline_anchored_match) = if req.check_multiline {
            match go_regex::validate_multiline_pattern(&req.pattern) {
                Ok(()) => {
                    let anchored = format!("^{}", req.pattern);
                    let am = go_regex::Regex::new(&anchored)
                        .ok()
                        .map(|r| r.is_match(&req.input));
                    (Some(true), None, am)
                }
                Err(e) => (Some(false), Some(e.to_string()), None),
            }
        } else {
            (None, None, None)
        };
        let resp = match go_regex::Regex::new(&req.pattern) {
            Err(e) => {
                let _ = (e.kind(), e.span(), e.message());
                Resp {
                    ok: false,
                    err: Some(e.to_string()),
                    is_match: None,
                    find: None,
                    find_all: None,
                    captures: None,
                    subexp_names: None,
                    replace_all: None,
                    multiline_ok,
                    multiline_err,
                    multiline_anchored_match,
                    subexp_indices: None,
                    go_replacement_new: None,
                }
            }
            Ok(re) => {
                let is_match = re.is_match(&req.input);
                let find = re.find(&req.input).map(|m| (m.start(), m.end()));
                let find_all = re.find_iter(&req.input).map(|m| (m.start(), m.end())).collect();
                let _ = re.num_subexp();
                let _ = re.captures_iter(&req.input).count();
                let captures = re.captures(&req.input).map(|caps| {
                    (0..caps.len())
                        .map(|i| caps.get(i).map(|m| (m.start(), m.end())))
                        .collect()
                });
                let subexp_names = re.subexp_names().to_vec();
                let replace_all = re.replace_all(&req.input, &req.replacement).into_owned();
                let subexp_indices = if req.lookup_names.is_empty() {
                    None
                } else {
                    let mut map = BTreeMap::new();
                    for name in &req.lookup_names {
                        let idx = re.subexp_index(name).map(|i| i as i64).unwrap_or(-1);
                        map.insert(name.clone(), idx);
                    }
                    Some(map)
                };
                let go_replacement_new = if req.check_go_replacement {
                    Some(
                        re.as_regex()
                            .replace_all(&req.input, go_regex::GoReplacement::new(&req.replacement))
                            .into_owned(),
                    )
                } else {
                    None
                };
                Resp {
                    ok: true,
                    err: None,
                    is_match: Some(is_match),
                    find: Some(find),
                    find_all: Some(find_all),
                    captures: Some(captures),
                    subexp_names: Some(subexp_names),
                    replace_all: Some(replace_all),
                    multiline_ok,
                    multiline_err,
                    multiline_anchored_match,
                    subexp_indices,
                    go_replacement_new,
                }
            }
        };
        println!("{}", serde_json::to_string(&resp).unwrap());
    }
}
