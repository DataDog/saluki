//! Routing of logs payloads, and the resolution of the logs intakes.

use std::{fmt, time::Duration};

use serde::Serialize;
use serde_json::Value;
use url::Url;

use super::Endpoints;
use crate::agent_decode::{boolean, field, integer, list, map, string, unexpected, DecodeError, Decoder};
use crate::domains::multi_region_failover;

/// Prefix that the site-derived logs intake host puts before the site.
const LOGS_INTAKE_HOST_PREFIX: &str = "agent-http-intake.logs.";

/// Prefix that the logs intake host of the failover region puts before the failover site.
const MRF_LOGS_INTAKE_HOST_PREFIX: &str = "agent-http-intake.logs.mrf.";

/// Intake paths that a logs URL can carry from an older configuration. The resolution drops them.
const LEGACY_PATH_PREFIXES: [&str; 2] = ["/v1/input", "/api/v2/logs"];

/// Key of the additional logs endpoints.
const ADDITIONAL_ENDPOINTS_KEY: &str = "logs_config.additional_endpoints";

/// Start of an API key that stands for a key that the Agent gets through delegated authentication.
const DELEGATED_AUTH_PREFIX: &str = "DELA[";

/// Routing of logs payloads.
///
/// Logs are routed on their own, so none of this affects metrics, traces, or events. The top-level `dd_url` doesn't
/// apply to logs.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LogsIntake {
    /// Intake URL that replaces the site-derived logs intake (`logs_config.logs_dd_url`).
    ///
    /// Empty when unset. Takes precedence over [`dd_url`](Self::dd_url).
    pub logs_dd_url: String,

    /// Logs intake host that replaces the site-derived logs intake (`logs_config.dd_url`).
    ///
    /// Empty when unset.
    pub dd_url: String,

    /// API key for the logs intake (`logs_config.api_key`).
    ///
    /// Empty when unset. See [`Endpoints::logs_api_key`].
    pub api_key: String,

    /// Whether a logs URL without a scheme uses plain HTTP (`logs_config.logs_no_ssl`).
    ///
    /// This applies to [`logs_dd_url`](Self::logs_dd_url), to the alternate intakes, and to the logs intake of the
    /// failover region.
    pub logs_no_ssl: bool,

    /// Whether the site-derived logs intake, and a [`dd_url`](Self::dd_url) without a scheme, use plain HTTP
    /// (`logs_config.dev_mode_no_ssl`).
    pub dev_mode_no_ssl: bool,

    /// Alternate logs intake for the Observability Pipelines Worker
    /// (`observability_pipelines_worker.logs.*`).
    pub opw_intake: AltLogsIntake,

    /// Alternate logs intake for Vector (`vector.logs.*`).
    pub vector_intake: AltLogsIntake,

    /// Endpoints that get a copy of every payload (`logs_config.additional_endpoints`), in their configured order.
    pub additional_endpoints: Vec<AdditionalLogsEndpoint>,
}

/// An alternate logs intake (Observability Pipelines Worker or Vector) that replaces the Datadog logs intake, or gets a
/// copy of the logs, when enabled.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AltLogsIntake {
    /// Whether logs go to an alternate logs intake.
    pub enabled: bool,

    /// URL of the alternate logs intake. Empty when unset.
    pub url: String,

    /// Whether the alternate logs intake gets a copy of the logs, instead of replacing the Datadog logs intake.
    pub dual_ship: bool,

    /// Whether the alternate logs intake is a reliable destination when it gets a copy of the logs.
    pub dual_ship_reliable: bool,
}

/// An entry of `logs_config.additional_endpoints`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AdditionalLogsEndpoint {
    /// Position in the configured list, which also counts the entries that didn't decode.
    pub position: usize,

    /// Host of the intake.
    pub host: String,

    /// Port of the intake. Zero means the default port of the scheme.
    pub port: i64,

    /// API key of the intake.
    pub api_key: String,

    /// Path that comes before the intake path. Empty when there is none.
    pub path_prefix: String,

    /// Whether requests use TLS. `None` follows the primary logs intake.
    pub use_ssl: Option<bool>,

    /// Whether the endpoint is a reliable destination.
    ///
    /// Defaults to `true`.
    pub is_reliable: bool,

    /// Age at which a connection to the intake closes. `None` follows `logs_config.connection_reset_interval`.
    pub connection_reset_interval: Option<Duration>,
}

impl AdditionalLogsEndpoint {
    /// Decodes `logs_config.additional_endpoints` as the Agent's [`getAdditionalEndpoints`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config_keys.go#L191-L199)
    /// does, and returns the endpoints and the problems found.
    ///
    /// The Agent decodes a string with `encoding/json`, and another value with `mapstructure`, and logs a warning for a
    /// value that doesn't decode. This function leaves out an entry that doesn't decode, where the Agent keeps the
    /// fields that do decode.
    pub fn decode_list(value: &Value) -> (Vec<Self>, Vec<DecodeError>) {
        let (parsed, decoder) = match value {
            Value::String(json) if json.is_empty() => return Default::default(),
            Value::String(json) => match serde_json::from_str(json) {
                Ok(parsed) => (parsed, Decoder::Json),
                // The error of the parser could quote a secret, so describe only the shape of the value.
                Err(_) => {
                    return (
                        Vec::new(),
                        vec![unexpected("additional_endpoints", "a JSON list", value)],
                    )
                }
            },
            other => (other.clone(), Decoder::Mapstructure),
        };
        let entries = match list("additional_endpoints", &parsed, decoder) {
            Ok(entries) => entries,
            Err(error) => return (Vec::new(), vec![error]),
        };

        let mut endpoints = Vec::with_capacity(entries.len());
        let mut errors = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            match Self::decode(index, entry, decoder) {
                Ok(endpoint) => endpoints.push(endpoint),
                Err(error) => errors.push(error),
            }
        }
        (endpoints, errors)
    }

    fn decode(position: usize, value: &Value, decoder: Decoder) -> Result<Self, DecodeError> {
        let path = format!("additional_endpoints[{position}]");
        let entry = map(&path, value)?;
        let path_of = |name: &str| format!("{path}.{name}");
        let optional = |name: &'static str| Some(field(entry, name)).filter(|value| !value.is_null());
        let optional_boolean = |name| {
            optional(name)
                .map(|value| boolean(&path_of(name), value, decoder))
                .transpose()
        };

        // The Agent also reads the version of the intake API from `version` (#4190).
        Ok(Self {
            position,
            host: string(&path_of("host"), field(entry, "host"), decoder)?,
            // The Agent's `Port` field has no tag, so the exact key is capitalized.
            port: integer(&path_of("port"), field(entry, "Port"), decoder)?,
            api_key: string(&path_of("api_key"), field(entry, "api_key"), decoder)?,
            path_prefix: string(&path_of("path_prefix"), field(entry, "path_prefix"), decoder)?,
            use_ssl: optional_boolean("use_ssl")?,
            is_reliable: optional_boolean("is_reliable")?.unwrap_or(true),
            // The Agent also reads a number of seconds:
            // https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/endpoints.go#L261-L262
            connection_reset_interval: optional("connection_reset_interval")
                .map(|value| integer(&path_of("connection_reset_interval"), value, decoder))
                .transpose()?
                .map(|secs| Duration::from_secs(u64::try_from(secs).unwrap_or(0))),
        })
    }

    /// Returns the endpoint to send to, or why there is none.
    fn resolve(&self, primary_use_ssl: bool) -> Result<LogsEndpoint, InvalidLogsEndpointReason> {
        if self.api_key.trim_start().starts_with(DELEGATED_AUTH_PREFIX) {
            return Err(InvalidLogsEndpointReason::DelegatedApiKey);
        }
        if self
            .api_key
            .trim()
            .bytes()
            .any(|byte| !(byte.is_ascii_graphic() || byte == b' ' || byte == b'\t'))
        {
            return Err(InvalidLogsEndpointReason::InvalidApiKey);
        }
        if self.host.is_empty() {
            return Err(InvalidLogsEndpointReason::NoHost);
        }

        let use_ssl = self.use_ssl.unwrap_or(primary_use_ssl);
        // An IPv6 address can already have its brackets.
        let needs_brackets = self.host.contains(':') && !self.host.starts_with('[');
        let authority = match (self.port, needs_brackets) {
            (0, _) => self.host.clone(),
            (port, true) => format!("[{}]:{port}", self.host),
            (port, false) => format!("{}:{port}", self.host),
        };
        validate_authority(&authority)?;
        let authority = normalize_authority(&authority, use_ssl)?;

        // The Agent escapes some characters of the prefix differently, such as `%` and `?`. Issue #4163 tracks the
        // differences in URL parsing.
        let path_prefix = if self.path_prefix.is_empty() {
            String::new()
        } else {
            let path = self.path_prefix.strip_prefix('/').unwrap_or(&self.path_prefix);
            let url =
                Url::parse(&format!("https://{authority}/{path}")).map_err(InvalidLogsEndpointReason::InvalidUrl)?;
            url.path().to_string()
        };

        Ok(LogsEndpoint {
            use_ssl,
            authority,
            path_prefix,
            source: ADDITIONAL_ENDPOINTS_KEY,
            warnings: Vec::new(),
        })
    }

    /// Returns `true` if `other` is at the same position, and differs from this endpoint only in its API key.
    fn same_route(&self, other: &Self) -> bool {
        let Self {
            position,
            host,
            port,
            api_key: _,
            path_prefix,
            use_ssl,
            is_reliable,
            connection_reset_interval,
        } = self;
        *position == other.position
            && *host == other.host
            && *port == other.port
            && *path_prefix == other.path_prefix
            && *use_ssl == other.use_ssl
            && *is_reliable == other.is_reliable
            && *connection_reset_interval == other.connection_reset_interval
    }
}

