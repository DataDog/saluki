//! Reads `datadog.yaml` text into the base configuration value.
//!
//! The Datadog Agent resolves keys while it loads the file, in two ways that a plain YAML parse
//! does not reproduce:
//!
//! - Inside the value of a Datadog leaf, a map key is typed by YAML 1.1 rules and rendered with Go's
//!   `%v` (`010` is `"8"`, `yes` is `"true"`, `1e3` is `"1000"`). Quoted keys stay as written.
//! - At the root and in each Datadog section, a key is lowercased and split on `.` before it is
//!   matched against the schema. `Log_Level` and `data_plane.api_listen_address` therefore address
//!   the same settings as their canonical spellings. The walk stops at a leaf.
//!
//! A Datadog leaf is a path from `datadog_leaf_paths` or a former name from `datadog_renamed_keys`,
//! and a section is a proper prefix of one. A key whose path is neither, including every Saluki-only
//! key, keeps its spelling and its place in its map. When that map is a Datadog section written in
//! another spelling, the key moves with the section: `DATA_PLANE: {standalone_mode: true}` sets
//! `data_plane.standalone_mode`.
//!
//! # Former names
//!
//! A setting renamed in the schema (`renamed_from`) is still read under its former name, which
//! resolves like any other leaf. Once the whole document is read, [`move_renamed_keys`] replaces the
//! current name's value with the former name's and removes the former name, as the Agent's
//! `processDeprecation` does. So
//! `statsd_metric_blocklist: [a]` sets `metric_filterlist`, and wins over a `metric_filterlist`
//! written in the same file. When several former names of one setting are written, the one
//! deprecated earliest wins. The value is not converted: the typed model casts it as it casts the
//! current name. Moving a nested former name removes a parent map it leaves empty, as the Agent's
//! `AllSettings` does not show an empty section left by a former name.
//!
//! A null former name clears the current name, which then keeps its default once nulls are dropped.
//! The Agent instead stores a nil that its getters read as the type's zero value; the two agree when
//! the current name's default is its type's zero value, as for `metric_filterlist` and
//! `metric_filterlist_match_prefix`.
//!
//! # Collisions
//!
//! Repeated YAML keys keep their last value before Datadog key resolution. A repeated section replaces
//! the whole earlier section, and a repeated key's final null replaces its earlier non-null value.
//!
//! Spellings that resolve to the same place never fail the load. Which one the Agent keeps mostly
//! depends on Go map order, so ADP applies its own stable rules:
//!
//! - A key that is already in its canonical place wins. This is a key in its nested lowercase path,
//!   or a leaf map key that is already the text it renders to, such as `'8'`. Reading every key as
//!   written gives the same value.
//! - Otherwise the spelling written last wins, as the Agent's parser does for a repeated key.
//! - A respelled key whose value is not a map stays where it was written instead of replacing a
//!   Datadog section.
//! - A null counts as absent, except that a null former name still clears the current name when no
//!   other spelling of that former name has a value.
//!
//! The other spellings are dropped.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::OnceLock;

use datadog_agent_config::{datadog_leaf_paths, datadog_renamed_keys, RenamedKey};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

/// Parses `text` into the base value, resolving Datadog keys the way the Agent does.
///
/// Limits and secret-free error text come from `saluki_config::yaml::options`. Repeated keys keep
/// their last value, and YAML merges apply in document order, as in Go YAML v2.
///
/// # Errors
///
/// Returns the YAML error message if the text is not valid YAML, or if a Datadog leaf's map has a null
/// key.
pub(crate) fn from_str(text: &str) -> Result<Value, String> {
    from_str_in(text, DatadogPaths::get())
}

/// Parses the fallback reading with the same duplicate policy, but no Datadog key resolution.
pub(crate) fn from_str_as_written(text: &str) -> Result<Value, String> {
    let document = raw::Document::parse(text)?;
    plain_value(&document.root, false, &document)
}

/// Same as [`from_str`], with `paths` as the Datadog paths.
fn from_str_in(text: &str, paths: &DatadogPaths) -> Result<Value, String> {
    let document = raw::Document::parse(text)?;
    let node = section_value(&document.root, paths, &[], &document)?;
    Ok(match node {
        Node::Section(entries) => {
            let mut placements = Placements::new(paths);
            placements.collect(entries, &[], &[]);
            Value::Object(placements.resolve())
        }
        Node::Value(value) => value,
    })
}

/// The Datadog paths, by kind.
struct DatadogPaths(HashMap<Vec<String>, PathKind>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathKind {
    /// A modeled setting. The walk stops here.
    Leaf,
    /// A former name of a setting. Read as a leaf, then moved to the setting.
    Former,
    /// A proper prefix of a leaf. The walk descends into it.
    Section,
}

impl DatadogPaths {
    fn get() -> &'static Self {
        static PATHS: OnceLock<DatadogPaths> = OnceLock::new();
        PATHS.get_or_init(|| DatadogPaths::new(datadog_leaf_paths(), datadog_renamed_keys()))
    }

    /// The paths of `leaves` and of the former names in `renamed`, and the sections that hold them.
    fn new(leaves: impl IntoIterator<Item = &'static [&'static str]>, renamed: &[RenamedKey]) -> Self {
        let mut kinds = HashMap::new();
        let leaves = leaves.into_iter().map(|path| (path, PathKind::Leaf));
        let formers = renamed.iter().map(|renamed| (renamed.former, PathKind::Former));
        for (path, kind) in leaves.chain(formers) {
            let path: Vec<String> = path.iter().map(|segment| (*segment).to_string()).collect();
            for end in 1..path.len() {
                kinds.insert(path[..end].to_vec(), PathKind::Section);
            }
            kinds.insert(path, kind);
        }
        DatadogPaths(kinds)
    }

    fn kind(&self, path: &[String]) -> Option<PathKind> {
        self.0.get(path).copied()
    }
}

/// The canonical path of `key` inside the section at `section`: the key lowercased and split on `.`.
fn canonical_path(section: &[String], key: &str) -> Vec<String> {
    let segments = key.to_lowercase().split('.').map(str::to_owned).collect::<Vec<_>>();
    [section, &segments].concat()
}

/// A node read at the root or inside a Datadog section.
enum Node {
    /// A map at the root or at a Datadog section path, with its keys as written, in document order.
    Section(Vec<(String, Node)>),
    /// Any other value.
    Value(Value),
}

