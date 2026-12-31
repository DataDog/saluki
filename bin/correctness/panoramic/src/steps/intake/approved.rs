//! The name prefixes under which Agent Data Plane (ADP) may send its own telemetry.
//!
//! ADP publishes its own telemetry under `datadog.agent.`. It sent its liveness gauge as
//! `datadog.agent_data_plane.running` for a while, and must not use that prefix again. Each entry other than
//! `datadog.agent.` needs a comment that gives the reason that ADP does not send the name under `datadog.agent.`.

/// The name prefixes under which ADP may send its own telemetry.
// TODO(telemetry-name-audit): the automatic audit reads the list. Until then, only tests do.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const APPROVED_PREFIXES: &[&str] = &["datadog.agent."];

/// The prefixes that ADP must never use again.
#[cfg(test)]
const RETIRED_PREFIXES: &[&str] = &["datadog.agent_data_plane."];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_approved_prefix_is_a_whole_segment_of_the_datadog_namespace() {
        for prefix in APPROVED_PREFIXES {
            assert!(prefix.starts_with("datadog."), "{}", prefix);
            // A prefix that ends in the middle of a segment, such as `datadog.agent`, also approves
            // `datadog.agent_data_plane.*`.
            assert!(prefix.ends_with('.'), "{}", prefix);
        }
    }

    #[test]
    fn no_approved_prefix_covers_a_retired_one() {
        for prefix in APPROVED_PREFIXES {
            for retired in RETIRED_PREFIXES {
                assert!(
                    !retired.starts_with(prefix) && !prefix.starts_with(retired),
                    "'{}' overlaps the retired '{}'",
                    prefix,
                    retired
                );
            }
        }
    }

    #[test]
    fn the_approved_prefixes_are_sorted_and_do_not_overlap() {
        for pair in APPROVED_PREFIXES.windows(2) {
            assert!(pair[0] < pair[1], "'{}' comes before '{}'", pair[1], pair[0]);
        }
        for prefix in APPROVED_PREFIXES {
            for other in APPROVED_PREFIXES {
                assert!(
                    prefix == other || !other.starts_with(prefix),
                    "'{}' covers '{}'",
                    prefix,
                    other
                );
            }
        }
    }
}