/// A logs intake, resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogsEndpoint {
    /// Whether requests use TLS.
    pub use_ssl: bool,

    /// Host of the intake, with the port when the configuration gives one.
    pub authority: String,

    /// Path that comes before the intake path, such as `/proxy`. Empty when there is none.
    pub path_prefix: String,

    /// Configuration key that the endpoint comes from, or `site` for the site-derived logs intake.
    pub source: &'static str,

    /// Problems in the configuration that the resolution worked around. The caller logs them.
    pub warnings: Vec<LogsEndpointWarning>,
}

impl LogsEndpoint {
    /// Returns the URL that the intake path goes after: the scheme, the authority, and the path prefix.
    pub fn base_url(&self) -> String {
        let scheme = if self.use_ssl { "https" } else { "http" };
        format!("{scheme}://{}{}", self.authority, self.path_prefix)
    }
}

/// A destination that gets a copy of the logs, next to the primary logs intake.
#[derive(Clone, Debug, PartialEq)]
pub struct AdditionalLogsDestination {
    /// Where the logs go.
    pub endpoint: LogsEndpoint,

    /// The API key of the requests. See [`Endpoints::logs_destination_api_key`].
    pub api_key: LogsApiKey,

    /// Whether the destination is reliable.
    ///
    /// A reliable destination retries, and can hold up the logs pipeline when no other reliable destination accepts
    /// logs. The other destinations send each payload once.
    pub is_reliable: bool,

    /// Age at which a connection to the intake closes. `None` follows `logs_config.connection_reset_interval`.
    pub connection_reset_interval: Option<Duration>,
}

/// Which setting holds the API key of a logs destination.
#[derive(Clone, Debug, PartialEq)]
pub enum LogsApiKey {
    /// The API key of the primary logs intake.
    Primary,

    /// The API key of an entry of `logs_config.additional_endpoints`.
    AdditionalEndpoint {
        /// Position of the entry among the entries that decoded.
        index: usize,

        /// Number of entries that decoded.
        count: usize,

        /// The entry, without its API key.
        entry: AdditionalLogsEndpoint,
    },
}

/// A problem in the logs intake configuration that the resolution worked around.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogsEndpointWarning {
    /// A URL has the `https` scheme, and the key that disables TLS is set. The URL keeps TLS.
    HttpsWithNoSsl {
        /// Key of the URL.
        key: &'static str,

        /// Key that disables TLS.
        no_ssl_key: &'static str,
    },

    /// A URL has the path of an intake version. The resolution drops the path.
    LegacyPathPrefix {
        /// Key of the URL.
        key: &'static str,

        /// The dropped path.
        path: String,
    },

    /// An entry of `logs_config.additional_endpoints` can't give an endpoint. The resolution leaves it out.
    SkippedAdditionalEndpoint {
        /// Position of the entry in the configured list.
        index: usize,

        /// Why the entry can't give an endpoint.
        reason: InvalidLogsEndpointReason,
    },

    /// Dual shipping is on, but no alternate logs intake is enabled with a URL.
    DualShipWithoutIntake,

    /// The alternate logs intake is reliable for dual shipping, but dual shipping is off.
    DualShipReliableWithoutDualShip,
}

impl fmt::Display for LogsEndpointWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpsWithNoSsl { key, no_ssl_key } => write!(
                f,
                "`{key}` is a URL with the `https` scheme, and `{no_ssl_key}` is true. These settings conflict: logs \
                 go over TLS."
            ),
            Self::LegacyPathPrefix { key, path } => write!(
                f,
                "`{key}` has the legacy path `{path}`. Logs go to the intake path of the configured API version \
                 instead."
            ),
            Self::SkippedAdditionalEndpoint { index, reason } => write!(
                f,
                "Entry {index} of `{ADDITIONAL_ENDPOINTS_KEY}` can't be used: {reason}. This endpoint gets no logs."
            ),
            Self::DualShipWithoutIntake => write!(
                f,
                "`observability_pipelines_worker.logs.dual_ship` or `vector.logs.dual_ship` has no effect, \
                 because no `logs.enabled` of these sections is true, or both `logs.url` are empty."
            ),
            Self::DualShipReliableWithoutDualShip => write!(
                f,
                "`observability_pipelines_worker.logs.dual_ship_reliable` or `vector.logs.dual_ship_reliable` has \
                 no effect, because neither section has `logs.dual_ship` set to true."
            ),
        }
    }
}

/// A logs intake setting that can't give an endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidLogsEndpoint {
    /// Key of the setting.
    pub key: &'static str,

    /// Value of the setting.
    pub value: String,

    /// Why the value can't give an endpoint.
    pub reason: InvalidLogsEndpointReason,
}

impl fmt::Display for InvalidLogsEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The message has the whole value, credentials included, as the Agent's does: its URL parse errors include the
        // URL, and its logs agent logs the error.
        write!(f, "could not parse `{}` ({:?}): {}", self.key, self.value, self.reason)
    }
}

impl std::error::Error for InvalidLogsEndpoint {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.reason {
            InvalidLogsEndpointReason::InvalidUrl(error) => Some(error),
            _ => None,
        }
    }
}

/// Why a logs intake setting can't give an endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidLogsEndpointReason {
    /// The value isn't a valid URL.
    InvalidUrl(url::ParseError),

    /// The URL or the entry has no host.
    NoHost,

    /// The host has a character that can't go in a request URI.
    InvalidHost,

    /// A `host:port` value has an IPv6 host without its closing `]`.
    MissingBracket,

    /// A `host:port` value has no port.
    MissingPort,

    /// A `host:port` value has more than one `:` outside brackets.
    TooManyColons,

    /// The port isn't a number from 0 to 65535.
    InvalidPort(String),

    /// The host has a path, a query, or a fragment.
    HostWithPath,

    /// The API key comes from delegated authentication, which ADP doesn't support.
    DelegatedApiKey,

    /// The API key can't go in an HTTP header.
    InvalidApiKey,
}

