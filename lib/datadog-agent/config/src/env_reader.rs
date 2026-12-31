//! Builds the typed configuration base from environment variables.
//!
//! [`DATADOG_ENV_KEYS`] maps the Agent's declared variable names to nested configuration paths;
//! paths are not inferred by splitting names. [`apply_datadog_env_vars`] decodes each key's first
//! non-empty environment value using [`crate::env_decode`]. Callers choose precedence with `overwrite`.
//! An invalid boolean stays a string, so the typed deserializer reads it as `false`.
//! Malformed collection JSON uses the Agent's per-key empty or partial fallback.

use std::collections::HashMap;

use serde_json::{Map, Value};
use tracing::warn;

use crate::env_decode::{decode, json_array_or_empty, json_map_array_or_empty, json_object_or_empty, EnvDecode};
use crate::generated::env_keys::{DATADOG_ENV_KEYS, DATADOG_RENAMED_KEYS};

/// One modeled configuration key and how to read it from the environment.
#[derive(Clone, Copy, Debug)]
pub struct EnvKey {
    /// The environment variable names bound to this key, highest priority first. The first one
    /// set to a non-empty value supplies the key's value, matching the Agent's per-key lookup; see
    /// [`EnvSnapshot`] for how case is matched.
    pub env_vars: &'static [&'static str],
    /// The nested path the typed deserializer reads (for example, `["proxy", "http"]`).
    pub path: &'static [&'static str],
    /// How to decode the raw string into the schema-declared JSON shape.
    pub decode: EnvDecode,
}

/// A former name of a Datadog schema setting, from the schema's `renamed_from`.
#[derive(Clone, Copy, Debug)]
pub struct RenamedKey {
    /// The former nested path (for example, `["statsd_metric_blocklist"]`).
    pub former: &'static [&'static str],
    /// The nested path of the setting it was renamed to.
    pub path: &'static [&'static str],
    /// The environment variable derived from the former name, if the setting is read from the
    /// environment. It is also in the setting's [`EnvKey::env_vars`].
    pub env_var: Option<&'static str>,
}

/// Decodes process environment variables into modeled Datadog paths in `base`.
///
/// Same as [`apply_datadog_env_vars`], but reads the process environment.
///
/// # Errors
///
/// Returns a message naming the environment variable when its value is malformed and has no Agent-compatible fallback.
// This function is in use by action-check-runner, do not delete
pub fn apply_datadog_env(base: &mut Value, overwrite: bool) -> Result<(), String> {
    apply_env_snapshot(base, EnvSnapshot::capture(), overwrite).map(drop)
}

/// Decodes supplied environment variables into modeled Datadog paths in `base`, and returns the name
/// of each variable that supplied a key of [`DATADOG_ENV_KEYS`], as written in `vars`.
///
/// Also applies `HTTP_PROXY`/`HTTPS_PROXY` as fallbacks for their `DD_` forms. When `overwrite` is
/// true, environment values replace existing values; otherwise, only absent paths are filled. A
/// variable that supplied a key is returned either way.
/// Invalid boolean strings stay as strings for the typed deserializer's `false` fallback. This function doesn't warn
/// about them, so the caller uses [`invalid_boolean_keys`](crate::invalid_boolean_keys) to do so.
///
/// # Errors
///
/// Returns a message naming the environment variable when its value is malformed and has no Agent-compatible fallback.
/// At startup, this aborts the boot.
pub fn apply_datadog_env_vars(
    base: &mut Value, vars: impl IntoIterator<Item = (String, String)>, overwrite: bool,
) -> Result<Vec<String>, String> {
    apply_env_snapshot(base, EnvSnapshot::from_vars(vars), overwrite)
}

fn apply_env_snapshot(base: &mut Value, env: EnvSnapshot, overwrite: bool) -> Result<Vec<String>, String> {
    let Some(root) = base.as_object_mut() else {
        return Ok(Vec::new());
    };
    let mut read = Vec::new();
    for key in DATADOG_ENV_KEYS {
        read.extend(apply_one(
            root,
            &env,
            key.env_vars,
            key.path,
            key.decode,
            overwrite,
            true,
        )?);
    }
    apply_proxy_env(root, &env, overwrite);
    Ok(read)
}

/// The nested path of every modeled Datadog key.
///
/// The merge that layers the Agent config stream over the base uses these to tell a schema section
/// (an intermediate object it descends into) from a leaf (a value it replaces wholesale), so a
/// map-typed leaf is never key-unioned across sources.
pub fn datadog_leaf_paths() -> impl Iterator<Item = &'static [&'static str]> {
    DATADOG_ENV_KEYS.iter().map(|key| key.path)
}