/// Builds scalars exactly as `serde_json::Value`'s own deserializer builds them.
macro_rules! visit_scalars {
    ($de:lifetime) => {
        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Value::deserialize(v.into_deserializer()).map(Into::into)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Value::deserialize(v.into_deserializer()).map(Into::into)
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Value::deserialize(v.into_deserializer()).map(Into::into)
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Value::deserialize(v.into_deserializer()).map(Into::into)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Value::deserialize(v.into_deserializer()).map(Into::into)
        }

        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Value::deserialize(v.into_deserializer()).map(Into::into)
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Value::Null.into())
        }

        fn visit_some<D: Deserializer<$de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Value::Null.into())
        }
    };
}

mod raw;

/// Reads a section after YAML merges and exact duplicate keys resolve.
fn section_value(
    node: &raw::RawNode, paths: &DatadogPaths, section: &[String], document: &raw::Document,
) -> Result<Node, String> {
    let raw::RawNode::Map(..) = node else {
        return plain_value(node, false, document).map(Node::Value);
    };

    let mut entries = Vec::new();
    for (key, spelling, value) in document.entries(node, false)? {
        if key.is_none() {
            return Err("null mapping keys are not supported; quote the key to use it as text".to_owned());
        }
        let path = canonical_path(section, spelling);
        let value = match paths.kind(&path) {
            Some(PathKind::Leaf | PathKind::Former) => Node::Value(plain_value(value, true, document)?),
            Some(PathKind::Section) => section_value(value, paths, &path, document)?,
            None => Node::Value(plain_value(value, false, document)?),
        };
        entries.push((spelling.to_owned(), value));
    }
    Ok(Node::Section(entries))
}

/// Converts values only after their containing map's exact duplicates resolve.
fn plain_value(node: &raw::RawNode, typed: bool, document: &raw::Document) -> Result<Value, String> {
    match node {
        raw::RawNode::Scalar(value) => Ok(value.clone()),
        raw::RawNode::Seq(items) => items
            .iter()
            .map(|item| plain_value(item, typed, document))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        raw::RawNode::Map(..) => {
            let mut written = HashSet::new();
            let mut entries = Map::new();
            for (key, spelling, node) in document.entries(node, typed)? {
                let key = key
                    .ok_or_else(|| "null mapping keys are not supported; quote the key to use it as text".to_owned())?;
                let key = if typed { key } else { Key::Written(spelling.to_owned()) };
                let value = plain_value(node, typed, document)?;

                // Distinct YAML keys can render to the same text. A written string wins over a
                // typed key, and a null yields to any other value.
                if value.is_null() {
                    let (Key::Written(text) | Key::Typed(text, _)) = key;
                    entries.entry(text).or_insert(value);
                } else {
                    match key {
                        Key::Written(text) => {
                            written.insert(text.clone());
                            entries.insert(text, value);
                        }
                        Key::Typed(text, _) if !written.contains(&text) => {
                            entries.insert(text, value);
                        }
                        Key::Typed(_, _) => {}
                    }
                }
            }
            Ok(Value::Object(entries))
        }
    }
}

/// A leaf map key, rendered like Go's `fmt.Sprintf("%v")`.
#[derive(Clone, Eq, Hash, PartialEq)]
enum Key {
    /// A key that is a string in YAML: quoted, or plain text that resolves to no other type.
    Written(String),
    /// A YAML 1.1 boolean or number, with its rendered text and type retained for duplicate identity.
    Typed(String, ScalarKind),
}

/// Integer `8` and float `8.0` stay distinct even though both render as `8`.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum ScalarKind {
    Boolean,
    Integer,
    Float,
}

/// Reads a map key typed by YAML 1.1 rules and renders it like Go's `fmt.Sprintf("%v")`.
struct RenderedKey;

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(RenderedKey)
    }
}