impl fmt::Display for InvalidLogsEndpointReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(error) => write!(f, "{error}"),
            Self::NoHost => f.write_str("no host"),
            Self::InvalidHost => f.write_str("the host has a character that can't go in a request URI"),
            Self::MissingBracket => f.write_str("missing ']' in address"),
            Self::MissingPort => f.write_str("missing port in address"),
            Self::TooManyColons => f.write_str("too many colons in address"),
            Self::InvalidPort(port) => write!(f, "invalid port {port:?}"),
            Self::HostWithPath => f.write_str("the host can't have a path"),
            Self::InvalidApiKey => f.write_str("the API key can't go in an HTTP header"),
            Self::DelegatedApiKey => f.write_str("API keys from delegated authentication are not supported"),
        }
    }
}

impl Endpoints {
    /// Returns the API key for the logs intake: `logs_config.api_key` when it isn't empty, and `api_key` otherwise.
    pub fn logs_api_key(&self) -> &str {
        if self.logs.api_key.is_empty() {
            &self.api_key
        } else {
            &self.logs.api_key
        }
    }

    /// Resolves the primary logs intake as the Agent's [`buildHTTPEndpoints`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config.go#L411-L569) does.
    ///
    /// In order:
    ///
    /// 1. An enabled alternate intake with a URL replaces the Datadog logs intake, unless dual shipping is on. The
    ///    Observability Pipelines Worker or Vector enables it, and the URL is the one of the Observability Pipelines
    ///    Worker, or the one of Vector when that is empty. The path of the URL is dropped.
    /// 2. [`logs_dd_url`](LogsIntake::logs_dd_url), with its path as the path prefix.
    /// 3. [`dd_url`](LogsIntake::dd_url), without its path.
    /// 4. The site-derived logs intake, `agent-http-intake.logs.<site>`, with whitespace trimmed from `site`, and
    ///    [`DEFAULT_SITE`](super::DEFAULT_SITE) when `site` is empty.
    ///
    /// A URL with the `http` or `https` scheme gives the scheme, the host, and the port. A value without a scheme
    /// must be `host:port` for an alternate intake and for `logs_dd_url`, and uses TLS unless
    /// [`logs_no_ssl`](LogsIntake::logs_no_ssl) is set. A value without a scheme is the host for `dd_url` and the site,
    /// and uses TLS unless [`dev_mode_no_ssl`](LogsIntake::dev_mode_no_ssl) is set.
    ///
    /// # Errors
    ///
    /// Returns an error if the setting that gives the endpoint can't be parsed. The Agent then fails to start: its logs
    /// agent returns the error from its start hook.
    ///
    /// The parsing differs from the Agent's for some unusual or malformed values (#4163).
    pub fn logs_primary_endpoint(&self) -> Result<LogsEndpoint, InvalidLogsEndpoint> {
        let logs = &self.logs;
        let mut warnings = Vec::new();

        if !self.logs_dual_ship() {
            if let Some(endpoint) = self.logs_alternate_endpoint()? {
                return Ok(endpoint);
            }
        }

        let (key, address) = if !logs.logs_dd_url.is_empty() {
            let key = "logs_config.logs_dd_url";
            let address = parse_address(
                key,
                &logs.logs_dd_url,
                NoSsl::new("logs_config.logs_no_ssl", logs.logs_no_ssl),
                SchemelessForm::HostPort,
                &mut warnings,
            )?;
            (key, address)
        } else {
            let (key, address) = if !logs.dd_url.is_empty() {
                ("logs_config.dd_url", logs.dd_url.clone())
            } else {
                ("site", format!("{LOGS_INTAKE_HOST_PREFIX}{}", self.effective_site()))
            };
            let mut address = parse_address(
                key,
                &address,
                NoSsl::new("logs_config.dev_mode_no_ssl", logs.dev_mode_no_ssl),
                SchemelessForm::Host,
                &mut warnings,
            )?;
            // Only `logs_dd_url` keeps the path of its URL.
            address.path_prefix.clear();
            (key, address)
        };

        Ok(LogsEndpoint {
            use_ssl: address.use_ssl,
            authority: address.authority,
            path_prefix: address.path_prefix,
            source: key,
            warnings,
        })
    }

    /// Resolves the destinations that get a copy of the logs as the Agent's [`buildHTTPEndpoints`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config.go#L411-L569) does, next to the
    /// primary logs intake that [`logs_primary_endpoint`](Self::logs_primary_endpoint) gave.
    ///
    /// The first one is the alternate intake when dual shipping is on. The entries of
    /// [`additional_endpoints`](LogsIntake::additional_endpoints) follow, in order. This function leaves out an entry
    /// that can't give an endpoint. It also returns the problems that don't belong to an endpoint that it returns. The
    /// caller logs them, and the [`warnings`](LogsEndpoint::warnings) of each endpoint.
    ///
    /// # Errors
    ///
    /// Returns an error if dual shipping is on and the URL of the alternate intake can't be parsed. The Agent then
    /// fails to start.
    pub fn logs_additional_destinations(
        &self, primary: &LogsEndpoint,
    ) -> Result<(Vec<AdditionalLogsDestination>, Vec<LogsEndpointWarning>), InvalidLogsEndpoint> {
        let logs = &self.logs;
        let mut destinations = Vec::new();
        let mut warnings = Vec::new();

        let dual_ship_reliable = logs.opw_intake.dual_ship_reliable || logs.vector_intake.dual_ship_reliable;
        if self.logs_dual_ship() {
            match self.logs_alternate_endpoint()? {
                Some(endpoint) => destinations.push(AdditionalLogsDestination {
                    endpoint,
                    api_key: LogsApiKey::Primary,
                    is_reliable: dual_ship_reliable,
                    connection_reset_interval: None,
                }),
                None => warnings.push(LogsEndpointWarning::DualShipWithoutIntake),
            }
        } else if dual_ship_reliable {
            warnings.push(LogsEndpointWarning::DualShipReliableWithoutDualShip);
        }

        for (index, entry) in logs.additional_endpoints.iter().enumerate() {
            match entry.resolve(primary.use_ssl) {
                Ok(endpoint) => destinations.push(AdditionalLogsDestination {
                    endpoint,
                    api_key: LogsApiKey::AdditionalEndpoint {
                        index,
                        count: logs.additional_endpoints.len(),
                        entry: AdditionalLogsEndpoint {
                            api_key: String::new(),
                            ..entry.clone()
                        },
                    },
                    is_reliable: entry.is_reliable,
                    connection_reset_interval: entry.connection_reset_interval,
                }),
                Err(reason) => warnings.push(LogsEndpointWarning::SkippedAdditionalEndpoint {
                    index: entry.position,
                    reason,
                }),
            }
        }

        Ok((destinations, warnings))
    }

