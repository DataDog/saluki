mod events;
pub use self::events::DatadogEventsConfiguration;

mod service_checks;
pub use self::service_checks::DatadogServiceChecksConfiguration;

mod metrics;
pub use self::metrics::{DatadogMetricsConfiguration, MetricsRouting};

mod logs;
pub use self::logs::{
    DatadogLogsConfiguration, LogsCompression, LogsFailoverFilter, LogsTagFilters, RejectedTagFilterPattern,
    TagFiltersReport,
};

mod stats;
pub use self::stats::DatadogApmStatsEncoderConfiguration;

mod traces;
pub use self::traces::{ApmMode, DatadogTraceConfiguration};