impl Visitor<'_> for RenderedKey {
    type Value = Key;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a scalar mapping key")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Key, E> {
        Ok(Key::Typed(v.to_string(), ScalarKind::Boolean))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Key, E> {
        Ok(Key::Typed(v.to_string(), ScalarKind::Integer))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Key, E> {
        Ok(Key::Typed(v.to_string(), ScalarKind::Integer))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Key, E> {
        Ok(Key::Typed(go_float(v), ScalarKind::Float))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Key, E> {
        Ok(Key::Written(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Key, E> {
        Ok(Key::Written(v))
    }

    fn visit_none<E: de::Error>(self) -> Result<Key, E> {
        Err(de::Error::custom(
            "null mapping keys are not supported; quote the key to use it as text",
        ))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Key, E> {
        Err(de::Error::custom(
            "null mapping keys are not supported; quote the key to use it as text",
        ))
    }
}

/// Renders `v` like Go's `%v` for a `float64`: the shortest digits that round-trip, in `%e` form when
/// the decimal exponent is below -4 or at least 6, and in plain decimal otherwise.
fn go_float(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_owned();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-Inf" } else { "+Inf" }.to_owned();
    }

    // Rust's `{:e}` yields the shortest round-trip digits as `d[.ddd]e<exp>`.
    let scientific = format!("{:e}", v.abs());
    let (mantissa, exponent) = scientific.split_once('e').expect("`{:e}` output has an exponent");
    let exponent: i32 = exponent.parse().expect("`{:e}` exponent is an integer");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let sign = if v.is_sign_negative() { "-" } else { "" };

    let body = if !(-4..6).contains(&exponent) {
        let (head, tail) = digits.split_at(1);
        let fraction = if tail.is_empty() {
            String::new()
        } else {
            format!(".{tail}")
        };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        format!("{head}{fraction}e{exponent_sign}{:02}", exponent.abs())
    } else if exponent < 0 {
        format!("0.{}{digits}", "0".repeat(exponent.unsigned_abs() as usize - 1))
    } else {
        // The decimal point sits after `exponent + 1` digits.
        let integer_len = exponent as usize + 1;
        if digits.len() <= integer_len {
            format!("{digits}{}", "0".repeat(integer_len - digits.len()))
        } else {
            format!("{}.{}", &digits[..integer_len], &digits[integer_len..])
        }
    };
    format!("{sign}{body}")
}

/// The values of a document, each at the place it resolves to, gathered before any is written so that
/// colliding spellings resolve the same way whatever order they were written in.
struct Placements<'p> {
    paths: &'p DatadogPaths,
    // Values whose written path is the path they resolve to, in document order.
    in_place: Vec<(Vec<String>, Value)>,
    // Values a respelling moved, in document order.
    moved: Vec<(Vec<String>, Value)>,
    // Null values in place, kept only where nothing else is written.
    nulls: Vec<Vec<String>>,
    // Every Datadog section a map was written for, so an empty section is kept.
    sections: Vec<Vec<String>>,
}

impl<'p> Placements<'p> {
    fn new(paths: &'p DatadogPaths) -> Self {
        Placements {
            paths,
            in_place: Vec::new(),
            moved: Vec::new(),
            nulls: Vec::new(),
            sections: Vec::new(),
        }
    }

    /// Gathers `entries`, a map written at `written` for the section at `section`.
    fn collect(&mut self, entries: Vec<(String, Node)>, section: &[String], written: &[String]) {
        for (key, node) in entries {
            let written_path = [written, std::slice::from_ref(&key)].concat();
            let canonical = canonical_path(section, &key);
            match node {
                // Only a map at a Datadog section path is read as a section.
                Node::Section(children) => {
                    self.collect(children, &canonical, &written_path);
                    self.sections.push(canonical);
                }
                Node::Value(value) => {
                    let kind = self.paths.kind(&canonical);
                    let path = match kind {
                        Some(PathKind::Leaf | PathKind::Former) => canonical,
                        // A non-map where a section belongs stays where it was written.
                        Some(PathKind::Section) => written_path.clone(),
                        // An unknown key keeps its spelling inside the section it resolves to.
                        None => [section, &[key]].concat(),
                    };
                    match (path == written_path, value) {
                        (true, Value::Null) => self.nulls.push(path),
                        (false, Value::Null) if kind == Some(PathKind::Former) => self.nulls.push(path),
                        (false, Value::Null) => {}
                        (true, value) => self.in_place.push((path, value)),
                        (false, value) => self.moved.push((path, value)),
                    }
                }
            }
        }
    }

    /// Writes the gathered values into one map, applying the collision rules in the module docs.
    fn resolve(self) -> Map<String, Value> {
        let mut root = Map::new();
        for (path, value) in self.in_place {
            write(&mut root, &path, value);
        }
        for (path, value) in self.moved.into_iter().rev() {
            if is_vacant(&root, &path) {
                write(&mut root, &path, value);
            }
        }
        for path in self.sections {
            if is_vacant(&root, &path) {
                write(&mut root, &path, Value::Object(Map::new()));
            }
        }
        for path in self.nulls {
            if is_vacant(&root, &path) {
                write(&mut root, &path, Value::Null);
            }
        }
        root
    }
}

/// Moves the value of every former setting name of `renamed` in `root` onto the setting, replacing
/// its value, and returns the former names found.
///
/// See the module docs. Only exact paths are matched: the caller has already resolved spellings.
pub(crate) fn move_renamed_keys<'a>(root: &mut Value, renamed: &'a [RenamedKey]) -> Vec<&'a RenamedKey> {
    let Value::Object(root) = root else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut moved: Vec<(&[&str], Value)> = Vec::new();
    for renamed in renamed {
        let Some(value) = take(root, renamed.former) else {
            continue;
        };
        found.push(renamed);
        // Former names are listed highest priority first, so the first one found wins.
        if !moved.iter().any(|(path, _)| *path == renamed.path) {
            moved.push((renamed.path, value));
        }
    }
    for (path, value) in moved {
        write(root, path, value);
    }
    found
}

/// Removes and returns the value at `path`, if every parent is an object and the value is there. A
/// parent left empty is removed too.
fn take(root: &mut Map<String, Value>, path: &[&str]) -> Option<Value> {
    let (first, rest) = path.split_first()?;
    if rest.is_empty() {
        return root.remove(*first);
    }
    let parent = root.get_mut(*first)?.as_object_mut()?;
    let value = take(parent, rest)?;
    if parent.is_empty() {
        root.remove(*first);
    }
    Some(value)
}

/// Returns whether `path` can be written without replacing a value: nothing is at it, and nothing on
/// the way to it is anything but an object.
fn is_vacant(root: &Map<String, Value>, path: &[String]) -> bool {
    let Some((last, parents)) = path.split_last() else {
        return false;
    };
    let mut current = root;
    for segment in parents {
        match current.get(segment) {
            None => return true,
            Some(Value::Object(children)) => current = children,
            Some(_) => return false,
        }
    }
    !current.contains_key(last)
}

/// Writes `value` at `path`, making an object of every parent.
fn write<S>(root: &mut Map<String, Value>, path: &[S], value: Value)
where
    S: AsRef<str>,
{
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut current = root;
    for segment in parents {
        let parent = current
            .entry(segment.as_ref())
            .or_insert_with(|| Value::Object(Map::new()));
        if !parent.is_object() {
            *parent = Value::Object(Map::new());
        }
        current = parent.as_object_mut().expect("the parent was just made an object");
    }
    current.insert(last.as_ref().to_owned(), value);
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Reads a document with its root as a Datadog leaf's value.
    fn leaf_document(text: &str) -> Value {
        let document = raw::Document::parse(text).unwrap();
        plain_value(&document.root, true, &document).unwrap()
    }

    /// Datadog leaves for the former-name tests.
    const LEAVES: &[&[&str]] = &[&["new_list"], &["new_flag"], &["new_map"], &["section", "new_nested"]];

    /// Former names of `LEAVES`, highest priority first for each setting.
    const RENAMED: &[RenamedKey] = &[
        RenamedKey {
            former: &["oldest_list"],
            path: &["new_list"],
            env_var: Some("DD_OLDEST_LIST"),
        },
        RenamedKey {
            former: &["old_list"],
            path: &["new_list"],
            env_var: Some("DD_OLD_LIST"),
        },
        RenamedKey {
            former: &["old_flag"],
            path: &["new_flag"],
            env_var: Some("DD_OLD_FLAG"),
        },
        RenamedKey {
            former: &["old_map"],
            path: &["new_map"],
            env_var: None,
        },
        RenamedKey {
            former: &["legacy", "old_nested"],
            path: &["section", "new_nested"],
            env_var: Some("DD_LEGACY_OLD_NESTED"),
        },
    ];

    fn renamed_paths() -> DatadogPaths {
        DatadogPaths::new(LEAVES.iter().copied(), RENAMED)
    }

    /// Reads `yaml` with `LEAVES` and `RENAMED` as the Datadog paths, and moves its former names, as
    /// the local base does.
    fn read_renamed(yaml: &str) -> Value {
        let mut value = from_str_in(yaml, &renamed_paths()).unwrap();
        move_renamed_keys(&mut value, RENAMED);
        value
    }

    /// Reads `yaml` and moves its former setting names, as the local base does.
    fn read_moving_former_names(yaml: &str) -> Value {
        let mut value = from_str(yaml).unwrap();
        move_renamed_keys(&mut value, datadog_renamed_keys());
        value
    }

    /// The keys of `additional_endpoints`, a Datadog leaf, in `yaml`.
    fn leaf_keys(yaml: &str) -> Result<Vec<String>, String> {
        let value = from_str(&format!("additional_endpoints:\n{yaml}"))?;
        Ok(value["additional_endpoints"]
            .as_object()
            .expect("the leaf is a map")
            .keys()
            .cloned()
            .collect())
    }

    #[test]
    fn leaf_map_keys_render_like_go_percent_v() {
        // Each spelling and rendering was produced by `fmt.Sprintf("%v", key)` on a key parsed by
        // go.yaml.in/yaml/v2 v2.4.4 into `map[interface{}]interface{}`, the Agent's parser.
        let cases = [
            // YAML 1.1 booleans.
            ("yes", "true"),
            ("No", "false"),
            ("on", "true"),
            ("Off", "false"),
            ("y", "true"),
            ("n", "false"),
            ("TRUE", "true"),
            // Integers.
            ("0x1F", "31"),
            ("0xAbC", "2748"),
            ("010", "8"),
            ("007", "7"),
            ("0o17", "15"),
            ("0b11", "3"),
            ("1_000", "1000"),
            ("+1", "1"),
            ("-1", "-1"),
            ("-0", "0"),
            ("9223372036854775807", "9223372036854775807"),
            ("9223372036854775808", "9223372036854775808"),
            ("18446744073709551615", "18446744073709551615"),
            ("!!int '010'", "8"),
            // Floats, in Go's shortest `%g` form.
            ("08", "8"),
            ("8.0", "8"),
            ("1e3", "1000"),
            ("1E3", "1000"),
            ("1e6", "1e+06"),
            ("100000.0", "100000"),
            ("123456.0", "123456"),
            ("1234567.0", "1.234567e+06"),
            ("1.5", "1.5"),
            (".5", "0.5"),
            ("1.", "1"),
            ("0.0001", "0.0001"),
            ("0.00001", "1e-05"),
            ("0.5e-3", "0.0005"),
            ("0.1", "0.1"),
            ("1e-7", "1e-07"),
            ("-1e6", "-1e+06"),
            ("1e20", "1e+20"),
            ("1e21", "1e+21"),
            ("-0.0", "-0"),
            ("18446744073709551616", "1.8446744073709552e+19"),
            ("-9223372036854775809", "-9.223372036854776e+18"),
            // Strings stay as written.
            ("1,000", "1,000"),
            ("1:20", "1:20"),
            ("2001-12-14", "2001-12-14"),
            ("https://x.test", "https://x.test"),
            ("host.name", "host.name"),
            ("Mixed.Case", "Mixed.Case"),
            // Quoted keys are strings, however they would resolve.
            ("'010'", "010"),
            ("\"yes\"", "yes"),
            ("'1e3'", "1e3"),
            ("'0x1F'", "0x1F"),
            ("!!str 010", "010"),
        ];
        for (written, rendered) in cases {
            assert_eq!(
                leaf_keys(&format!("  {written}: [k]\n")).unwrap(),
                [rendered],
                "key `{written}`"
            );
        }
    }

    #[test]
    fn go_float_rendering_covers_the_exponent_thresholds() {
        // The exponent form starts at 1e6 and below 1e-4; digits are the shortest that round-trip.
        let cases = [
            (0.0, "0"),
            (1.0, "1"),
            (-2.5, "-2.5"),
            (99999.9, "99999.9"),
            (100000.0, "100000"),
            (999999.0, "999999"),
            (1_000_000.0, "1e+06"),
            (1_234_567.0, "1.234567e+06"),
            (0.001, "0.001"),
            (0.0001, "0.0001"),
            (0.000_099, "9.9e-05"),
            (1e100, "1e+100"),
            (1.5e-7, "1.5e-07"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "+Inf"),
            (f64::NEG_INFINITY, "-Inf"),
        ];
        for (value, rendered) in cases {
            assert_eq!(go_float(value), rendered, "{value:e}");
        }
    }

    #[test]
    fn leaf_map_keys_that_render_the_same_keep_one_entry() {
        // A key written as its rendered text keeps its entry in either order; among typed keys the
        // later one wins.
        let cases = [
            ("  yes: [a]\n  'true': [b]\n", json!({"true": ["b"]})),
            ("  'true': [b]\n  yes: [a]\n", json!({"true": ["b"]})),
            ("  010: [a]\n  '8': [b]\n", json!({"8": ["b"]})),
            ("  '8': [b]\n  010: [a]\n", json!({"8": ["b"]})),
            ("  yes: [a]\n  true: [b]\n", json!({"true": ["b"]})),
            ("  true: [b]\n  yes: [a]\n", json!({"true": ["a"]})),
            ("  010: [a]\n  8.0: [b]\n", json!({"8": ["b"]})),
            ("  8.0: [b]\n  010: [a]\n", json!({"8": ["a"]})),
            (
                "  on: [a]\n  y: [b]\n  '1000': [c]\n  1e3: [d]\n",
                json!({"true": ["b"], "1000": ["c"]}),
            ),
        ];
        for (yaml, expected) in cases {
            let value = from_str(&format!("additional_endpoints:\n{yaml}")).expect(yaml);
            assert_eq!(value["additional_endpoints"], expected, "{yaml:?}");
        }
    }

    #[test]
    fn a_null_leaf_map_entry_yields_to_a_key_that_renders_the_same() {
        // Regression: a null entry used to claim its rendered key, so `'true': ~` dropped `yes: [a]`
        // in either order, and the base then dropped the null, leaving no entry.
        let cases = [
            ("  'true': ~\n  yes: [a]\n", json!({"true": ["a"]})),
            ("  yes: [a]\n  'true': ~\n", json!({"true": ["a"]})),
            ("  yes: ~\n  'true': [b]\n", json!({"true": ["b"]})),
            ("  'true': [b]\n  yes: ~\n", json!({"true": ["b"]})),
            ("  yes: ~\n  true: [b]\n", json!({"true": ["b"]})),
            ("  true: [b]\n  yes: ~\n", json!({"true": null})),
            ("  'true': ~\n  yes: ~\n", json!({"true": null})),
            // A null does not reset which non-null key wins.
            ("  '8': [b]\n  010: ~\n  8.0: [a]\n", json!({"8": ["b"]})),
        ];
        for (yaml, expected) in cases {
            let value = from_str(&format!("additional_endpoints:\n{yaml}")).expect(yaml);
            assert_eq!(value["additional_endpoints"], expected, "{yaml:?}");
        }
    }

    #[test]
    fn a_null_leaf_map_key_is_an_error() {
        for key in ["~", "null"] {
            let error = leaf_keys(&format!("  {key}: [k]\n")).expect_err(key).to_string();
            assert!(
                error.starts_with("null mapping keys are not supported"),
                "{key}: {error}"
            );
        }
        assert_eq!(leaf_keys("  '': [k]\n").unwrap(), [""]);
    }

    #[test]
    fn leaf_keys_are_rendered_at_every_depth_and_inside_lists() {
        let value = from_str(
            "dogstatsd_mapper_profiles:\n  - name: p\n    mappings:\n      - tags: {010: v, yes: w}\n  - [{0x1F: x}]\nadditional_endpoints:\n  a: {on: {1e3: 1}}\n",
        )
        .unwrap();

        assert_eq!(
            value,
            json!({
                "dogstatsd_mapper_profiles": [
                    {"name": "p", "mappings": [{"tags": {"8": "v", "true": "w"}}]},
                    [{"31": "x"}],
                ],
                "additional_endpoints": {"a": {"true": {"1000": 1}}},
            })
        );
    }

    #[test]
    fn leaf_values_are_built_like_serde_json_builds_them() {
        // Values, as opposed to keys, are untouched: the comparison is against the library's own reading.
        let yaml = "num: 010\nflag: yes\nfloat: 1.5\ntext: '010'\nnothing: ~\nlist: [1, [x], {}]\ninf: .inf\nnan: .nan\nbig: 18446744073709551615\n";
        let expected: Value = saluki_config::yaml::from_str(yaml).unwrap();

        let actual = leaf_document(yaml);

        assert_eq!(actual, expected);
    }

    #[test]
    fn keys_outside_the_datadog_schema_are_read_as_written() {
        let value = from_str("unknown_labels_xyz:\n  host.name: a\n  010: b\n  Yes: c\n  'on': d\n").unwrap();

        assert_eq!(
            value,
            json!({"unknown_labels_xyz": {"host.name": "a", "010": "b", "Yes": "c", "on": "d"}})
        );
    }

    #[test]
    fn documents_without_datadog_paths_parse_like_serde_json_value() {
        let documents = [
            "",
            "# only a comment\n",
            "~\n",
            "just a string\n",
            "- 1\n- a: b\n",
            "a: 1\nB.c: 2\n'd.e': [x, {F: 3}]\n",
            "yes: 1\n010: 2\nno: {on: off}\n",
            "base: &base {a: 1, b: 2}\nderived:\n  <<: *base\n  b: 3\n",
            "merged:\n  <<: [{a: 1}, {a: 2, b: 2}]\n  c: 3\n",
            "a: .inf\nb: -.inf\nc: .nan\nd: [.nan, {e: .inf}]\n",
            "n: 010\nh: 0x1F\nnot_octal: 08\nq: '010'\nz:\nk: 1e3\n",
            "unicode: \"\\u00e9\"\n\"É\": ok\n",
            "nested:\n  deeper:\n    deepest: [1, 2, {x: y}]\n",
        ];
        for document in documents {
            let expected: Value = saluki_config::yaml::from_str(document).unwrap();
            assert_eq!(from_str(document).unwrap(), expected, "{document:?}");
        }
    }

    #[test]
    fn repeated_keys_keep_the_last_value_before_key_resolution() {
        // The recorder's `yaml-duplicate-key` case pins the Agent's last-value behavior.
        let cases = [
            ("log_level: warn\nlog_level: error\n", json!({"log_level": "error"})),
            ("Log_Level: warn\nLog_Level: error\n", json!({"log_level": "error"})),
            ("log_level: warn\nlog_level: ~\n", json!({"log_level": null})),
            ("log_level: ~\nlog_level: error\n", json!({"log_level": "error"})),
            (
                "proxy: {http: first, https: discarded}\nproxy: {http: last}\n",
                json!({"proxy": {"http": "last"}}),
            ),
            (
                "PROXY: {http: first, https: discarded}\nPROXY: {http: last}\n",
                json!({"proxy": {"http": "last"}}),
            ),
            ("proxy: {http: first, http: last}\n", json!({"proxy": {"http": "last"}})),
            ("proxy: {http: first, http: ~}\n", json!({"proxy": {"http": null}})),
            ("proxy: {http: first}\nproxy: ~\n", json!({"proxy": null})),
            ("proxy: {http: first}\nproxy: {}\n", json!({"proxy": {}})),
            (
                "additional_endpoints: {url: [first], url: [last]}\n",
                json!({"additional_endpoints": {"url": ["last"]}}),
            ),
            (
                "additional_endpoints: {url: [first], url: ~}\n",
                json!({"additional_endpoints": {"url": null}}),
            ),
            (
                "additional_endpoints: {010: [first], 8: ~}\n",
                json!({"additional_endpoints": {"8": null}}),
            ),
            (
                "additional_endpoints: {yes: [first], true: ~}\n",
                json!({"additional_endpoints": {"true": null}}),
            ),
            (
                "dogstatsd_mapper_profiles: [{name: first, name: last}]\n",
                json!({"dogstatsd_mapper_profiles": [{"name": "last"}]}),
            ),
            ("unknown: {a: 1, a: 2}\n", json!({"unknown": {"a": 2}})),
            ("unknown: {a: 1, a: ~}\n", json!({"unknown": {"a": null}})),
            ("unknown: {a: 1}\nunknown: {b: 2}\n", json!({"unknown": {"b": 2}})),
        ];
        for (yaml, expected) in cases {
            assert_eq!(from_str(yaml).unwrap(), expected, "{yaml:?}");
        }
        assert_eq!(read_renamed("old_list: [a]\nold_list: ~\n"), json!({"new_list": null}));
    }

    #[test]
    fn repeated_keys_resolve_before_dotted_and_cased_spelling_collisions() {
        let cases = [
            (
                "proxy.http: first\nproxy.http: last\n",
                json!({"proxy": {"http": "last"}}),
            ),
            (
                "proxy: {http: discarded}\nproxy.http: dotted\nproxy: {https: last}\n",
                json!({"proxy": {"http": "dotted", "https": "last"}}),
            ),
            (
                "Log_Level: first\nlog_level: canonical\nLog_Level: last\n",
                json!({"log_level": "canonical"}),
            ),
            (
                "LOG_LEVEL: first\nLog_Level: middle\nLOG_LEVEL: last\n",
                json!({"log_level": "last"}),
            ),
            (
                "proxy: {HTTP: first, http: canonical, HTTP: last}\n",
                json!({"proxy": {"http": "canonical"}}),
            ),
        ];
        for (yaml, expected) in cases {
            assert_eq!(from_str(yaml).unwrap(), expected, "{yaml:?}");
        }
    }

    #[test]
    fn yaml_merges_match_the_agent_yaml_v2_oracle() {
        // The paired Go oracle is config-recorder/go/yaml_merge_test.go.
        let paths = DatadogPaths::new(LEAVES.iter().copied(), RENAMED);
        for (yaml, expected) in [
            ("new_map: {<<: {yes: ~}, true: enabled}", json!({"true": "enabled"})),
            ("new_map: {true: enabled, <<: {yes: ~}}", json!({"true": null})),
            (
                "new_map: {<<: [{yes: first}, {true: second}]}",
                json!({"true": "first"}),
            ),
            (
                "new_map: {<<: [{yes: first, true: last}, {true: second}]}",
                json!({"true": "last"}),
            ),
            (
                "base: &base {<<: {yes: ~}, true: enabled}\nnew_map: *base",
                json!({"true": "enabled"}),
            ),
            (
                "value: &value inherited\nnew_map: {<<: {yes: *value}, true: enabled}",
                json!({"true": "enabled"}),
            ),
            (
                "base: &base [{<<: {yes: ~}, true: enabled}]\nnew_map: {values: *base}",
                json!({"values": [{"true": "enabled"}]}),
            ),
            ("new_map: {'<<': literal}", json!({"<<": "literal"})),
            ("new_map: {!!str <<: literal}", json!({"<<": "literal"})),
            ("new_map: {!!merge '<<': {yes: enabled}}", json!({"true": "enabled"})),
            (
                "new_map: {!<tag:yaml.org,2002:merge> '<<': {yes: enabled}}",
                json!({"true": "enabled"}),
            ),
            ("new_map: {<<: {010: inherited}, 8: explicit}", json!({"8": "explicit"})),
            ("new_map: {<<: {yes: first}, <<: {true: last}}", json!({"true": "last"})),
        ] {
            let actual = from_str_in(yaml, &paths).unwrap();
            assert_eq!(actual["new_map"], expected, "{yaml}");
        }
    }

    #[test]
    fn typed_signed_zeros_keep_the_last_value_and_key_spelling() {
        for (yaml, expected) in [
            ("additional_endpoints: {-0.0: [old], 0.0: [new]}", json!({"0": ["new"]})),
            (
                "additional_endpoints: {0.0: [old], -0.0: [new]}",
                json!({"-0": ["new"]}),
            ),
        ] {
            assert_eq!(from_str(yaml).unwrap()["additional_endpoints"], expected, "{yaml}");
        }
    }

    #[test]
    fn binary_mapping_keys_keep_decoded_text() {
        for (yaml, expected) in [
            ("!!binary bG9nX2xldmVs: debug", json!({"log_level": "debug"})),
            (
                "!!binary bG9nX2xldmVs: debug\nlog_level: warn",
                json!({"log_level": "warn"}),
            ),
            (
                "log_level: warn\n!!binary bG9nX2xldmVs: debug",
                json!({"log_level": "debug"}),
            ),
            (
                "proxy: {!!binary aHR0cA==: endpoint}",
                json!({"proxy": {"http": "endpoint"}}),
            ),
            (
                "additional_endpoints: {!!binary dHJ1ZQ==: [key]}",
                json!({"additional_endpoints": {"true": ["key"]}}),
            ),
            (
                "unknown: {!!binary PDw=: literal}",
                json!({"unknown": {"<<": "literal"}}),
            ),
        ] {
            assert_eq!(from_str(yaml).unwrap(), expected, "{yaml}");
            assert_eq!(from_str_as_written(yaml).unwrap(), expected, "{yaml}");
        }
    }

    #[test]
    fn written_reading_and_sections_apply_merges_in_document_order() {
        for yaml in [
            "proxy: {http: explicit}\n<<: {proxy: {http: merged}}",
            "proxy: {http: explicit, <<: {http: merged}}",
            "proxy: {http: explicit}\n!<tag:yaml.org,2002:merge> '<<': {proxy: {http: merged}}",
            "proxy: {http: explicit, !<tag:yaml.org,2002:merge> '<<': {http: merged}}",
        ] {
            assert_eq!(from_str(yaml).unwrap()["proxy"]["http"], "merged", "{yaml}");
            assert_eq!(from_str_as_written(yaml).unwrap()["proxy"]["http"], "merged", "{yaml}");
        }
    }

    #[test]
    fn discarded_duplicate_sections_are_not_converted() {
        let yaml = "additional_endpoints: {~: [invalid]}\nadditional_endpoints: {}\n";
        assert_eq!(from_str(yaml).unwrap()["additional_endpoints"], json!({}));
        assert_eq!(from_str_as_written(yaml).unwrap()["additional_endpoints"], json!({}));
    }

    #[test]
    fn datadog_yaml_preserves_depth_alias_and_merge_limits() {
        let depth = serde_saphyr::Budget::default().max_depth;
        let valid = format!("{}null{}", "[".repeat(depth), "]".repeat(depth));
        assert!(from_str(&valid).is_ok());
        let nested = format!("{}null{}", "[".repeat(depth + 1), "]".repeat(depth + 1));
        assert!(from_str(&nested).is_err());
        let merges = format!(
            "new_map:\n{}",
            "  <<: {}\n".repeat(serde_saphyr::Budget::default().max_merge_keys + 1)
        );
        assert!(from_str(&merges).unwrap_err().contains("merge key limit"));
        let aliases = format!(
            "base: &base [value]\nitems: [{}]",
            "*base,".repeat(serde_saphyr::Budget::default().max_aliases + 1)
        );
        assert!(from_str(&aliases).is_err());
    }

    #[test]
    fn invalid_merge_values_fail_without_source_text() {
        for value in ["null", "secret-credential", "[{}, secret-credential]", "[[{}]]"] {
            let yaml = format!("new_map: {{<<: {value}}}");
            let error = from_str(&yaml).unwrap_err();
            assert!(!error.contains("secret-credential"), "{error}");
            assert!(error.contains("merge requires"), "{error}");
            assert!(from_str_as_written(&yaml).is_err());
        }
    }

    #[test]
    fn repeated_keys_preserve_merge_expansion_and_explicit_overrides() {
        let cases = [
            (
                "<<: {log_level: warn, log_level: error}\n",
                json!({"log_level": "error"}),
            ),
            (
                "<<: [{log_level: warn, log_level: error}, {log_level: debug, site: example.test}]\n",
                json!({"log_level": "error", "site": "example.test"}),
            ),
            (
                "proxy: &proxy {http: first, http: last}\nPROXY: *proxy\n",
                json!({"proxy": {"http": "last"}}),
            ),
            (
                "<<: {proxy: {http: discarded}}\nproxy: {http: first}\nproxy: {https: last}\n",
                json!({"proxy": {"https": "last"}}),
            ),
            (
                "additional_endpoints: {<<: {url: [merged]}, url: [first], url: ~}\n",
                json!({"additional_endpoints": {"url": null}}),
            ),
        ];
        for (yaml, expected) in cases {
            assert_eq!(from_str(yaml).unwrap(), expected, "{yaml:?}");
        }
    }

    #[test]
    fn datadog_yaml_errors_do_not_include_source_lines() {
        let error = from_str("api_key: secret-value\nlog_level: warn\nlog_level: [unclosed\n").unwrap_err();
        assert!(!error.contains("secret-value"), "{error}");
        assert!(error.contains("line 3"), "{error}");
    }

    #[test]
    fn documents_without_datadog_paths_fail_like_serde_json_value() {
        let documents = ["a: [unclosed\n", "a: *missing\n"];
        for document in documents {
            let expected = saluki_config::yaml::from_str::<Value>(document)
                .unwrap_err()
                .to_string();
            let actual = from_str(document).unwrap_err().to_string();
            assert_eq!(actual, expected, "{document:?}");
        }
    }

    #[test]
    fn a_former_name_moves_to_its_setting_and_wins_over_it() {
        let cases = [
            ("old_list: [a]\n", json!({"new_list": ["a"]})),
            ("new_list: [b]\n", json!({"new_list": ["b"]})),
            ("new_list: [b]\nold_list: [a]\n", json!({"new_list": ["a"]})),
            ("old_list: [a]\nnew_list: [b]\n", json!({"new_list": ["a"]})),
            // An empty former list still wins.
            ("new_list: [b]\nold_list: []\n", json!({"new_list": []})),
            // Each setting is renamed on its own.
            (
                "new_list: [b]\nold_flag: true\n",
                json!({"new_list": ["b"], "new_flag": true}),
            ),
            // The value is moved as written, for the typed model to cast.
            ("old_list: a b\n", json!({"new_list": "a b"})),
            ("old_flag: 'true'\n", json!({"new_flag": "true"})),
        ];
        for (yaml, expected) in cases {
            assert_eq!(read_renamed(yaml), expected, "{yaml:?}");
        }
    }

    #[test]
    fn the_earliest_deprecated_former_name_wins() {
        for yaml in ["old_list: [b]\noldest_list: [a]\n", "oldest_list: [a]\nold_list: [b]\n"] {
            let mut value = from_str_in(yaml, &renamed_paths()).unwrap();

            let found: Vec<_> = move_renamed_keys(&mut value, RENAMED)
                .into_iter()
                .map(|renamed| renamed.former)
                .collect();

            assert_eq!(value, json!({"new_list": ["a"]}), "{yaml:?}");
            assert_eq!(found, [["oldest_list"], ["old_list"]], "{yaml:?}");
        }
    }

    #[test]
    fn a_respelled_former_name_resolves_like_any_leaf_before_it_moves() {
        let cases = [
            ("OLD_LIST: [a]\nnew_list: [b]\n", json!({"new_list": ["a"]})),
            ("New_List: [b]\nOld_List: [a]\n", json!({"new_list": ["a"]})),
            // Spellings of one former name collide as other spellings do: the canonical one wins.
            ("old_list: [a]\nOLD_LIST: [c]\n", json!({"new_list": ["a"]})),
            ("OLD_LIST: [c]\nold_list: [a]\n", json!({"new_list": ["a"]})),
        ];
        for (yaml, expected) in cases {
            assert_eq!(read_renamed(yaml), expected, "{yaml:?}");
        }
    }

    #[test]
    fn a_null_former_name_clears_its_setting() {
        let cases = [
            ("new_list: [b]\nold_list:\n", json!({"new_list": null})),
            ("new_list: [b]\nOLD_LIST: ~\n", json!({"new_list": null})),
            // Another spelling of the former name with a value still wins over its null.
            ("OLD_LIST: ~\nold_list: [a]\n", json!({"new_list": ["a"]})),
            ("old_list: ~\nOLD_LIST: [a]\n", json!({"new_list": ["a"]})),
        ];
        for (yaml, expected) in cases {
            assert_eq!(read_renamed(yaml), expected, "{yaml:?}");
        }
    }

    #[test]
    fn a_former_name_is_read_as_a_leaf() {
        assert_eq!(
            read_renamed("old_map: {010: a, yes: b, 'c': c}\n"),
            json!({"new_map": {"8": "a", "true": "b", "c": "c"}})
        );
    }

    #[test]
    fn a_nested_former_name_resolves_through_its_own_sections() {
        // `legacy` is a section only because a former name is in it. Moving the former name removes
        // the map once it is empty, and keeps it while it holds other keys.
        for yaml in [
            "legacy: {old_nested: 1}\n",
            "LEGACY: {Old_Nested: 1}\n",
            "legacy.old_nested: 1\n",
            "Legacy.OLD_NESTED: 1\n",
            "section: {new_nested: 0}\nlegacy: {old_nested: 1}\n",
        ] {
            assert_eq!(read_renamed(yaml), json!({"section": {"new_nested": 1}}), "{yaml:?}");
        }
        assert_eq!(
            read_renamed("legacy: {old_nested: 1, other: 2}\n"),
            json!({"section": {"new_nested": 1}, "legacy": {"other": 2}})
        );
    }

    #[test]
    fn moving_former_names_matches_exact_paths_only() {
        let mut value = json!({"OLD_LIST": ["respelled"], "old_flag": true, "new_flag": false});

        let found: Vec<_> = move_renamed_keys(&mut value, RENAMED)
            .into_iter()
            .map(|renamed| renamed.former)
            .collect();

        assert_eq!(value, json!({"OLD_LIST": ["respelled"], "new_flag": true}));
        assert_eq!(found, [["old_flag"]]);
    }

    #[test]
    fn a_former_name_moves_to_its_setting_and_wins_over_it_in_the_vendored_schema() {
        let cases = [
            ("statsd_metric_blocklist: [a]\n", json!({"metric_filterlist": ["a"]})),
            ("metric_filterlist: [b]\n", json!({"metric_filterlist": ["b"]})),
            (
                "metric_filterlist: [b]\nstatsd_metric_blocklist: [a]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
            (
                "statsd_metric_blocklist: [a]\nmetric_filterlist: [b]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
            // An empty former list still wins.
            (
                "metric_filterlist: [b]\nstatsd_metric_blocklist: []\n",
                json!({"metric_filterlist": []}),
            ),
            // Each setting is renamed on its own.
            (
                "metric_filterlist: [b]\nstatsd_metric_blocklist_match_prefix: true\n",
                json!({"metric_filterlist": ["b"], "metric_filterlist_match_prefix": true}),
            ),
            // The value is moved as written, for the typed model to cast.
            ("statsd_metric_blocklist: a b\n", json!({"metric_filterlist": "a b"})),
            (
                "statsd_metric_blocklist_match_prefix: 'true'\n",
                json!({"metric_filterlist_match_prefix": "true"}),
            ),
        ];
        for (yaml, expected) in cases {
            assert_eq!(read_moving_former_names(yaml), expected, "{yaml:?}");
        }
    }

    #[test]
    fn a_respelled_former_name_resolves_like_any_leaf_before_it_moves_in_the_vendored_schema() {
        let cases = [
            (
                "STATSD_METRIC_BLOCKLIST: [a]\nmetric_filterlist: [b]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
            (
                "Metric_Filterlist: [b]\nStatsD_Metric_Blocklist: [a]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
            // Spellings of one former name collide as other spellings do: the canonical one wins.
            (
                "statsd_metric_blocklist: [a]\nSTATSD_METRIC_BLOCKLIST: [c]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
            (
                "STATSD_METRIC_BLOCKLIST: [c]\nstatsd_metric_blocklist: [a]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
        ];
        for (yaml, expected) in cases {
            assert_eq!(read_moving_former_names(yaml), expected, "{yaml:?}");
        }
    }

    #[test]
    fn a_null_former_name_clears_its_setting_in_the_vendored_schema() {
        let cases = [
            (
                "metric_filterlist: [b]\nstatsd_metric_blocklist:\n",
                json!({"metric_filterlist": null}),
            ),
            (
                "metric_filterlist: [b]\nSTATSD_METRIC_BLOCKLIST: ~\n",
                json!({"metric_filterlist": null}),
            ),
            // Another spelling of the former name with a value still wins over its null.
            (
                "STATSD_METRIC_BLOCKLIST: ~\nstatsd_metric_blocklist: [a]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
            (
                "statsd_metric_blocklist: ~\nSTATSD_METRIC_BLOCKLIST: [a]\n",
                json!({"metric_filterlist": ["a"]}),
            ),
        ];
        for (yaml, expected) in cases {
            assert_eq!(read_moving_former_names(yaml), expected, "{yaml:?}");
        }
    }

    #[test]
    fn moving_former_names_matches_exact_paths_only_in_the_vendored_schema() {
        let mut value = json!({
            "STATSD_METRIC_BLOCKLIST": ["respelled"],
            "statsd_metric_blocklist_match_prefix": true,
            "metric_filterlist_match_prefix": false,
        });

        let found: Vec<_> = move_renamed_keys(&mut value, datadog_renamed_keys())
            .into_iter()
            .map(|renamed| renamed.former)
            .collect();

        assert_eq!(
            value,
            json!({"STATSD_METRIC_BLOCKLIST": ["respelled"], "metric_filterlist_match_prefix": true})
        );
        assert_eq!(found, [["statsd_metric_blocklist_match_prefix"]]);
    }

    #[test]
    fn datadog_paths_can_be_matched_at_the_section_level_without_key_resolution() {
        // Section-level keys are read as written, which is only the Agent's reading if no segment of
        // a Datadog path changes under case folding, splitting, or YAML 1.1 typing.
        for paths in [DatadogPaths::get(), &renamed_paths()] {
            assert!(!paths.0.is_empty());
            for (path, kind) in &paths.0 {
                for segment in path {
                    assert_eq!(&segment.to_lowercase(), segment, "`{path:?}` has an uppercase segment");
                    assert!(!segment.contains('.'), "`{path:?}` has a segment with a dot");
                    let parsed = leaf_document(&format!("{segment}: 1\n"));
                    assert_eq!(
                        parsed.as_object().map(|map| map.keys().collect::<Vec<_>>()),
                        Some(vec![segment]),
                        "segment `{segment}` of `{path:?}` resolves to a non-string scalar"
                    );
                }
                if matches!(kind, PathKind::Leaf | PathKind::Former) {
                    for end in 1..path.len() {
                        assert_eq!(
                            paths.kind(&path[..end]),
                            Some(PathKind::Section),
                            "`{path:?}` descends through a leaf"
                        );
                    }
                }
            }
        }
    }
}