    /// Resolves the logs intake of the failover region as the Agent's [`buildHTTPEndpoints`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config.go#L411-L569) does, or returns `None` when
    /// the failover region has neither a URL nor a site.
    ///
    /// [`dd_url`](multi_region_failover::Domain::dd_url) takes precedence, with its path as the path prefix. When only
    /// [`site`](multi_region_failover::Domain::site) is set, the intake is `agent-http-intake.logs.mrf.<site>`. A value
    /// without a scheme is the host, and uses TLS unless [`logs_no_ssl`](LogsIntake::logs_no_ssl) is set.
    ///
    /// # Errors
    ///
    /// Returns an error if the setting that gives the endpoint can't be parsed. The Agent then fails to start.
    pub fn logs_failover_endpoint(
        &self, failover: &multi_region_failover::Domain,
    ) -> Result<Option<LogsEndpoint>, InvalidLogsEndpoint> {
        let (key, value) = match (&failover.dd_url, &failover.site) {
            (Some(url), _) => ("multi_region_failover.dd_url", url.clone()),
            (None, Some(site)) => (
                "multi_region_failover.site",
                format!("{MRF_LOGS_INTAKE_HOST_PREFIX}{site}"),
            ),
            (None, None) => return Ok(None),
        };

        let mut warnings = Vec::new();
        let address = parse_address(
            key,
            &value,
            NoSsl::new("logs_config.logs_no_ssl", self.logs.logs_no_ssl),
            SchemelessForm::Host,
            &mut warnings,
        )?;
        let authority = normalize_authority(&address.authority, address.use_ssl)
            .map_err(|reason| InvalidLogsEndpoint { key, value, reason })?;
        Ok(Some(LogsEndpoint {
            use_ssl: address.use_ssl,
            authority,
            path_prefix: address.path_prefix,
            source: key,
            warnings,
        }))
    }

    /// Returns the current API key of a logs destination, or an empty string when it no longer has a usable one.
    ///
    /// An additional endpoint has no usable key after a runtime change to the number of entries, or to anything else
    /// than the API key of its entry: the key at its position might then belong to another intake.
    ///
    /// The Agent's [`onConfigUpdateAdditionalEndpoints`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/endpoints.go#L475-L553)
    /// also stops sending to such an endpoint, and to one whose entry changed places with an entry of the same route.
    /// Issue #4189 tracks these differences.
    pub fn logs_destination_api_key(&self, api_key: &LogsApiKey) -> &str {
        match api_key {
            LogsApiKey::Primary => self.logs_api_key(),
            LogsApiKey::AdditionalEndpoint { index, count, entry } => self
                .logs
                .additional_endpoints
                .get(*index)
                .filter(|current| self.logs.additional_endpoints.len() == *count && entry.same_route(current))
                .filter(|current| !current.api_key.trim_start().starts_with(DELEGATED_AUTH_PREFIX))
                .map_or("", |current| current.api_key.as_str()),
        }
    }

    /// Returns whether the alternate logs intake gets a copy of the logs, instead of replacing the Datadog logs intake.
    fn logs_dual_ship(&self) -> bool {
        self.logs.opw_intake.dual_ship || self.logs.vector_intake.dual_ship
    }

    /// Resolves the alternate logs intake, or returns `None` when it isn't enabled or has no URL.
    fn logs_alternate_endpoint(&self) -> Result<Option<LogsEndpoint>, InvalidLogsEndpoint> {
        let logs = &self.logs;
        if !(logs.opw_intake.enabled || logs.vector_intake.enabled) {
            return Ok(None);
        }

        // The first URL that is set is the one used, even when it belongs to the intake that isn't enabled.
        let Some((key, url)) = [
            ("observability_pipelines_worker.logs.url", &logs.opw_intake.url),
            ("vector.logs.url", &logs.vector_intake.url),
        ]
        .into_iter()
        .find(|(_, url)| !url.is_empty()) else {
            return Ok(None);
        };

        let mut warnings = Vec::new();
        let address = parse_address(
            key,
            url,
            NoSsl::new("logs_config.logs_no_ssl", logs.logs_no_ssl),
            SchemelessForm::HostPort,
            &mut warnings,
        )?;
        Ok(Some(LogsEndpoint {
            use_ssl: address.use_ssl,
            authority: address.authority,
            path_prefix: String::new(),
            source: key,
            warnings,
        }))
    }
}

/// The key that makes a value without a scheme use plain HTTP, and its value.
#[derive(Clone, Copy)]
struct NoSsl {
    key: &'static str,
    enabled: bool,
}

impl NoSsl {
    const fn new(key: &'static str, enabled: bool) -> Self {
        Self { key, enabled }
    }
}

/// How a value without a scheme reads.
#[derive(Clone, Copy)]
enum SchemelessForm {
    /// `host:port`, as the Agent's `parseAddress` reads it.
    HostPort,

    /// A host, which can carry a port, as the Agent's `parseAddressAsHost` reads it.
    Host,
}

/// A parsed logs address.
struct Address {
    use_ssl: bool,
    authority: String,
    path_prefix: String,
}

/// Parses a logs address as the Agent's [`parseAddressWithScheme`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config.go#L573-L588) does.
fn parse_address(
    key: &'static str, address: &str, no_ssl: NoSsl, schemeless: SchemelessForm,
    warnings: &mut Vec<LogsEndpointWarning>,
) -> Result<Address, InvalidLogsEndpoint> {
    let invalid = |reason: InvalidLogsEndpointReason| InvalidLogsEndpoint {
        key,
        value: address.to_string(),
        reason,
    };

    // Like the Agent, match the scheme without folding its case.
    let parsed = if address.starts_with("https://") || address.starts_with("http://") {
        if address.starts_with("https://") && no_ssl.enabled {
            warnings.push(LogsEndpointWarning::HttpsWithNoSsl {
                key,
                no_ssl_key: no_ssl.key,
            });
        }
        parse_url(key, address, warnings).map_err(invalid)?
    } else {
        let authority = match schemeless {
            SchemelessForm::HostPort => split_host_port(address).map_err(invalid)?,
            SchemelessForm::Host => address.to_string(),
        };
        Address {
            use_ssl: !no_ssl.enabled,
            authority,
            path_prefix: String::new(),
        }
    };

    validate_authority(&parsed.authority).map_err(invalid)?;
    Ok(parsed)
}

/// Parses a URL with the `http` or `https` scheme as the Agent's [`parseURL`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config.go#L590-L616) does.
///
/// The path prefix is the path of the URL with its escapes. The URL parser escapes the characters that a path can't
/// hold as they are, such as a space. Go's `URL.EscapedPath` can differ for a path with an escaped `/`, escaped dot
/// segments, or a malformed escape (#4163).
///
/// For a URL with an empty host, such as `https:///logs.example.com`, the URL parser takes the first path segment as
/// the host. Go's parser gives an empty host, and the Agent fails every send (#4163).
fn parse_url(
    key: &'static str, address: &str, warnings: &mut Vec<LogsEndpointWarning>,
) -> Result<Address, InvalidLogsEndpointReason> {
    let url = Url::parse(address).map_err(InvalidLogsEndpointReason::InvalidUrl)?;
    let host = url.host_str().ok_or(InvalidLogsEndpointReason::NoHost)?;
    // The Agent leaves a port of zero out of the URL.
    let authority = match url.port() {
        Some(port) if port != 0 => format!("{host}:{port}"),
        _ => host.to_string(),
    };

    // The parsed URL always has a path, so check that the value has one: a `/` after the authority, before the query
    // or the fragment.
    let after_scheme = &address[address.find("://").map_or(0, |index| index + 3)..];
    let has_path = after_scheme
        .find(['/', '?', '#'])
        .is_some_and(|start| after_scheme[start..].starts_with('/'));
    let path_prefix = if !has_path {
        String::new()
    } else if LEGACY_PATH_PREFIXES.contains(&url.path()) {
        warnings.push(LogsEndpointWarning::LegacyPathPrefix {
            key,
            path: url.path().to_string(),
        });
        String::new()
    } else {
        url.path().to_string()
    };

    Ok(Address {
        use_ssl: url.scheme() == "https",
        authority,
        path_prefix,
    })
}