/// Every former name of a Datadog schema setting, modeled or not.
///
/// Entries for one setting are adjacent and highest priority first: the name deprecated earliest
/// comes first, as in the Agent. No former path is a schema path, or contains or is contained by
/// one.
pub fn datadog_renamed_keys() -> &'static [RenamedKey] {
    DATADOG_RENAMED_KEYS
}

/// Decodes one key from the process environment into `base` at the supplied path.
///
/// Reads the first non-empty variable named in `env_vars`. When `overwrite` is false, existing values
/// win.
///
/// # Errors
///
/// Returns a message when the environment value is malformed for `decode`.
pub fn apply_env_at_path(
    base: &mut Value, env_vars: &[&str], path: &[&str], decode: EnvDecode, overwrite: bool,
) -> Result<(), String> {
    let Some(root) = base.as_object_mut() else {
        return Ok(());
    };
    let env = EnvSnapshot::capture();
    apply_one(root, &env, env_vars, path, decode, overwrite, false).map(drop)
}

/// Decodes one key from supplied environment variables into `base` at the supplied path.
///
/// Identical to [`apply_env_at_path`] except for where the variables come from. Callers that read
/// the process environment once and reuse it pass it here, and tests pass their own variables so
/// that they do not depend on the ambient process environment.
///
/// # Errors
///
/// Returns a message when the environment value is malformed for `decode`.
pub fn apply_env_at_path_vars(
    base: &mut Value, vars: impl IntoIterator<Item = (String, String)>, env_vars: &[&str], path: &[&str],
    decode: EnvDecode, overwrite: bool,
) -> Result<(), String> {
    let Some(root) = base.as_object_mut() else {
        return Ok(());
    };
    let env = EnvSnapshot::from_vars(vars);
    apply_one(root, &env, env_vars, path, decode, overwrite, false).map(drop)
}

/// The canonical proxy variables that carry no `DD_` prefix.
///
/// `HTTP_PROXY` and `HTTPS_PROXY` are honored by the Datadog Agent but are not declared by the
/// vendored schema (they are wired only by the Agent's bespoke proxy handling), so they are not in
/// [`DATADOG_ENV_KEYS`] and are injected here by hand. They are a fallback below the schema's
/// `DD_PROXY_HTTP`/`DD_PROXY_HTTPS`: when the `DD_`-prefixed form is set, the canonical form is
/// ignored, matching the Agent's ordering. Canonical `NO_PROXY` is intentionally unsupported.
///
/// The canonical names are matched case-insensitively through [`EnvSnapshot`], so the common
/// lowercase Unix convention (`http_proxy`/`https_proxy`) is honored alongside the uppercase form.
fn apply_proxy_env(root: &mut Map<String, Value>, env: &EnvSnapshot, overwrite: bool) {
    const PROXY: &[(&str, &str, &[&str])] = &[
        ("DD_PROXY_HTTP", "HTTP_PROXY", &["proxy", "http"]),
        ("DD_PROXY_HTTPS", "HTTPS_PROXY", &["proxy", "https"]),
    ];
    for (dd_var, canonical_var, path) in PROXY {
        // The DD_-prefixed form is handled by the generated table and wins; only fill from the
        // canonical form when the DD_ form is unset.
        if env.contains(dd_var) {
            continue;
        }
        if let Some((_, raw)) = env.lookup(&[canonical_var]) {
            write_at_path(root, path, Value::String(raw.to_owned()), overwrite);
        }
    }
}

