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
    #[serde(default)]
    compile_only: bool,
}

#[derive(Serialize)]
struct AdmissionResp {
    ok: bool,
    err: Option<String>,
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
    num_subexp: Option<usize>,
    captures_all: Option<Vec<Vec<Option<(usize, usize)>>>>,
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
    let re = go_regex::Regex::new("(a)").expect("compile range probe regex");
    let mut replacement = String::with_capacity(6);
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut range_start: Option<u32> = None;
    let mut range_end = 0;

    for code_point in 0..=0x10ffff {
        let Some(ch) = char::from_u32(code_point) else {
            if let Some(start) = range_start.take() {
                ranges.push((start, range_end));
            }
            continue;
        };

        replacement.clear();
        replacement.push_str("$1");
        replacement.push(ch);
        let expansion = re.replace_all_with("a", go_regex::GoReplacement::new(&replacement));
        if expansion.is_empty() {
            if range_start.is_none() {
                range_start = Some(code_point);
            }
            range_end = code_point;
        } else if let Some(start) = range_start.take() {
            ranges.push((start, range_end));
        }
    }
    if let Some(start) = range_start {
        ranges.push((start, range_end));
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

        if req.compile_only {
            let resp = match go_regex::Regex::new(&req.pattern) {
                Ok(_) => AdmissionResp { ok: true, err: None },
                Err(err) => AdmissionResp {
                    ok: false,
                    err: Some(err.to_string()),
                },
            };
            println!("{}", serde_json::to_string(&resp).unwrap());
            continue;
        }

        let (multiline_ok, multiline_err, multiline_anchored_match) = if req.check_multiline {
            match go_regex::Regex::new(&req.pattern) {
                Ok(_) => {
                    let anchored = format!("^{}", req.pattern);
                    match go_regex::Regex::new(&anchored) {
                        Ok(re) => (Some(true), None, Some(re.is_match(&req.input))),
                        Err(err) => (Some(false), Some(err.to_string()), None),
                    }
                }
                Err(err) => (Some(false), Some(err.to_string()), None),
            }
        } else {
            (None, None, None)
        };

        let resp = match go_regex::Regex::new(&req.pattern) {
            Err(err) => {
                let _ = (err.kind(), err.span(), err.message());
                Resp {
                    ok: false,
                    err: Some(err.to_string()),
                    is_match: None,
                    find: None,
                    find_all: None,
                    captures: None,
                    subexp_names: None,
                    num_subexp: None,
                    captures_all: None,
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
                let find_all = re
                    .find_iter(&req.input)
                    .map(|m| (m.start(), m.end()))
                    .collect();
                let captures = re.captures(&req.input).map(|caps| {
                    (0..caps.len())
                        .map(|i| caps.get(i).map(|m| (m.start(), m.end())))
                        .collect()
                });
                let captures_all = re
                    .captures_iter(&req.input)
                    .map(|caps| {
                        (0..caps.len())
                            .map(|i| caps.get(i).map(|m| (m.start(), m.end())))
                            .collect()
                    })
                    .collect();
                let subexp_names = re.subexp_names().to_vec();
                let num_subexp = re.num_subexp();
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
                        re.replace_all_with(
                            &req.input,
                            go_regex::GoReplacement::new(&req.replacement),
                        )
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
                    num_subexp: Some(num_subexp),
                    captures_all: Some(captures_all),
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
