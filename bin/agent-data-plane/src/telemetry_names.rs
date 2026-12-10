//! Names for the telemetry that Agent Data Plane emits about itself.
//!
//! ADP names its own telemetry in two ways:
//!
//! - Internal metrics go to the metrics registry. The bootstrapper adds [`INTERNAL_METRICS_PREFIX`] to their names, and
//!   the Datadog Agent adds `datadog.agent.` when it forwards them. Thus, `component_errors_total` arrives as
//!   `datadog.agent.data_plane.component_errors_total`. Code that finds these metrics in the registry, such as the
//!   remap rules and the status sections, uses [`internal_metric_name!`] to make the prefixed name.
//! - Some sources, such as the liveness source, put metrics and service checks directly into the data pipelines.
//!   Nothing adds a prefix to these names, so each name holds the full name. Use [`data_plane_telemetry_name!`] to
//!   make these names.
//!
//! All of these names get the prefix from [`internal_metrics_prefix!`], the only place that holds it. The tests in this
//! module fail on names in the crate source that are written by hand or use a retired prefix.

/// Expands to the prefix that the bootstrapper adds to the names of ADP's internal metrics, as a string literal.
///
/// This is the only place that holds the prefix. It's a macro, and not a constant, so that `concat!` can use it.
macro_rules! internal_metrics_prefix {
    () => {
        "data_plane"
    };
}

pub(crate) use internal_metrics_prefix;

/// Prefix that the bootstrapper adds to the names of ADP's internal metrics.
pub const INTERNAL_METRICS_PREFIX: &str = internal_metrics_prefix!();

/// Makes the name of an internal metric as it is in the metrics registry, with the bootstrap prefix.
///
/// The argument is the name that the code registers the metric with, and must be a string literal. For example,
/// `internal_metric_name!("component_errors_total")` gives `data_plane.component_errors_total`.
macro_rules! internal_metric_name {
    ($name:literal) => {
        concat!($crate::telemetry_names::internal_metrics_prefix!(), ".", $name)
    };
}

pub(crate) use internal_metric_name;

/// Makes the full name of a metric or service check that ADP puts directly into its data pipelines.
///
/// The name starts with `datadog.agent.data_plane.`, the name that internal metrics get after the Datadog Agent
/// forwards them. The argument is the part of the name after this prefix, and must be a string literal.
macro_rules! data_plane_telemetry_name {
    ($suffix:literal) => {
        concat!(
            "datadog.agent.",
            $crate::telemetry_names::internal_metrics_prefix!(),
            ".",
            $suffix
        )
    };
}

pub(crate) use data_plane_telemetry_name;

#[cfg(test)]
mod tests {
    use std::path::{Component, Path, PathBuf};

    use super::*;

    /// Every prefix that the bootstrapper has added to ADP's internal metric names, oldest first.
    ///
    /// The last entry is the current prefix. When the prefix changes, add the new prefix at the end and keep the old
    /// ones, so that the scan keeps flagging names that still use an old prefix.
    const INTERNAL_PREFIX_HISTORY: &[&str] = &["adp", "data_plane"];

    /// Prefixes that names ADP put directly into its pipelines had before, in dotted and OpenMetrics exposition forms.
    ///
    /// `INTERNAL_PREFIX_HISTORY` gives the other retired prefixes.
    const RETIRED_PIPELINE_PREFIXES: &[&str] = &["datadog.agent_data_plane.", "datadog__agent_data_plane__"];

    /// String literals that start with `datadog.agent.`, but not with `datadog.agent.data_plane.`, and that are correct.
    ///
    /// Add a name here only when ADP must send it under a name that the Datadog Agent owns.
    const ALLOWED_AGENT_NAMES: &[&str] = &[];

    /// Prefixes of the `data_plane.*` configuration keys that the crate source holds.
    ///
    /// Configuration keys have the same form as prefixed internal metric names. The scan accepts a string literal that
    /// starts with one of these prefixes as a configuration key. Add a prefix here only for configuration keys.
    const CONFIG_KEY_PREFIXES: &[&str] = &["data_plane.experimental."];

    #[test]
    fn current_prefix_is_last_in_history() {
        assert_eq!(
            INTERNAL_PREFIX_HISTORY.last(),
            Some(&INTERNAL_METRICS_PREFIX),
            "Add the new prefix to the end of `INTERNAL_PREFIX_HISTORY`, and keep the old prefixes."
        );
    }

    #[test]
    fn internal_metric_name_expands_to_pinned_name() {
        assert_eq!(
            internal_metric_name!("component_errors_total"),
            "data_plane.component_errors_total"
        );
    }

    #[test]
    fn data_plane_telemetry_name_expands_to_pinned_name() {
        assert_eq!(
            data_plane_telemetry_name!("running"),
            "datadog.agent.data_plane.running"
        );
    }

    #[test]
    fn test_code_lines_finds_cfg_test_modules() {
        let source = "\
const A: &str = \"a\";
#[cfg(test)]
fn helper() {}
#[cfg(test)]
#[allow(dead_code)]
mod tests {
    fn f() {
        let _ = \"b\";
    }
}
const C: &str = \"c\";
";
        let expected = [false, false, false, false, false, true, true, true, true, true, false];
        assert_eq!(test_code_lines(Path::new("src/lib.rs"), source), expected);
        assert!(test_code_lines(Path::new("src/api_tests.rs"), source)
            .iter()
            .all(|in_test| *in_test));
    }

    #[test]
    fn source_uses_data_plane_telemetry_prefix() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let this_file = manifest_dir.join("src").join("telemetry_names.rs");