/// Reads, decodes, and writes one key, and returns the name of the variable read.
///
/// `agent_fallbacks` applies Datadog-specific collection and boolean fallbacks without relaxing Saluki-only callers.
fn apply_one(
    root: &mut Map<String, Value>, env: &EnvSnapshot, env_vars: &[&str], path: &[&str], how: EnvDecode,
    overwrite: bool, agent_fallbacks: bool,
) -> Result<Option<String>, String> {
    let Some((name, raw)) = env.lookup(env_vars) else {
        return Ok(None);
    };
    let value = match how {
        // Preserve ParseEnvJSON's nil map for raw Get consumers, including explicit null and malformed input.
        // It still replaces the file value; typed map consumers read null as an empty map.
        EnvDecode::JsonObjectOrEmpty if raw.trim() == "null" => Value::Null,
        EnvDecode::JsonObjectOrEmpty => json_object_or_empty(raw).unwrap_or_else(|error| {
            warn!(
                env_var = name,
                key = %path.join("."),
                %error,
                "Environment variable isn't a JSON object. Reading it as a nil map, as the Datadog Agent does."
            );
            Value::Null
        }),
        EnvDecode::JsonArrayOrEmpty | EnvDecode::JsonMapArrayOrEmpty => {
            let decoded = if how == EnvDecode::JsonMapArrayOrEmpty {
                json_map_array_or_empty(raw)
            } else {
                json_array_or_empty(raw)
            };
            decoded.unwrap_or_else(|error| {
                warn!(
                    env_var = name,
                    key = %path.join("."),
                    %error,
                    "Environment variable isn't a JSON array. Reading it as an empty list, as the Datadog Agent does."
                );
                Value::Array(Vec::new())
            })
        }
        // Keep malformed JSON for the typed map/list getter's empty fallback. Generic Saluki JSON remains strict.
        EnvDecode::Json | EnvDecode::JsonValue if agent_fallbacks => decode(raw, how).unwrap_or_else(|error| {
            warn!(
                env_var = name,
                key = %path.join("."),
                %error,
                "Environment variable isn't valid JSON. Keeping the string for the Datadog Agent collection fallback."
            );
            Value::String(raw.to_owned())
        }),
        EnvDecode::JsonListOrCommaSeparated | EnvDecode::JsonListOrSpaceSeparated if agent_fallbacks => {
            decode(raw, how).unwrap_or_else(|error| {
                warn!(
                    env_var = name,
                    key = %path.join("."),
                    %error,
                    "Environment variable isn't a JSON string list. Reading it as an empty list, as the Datadog Agent does."
                );
                Value::Array(Vec::new())
            })
        }
        EnvDecode::TracesSpan if agent_fallbacks => decode(raw, how).unwrap_or_else(|error| {
            warn!(env_var = name, %error, "Cannot parse analyzed spans; using an empty map, as the Datadog Agent does.");
            Value::Object(Map::new())
        }),
        // The typed deserializer reads the kept string as `false`.
        EnvDecode::Bool if agent_fallbacks => decode(raw, how).unwrap_or_else(|_| Value::String(raw.to_owned())),
        _ => decode(raw, how).map_err(|msg| format!("environment variable `{name}` ({}): {msg}", path.join(".")))?,
    };
    write_at_path(root, path, value, overwrite);
    Ok(Some(name.to_owned()))
}

/// A snapshot of the non-empty process environment, with exact-case lookup and a case-insensitive
/// fallback.
///
/// The Agent looks each bound name up with a case-sensitive `os.LookupEnv`, so an exact-case match
/// wins. ADP also accepts other case spellings (`dd_dogstatsd_port` for `DD_DOGSTATSD_PORT`), which
/// apply only when no bound name is set in its exact case.
struct EnvSnapshot {
    /// Non-empty values keyed by exact variable name.
    exact: HashMap<String, String>,
    /// The first-seen non-empty variable (name, value) for each lowercase name.
    folded: HashMap<String, (String, String)>,
}

impl EnvSnapshot {
    /// Captures the process environment, dropping empty values.
    fn capture() -> Self {
        Self::from_vars(std::env::vars())
    }

    /// Builds a snapshot from environment variable pairs.
    ///
    /// An empty string counts as unset, matching the Agent (`os.LookupEnv` plus an emptiness
    /// check).
    fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut exact = HashMap::new();
        let mut folded = HashMap::new();
        for (name, value) in vars {
            if value.is_empty() {
                continue;
            }
            folded
                .entry(name.to_lowercase())
                .or_insert_with(|| (name.clone(), value.clone()));
            exact.entry(name).or_insert(value);
        }
        Self { exact, folded }
    }

    /// Returns the actual name and value of the variable that supplies `names` (highest priority
    /// first).
    ///
    /// Tries every name exactly, in order, then every name case-insensitively, in order. Among case
    /// variants of one name, the first variable captured wins.
    fn lookup(&self, names: &[&str]) -> Option<(&str, &str)> {
        names
            .iter()
            .find_map(|name| self.exact.get_key_value(*name))
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .or_else(|| {
                names
                    .iter()
                    .find_map(|name| self.folded.get(&name.to_lowercase()))
                    .map(|(name, value)| (name.as_str(), value.as_str()))
            })
    }

    /// Whether any case variant of `name` is set to a non-empty value.
    fn contains(&self, name: &str) -> bool {
        self.folded.contains_key(&name.to_lowercase())
    }
}