/// Splits `host:port` as Go's `net.SplitHostPort` does in the Agent's [`parseAddress`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config.go#L619-L629), and checks
/// that the port is a number.
///
/// Returns the authority to send to, with an IPv6 host in brackets and without a port of zero. Unlike the Agent, ADP
/// rejects a port above 65535 here, where the Agent fails every send (#4163).
fn split_host_port(address: &str) -> Result<String, InvalidLogsEndpointReason> {
    let (host, port) = if let Some(rest) = address.strip_prefix('[') {
        let (host, rest) = rest.split_once(']').ok_or(InvalidLogsEndpointReason::MissingBracket)?;
        let port = rest.strip_prefix(':').ok_or(InvalidLogsEndpointReason::MissingPort)?;
        (format!("[{host}]"), port)
    } else {
        let (host, port) = address.rsplit_once(':').ok_or(InvalidLogsEndpointReason::MissingPort)?;
        if host.contains(':') {
            return Err(InvalidLogsEndpointReason::TooManyColons);
        }
        (host.to_string(), port)
    };

    let port: u16 = port
        .parse()
        .map_err(|_| InvalidLogsEndpointReason::InvalidPort(port.to_string()))?;
    // The Agent leaves a port of zero out of the URL.
    Ok(if port == 0 { host } else { format!("{host}:{port}") })
}

/// Checks that `authority` makes a valid URL, without a path.
///
/// The Agent doesn't check the host of a value without a scheme: it starts, and its sends fail. A value without a
/// scheme that ends with `/` passes this check, and ADP sends to `//` and the intake path, where the Agent fails every
/// send (#4163).
fn validate_authority(authority: &str) -> Result<(), InvalidLogsEndpointReason> {
    let url = Url::parse(&format!("https://{authority}")).map_err(InvalidLogsEndpointReason::InvalidUrl)?;
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(InvalidLogsEndpointReason::HostWithPath);
    }
    Ok(())
}

