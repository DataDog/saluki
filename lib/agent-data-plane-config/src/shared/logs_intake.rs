//! Routing of logs payloads, and the resolution of the primary logs intake.

use std::fmt;

use serde::Serialize;
use url::Url;

use super::Endpoints;

/// Prefix that the site-derived logs intake host puts before the site.
const LOGS_INTAKE_HOST_PREFIX: &str = "agent-http-intake.logs.";

/// Intake paths that a logs URL can carry from an older configuration. The resolution drops them.
const LEGACY_PATH_PREFIXES: [&str; 2] = ["/v1/input", "/api/v2/logs"];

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
    /// This applies to [`logs_dd_url`](Self::logs_dd_url) and to the alternate intakes.
    pub logs_no_ssl: bool,

    /// Whether the site-derived logs intake, and a [`dd_url`](Self::dd_url) without a scheme, use plain HTTP
    /// (`logs_config.dev_mode_no_ssl`).
    pub dev_mode_no_ssl: bool,

    /// Alternate logs intake for the Observability Pipelines Worker
    /// (`observability_pipelines_worker.logs.*`).
    pub opw_intake: AltLogsIntake,

    /// Alternate logs intake for Vector (`vector.logs.*`).
    pub vector_intake: AltLogsIntake,
}

/// An alternate logs intake (Observability Pipelines Worker or Vector) that replaces the Datadog logs intake when
/// enabled.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AltLogsIntake {
    /// Whether an alternate logs intake replaces the Datadog logs intake.
    pub enabled: bool,

    /// URL of the alternate logs intake. Empty when unset.
    pub url: String,
}

/// The primary logs intake, resolved.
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

    /// The URL has no host.
    NoHost,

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
}

impl fmt::Display for InvalidLogsEndpointReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(error) => write!(f, "{error}"),
            Self::NoHost => f.write_str("the URL has no host"),
            Self::MissingBracket => f.write_str("missing ']' in address"),
            Self::MissingPort => f.write_str("missing port in address"),
            Self::TooManyColons => f.write_str("too many colons in address"),
            Self::InvalidPort(port) => write!(f, "invalid port {port:?}"),
            Self::HostWithPath => f.write_str("the host can't have a path"),
        }
    }
}

impl Endpoints {
    /// Returns the API key for the logs intake: `logs_config.api_key` when it isn't empty, and `api_key` otherwise.
    pub fn logs_api_key(&self) -> String {
        if self.logs.api_key.is_empty() {
            self.api_key.clone()
        } else {
            self.logs.api_key.clone()
        }
    }

    /// Resolves the primary logs intake as the Agent's [`buildHTTPEndpoints`](https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs/agent/config/config.go#L411-L569) does.
    ///
    /// In order:
    ///
    /// 1. An enabled alternate intake with a URL replaces the Datadog logs intake. The Observability Pipelines Worker
    ///    or Vector enables it, and the URL is the one of the Observability Pipelines Worker, or the one of Vector when
    ///    that is empty. The path of the URL is dropped.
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

        // Either intake enables the replacement, and the first URL that is set is the one used, even when it belongs to
        // the intake that isn't enabled.
        let alternate_enabled = logs.opw_intake.enabled || logs.vector_intake.enabled;
        let alternate_url = [
            ("observability_pipelines_worker.logs.url", &logs.opw_intake.url),
            ("vector.logs.url", &logs.vector_intake.url),
        ]
        .into_iter()
        .find(|(_, url)| !url.is_empty());
        if let (true, Some((key, url))) = (alternate_enabled, alternate_url) {
            let address = parse_address(
                key,
                url,
                NoSsl::new("logs_config.logs_no_ssl", logs.logs_no_ssl),
                SchemelessForm::HostPort,
                &mut warnings,
            )?;
            return Ok(LogsEndpoint {
                use_ssl: address.use_ssl,
                authority: address.authority,
                path_prefix: String::new(),
                source: key,
                warnings,
            });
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

#[cfg(test)]
mod tests {
    use super::{AltLogsIntake, InvalidLogsEndpointReason, LogsEndpoint, LogsEndpointWarning, LogsIntake};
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
        }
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
}
