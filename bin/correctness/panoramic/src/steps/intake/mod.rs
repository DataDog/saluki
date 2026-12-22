//! Telemetry received by a `datadog-intake` server and the steps that assert on it.

pub(crate) mod approved;

mod collected;
pub use self::collected::CollectedData;

mod criteria;
pub use self::criteria::{tag_key, MetricCriteria, Mismatch, TagMatch, WrittenCriteria};

#[cfg(test)]
pub(crate) mod fixtures;

pub mod metrics;

pub(crate) mod points;

mod selector;
pub(crate) use self::selector::MetricSelector;

mod sender;
pub(crate) use self::sender::IntakeFromFactory;

mod settled;
pub(crate) use self::settled::IntakeSettledFactory;