/// Writes `value` at `path`, creating intermediate objects. When `overwrite` is false, an existing
/// value at the full path is left in place (the file wins).
fn write_at_path(root: &mut Map<String, Value>, path: &[&str], value: Value, overwrite: bool) {
    let Some((leaf, sections)) = path.split_last() else {
        return;
    };
    if !overwrite && path_present(root, path) {
        return;
    }
    let mut current = root;
    for segment in sections {
        let node = current
            .entry((*segment).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        current = node.as_object_mut().expect("node was just ensured to be an object");
    }
    current.insert((*leaf).to_string(), value);
}

/// Returns whether a leaf already exists at `path`, walking object nodes from `root`.
fn path_present(root: &Map<String, Value>, path: &[&str]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return false;
    };
    let mut current = match root.get(*first) {
        Some(v) => v,
        None => return false,
    };
    for segment in rest {
        match current.get(*segment) {
            Some(v) => current = v,
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn at<'a>(base: &'a Value, path: &[&str]) -> Option<&'a Value> {
        let mut cur = base;
        for seg in path {
            cur = cur.get(seg)?;
        }
        Some(cur)
    }

    #[test]
    fn decodes_scalars_and_lists_to_shape() {
        let env = vars(&[
            ("DD_DOGSTATSD_PORT", "9125"),
            ("DD_API_KEY", "00000"),
            ("DD_DOGSTATSD_TAGS", "env:prod team:core"),
        ]);

        let mut base = json!({});
        apply_datadog_env_vars(&mut base, env, true).unwrap();

        // Numeric-looking API keys must remain strings.
        assert_eq!(at(&base, &["dogstatsd_port"]), Some(&json!(9125)));
        assert_eq!(at(&base, &["api_key"]), Some(&json!("00000")));
        assert_eq!(at(&base, &["dogstatsd_tags"]), Some(&json!(["env:prod", "team:core"])));
    }

    #[test]
    fn invalid_datadog_booleans_keep_the_raw_string_and_environment_precedence() {
        for raw in ["yes", "on", " true "] {
            for overwrite in [false, true] {
                let mut base = json!({ "logs_enabled": true });
                let read = apply_datadog_env_vars(&mut base, vars(&[("DD_LOGS_ENABLED", raw)]), overwrite).unwrap();
                assert_eq!(read, ["DD_LOGS_ENABLED"]);
                assert_eq!(base["logs_enabled"], if overwrite { json!(raw) } else { json!(true) });
                let config: crate::DatadogConfiguration = serde_json::from_value(base).unwrap();
                assert_eq!(config.logs_enabled, !overwrite);
            }
        }

        let mut base = json!({});
        apply_datadog_env_vars(&mut base, vars(&[("DD_LOGS_ENABLED", "T")]), true).unwrap();
        assert_eq!(base["logs_enabled"], json!(true));
    }

    #[test]
    fn malformed_datadog_collection_json_keeps_the_string_for_the_typed_empty_fallback() {
        for (name, path) in [
            ("DD_ADDITIONAL_ENDPOINTS", &["additional_endpoints"][..]),
            ("DD_METRIC_TAG_FILTERLIST", &["metric_tag_filterlist"][..]),
        ] {
            for raw in ["not json", "{bad", "[bad]"] {
                for overwrite in [false, true] {
                    let mut base = json!({});
                    write_at_path(base.as_object_mut().unwrap(), path, json!([]), true);
                    let read = apply_datadog_env_vars(&mut base, vars(&[(name, raw)]), overwrite).unwrap();
                    assert_eq!(read, [name]);
                    assert_eq!(at(&base, path), Some(&if overwrite { json!(raw) } else { json!([]) }));
                    let config: crate::DatadogConfiguration = serde_json::from_value(base).unwrap();
                    assert!(config.additional_endpoints.is_empty());
                    assert!(config.metric_tag_filterlist.is_empty());
                }
            }
        }
    }

    #[test]
    fn datadog_json_list_transform_errors_replace_the_file_list_with_an_empty_list() {
        for raw in ["[bad]", r#"["env:prod",7]"#] {
            for overwrite in [false, true] {
                let mut base = json!({"apm_config": {"filter_tags": {"require": ["file:tag"]}}});
                apply_datadog_env_vars(&mut base, vars(&[("DD_APM_FILTER_TAGS_REQUIRE", raw)]), overwrite).unwrap();
                assert_eq!(
                    base["apm_config"]["filter_tags"]["require"],
                    if overwrite { json!([]) } else { json!(["file:tag"]) },
                    "{raw}"
                );
            }
        }
    }

    #[test]
    fn datadog_json_map_lists_preserve_nil_elements_from_parse_env_json() {
        for (name, path) in [
            ("DD_APM_REPLACE_TAGS", &["apm_config", "replace_tags"][..]),
            ("DD_METRIC_FILTERLIST_PREFIX", &["metric_filterlist_prefix"][..]),
        ] {
            for (raw, expected) in [
                (r#"["cr-a","cr-b"]"#, json!([null, null])),
                (r#"[{},"bad",null,{}]"#, json!([{}, null, null, {}])),
                ("not json", json!([])),
                (r#"{"name":"not a list"}"#, json!([])),
            ] {
                let base = apply_vars(&[(name, raw)]).unwrap();
                assert_eq!(at(&base, path), Some(&expected), "{name}: {raw}");
            }
        }
    }

    #[test]
    fn datadog_json_string_lists_use_the_empty_parse_env_json_fallback() {
        for raw in ["not json", "{bad", r#"{"tag":"not a list"}"#] {
            for overwrite in [false, true] {
                let mut base = json!({"apm_config": {"peer_tags": ["file-tag"]}});
                apply_datadog_env_vars(&mut base, vars(&[("DD_APM_PEER_TAGS", raw)]), overwrite).unwrap();
                assert_eq!(
                    base["apm_config"]["peer_tags"],
                    if overwrite { json!([]) } else { json!(["file-tag"]) },
                    "{raw}"
                );
            }
        }
    }

    #[test]
    fn malformed_analyzed_spans_use_the_agent_empty_map_without_changing_precedence() {
        for raw in ["not json", "service.operation=bad", "valid.operation=0.5,invalid"] {
            for overwrite in [false, true] {
                let mut base = json!({"apm_config": {"analyzed_spans": {"file.operation": 0.25}}});
                apply_datadog_env_vars(&mut base, vars(&[("DD_APM_ANALYZED_SPANS", raw)]), overwrite).unwrap();
                assert_eq!(
                    base["apm_config"]["analyzed_spans"],
                    if overwrite {
                        json!({})
                    } else {
                        json!({"file.operation": 0.25})
                    },
                    "{raw}"
                );
            }
        }
    }

    #[test]
    fn routing_allowlists_reject_malformed_file_and_environment_values() {
        for (key, env_var) in [
            (
                "metric_allowlist",
                "DD_EXPERIMENTAL_METRICS_ENDPOINT_ROUTING_METRIC_ALLOWLIST",
            ),
            (
                "metric_prefix_allowlist",
                "DD_EXPERIMENTAL_METRICS_ENDPOINT_ROUTING_METRIC_PREFIX_ALLOWLIST",
            ),
        ] {
            for value in [json!("not json"), json!("[bad]"), json!([]), json!(r#"["endpoint"]"#)] {
                let base = json!({"experimental": {"metrics_endpoint_routing": {key: value}}});
                assert!(
                    serde_json::from_value::<crate::DatadogConfiguration>(base).is_err(),
                    "{key}: {value}"
                );
            }
            for raw in ["not json", "[bad]", "[]", r#"["endpoint"]"#] {
                let mut base = json!({"experimental": {"metrics_endpoint_routing": {
                    key: {"https://example.test": ["allowed.metric"]}
                }}});
                apply_datadog_env_vars(&mut base, vars(&[(env_var, raw)]), true).unwrap();
                assert!(
                    serde_json::from_value::<crate::DatadogConfiguration>(base).is_err(),
                    "{env_var}: {raw}"
                );
            }
            for value in [
                json!({"endpoint": "metric"}),
                json!(r#"{"endpoint":["metric"]}"#),
                json!({}),
                json!(null),
            ] {
                let base = json!({"experimental": {"metrics_endpoint_routing": {key: value}}});
                assert!(
                    serde_json::from_value::<crate::DatadogConfiguration>(base).is_ok(),
                    "{key}: {value}"
                );
            }
        }
    }

    #[test]
    fn saluki_collection_json_errors_stay_errors() {
        for how in [
            EnvDecode::Json,
            EnvDecode::JsonValue,
            EnvDecode::JsonListOrSpaceSeparated,
            EnvDecode::TracesSpan,
        ] {
            let mut base = json!({"key": ["file"]});
            let result = apply_env_at_path_vars(
                &mut base,
                vars(&[("SALUKI_KEY", "[bad]")]),
                &["SALUKI_KEY"],
                &["key"],
                how,
                true,
            );
            assert!(result.is_err(), "{how:?}");
            assert_eq!(base, json!({"key": ["file"]}));
        }
    }

    #[test]
    fn writes_at_nested_path() {
        let mut base = json!({});
        apply_datadog_env_vars(&mut base, vars(&[("DD_APM_ERROR_TPS", "12.5")]), true).unwrap();

        assert_eq!(at(&base, &["apm_config", "errors_per_second"]), Some(&json!(12.5)));
    }

    #[test]
    fn precedence_overwrite_versus_fill() {
        let env = vars(&[("DD_DOGSTATSD_PORT", "9125")]);

        let mut env_wins = json!({ "dogstatsd_port": 8125 });
        apply_datadog_env_vars(&mut env_wins, env.clone(), true).unwrap();
        assert_eq!(at(&env_wins, &["dogstatsd_port"]), Some(&json!(9125)));

        let mut file_wins = json!({ "dogstatsd_port": 8125 });
        apply_datadog_env_vars(&mut file_wins, env, false).unwrap();
        assert_eq!(at(&file_wins, &["dogstatsd_port"]), Some(&json!(8125)));
    }

    #[test]
    fn env_var_names_are_matched_case_insensitively() {
        let env = EnvSnapshot::from_vars([
            ("dd_dogstatsd_port".to_string(), "9125".to_string()),
            ("Dd_Api_Key".to_string(), "00000".to_string()),
        ]);

        assert_eq!(env.lookup(&["DD_DOGSTATSD_PORT"]), Some(("dd_dogstatsd_port", "9125")));
        assert_eq!(env.lookup(&["DD_API_KEY"]), Some(("Dd_Api_Key", "00000")));
    }

    fn apply_vars(pairs: &[(&str, &str)]) -> Result<Value, String> {
        let mut base = json!({});
        apply_datadog_env_vars(&mut base, vars(pairs), true)?;
        Ok(base)
    }

    #[test]
    fn the_first_alias_in_declared_order_wins() {
        // `DD_APM_MAX_EPS` is declared before `DD_MAX_EPS`, whatever order the environment lists them in.
        for pairs in [
            [("DD_APM_MAX_EPS", "100"), ("DD_MAX_EPS", "200")],
            [("DD_MAX_EPS", "200"), ("DD_APM_MAX_EPS", "100")],
        ] {
            let base = apply_vars(&pairs).unwrap();
            assert_eq!(at(&base, &["apm_config", "max_events_per_second"]), Some(&json!(100.0)));
        }

        let base = apply_vars(&[("DD_MAX_EPS", "200")]).unwrap();
        assert_eq!(at(&base, &["apm_config", "max_events_per_second"]), Some(&json!(200.0)));
    }

    #[test]
    fn an_empty_first_alias_falls_through_to_the_next() {
        let base = apply_vars(&[("DD_APM_MAX_EPS", ""), ("DD_MAX_EPS", "200")]).unwrap();
        assert_eq!(at(&base, &["apm_config", "max_events_per_second"]), Some(&json!(200.0)));
    }

    #[test]
    fn an_exact_case_name_beats_a_different_case_duplicate() {
        // The Agent's case-sensitive lookup sees only the exact spelling.
        for pairs in [
            [("dd_dogstatsd_port", "2"), ("DD_DOGSTATSD_PORT", "1")],
            [("DD_DOGSTATSD_PORT", "1"), ("dd_dogstatsd_port", "2")],
        ] {
            let base = apply_vars(&pairs).unwrap();
            assert_eq!(at(&base, &["dogstatsd_port"]), Some(&json!(1)));
        }
    }

    #[test]
    fn an_exact_case_later_alias_beats_a_different_case_earlier_alias() {
        let base = apply_vars(&[("dd_apm_max_eps", "100"), ("DD_MAX_EPS", "200")]).unwrap();
        assert_eq!(at(&base, &["apm_config", "max_events_per_second"]), Some(&json!(200.0)));
    }

    #[test]
    fn the_variables_read_are_returned_as_written() {
        let read = |pairs: &[(&str, &str)]| apply_datadog_env_vars(&mut json!({}), vars(pairs), false).unwrap();

        assert_eq!(read(&[("dd_apm_max_eps", "100")]), ["dd_apm_max_eps"]);
        // A variable set in another case is not read when another bound name is set in its exact case.
        assert_eq!(
            read(&[("dd_apm_max_eps", "100"), ("DD_MAX_EPS", "200")]),
            ["DD_MAX_EPS"]
        );
        assert_eq!(
            read(&[("DD_APM_MAX_EPS", ""), ("DD_UNBOUND", "1")]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_former_name_is_read_before_the_current_one() {
        let filterlist = &["metric_filterlist"];
        let match_prefix = &["metric_filterlist_match_prefix"];
        for pairs in [
            [("DD_STATSD_METRIC_BLOCKLIST", "old"), ("DD_METRIC_FILTERLIST", "new")],
            [("DD_METRIC_FILTERLIST", "new"), ("DD_STATSD_METRIC_BLOCKLIST", "old")],
        ] {
            assert_eq!(at(&apply_vars(&pairs).unwrap(), filterlist), Some(&json!(["old"])));
        }
        let base = apply_vars(&[
            ("DD_STATSD_METRIC_BLOCKLIST_MATCH_PREFIX", "true"),
            ("DD_METRIC_FILTERLIST_MATCH_PREFIX", "false"),
        ])
        .unwrap();
        assert_eq!(at(&base, match_prefix), Some(&json!(true)));

        // The former name is decoded as the current key: a space-separated list.
        let base = apply_vars(&[("DD_STATSD_METRIC_BLOCKLIST", "a b")]).unwrap();
        assert_eq!(at(&base, filterlist), Some(&json!(["a", "b"])));
        assert_eq!(at(&base, &["statsd_metric_blocklist"]), None);

        let base = apply_vars(&[("DD_METRIC_FILTERLIST", "new")]).unwrap();
        assert_eq!(at(&base, filterlist), Some(&json!(["new"])));
    }

    #[test]
    fn an_empty_former_name_falls_through_to_the_current_one() {
        let base = apply_vars(&[("DD_STATSD_METRIC_BLOCKLIST", ""), ("DD_METRIC_FILTERLIST", "new")]).unwrap();
        assert_eq!(at(&base, &["metric_filterlist"]), Some(&json!(["new"])));
    }

    #[test]
    fn the_decode_error_names_the_variable_that_was_read() {
        let error = apply_vars(&[("DD_MAX_EPS", "fast")]).unwrap_err();
        assert!(error.starts_with("environment variable `DD_MAX_EPS` (apm_config.max_events_per_second): "));

        // A case-insensitive match is reported under the name it was set with.
        let error = apply_vars(&[("dd_max_eps", "fast")]).unwrap_err();
        assert!(error.starts_with("environment variable `dd_max_eps` (apm_config.max_events_per_second): "));
    }

    #[test]
    fn agent_integer_and_list_spellings_decode_to_shape() {
        let base = apply_vars(&[
            ("DD_DOGSTATSD_PORT", "0x10"),
            ("DD_APM_OBFUSCATION_ELASTICSEARCH_KEEP_VALUES", r#"["cr-a","cr-b"]"#),
        ])
        .unwrap();
        assert_eq!(at(&base, &["dogstatsd_port"]), Some(&json!(16)));
        assert_eq!(
            at(&base, &["apm_config", "obfuscation", "elasticsearch", "keep_values"]),
            Some(&json!(["cr-a", "cr-b"]))
        );
    }

    #[test]
    fn ignore_resources_reads_a_csv_record() {
        // Both variables reach the key, and a quoted pattern may contain a comma.
        for name in ["DD_APM_IGNORE_RESOURCES", "DD_IGNORE_RESOURCE"] {
            let base = apply_vars(&[(name, r#"GET /ping, "(GET|POST) /a,b""#)]).unwrap();
            assert_eq!(
                at(&base, &["apm_config", "ignore_resources"]),
                Some(&json!(["GET /ping", "(GET|POST) /a,b"])),
                "{name}"
            );
        }
    }

    #[test]
    fn canonical_proxy_is_a_fallback_below_dd_form() {
        let canonical = ("HTTP_PROXY", "http://canonical:3128");
        let mut base = json!({});
        apply_datadog_env_vars(&mut base, vars(&[canonical]), true).unwrap();
        assert_eq!(at(&base, &["proxy", "http"]), Some(&json!("http://canonical:3128")));

        let both = vars(&[canonical, ("DD_PROXY_HTTP", "http://prefixed:3128")]);
        let mut base = json!({});
        apply_datadog_env_vars(&mut base, both, true).unwrap();
        assert_eq!(at(&base, &["proxy", "http"]), Some(&json!("http://prefixed:3128")));
    }

    #[test]
    fn lowercase_proxy_env_is_honored() {
        let env = EnvSnapshot::from_vars([("http_proxy".to_string(), "http://lower:3128".to_string())]);
        let mut base = json!({});
        apply_proxy_env(base.as_object_mut().unwrap(), &env, true);

        assert_eq!(at(&base, &["proxy", "http"]), Some(&json!("http://lower:3128")));
    }

    #[test]
    fn apply_datadog_env_signature_is_stable_at_crate_root() {
        // Pins public API used outside Saluki.
        let _: fn(&mut Value, bool) -> Result<(), String> = crate::apply_datadog_env;
    }

    #[test]
    fn malformed_value_propagates() {
        let mut base = json!({});
        let result = apply_datadog_env_vars(&mut base, vars(&[("DD_DOGSTATSD_PORT", "not-a-number")]), true);
        assert!(result.is_err());
    }

    #[test]
    fn serverless_enabled_has_no_environment_variable() {
        // The Agent declares `serverless.enabled` with `SetDefault`, so it has no variable: a value, valid or not, is
        // ignored, and never aborts the load.
        for raw in ["true", "yes", "not-a-bool"] {
            let mut base = json!({ "serverless": { "enabled": false } });
            apply_datadog_env_vars(&mut base, vars(&[("DD_SERVERLESS_ENABLED", raw)]), true)
                .unwrap_or_else(|error| panic!("`{raw}` should be ignored: {error}"));
            assert_eq!(base, json!({ "serverless": { "enabled": false } }), "{raw}");
        }
    }

    #[test]
    fn logs_dev_mode_no_ssl_has_no_environment_variable() {
        // The Agent declares `logs_config.dev_mode_no_ssl` with `SetDefault`, so it has no variable either.
        for raw in ["true", "not-a-bool"] {
            let mut base = json!({ "logs_config": { "dev_mode_no_ssl": false } });
            apply_datadog_env_vars(&mut base, vars(&[("DD_LOGS_CONFIG_DEV_MODE_NO_SSL", raw)]), true)
                .unwrap_or_else(|error| panic!("`{raw}` should be ignored: {error}"));
            assert_eq!(base, json!({ "logs_config": { "dev_mode_no_ssl": false } }), "{raw}");
        }
    }

    #[test]
    fn span_derived_primary_tags_that_are_not_a_json_array_read_as_an_empty_list() {
        // Like the Agent's `ParseEnvJSON`, a value that isn't a JSON array is an empty list, so that a deployment that
        // ignores the setting starts with any value.
        for (raw, expected) in [
            (r#"["aas.site.name"]"#, json!(["aas.site.name"])),
            ("aas.site.name", json!([])),
            ("aas.site.name aas.resource.group", json!([])),
            ("[not json", json!([])),
        ] {
            let base = apply_vars(&[("DD_APM_SPAN_DERIVED_PRIMARY_TAGS", raw)])
                .unwrap_or_else(|error| panic!("`{raw}` should be read: {error}"));
            assert_eq!(
                base,
                json!({ "apm_config": { "span_derived_primary_tags": expected } }),
                "{raw}"
            );
        }
    }

    #[test]
    fn apm_mode_is_read_from_the_environment_as_a_string() {
        for raw in ["edge", "[edge]", "{\"a\": \"b\"}", "1"] {
            let base =
                apply_vars(&[("DD_APM_MODE", raw)]).unwrap_or_else(|error| panic!("`{raw}` should be read: {error}"));
            assert_eq!(base, json!({ "apm_config": { "mode": raw } }), "{raw}");
        }
    }

    #[test]
    fn otelcollector_gateway_mode_is_read_from_the_environment_as_a_string() {
        for raw in ["true", "disabled", "[true]"] {
            let base = apply_vars(&[("DD_OTELCOLLECTOR_GATEWAY_MODE", raw)])
                .unwrap_or_else(|error| panic!("`{raw}` should be read: {error}"));
            assert_eq!(
                base,
                json!({ "otelcollector": { "gateway": { "mode": raw } } }),
                "{raw}"
            );
        }
    }

    #[test]
    fn logs_processing_rules_that_are_not_a_json_array_stay_a_string() {
        // Like the Agent, keep the string, so that the rules are only rejected when the logs pipeline starts. A single
        // rule as a JSON object is a string too: unlike a single map in YAML, the Agent doesn't read it as a rule.
        for raw in [
            "- type: exclude_at_match",
            r#"{"type": "exclude_truncated", "name": "x"}"#,
        ] {
            let mut base = json!({});
            apply_datadog_env_vars(&mut base, vars(&[("DD_LOGS_CONFIG_PROCESSING_RULES", raw)]), true)
                .expect("a string that isn't a JSON array is kept");
            assert_eq!(base, json!({ "logs_config": { "processing_rules": raw } }), "{raw}");
        }

        let mut base = json!({});
        apply_datadog_env_vars(
            &mut base,
            vars(&[("DD_LOGS_CONFIG_PROCESSING_RULES", r#"[{"type": "exclude_truncated"}]"#)]),
            true,
        )
        .expect("a JSON array is decoded");
        assert_eq!(
            base,
            json!({ "logs_config": { "processing_rules": [{ "type": "exclude_truncated" }] } })
        );
    }

    #[test]
    fn logs_tag_filters_that_are_not_a_json_object_replace_the_file_value_with_a_nil_map() {
        // Preserve the nil map visible to raw Get consumers, replacing filters from the file.
        for raw in ["not json", r#"["a:b"]"#, r#""a:b""#, "null"] {
            let mut base = json!({ "logs_config": { "tag_filters": { "exclude": ["file:*"] } } });
            apply_datadog_env_vars(&mut base, vars(&[("DD_LOGS_CONFIG_TAG_FILTERS", raw)]), true)
                .expect("a value that isn't a JSON object is read as a nil map");
            assert_eq!(base, json!({ "logs_config": { "tag_filters": null } }), "{raw}");
        }

        let mut base = json!({ "logs_config": { "tag_filters": { "exclude": ["file:*"] } } });
        apply_datadog_env_vars(
            &mut base,
            vars(&[("DD_LOGS_CONFIG_TAG_FILTERS", r#"{"include": "env:prod"}"#)]),
            true,
        )
        .expect("a JSON object is decoded");
        assert_eq!(
            base,
            json!({ "logs_config": { "tag_filters": { "include": "env:prod" } } })
        );
    }
}