        let mut files = Vec::new();
        collect_rust_files(&manifest_dir.join("src"), &mut files);
        collect_rust_files(&manifest_dir.join("tests"), &mut files);
        assert!(files.contains(&this_file), "scan didn't find the crate source files");

        let mut violations = Vec::new();
        for path in files.iter().filter(|path| **path != this_file) {
            let relative = path.strip_prefix(manifest_dir).unwrap_or(path);
            let source = std::fs::read_to_string(path).expect("source file must be readable");
            let in_test = test_code_lines(relative, &source);
            for (line_idx, line) in source.lines().enumerate() {
                for literal in string_literal_starts(line) {
                    if let Some(reason) = check_literal(literal, in_test[line_idx]) {
                        violations.push(format!(
                            "{}:{}: \"{}\": {}",
                            relative.display(),
                            line_idx + 1,
                            literal,
                            reason
                        ));
                    }
                }
            }
        }

        assert!(
            violations.is_empty(),
            "Found telemetry names that are written by hand or use a retired prefix. Use `data_plane_telemetry_name!` \
             for names that ADP puts directly into its pipelines, and `internal_metric_name!` to find internal metrics \
             in the registry. Register internal metrics without a prefix. Tests can write out a full \
             `datadog.agent.data_plane.` name to pin it. If a `datadog.agent.` name is correct, add it to \
             `ALLOWED_AGENT_NAMES` in src/telemetry_names.rs. If a `data_plane.` literal is a configuration key, add \
             its prefix to `CONFIG_KEY_PREFIXES`.\n{}",
            violations.join("\n")
        );
    }

    /// Returns why the string literal is not a correct telemetry name, or `None` if the scan accepts it.
    fn check_literal(literal: &str, in_test: bool) -> Option<&'static str> {
        if CONFIG_KEY_PREFIXES.iter().any(|prefix| literal.starts_with(prefix)) {
            return None;
        }

        for prefix in INTERNAL_PREFIX_HISTORY {
            let current = *prefix == INTERNAL_METRICS_PREFIX;
            if literal.starts_with(&format!("{prefix}.")) || literal.starts_with(&format!("{prefix}__")) {
                return Some(if current {
                    "hand-written internal metric name"
                } else {
                    "retired internal metric prefix"
                });
            }
            if !current && literal.starts_with(&format!("datadog__agent__{prefix}__")) {
                return Some("retired pipeline prefix");
            }
        }

        if RETIRED_PIPELINE_PREFIXES
            .iter()
            .any(|prefix| literal.starts_with(prefix))
        {
            return Some("retired pipeline prefix");
        }

        if literal.starts_with("datadog.agent.") && !ALLOWED_AGENT_NAMES.contains(&literal) {
            if !literal.starts_with(&format!("datadog.agent.{INTERNAL_METRICS_PREFIX}.")) {
                return Some("pipeline name without the current prefix");
            }
            if !in_test {
                return Some("hand-written pipeline name outside tests");
            }
        }

        None
    }

    fn collect_rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("directory entry must be readable").path();
            if path.is_dir() {
                collect_rust_files(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }

    /// Returns, for each line of the file, whether the line is test code.
    ///
    /// A file in a `tests` directory, or a file named `tests.rs` or `*_tests.rs`, is all test code. In other files,
    /// test code is a `mod` item marked `#[cfg(test)]`, up to its closing brace. This counts braces and doesn't parse
    /// Rust, so an unmatched brace in a string or character literal in a test module moves the end of the module.
    fn test_code_lines(path: &Path, source: &str) -> Vec<bool> {
        let line_count = source.lines().count();
        let in_tests_dir = path
            .components()
            .any(|part| part == Component::Normal("tests".as_ref()));
        let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if in_tests_dir || file_name == "tests.rs" || file_name.ends_with("_tests.rs") {
            return vec![true; line_count];
        }

        let mut in_test = vec![false; line_count];
        let mut cfg_test_pending = false;
        let mut module_depth: Option<isize> = None;
        for (idx, line) in source.lines().enumerate() {
            let trimmed = line.trim();
            let brace_delta = line.matches('{').count() as isize - line.matches('}').count() as isize;

            if let Some(depth) = module_depth.as_mut() {
                in_test[idx] = true;
                *depth += brace_delta;
                if *depth <= 0 {
                    module_depth = None;
                }
                continue;
            }

            if trimmed == "#[cfg(test)]" {
                cfg_test_pending = true;
                continue;
            }
            if !cfg_test_pending || trimmed.starts_with("#[") {
                continue;
            }
            cfg_test_pending = false;

            let item = trimmed
                .trim_start_matches("pub(crate) ")
                .trim_start_matches("pub(super) ")
                .trim_start_matches("pub ");
            if item.starts_with("mod ") && trimmed.contains('{') {
                in_test[idx] = true;
                if brace_delta > 0 {
                    module_depth = Some(brace_delta);
                }
            }
        }
        in_test
    }

    /// Returns the text after each `"` on the line, up to the next `"` or the end of the line.
    ///
    /// This doesn't parse Rust. It also returns the text between two string literals, but that text can't start with
    /// a telemetry name prefix in formatted code, so the scan doesn't give false errors for it.
    fn string_literal_starts(line: &str) -> impl Iterator<Item = &str> {
        line.match_indices('"').map(move |(idx, _)| {
            let rest = &line[idx + 1..];
            rest.split('"').next().unwrap_or(rest)
        })
    }
}
