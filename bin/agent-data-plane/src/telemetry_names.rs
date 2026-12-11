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
//! module fail on names in the crate source that are written by hand.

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
    use std::path::{Path, PathBuf};

    use super::*;

    /// Every prefix that the bootstrapper has added to ADP's internal metric names, oldest first.
    ///
    /// The last entry is the current prefix. When the prefix changes, add the new prefix at the end and keep the old
    /// ones, so that the scan keeps flagging names that still use an old prefix.
    const INTERNAL_PREFIX_HISTORY: &[&str] = &["adp", "data_plane"];

    /// Other prefixes that ADP's telemetry names had before, in dotted and OpenMetrics exposition forms.
    const RETIRED_PREFIXES: &[&str] = &["datadog.agent_data_plane.", "datadog__agent_data_plane__"];

    /// String literals that start with `datadog.agent.` and that are correct.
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
    fn data_plane_telemetry_name_expands_to_pinned_names() {
        assert_eq!(
            data_plane_telemetry_name!("running"),
            "datadog.agent.data_plane.running"
        );
        assert_eq!(data_plane_telemetry_name!("up"), "datadog.agent.data_plane.up");
    }

    /// Checks that the crate source makes its telemetry names with the macros in this module.
    ///
    /// The scan flags each string literal outside this file that starts with a telemetry prefix: `datadog.agent.`, a
    /// current or retired internal metric prefix, or another retired prefix. Tests use the macros too, and the tests
    /// above pin what the macros expand to. The scan can't recognize a name without one of these prefixes, such as an
    /// internal metric name before the bootstrapper adds the prefix, or a name with a misspelled prefix.
    #[test]
    fn telemetry_names_use_the_macros() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let this_file = manifest_dir.join("src").join("telemetry_names.rs");
        let forbidden_prefixes = forbidden_prefixes();

        let mut files = Vec::new();
        collect_rust_files(&manifest_dir.join("src"), &mut files);
        collect_rust_files(&manifest_dir.join("tests"), &mut files);
        assert!(files.contains(&this_file), "scan didn't find the crate source files");

        let mut violations = Vec::new();
        for path in files.iter().filter(|path| **path != this_file) {
            let source = std::fs::read_to_string(path).expect("source file must be readable");
            for (line_idx, line) in source.lines().enumerate() {
                for literal in string_literal_starts(line) {
                    if CONFIG_KEY_PREFIXES.iter().any(|prefix| literal.starts_with(prefix))
                        || ALLOWED_AGENT_NAMES.contains(&literal)
                    {
                        continue;
                    }
                    if let Some(prefix) = forbidden_prefixes
                        .iter()
                        .find(|prefix| literal.starts_with(prefix.as_str()))
                    {
                        let relative = path.strip_prefix(manifest_dir).unwrap_or(path);
                        violations.push(format!(
                            "{}:{}: \"{}\" starts with `{}`",
                            relative.display(),
                            line_idx + 1,
                            literal,
                            prefix
                        ));
                    }
                }
            }
        }

        assert!(
            violations.is_empty(),
            "Found telemetry names that are written by hand. Make them with `internal_metric_name!` or \
             `data_plane_telemetry_name!`, in tests too, and register internal metrics without a prefix. If a \
             `datadog.agent.` name is correct, add it to `ALLOWED_AGENT_NAMES` in src/telemetry_names.rs. If a \
             `data_plane.` literal is a configuration key, add its prefix to `CONFIG_KEY_PREFIXES`.\n{}",
            violations.join("\n")
        );
    }

    /// Returns the prefixes that a string literal outside this file must not start with.
    fn forbidden_prefixes() -> Vec<String> {
        let mut prefixes = vec!["datadog.agent.".to_string()];
        for prefix in INTERNAL_PREFIX_HISTORY {
            prefixes.push(format!("{prefix}."));
            prefixes.push(format!("{prefix}__"));
            prefixes.push(format!("datadog__agent__{prefix}__"));
        }
        prefixes.extend(RETIRED_PREFIXES.iter().map(|prefix| prefix.to_string()));
        prefixes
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

    /// Returns the text after each `"` on the line, up to the next `"` or the end of the line.
    ///
    /// This doesn't parse Rust, so it also returns the text between two string literals, and quoted text in comments.
    /// That can only make the scan flag more text, never less: the scan sees the start of every string literal.
    fn string_literal_starts(line: &str) -> impl Iterator<Item = &str> {
        line.match_indices('"').map(move |(idx, _)| {
            let rest = &line[idx + 1..];
            rest.split('"').next().unwrap_or(rest)
        })
    }
}