/// Returns `authority` with its host as a request URI can hold it.
///
/// The URL parser writes an international host in ASCII form, as Go's HTTP client does. It leaves out the default port
/// of the scheme, and whitespace at the end of `authority`.
///
/// # Errors
///
/// Returns an error if the host doesn't parse, or has a character that the URL parser accepts and a request URI doesn't.
fn normalize_authority(authority: &str, use_ssl: bool) -> Result<String, InvalidLogsEndpointReason> {
    let scheme = if use_ssl { "https" } else { "http" };
    let url = Url::parse(&format!("{scheme}://{authority}")).map_err(InvalidLogsEndpointReason::InvalidUrl)?;
    let host = url.host_str().ok_or(InvalidLogsEndpointReason::NoHost)?;
    if host.contains(['"', '`', '{', '}']) {
        return Err(InvalidLogsEndpointReason::InvalidHost);
    }
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{json, Value};

    use super::{
        AdditionalLogsDestination, AdditionalLogsEndpoint, AltLogsIntake, InvalidLogsEndpointReason, LogsApiKey,
        LogsEndpoint, LogsEndpointWarning, LogsIntake,
    };
    use crate::domains::multi_region_failover;
    use crate::shared::Endpoints;
    use crate::ConfigValue;

    fn endpoints(logs: LogsIntake) -> Endpoints {
        Endpoints {
            site: ConfigValue::explicit("datadoghq.eu".to_string()),
            // The top-level `dd_url` never applies to logs.
            dd_url: ConfigValue::explicit("https://app.example.com".to_string()),
            api_key: "global-key".to_string(),
            logs,
            ..Endpoints::default()
        }
    }

    fn alternate(enabled: bool, url: &str) -> AltLogsIntake {
        AltLogsIntake {
            enabled,
            url: url.to_string(),
            ..AltLogsIntake::default()
        }
    }

    /// Decodes additional endpoints that have no problems.
    fn additional(value: Value) -> Vec<AdditionalLogsEndpoint> {
        let (endpoints, errors) = AdditionalLogsEndpoint::decode_list(&value);
        assert!(errors.is_empty(), "{errors:?}");
        endpoints
    }

    fn resolve_additional(logs: LogsIntake) -> (Vec<AdditionalLogsDestination>, Vec<LogsEndpointWarning>) {
        let endpoints = endpoints(logs);
        let primary = endpoints.logs_primary_endpoint().expect("the primary resolves");
        endpoints
            .logs_additional_destinations(&primary)
            .expect("the additional destinations resolve")
    }

    fn resolve(logs: LogsIntake) -> LogsEndpoint {
        endpoints(logs).logs_primary_endpoint().expect("the endpoint resolves")
    }

    #[test]
    fn logs_go_to_the_site_logs_intake_by_default() {
        for (site, expected) in [
            ("", "https://agent-http-intake.logs.datadoghq.com"),
            (" datadoghq.eu ", "https://agent-http-intake.logs.datadoghq.eu"),
        ] {
            let endpoints = Endpoints {
                site: ConfigValue::explicit(site.to_string()),
                dd_url: ConfigValue::explicit("https://app.example.com".to_string()),
                ..Endpoints::default()
            };

            let endpoint = endpoints.logs_primary_endpoint().unwrap();
            assert_eq!(expected, endpoint.base_url(), "{site:?}");
            assert_eq!("site", endpoint.source);
        }
    }

    #[test]
    fn the_primary_logs_intake_follows_the_agent_precedence() {
        // (name, logs intake, expected base URL, expected source)
        let cases = [
            (
                "logs_dd_url wins over dd_url",
                LogsIntake {
                    logs_dd_url: "https://logs.example.com/prefix".to_string(),
                    dd_url: "host.example.com".to_string(),
                    ..LogsIntake::default()
                },
                "https://logs.example.com/prefix",
                "logs_config.logs_dd_url",
            ),
            (
                "dd_url wins over site",
                LogsIntake {
                    dd_url: "host.example.com".to_string(),
                    ..LogsIntake::default()
                },
                "https://host.example.com",
                "logs_config.dd_url",
            ),
            (
                "an enabled OPW wins over logs_dd_url",
                LogsIntake {
                    logs_dd_url: "https://logs.example.com".to_string(),
                    opw_intake: alternate(true, "http://opw.example.com:8080"),
                    ..LogsIntake::default()
                },
                "http://opw.example.com:8080",
                "observability_pipelines_worker.logs.url",
            ),
            (
                "an enabled Vector replaces the intake",
                LogsIntake {
                    vector_intake: alternate(true, "http://vector.example.com:8080"),
                    ..LogsIntake::default()
                },
                "http://vector.example.com:8080",
                "vector.logs.url",
            ),
            (
                "the OPW URL wins when only Vector is enabled",
                LogsIntake {
                    opw_intake: alternate(false, "http://opw.example.com:8080"),
                    vector_intake: alternate(true, "http://vector.example.com:8080"),
                    ..LogsIntake::default()
                },
                "http://opw.example.com:8080",
                "observability_pipelines_worker.logs.url",
            ),
            (
                "the Vector URL fills in an empty OPW URL",
                LogsIntake {
                    opw_intake: alternate(true, ""),
                    vector_intake: alternate(false, "http://vector.example.com:8080"),
                    ..LogsIntake::default()
                },
                "http://vector.example.com:8080",
                "vector.logs.url",
            ),
            (
                "an enabled OPW without a URL keeps the intake",
                LogsIntake {
                    logs_dd_url: "https://logs.example.com".to_string(),
                    opw_intake: alternate(true, ""),
                    ..LogsIntake::default()
                },
                "https://logs.example.com",
                "logs_config.logs_dd_url",
            ),
            (
                "a disabled OPW keeps the intake",
                LogsIntake {
                    opw_intake: alternate(false, "http://opw.example.com:8080"),
                    ..LogsIntake::default()
                },
                "https://agent-http-intake.logs.datadoghq.eu",
                "site",
            ),
        ];

        for (name, logs, expected, source) in cases {
            let endpoint = resolve(logs);
            assert_eq!(expected, endpoint.base_url(), "{name}");
            assert_eq!(source, endpoint.source, "{name}");
            assert!(endpoint.warnings.is_empty(), "{name}: {:?}", endpoint.warnings);
        }
    }

    #[test]
    fn schemes_paths_and_tls_follow_the_agent_parsing() {
        // (name, logs intake, expected base URL)
        let cases = [
            (
                "logs_dd_url without a scheme is host:port over TLS",
                LogsIntake {
                    logs_dd_url: "logs.example.com:10516".to_string(),
                    ..LogsIntake::default()
                },
                "https://logs.example.com:10516",
            ),
            (
                "logs_no_ssl makes host:port plain HTTP",
                LogsIntake {
                    logs_dd_url: "logs.example.com:8080".to_string(),
                    logs_no_ssl: true,
                    ..LogsIntake::default()
                },
                "http://logs.example.com:8080",
            ),
            (
                "an http logs_dd_url is plain HTTP and keeps its path",
                LogsIntake {
                    logs_dd_url: "http://proxy.example.com:3128/logs/".to_string(),
                    ..LogsIntake::default()
                },
                "http://proxy.example.com:3128/logs/",
            ),
            (
                "a logs_dd_url port of zero is left out",
                LogsIntake {
                    logs_dd_url: "logs.example.com:0".to_string(),
                    ..LogsIntake::default()
                },
                "https://logs.example.com",
            ),
            (
                "a logs_dd_url URL with a port of zero is left out",
                LogsIntake {
                    logs_dd_url: "https://logs.example.com:0".to_string(),
                    ..LogsIntake::default()
                },
                "https://logs.example.com",
            ),
            (
                "a logs_dd_url path is escaped, and keeps its escapes",
                LogsIntake {
                    logs_dd_url: "https://proxy.example.com/team logs/a%20b/é".to_string(),
                    ..LogsIntake::default()
                },
                "https://proxy.example.com/team%20logs/a%20b/%C3%A9",
            ),
            (
                "an IPv6 logs_dd_url keeps its brackets",
                LogsIntake {
                    logs_dd_url: "[::1]:8080".to_string(),
                    logs_no_ssl: true,
                    ..LogsIntake::default()
                },
                "http://[::1]:8080",
            ),
            (
                "logs_dd_url ignores dev_mode_no_ssl",
                LogsIntake {
                    logs_dd_url: "logs.example.com:443".to_string(),
                    dev_mode_no_ssl: true,
                    ..LogsIntake::default()
                },
                "https://logs.example.com:443",
            ),
            (
                "dd_url without a scheme is the host, port included",
                LogsIntake {
                    dd_url: "host.example.com:10516".to_string(),
                    ..LogsIntake::default()
                },
                "https://host.example.com:10516",
            ),
            (
                "dd_url drops the path of its URL",
                LogsIntake {
                    dd_url: "http://host.example.com:8080/prefix".to_string(),
                    ..LogsIntake::default()
                },
                "http://host.example.com:8080",
            ),
            (
                "dev_mode_no_ssl makes dd_url plain HTTP",
                LogsIntake {
                    dd_url: "host.example.com".to_string(),
                    dev_mode_no_ssl: true,
                    ..LogsIntake::default()
                },
                "http://host.example.com",
            ),
            (
                "dd_url ignores logs_no_ssl",
                LogsIntake {
                    dd_url: "host.example.com".to_string(),
                    logs_no_ssl: true,
                    ..LogsIntake::default()
                },
                "https://host.example.com",
            ),
            (
                "dev_mode_no_ssl makes the site intake plain HTTP",
                LogsIntake {
                    dev_mode_no_ssl: true,
                    ..LogsIntake::default()
                },
                "http://agent-http-intake.logs.datadoghq.eu",
            ),
            (
                "an OPW URL drops its path",
                LogsIntake {
                    opw_intake: alternate(true, "https://opw.example.com:8443/prefix"),
                    ..LogsIntake::default()
                },
                "https://opw.example.com:8443",
            ),
            (
                "logs_no_ssl makes an OPW host:port plain HTTP",
                LogsIntake {
                    opw_intake: alternate(true, "opw.example.com:8080"),
                    logs_no_ssl: true,
                    ..LogsIntake::default()
                },
                "http://opw.example.com:8080",
            ),
        ];

        for (name, logs, expected) in cases {
            assert_eq!(expected, resolve(logs).base_url(), "{name}");
        }
    }

    #[test]
    fn conflicting_and_legacy_settings_resolve_with_warnings() {
        let endpoint = resolve(LogsIntake {
            logs_dd_url: "https://logs.example.com/api/v2/logs".to_string(),
            logs_no_ssl: true,
            ..LogsIntake::default()
        });

        // The `https` scheme keeps TLS, and the legacy intake path is dropped.
        assert_eq!("https://logs.example.com", endpoint.base_url());
        assert_eq!(
            vec![
                LogsEndpointWarning::HttpsWithNoSsl {
                    key: "logs_config.logs_dd_url",
                    no_ssl_key: "logs_config.logs_no_ssl",
                },
                LogsEndpointWarning::LegacyPathPrefix {
                    key: "logs_config.logs_dd_url",
                    path: "/api/v2/logs".to_string(),
                },
            ],
            endpoint.warnings
        );

        let endpoint = resolve(LogsIntake {
            logs_dd_url: "http://logs.example.com/v1/input".to_string(),
            ..LogsIntake::default()
        });
        assert_eq!("http://logs.example.com", endpoint.base_url());
        assert_eq!(1, endpoint.warnings.len());
    }

    #[test]
    fn unparsable_logs_urls_are_errors() {
        // (name, logs intake, key in error)
        let cases = [
            (
                "logs_dd_url without a scheme needs a port",
                LogsIntake {
                    logs_dd_url: "logs.example.com".to_string(),
                    ..LogsIntake::default()
                },
                "logs_config.logs_dd_url",
            ),
            (
                "logs_dd_url with a non-numeric port",
                LogsIntake {
                    logs_dd_url: "logs.example.com:https".to_string(),
                    ..LogsIntake::default()
                },
                "logs_config.logs_dd_url",
            ),
            (
                "logs_dd_url with leading whitespace has no scheme",
                LogsIntake {
                    logs_dd_url: " https://logs.example.com".to_string(),
                    ..LogsIntake::default()
                },
                "logs_config.logs_dd_url",
            ),
            (
                "an OPW URL without a scheme needs a port",
                LogsIntake {
                    logs_dd_url: "https://logs.example.com".to_string(),
                    opw_intake: alternate(true, "opw.example.com"),
                    ..LogsIntake::default()
                },
                "observability_pipelines_worker.logs.url",
            ),
            (
                "dd_url with a space",
                LogsIntake {
                    dd_url: "host example.com".to_string(),
                    ..LogsIntake::default()
                },
                "logs_config.dd_url",
            ),
        ];

        for (name, logs, key) in cases {
            let error = endpoints(logs).logs_primary_endpoint().expect_err(name);
            assert_eq!(key, error.key, "{name}");
        }
    }

    #[test]
    fn an_invalid_logs_endpoint_names_its_reason_and_keeps_the_url_error() {
        let error = endpoints(LogsIntake {
            logs_dd_url: "logs.example.com:https".to_string(),
            ..LogsIntake::default()
        })
        .logs_primary_endpoint()
        .unwrap_err();
        assert_eq!(
            InvalidLogsEndpointReason::InvalidPort("https".to_string()),
            error.reason
        );
        assert!(std::error::Error::source(&error).is_none());

        let error = endpoints(LogsIntake {
            logs_dd_url: "https://logs example.com".to_string(),
            ..LogsIntake::default()
        })
        .logs_primary_endpoint()
        .unwrap_err();
        assert!(matches!(error.reason, InvalidLogsEndpointReason::InvalidUrl(_)));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn the_logs_api_key_falls_back_to_the_global_key() {
        assert_eq!("global-key", endpoints(LogsIntake::default()).logs_api_key());

        let logs = LogsIntake {
            api_key: "logs-key".to_string(),
            ..LogsIntake::default()
        };
        assert_eq!("logs-key", endpoints(logs).logs_api_key());
    }

    #[test]
    fn logs_intake_settings_dont_move_the_other_endpoints() {
        let defaults = endpoints(LogsIntake::default());
        let endpoints = endpoints(LogsIntake {
            logs_dd_url: "https://logs.example.com".to_string(),
            dd_url: "host.example.com".to_string(),
            api_key: "logs-key".to_string(),
            ..LogsIntake::default()
        });

        assert_eq!(defaults.primary_endpoint(), endpoints.primary_endpoint());
        assert_eq!(defaults.traces_primary_endpoint(), endpoints.traces_primary_endpoint());
        assert_eq!("global-key", endpoints.api_key);
    }

    #[test]
    fn additional_endpoints_decode_as_in_the_agent() {
        let full = AdditionalLogsEndpoint {
            position: 0,
            host: "logs.example.com".to_string(),
            port: 8443,
            api_key: "key".to_string(),
            path_prefix: "/prefix".to_string(),
            use_ssl: Some(false),
            is_reliable: false,
            connection_reset_interval: Some(Duration::from_secs(30)),
        };
        let minimal = AdditionalLogsEndpoint {
            position: 0,
            host: "logs.example.com".to_string(),
            port: 0,
            api_key: String::new(),
            path_prefix: String::new(),
            use_ssl: None,
            is_reliable: true,
            connection_reset_interval: None,
        };
        let full_entry = json!({
            "host": "logs.example.com", "port": 8443, "api_key": "key", "path_prefix": "/prefix", "use_ssl": false,
            "is_reliable": false, "connection_reset_interval": 30,
        });

        // (name, value, expected endpoints, number of errors)
        let cases = [
            ("nothing", Value::Null, vec![], 0),
            ("an empty string", json!(""), vec![], 0),
            ("every field", json!([full_entry]), vec![full.clone()], 0),
            (
                "a JSON string",
                json!(json!([full_entry]).to_string()),
                vec![full.clone()],
                0,
            ),
            (
                "the defaults",
                json!([{ "host": "logs.example.com" }]),
                vec![minimal.clone()],
                0,
            ),
            (
                "weakly typed values",
                json!([{
                    "Host": "logs.example.com", "Port": "8443", "api_key": "key", "path_prefix": "/prefix",
                    "use_ssl": "false", "is_reliable": 0, "connection_reset_interval": "30",
                }]),
                vec![full],
                0,
            ),
            (
                "a JSON string isn't weakly typed",
                json!(r#"[{ "host": "logs.example.com", "port": "8443" }]"#),
                vec![],
                1,
            ),
            (
                "an entry that doesn't decode is left out",
                json!([{ "host": "a", "port": "https" }, "b", { "host": "logs.example.com" }]),
                vec![AdditionalLogsEndpoint { position: 2, ..minimal }],
                2,
            ),
            ("a string that isn't JSON", json!("logs.example.com"), vec![], 1),
            ("a JSON string that isn't a list", json!("{}"), vec![], 1),
        ];

        for (name, value, expected, errors) in cases {
            let decoded = AdditionalLogsEndpoint::decode_list(&value);
            assert_eq!(expected, decoded.0, "{name}");
            assert_eq!(errors, decoded.1.len(), "{name}: {:?}", decoded.1);
        }
    }

    #[test]
    fn decode_errors_dont_show_secrets() {
        for value in [
            json!(r#"[{ "api_key": "secret-key" "#),
            json!([{ "host": "a", "api_key": ["secret-key"] }, "secret-key"]),
        ] {
            let (_, errors) = AdditionalLogsEndpoint::decode_list(&value);
            assert!(!errors.is_empty());
            assert!(!format!("{errors:?}").contains("secret-key"), "{errors:?}");
        }
    }

    #[test]
    fn additional_endpoints_resolve_as_in_the_agent() {
        // (entry, whether the primary is plain HTTP, expected base URL)
        let cases = [
            (json!({ "host": "a.example.com" }), false, "https://a.example.com"),
            // An entry follows the TLS setting of the primary, unless it sets its own.
            (json!({ "host": "a.example.com" }), true, "http://a.example.com"),
            (
                json!({ "host": "a.example.com", "use_ssl": true }),
                true,
                "https://a.example.com",
            ),
            (
                json!({ "host": "a.example.com", "use_ssl": false }),
                false,
                "http://a.example.com",
            ),
            (
                json!({ "host": "a.example.com", "port": 8443 }),
                false,
                "https://a.example.com:8443",
            ),
            (json!({ "host": "::1", "port": 8443 }), false, "https://[::1]:8443"),
            (json!({ "host": "[::1]", "port": 8443 }), false, "https://[::1]:8443"),
            (json!({ "host": "[::1]" }), false, "https://[::1]"),
            // Only the default port of the scheme is left out.
            (
                json!({ "host": "a.example.com", "port": 443 }),
                true,
                "http://a.example.com:443",
            ),
            // The host has to fit in a request URI.
            (json!({ "host": "a.example.com " }), false, "https://a.example.com"),
            (
                json!({ "host": "exämple.com", "port": 8443 }),
                false,
                "https://xn--exmple-cua.com:8443",
            ),
            (
                json!({ "host": "a.example.com", "path_prefix": "/p" }),
                false,
                "https://a.example.com/p",
            ),
            (
                json!({ "host": "a.example.com", "path_prefix": "p q" }),
                false,
                "https://a.example.com/p%20q",
            ),
            // Unlike `logs_dd_url`, an entry keeps a legacy intake path.
            (
                json!({ "host": "a.example.com", "path_prefix": "/v1/input" }),
                false,
                "https://a.example.com/v1/input",
            ),
        ];

        for (entry, plain_primary, expected) in cases {
            let scheme = if plain_primary { "http" } else { "https" };
            let (destinations, warnings) = resolve_additional(LogsIntake {
                logs_dd_url: format!("{scheme}://logs.example.com/primary"),
                additional_endpoints: additional(json!([entry])),
                ..LogsIntake::default()
            });

            assert!(warnings.is_empty(), "{entry}: {warnings:?}");
            assert_eq!(1, destinations.len(), "{entry}");
            assert_eq!(expected, destinations[0].endpoint.base_url(), "{entry}");
            assert!(destinations[0].is_reliable, "{entry}");
        }
    }

    #[test]
    fn additional_endpoints_that_cant_be_used_are_left_out() {
        let (destinations, warnings) = resolve_additional(LogsIntake {
            additional_endpoints: AdditionalLogsEndpoint::decode_list(&json!([
                { "host": "undecodable.example.com", "port": "https" },
                { "api_key": "no-host" },
                { "host": "https://a.example.com" },
                { "host": "a.example.com", "port": 70000 },
                { "host": "a.example.com", "api_key": "DELA[org]" },
                { "host": "{region}.example.com" },
                { "host": "a.example.com", "api_key": "two\nlines" },
                { "host": "a.example.com", "api_key": "clé" },
                { "host": "b.example.com", "is_reliable": false, "connection_reset_interval": 0 },
            ]))
            .0,
            ..LogsIntake::default()
        });

        let skipped = warnings
            .iter()
            .map(|warning| match warning {
                LogsEndpointWarning::SkippedAdditionalEndpoint { index, .. } => *index,
                other => panic!("unexpected warning: {other:?}"),
            })
            .collect::<Vec<_>>();
        // The positions also count the first entry, which didn't decode.
        assert_eq!(vec![1, 2, 3, 4, 5, 6, 7], skipped);
        assert_eq!(1, destinations.len());
        assert_eq!("https://b.example.com", destinations[0].endpoint.base_url());
        assert!(!destinations[0].is_reliable);
        assert_eq!(Some(Duration::ZERO), destinations[0].connection_reset_interval);
    }

    #[test]
    fn the_failover_region_gives_a_logs_intake() {
        // (failover URL, failover site, `logs_no_ssl`, expected URL)
        let cases = [
            (None, None, false, None),
            (
                None,
                Some("datadoghq.com"),
                false,
                Some("https://agent-http-intake.logs.mrf.datadoghq.com"),
            ),
            (
                None,
                Some("datadoghq.com"),
                true,
                Some("http://agent-http-intake.logs.mrf.datadoghq.com"),
            ),
            (
                Some("https://mrf.example.com:8443/prefix"),
                Some("datadoghq.com"),
                false,
                Some("https://mrf.example.com:8443/prefix"),
            ),
            (
                Some("http://mrf.example.com"),
                None,
                false,
                Some("http://mrf.example.com"),
            ),
            (
                Some("https://mrf.example.com/api/v2/logs"),
                None,
                false,
                Some("https://mrf.example.com"),
            ),
            (Some("mrf.example.com"), None, false, Some("https://mrf.example.com")),
            (Some("mrf.example.com "), None, false, Some("https://mrf.example.com")),
        ];

        for (dd_url, site, logs_no_ssl, expected) in cases {
            let failover = multi_region_failover::Domain {
                dd_url: dd_url.map(str::to_string),
                site: site.map(str::to_string),
                ..Default::default()
            };
            let endpoint = endpoints(LogsIntake {
                logs_no_ssl,
                ..LogsIntake::default()
            })
            .logs_failover_endpoint(&failover)
            .expect("the endpoint resolves");

            assert_eq!(
                expected.map(str::to_string),
                endpoint.map(|endpoint| endpoint.base_url()),
                "{dd_url:?} {site:?} {logs_no_ssl}"
            );
        }

        let invalid = multi_region_failover::Domain {
            dd_url: Some("https://mrf example.com".to_string()),
            ..Default::default()
        };
        let error = endpoints(LogsIntake::default())
            .logs_failover_endpoint(&invalid)
            .unwrap_err();
        assert_eq!("multi_region_failover.dd_url", error.key);
    }

    #[test]
    fn dual_shipping_keeps_datadog_as_the_primary_intake() {
        const DATADOG: &str = "https://agent-http-intake.logs.datadoghq.eu";
        const OPW: &str = "http://opw.example.com:8080";
        let intake = |enabled, url: &str, dual_ship, dual_ship_reliable| AltLogsIntake {
            enabled,
            url: url.to_string(),
            dual_ship,
            dual_ship_reliable,
        };
        let unset = AltLogsIntake::default;

        // (name, OPW, Vector, expected primary, expected copy and whether it is reliable, expected warnings)
        let cases = [
            ("replaced", intake(true, OPW, false, false), unset(), OPW, None, vec![]),
            (
                "dual shipped",
                intake(true, OPW, true, false),
                unset(),
                DATADOG,
                Some(false),
                vec![],
            ),
            (
                "reliable",
                intake(true, OPW, true, true),
                unset(),
                DATADOG,
                Some(true),
                vec![],
            ),
            (
                "through Vector",
                unset(),
                intake(true, OPW, true, true),
                DATADOG,
                Some(true),
                vec![],
            ),
            (
                "OPW and Vector settings mix",
                intake(true, OPW, false, false),
                intake(false, "", true, true),
                DATADOG,
                Some(true),
                vec![],
            ),
            (
                "not enabled",
                intake(false, OPW, true, false),
                unset(),
                DATADOG,
                None,
                vec![LogsEndpointWarning::DualShipWithoutIntake],
            ),
            (
                "no URL",
                intake(true, "", true, false),
                unset(),
                DATADOG,
                None,
                vec![LogsEndpointWarning::DualShipWithoutIntake],
            ),
            (
                "reliable without dual shipping",
                intake(true, OPW, false, true),
                unset(),
                OPW,
                None,
                vec![LogsEndpointWarning::DualShipReliableWithoutDualShip],
            ),
        ];

        for (name, opw_intake, vector_intake, primary, copy, expected_warnings) in cases {
            let logs = LogsIntake {
                opw_intake,
                vector_intake,
                ..LogsIntake::default()
            };

            assert_eq!(primary, resolve(logs.clone()).base_url(), "{name}");
            let (destinations, warnings) = resolve_additional(logs);
            assert_eq!(expected_warnings, warnings, "{name}");
            assert_eq!(copy, destinations.first().map(|copy| copy.is_reliable), "{name}");
            for destination in destinations {
                assert_eq!(OPW, destination.endpoint.base_url(), "{name}");
                assert_eq!(LogsApiKey::Primary, destination.api_key, "{name}");
            }
        }
    }

    #[test]
    fn the_dual_shipped_intake_comes_before_the_additional_endpoints() {
        let (destinations, _) = resolve_additional(LogsIntake {
            opw_intake: AltLogsIntake {
                dual_ship: true,
                ..alternate(true, "http://opw.example.com:8080")
            },
            additional_endpoints: additional(json!([{ "host": "a.example.com" }, { "host": "b.example.com" }])),
            ..LogsIntake::default()
        });

        let urls = destinations
            .iter()
            .map(|destination| destination.endpoint.base_url())
            .collect::<Vec<_>>();
        assert_eq!(
            vec![
                "http://opw.example.com:8080",
                "https://a.example.com",
                "https://b.example.com"
            ],
            urls
        );
    }

    #[test]
    fn an_unparsable_dual_shipped_intake_is_an_error() {
        let endpoints = endpoints(LogsIntake {
            opw_intake: AltLogsIntake {
                dual_ship: true,
                ..alternate(true, "opw.example.com")
            },
            ..LogsIntake::default()
        });

        let primary = endpoints.logs_primary_endpoint().expect("Datadog stays the primary");
        let error = endpoints.logs_additional_destinations(&primary).unwrap_err();
        assert_eq!("observability_pipelines_worker.logs.url", error.key);
    }

    #[test]
    fn the_api_key_of_an_additional_endpoint_follows_its_entry() {
        let with_entries = |entries| {
            endpoints(LogsIntake {
                additional_endpoints: AdditionalLogsEndpoint::decode_list(&entries).0,
                ..LogsIntake::default()
            })
        };
        let started = with_entries(json!([
            { "host": "a.example.com", "api_key": "first" },
            { "host": "b.example.com", "api_key": "second" },
        ]));
        let primary = started.logs_primary_endpoint().unwrap();
        let (destinations, _) = started.logs_additional_destinations(&primary).unwrap();
        let api_key = &destinations[1].api_key;

        assert_eq!("second", started.logs_destination_api_key(api_key));
        assert_eq!("global-key", started.logs_destination_api_key(&LogsApiKey::Primary));

        // (name, entries after a runtime change, expected API key)
        let cases = [
            (
                "a rotated key",
                json!([{ "host": "a.example.com" }, { "host": "b.example.com", "api_key": "rotated" }]),
                "rotated",
            ),
            (
                "another host at the position",
                json!([{ "host": "a.example.com" }, { "host": "c.example.com", "api_key": "other" }]),
                "",
            ),
            (
                "another number of entries",
                json!([{ "host": "a" }, { "host": "b.example.com", "api_key": "other" }, { "host": "c" }]),
                "",
            ),
            (
                "another position, after an entry that doesn't decode",
                json!([{ "host": "a.example.com" }, { "port": "x" }, { "host": "b.example.com", "api_key": "other" }]),
                "",
            ),
            ("no entries", json!([]), ""),
        ];
        for (name, entries, expected) in cases {
            assert_eq!(
                expected,
                with_entries(entries).logs_destination_api_key(api_key),
                "{name}"
            );
        }
    }
}
