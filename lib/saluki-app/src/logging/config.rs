use std::fmt;

use bytesize::ByteSize;
use saluki_common::logging::parse_filter_directives;
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use serde::Deserialize;
use tracing::Level;
use tracing_subscriber::filter::{LevelFilter, Targets};

const DEFAULT_LOG_FILE_MAX_SIZE: ByteSize = ByteSize::mib(10);
const DEFAULT_LOG_FILE_MAX_ROLLS: usize = 1;
const DEFAULT_DEBUG_LOG_CAPTURE_MAX_SIZE: ByteSize = ByteSize::mib(2);

/// Logging configuration.
///
/// This is a plain value type. Callers construct instances directly, either via [`simple`] for a basic
/// console-only configuration or via a translator that maps from the application's wider configuration into this
/// type, applying any application-specific rules.
///
/// [`simple`]: LoggingConfiguration::simple
pub struct LoggingConfiguration {
    /// Verbosity directives (for example, `info`, `debug`, `saluki=trace`).
    pub log_level: LogLevel,

    /// Whether to emit log records as JSON instead of the default human-readable format.
    pub log_format_json: bool,

    /// Whether to use RFC 3339 timestamps (`2024-12-31T18:59:59.123456789-05:00`) in log output.
    ///
    /// When `false` (the default), timestamps use the legacy format (`2024-12-31 18:59:59 EST`). Both formats use the
    /// system's local time zone.
    ///
    /// Defaults to `false`.
    pub log_format_rfc3339: bool,

    /// Whether to write log records to standard output.
    pub log_to_console: bool,

    /// Whether to write log records to syslog.
    ///
    /// Defaults to `false`. When this is `true` and [`syslog_uri`] is empty, callers should resolve the destination to
    /// the platform's default local syslog URI before constructing the logging output stack.
    ///
    /// [`syslog_uri`]: LoggingConfiguration::syslog_uri
    pub log_to_syslog: bool,

    /// URI of the syslog destination.
    ///
    /// Defaults to an empty string. An empty value means "use the platform default" only when [`log_to_syslog`] is
    /// enabled; otherwise it has no effect. Supported URI schemes are handled by the syslog output implementation.
    ///
    /// [`log_to_syslog`]: LoggingConfiguration::log_to_syslog
    pub syslog_uri: String,

    /// Whether to use the Agent's RFC-style syslog header.
    ///
    /// Defaults to `false`, which preserves the Agent's legacy syslog header format. Set this to `true` when the
    /// receiving syslog daemon expects the Agent's RFC-style header.
    pub syslog_rfc: bool,

    /// Path to the log file to write to, or empty to disable file logging.
    pub log_file: String,

    /// Maximum size of a log file before it's rolled over.
    pub log_file_max_size: ByteSize,

    /// Maximum number of rolled-over log files to retain. `0` retains one.
    pub log_file_max_rolls: usize,

    /// Whether to capture recent debug-level log records in memory for later collection.
    ///
    /// When this is `true`, records at DEBUG level and above are captured into a compressed in-memory ring buffer
    /// regardless of the verbosity configured by [`log_level`], so that recent verbose output is available after an
    /// incident without having to reproduce the conditions that caused it. Capture is in addition to the normal
    /// outputs, and never changes what those outputs emit.
    ///
    /// This setting is applied when the logging subsystem is initialized and has no effect afterwards: the capture
    /// layer is installed into the subscriber once, so reloading the logging configuration leaves it as it was.
    ///
    /// Defaults to `true`.
    ///
    /// [`log_level`]: LoggingConfiguration::log_level
    pub debug_log_capture_enabled: bool,

    /// Amount of memory the debug log capture may use to retain log records.
    ///
    /// Larger values retain more history at the cost of a larger idle footprint. This sizes the retained history
    /// rather than acting as a hard allocation ceiling; see [`CompressedRingBuffer`] for exactly what the budget
    /// covers. Has no effect when [`debug_log_capture_enabled`] is `false`.
    ///
    /// Defaults to 2MiB.
    ///
    /// [`CompressedRingBuffer`]: crate::logging::CompressedRingBuffer
    /// [`debug_log_capture_enabled`]: LoggingConfiguration::debug_log_capture_enabled
    pub debug_log_capture_max_size: ByteSize,
}

impl LoggingConfiguration {
    /// Returns a configuration that writes only to the console in human-readable format at INFO level.
    ///
    /// Used as a safe default when an application hasn't yet supplied an explicit configuration.
    pub fn simple() -> Self {
        Self {
            log_level: LevelFilter::INFO.into(),
            log_format_json: false,
            log_format_rfc3339: false,
            log_to_console: true,
            log_to_syslog: false,
            syslog_uri: String::new(),
            syslog_rfc: false,
            log_file: String::new(),
            log_file_max_size: DEFAULT_LOG_FILE_MAX_SIZE,
            log_file_max_rolls: DEFAULT_LOG_FILE_MAX_ROLLS,
            debug_log_capture_enabled: true,
            debug_log_capture_max_size: DEFAULT_DEBUG_LOG_CAPTURE_MAX_SIZE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_defaults_to_console_only_logging_with_syslog_disabled() {
        let config = LoggingConfiguration::simple();

        assert_eq!(config.log_level.as_targets().to_string(), "info");
        assert!(!config.log_format_json);
        assert!(!config.log_format_rfc3339);
        assert!(config.log_to_console);
        assert!(!config.log_to_syslog);
        assert!(config.syslog_uri.is_empty());
        assert!(!config.syslog_rfc);
        assert!(config.log_file.is_empty());
        assert_eq!(config.log_file_max_size, DEFAULT_LOG_FILE_MAX_SIZE);
        assert_eq!(config.log_file_max_rolls, DEFAULT_LOG_FILE_MAX_ROLLS);
        assert!(config.debug_log_capture_enabled);
        assert_eq!(config.debug_log_capture_max_size, DEFAULT_DEBUG_LOG_CAPTURE_MAX_SIZE);
    }

    #[test]
    fn log_level_try_from_rejects_empty_string() {
        let error = match LogLevel::try_from(String::new()) {
            Ok(_) => panic!("an empty log level must be rejected"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("cannot be empty"),
            "unexpected error message: {error}"
        );
    }

    #[test]
    fn log_level_try_from_parses_valid_directive() {
        let log_level = LogLevel::try_from("saluki=debug".to_string()).expect("a valid directive should parse");
        assert_eq!(log_level.as_targets().to_string(), "saluki=debug");
    }
}

/// A parsed `tracing` log level filter.
///
/// Wraps [`Targets`] so it can be deserialized from a string (for example, `"info"`, `"saluki=trace,info"`). See
/// [`parse_filter_directives`] for the accepted syntax.
#[derive(Deserialize)]
#[serde(try_from = "String")]
pub struct LogLevel(Targets);

impl LogLevel {
    /// Returns the underlying `Targets` filter.
    pub fn as_targets(&self) -> Targets {
        self.0.clone()
    }

    /// Creates a `LogLevel` at the INFO level.
    ///
    /// This applies to all targets, with no prefix filtering whatsoever.
    pub fn info() -> Self {
        Self(Targets::new().with_default(Level::INFO))
    }
}

impl From<LevelFilter> for LogLevel {
    fn from(level: LevelFilter) -> Self {
        Self(Targets::new().with_default(level))
    }
}

impl TryFrom<String> for LogLevel {
    type Error = GenericError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(generic_error!("Log level cannot be empty."));
        }

        parse_filter_directives(&value)
            .map(Self)
            .error_context("Failed to parse valid log level.")
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
