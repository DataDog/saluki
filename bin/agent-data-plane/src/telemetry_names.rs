//! Names for the telemetry that Agent Data Plane emits about itself.
//!
//! ADP names its own telemetry in two ways:
//!
//! - Internal metrics go to the metrics registry. The bootstrapper adds [`INTERNAL_METRICS_PREFIX`] to their names, and
//!   the Datadog Agent adds `datadog.agent.` when it forwards them. Thus, `component_errors_total` arrives as
//!   `datadog.agent.data_plane.component_errors_total`. Code that finds these metrics in the registry, such as the
//!   remap rules and the status sections, uses [`internal_metric_name!`] to make the prefixed name.
//! - Some sources, such as the liveness source, put metrics and service checks directly into the data pipelines. No
//!   prefix gets added to these names, so they must hold the full name. Use [`data_plane_telemetry_name!`] to make
//!   these names.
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
    use std::path::{Path, PathBuf};

    use super::*;

    /// Prefix that the Datadog Agent adds to the internal metrics that it forwards.
    const AGENT_FORWARDED_PREFIX: &str = "datadog.agent.";

    /// Prefixes that ADP used before, in dotted and OpenMetrics exposition forms.
    ///
    /// A string literal that starts with one of these prefixes is an error.
    const RETIRED_PREFIXES: &[&str] = &[
        "adp.",
        "adp__",
        "datadog.agent.adp.",
        "datadog__agent__adp__",
        "datadog.agent_data_plane.",
        "datadog__agent_data_plane__",
    ];

    /// String literals that start with `datadog.agent.`, but not with `datadog.agent.data_plane.`, and that are correct.
    ///
    /// Add a name here only when ADP must send it under a name that the Datadog Agent owns.
    const ALLOWED_AGENT_NAMES: &[&str] = &[];

    /// Files that hold `data_plane.*` configuration keys.
    ///
    /// Configuration keys have the same form as prefixed internal metric names, so the scan doesn't look for
    /// hand-written internal metric names in these files.
    const CONFIG_KEY_FILES: &[&str] = &["src/config.rs", "src/component_inputs/otlp.rs"];

    #[test]
    fn internal_metric_name_has_bootstrap_prefix() {
        assert_eq!(
            internal_metric_name!("component_errors_total"),
            format!("{INTERNAL_METRICS_PREFIX}.component_errors_total")
        );
    }

    #[test]
    fn pipeline_prefix_matches_forwarded_internal_prefix() {
        assert_eq!(
            data_plane_telemetry_name!("running"),
            format!("{AGENT_FORWARDED_PREFIX}{INTERNAL_METRICS_PREFIX}.running")
        );
    }

    #[test]
    fn source_uses_data_plane_telemetry_prefix() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let this_file = manifest_dir.join("src").join("telemetry_names.rs");
        let data_plane_prefix = format!("{AGENT_FORWARDED_PREFIX}{INTERNAL_METRICS_PREFIX}.");
        let internal_prefixes = [
            format!("{INTERNAL_METRICS_PREFIX}."),
            format!("{INTERNAL_METRICS_PREFIX}__"),
        ];
        let config_key_files: Vec<PathBuf> = CONFIG_KEY_FILES.iter().map(|file| manifest_dir.join(file)).collect();
        for file in &config_key_files {
            assert!(
                file.is_file(),
                "`CONFIG_KEY_FILES` lists a missing file: {}",
                file.display()
            );
        }

        let mut files = Vec::new();
        collect_rust_files(&manifest_dir.join("src"), &mut files);
        collect_rust_files(&manifest_dir.join("tests"), &mut files);
        assert!(files.contains(&this_file), "scan didn't find the crate source files");

        let mut violations = Vec::new();
        for path in files.iter().filter(|path| **path != this_file) {
            let source = std::fs::read_to_string(path).expect("source file must be readable");
            let has_config_keys = config_key_files.contains(path);
            for (line_idx, line) in source.lines().enumerate() {
                for literal in string_literal_starts(line) {
                    let retired = RETIRED_PREFIXES.iter().any(|prefix| literal.starts_with(prefix));
                    let foreign_agent_name = literal.starts_with(AGENT_FORWARDED_PREFIX)
                        && !literal.starts_with(&data_plane_prefix)
                        && !ALLOWED_AGENT_NAMES.contains(&literal);
                    let hand_written_internal_name =
                        !has_config_keys && internal_prefixes.iter().any(|prefix| literal.starts_with(prefix));
                    if retired || foreign_agent_name || hand_written_internal_name {
                        let relative = path.strip_prefix(manifest_dir).unwrap_or(path);
                        violations.push(format!("{}:{}: \"{}\"", relative.display(), line_idx + 1, literal));
                    }
                }
            }
        }

        assert!(
            violations.is_empty(),
            "Found hand-written telemetry names, or names with a retired prefix. Use `data_plane_telemetry_name!` for \
             names that ADP puts directly into its pipelines, and `internal_metric_name!` to find internal metrics in \
             the registry. Register internal metrics without a prefix. If a `datadog.agent.` name is correct, add it \
             to `ALLOWED_AGENT_NAMES` in src/telemetry_names.rs.\n{}",
            violations.join("\n")
        );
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
    /// This doesn't parse Rust. It also returns the text between two string literals, but that text can't start with
    /// a telemetry name prefix in formatted code, so the scan doesn't give false errors for it.
    fn string_literal_starts(line: &str) -> impl Iterator<Item = &str> {
        line.match_indices('"').map(move |(idx, _)| {
            let rest = &line[idx + 1..];
            rest.split('"').next().unwrap_or(rest)
        })
    }
}
