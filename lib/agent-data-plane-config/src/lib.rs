//! ADP-native configuration model: the typed target of configuration translation.
//!
//! This crate owns the domain-shaped model types that translation produces and that ADP runtime
//! code consumes: `SalukiConfiguration { control, shared, domains }`, `ControlConfiguration`,
//! `SharedConfiguration`, `DomainConfiguration` and its per-domain structs.
//!
//! It does not embed component config structs (those stay in `saluki-components`, built from this
//! model). It depends on neither the raw configuration map nor the Datadog source model, so a
//! consumer can depend on it without inheriting either.
//!
//! Every field is plain, source-agnostic data. There are no source key names in identifiers and no
//! source serde (these structs are serialized for the `/config/runtime` view but never
//! deserialized from a source language; that is the source adapter's job).
//!
//! A field whose meaning depends on whether its value was set explicitly, rather than on the value
//! alone, is a [`ConfigValue<T>`] instead of a plain `T`.

use std::time::Duration;

use serde::Serialize;
use snafu::Snafu;

pub mod agent_decode;
pub mod control;
pub mod defaults;
pub mod domains;
pub mod provenance;
pub mod shared;

pub use control::{ControlConfiguration, Logging};
pub use domains::DomainConfiguration;
pub use provenance::{ConfigValue, Provenance};
pub use shared::SharedConfiguration;

/// Smallest topology shutdown timeout when `data_plane.stop_timeout` is not set explicitly.
const MIN_DEFAULT_TOPOLOGY_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// The complete ADP-native runtime configuration after translation.
///
/// Two writers fill it: the Datadog witness `drive` (schema fields) and `seed` (Saluki-only
/// fields). They write disjoint fields. It is read by the orchestration layer (`control`) and by
/// components at topology assembly (`shared` and `domains`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SalukiConfiguration {
    /// Read first: decides which pipelines/topology to build. Orchestration layer only.
    pub control: ControlConfiguration,
    /// Cross-cutting values consumed by more than one domain, each with a single home.
    pub shared: SharedConfiguration,
    /// Per-domain resolved config, grouped by ownership domain.
    pub domains: DomainConfiguration,
}

impl SalukiConfiguration {
    /// Returns the topology shutdown timeout.
    ///
    /// It is `control.stop_timeout` as written when `data_plane.stop_timeout` is set explicitly, even when it is zero.
    /// Otherwise, it is the sum of `control.aggregator_stop_timeout` and `shared.endpoints.forwarder.stop_timeout`, but
    /// never less than `MIN_DEFAULT_TOPOLOGY_STOP_TIMEOUT`. The sum saturates at `Duration::MAX`.
    ///
    /// The timeout starts when shutdown starts, and the topology halts each component that is still running when it
    /// elapses. The forwarder's grace starts later, when its input closes, and no component timeout bounds the final
    /// aggregation flush yet. So the sum doesn't guarantee the forwarder its full grace.
    pub fn stop_timeout(&self) -> Duration {
        match self.control.stop_timeout {
            Some(timeout) => timeout,
            None => self
                .control
                .aggregator_stop_timeout
                .saturating_add(self.shared.endpoints.forwarder.stop_timeout)
                .max(MIN_DEFAULT_TOPOLOGY_STOP_TIMEOUT),
        }
    }
}

/// An error produced while translating a `DatadogConfiguration` or `SalukiOnly` value into a
/// `SalukiConfiguration` value.
#[derive(Debug, Snafu)]
pub struct Error(ErrorRepr);

#[derive(Debug, Snafu)]
#[snafu(module)]
enum ErrorRepr {
    #[snafu(display("{context}: {source}"))]
    WithSource { context: String, source: BoxError },

    #[snafu(display("{context}"))]
    Message { context: String },
}

/// A boxed source error that can cross thread boundaries.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

impl Error {
    /// Create an error that wraps an underlying error.
    ///
    /// Displays `{context}: {error}`.
    pub fn new<S, E>(context: S, error: E) -> Self
    where
        S: Into<String>,
        E: Into<BoxError>,
    {
        Self(ErrorRepr::WithSource {
            context: context.into(),
            source: error.into(),
        })
    }

    /// Create an error without an underlying source error.
    pub fn new_without_source<S>(context: S) -> Self
    where
        S: Into<String>,
    {
        Self(ErrorRepr::Message {
            context: context.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_timeout_is_the_explicit_value_or_the_component_timeouts_with_a_floor() {
        let secs = Duration::from_secs;
        // (data_plane.stop_timeout, aggregator_stop_timeout, forwarder_stop_timeout, expected)
        let cases = [
            (None, secs(2), secs(2), MIN_DEFAULT_TOPOLOGY_STOP_TIMEOUT),
            (None, secs(10), secs(7), secs(17)),
            (Some(secs(30)), secs(2), secs(2), secs(30)),
            (Some(secs(3)), secs(3), secs(7), secs(3)),
            (Some(Duration::ZERO), secs(2), secs(2), Duration::ZERO),
        ];
        for (stop_timeout, aggregator, forwarder, expected) in cases {
            let mut config = SalukiConfiguration::default();
            config.control.stop_timeout = stop_timeout;
            config.control.aggregator_stop_timeout = aggregator;
            config.shared.endpoints.forwarder.stop_timeout = forwarder;

            assert_eq!(
                config.stop_timeout(),
                expected,
                "data_plane.stop_timeout = {stop_timeout:?}, aggregator = {aggregator:?}, forwarder = {forwarder:?}"
            );
        }
    }

    #[test]
    fn stop_timeout_saturates_when_sum_overflows() {
        let mut config = SalukiConfiguration::default();
        config.control.aggregator_stop_timeout = Duration::MAX;
        config.shared.endpoints.forwarder.stop_timeout = Duration::from_secs(1);

        assert_eq!(config.stop_timeout(), Duration::MAX);
    }

    #[test]
    fn error_display_and_source() {
        use std::error::Error as _;

        let without_source = Error::new_without_source("bad value");
        assert_eq!(without_source.to_string(), "bad value");
        assert!(without_source.source().is_none());

        let inner = std::io::Error::other("root cause");
        let with_source = Error::new("bad value", inner);
        assert_eq!(with_source.to_string(), "bad value: root cause");
        assert_eq!(
            with_source.source().map(ToString::to_string).as_deref(),
            Some("root cause")
        );
    }
}
