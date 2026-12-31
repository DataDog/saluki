use std::{
    collections::{HashMap, HashSet},
    fmt,
    str::FromStr,
    sync::LazyLock,
};

use http::uri::Authority;
use regex::Regex;
use saluki_error::{ErrorContext as _, GenericError};
use saluki_metadata;
use snafu::{ResultExt, Snafu};
use stringtheory::MetaString;
use tracing::{debug, error};
use url::Url;

use super::api_key::ApiKeyCell;
use super::protocol::{MetricsPayloadInfo, MetricsProtocolVersion, UseV3ApiConfig, V3Mode, V3RoutingConfig};
use super::routing::RoutingTargetId;

/// The official Datadog sites with no subdomain, such as `datadoghq.com`, as a regex alternation.
const DD_SITE_PATTERN: &str = r"datad(?:oghq|0g)\.(?:com|eu)|ddog-gov\.com";

/// An optional region prefix, such as `us3.`.
const DD_REGION_PATTERN: &str = r"(?:[a-z]{2,}\d{1,2}\.)?";

/// An official Datadog application host, such as `app.datadoghq.com` or `app.us5.datadoghq.com`.
static DD_URL_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^app(\.mrf)?\.{DD_REGION_PATTERN}({DD_SITE_PATTERN})$")).unwrap());

/// An official Datadog site with no subdomain, such as `datadoghq.com`.
static DD_SITE_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^({DD_SITE_PATTERN})$")).unwrap());

/// An official Datadog site, with its optional region and Multi-Region Failover label, such as `us5.datadoghq.com`.
static DD_AGENT_SITE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^(?:mrf\.)?{DD_REGION_PATTERN}(?:{DD_SITE_PATTERN})$")).unwrap());

/// The site suffix of a configured or resolved endpoint, including its region.
static DD_SITE_SUFFIX_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?:^|\.)(?P<site>{DD_REGION_PATTERN}(?:{DD_SITE_PATTERN}))$")).unwrap());

/// Per-endpoint V3 protocol settings.
///
/// These settings control which protocol versions an endpoint will accept for metrics payloads.
/// Settings are derived from a global `V3ApiConfig` by matching the endpoint URL against the
/// configured V3 endpoint lists.
#[derive(Clone, Debug, Default)]
pub struct EndpointV3Settings {
    /// Whether this endpoint accepts V3 series payloads.
    pub use_v3_series: bool,

    /// Whether this endpoint accepts V3 sketches payloads.
    pub use_v3_sketches: bool,
}

/// Inputs used to derive V3 settings for one endpoint.
pub(crate) struct V3EndpointConfig<'a> {
    /// Endpoint string as it appeared in configuration for this routed endpoint.
    pub(crate) configured_endpoint: &'a str,
    /// Agent-compatible V3 config of series and sketches.
    pub(crate) use_v3_api: &'a UseV3ApiConfig,
    /// OPW/Vector route-specific V3 series override. When set, the endpoint gets V2 sketches.
    pub(crate) metrics_primary_v3_override: Option<bool>,
    /// Serializer V3 sketches endpoint list.
    pub(crate) serializer_v3_sketches_endpoints: &'a [String],
}

impl EndpointV3Settings {
    /// Returns endpoint settings with all V3 routing disabled.
    pub const fn disabled() -> Self {
        Self {
            use_v3_series: false,
            use_v3_sketches: false,
        }
    }

    /// Creates V3 settings using Agent-compatible V3 configuration.
    pub fn from_v3_config(config: V3EndpointConfig<'_>) -> Self {
        let use_v3_series = if let Some(metrics_primary_use_v3) = config.metrics_primary_v3_override {
            metrics_primary_use_v3
        } else {
            routing_uses_v3(&config.use_v3_api.series, config.configured_endpoint)
        };

        // The Agent never sends V3 sketches to OPW or Vector, whatever the other settings say.
        let use_v3_sketches = config.metrics_primary_v3_override.is_none()
            && (config
                .serializer_v3_sketches_endpoints
                .iter()
                .any(|e| config.configured_endpoint == e)
                || routing_uses_v3(&config.use_v3_api.sketches, config.configured_endpoint));

        Self {
            use_v3_series,
            use_v3_sketches,
        }
    }

    /// Determines if this endpoint should receive a payload with the given payload info.
    ///
    /// Returns `true` if the endpoint should receive the payload, `false` otherwise.
    ///
    /// The logic is:
    /// - V2 series payload: accept if series V3 is disabled
    /// - V2 sketches payload: accept if sketches V3 is disabled
    /// - V3 series payload: accept if series V3 is enabled
    /// - V3 sketches payload: accept if sketches V3 is enabled
    /// - Non-metrics payloads (None): always accept
    pub fn should_receive_payload(&self, payload_info: Option<MetricsPayloadInfo>) -> bool {
        let Some(info) = payload_info else {
            // No payload info - this is a non-metrics payload or legacy payload, always accept.
            return true;
        };

        let is_sketch = info.is_sketch();

        match info.version {
            MetricsProtocolVersion::V2 => {
                if is_sketch {
                    // V2 sketches: accept if V3 sketches is disabled.
                    !self.use_v3_sketches
                } else {
                    // V2 series: accept if V3 series is disabled.
                    !self.use_v3_series
                }
            }

            MetricsProtocolVersion::V3 => {
                if is_sketch {
                    // V3 sketches: accept if V3 sketches is enabled.
                    self.use_v3_sketches
                } else {
                    // V3 series: accept if V3 series is enabled.
                    self.use_v3_series
                }
            }
        }
    }
}

fn configured_endpoint_is_datadog_url(configured_endpoint: &str) -> bool {
    Url::parse(configured_endpoint.trim()).is_ok_and(|url| is_datadog_url(&url))
}

/// Returns whether an endpoint gets V3 payloads: its own mode wins over the global one.
fn routing_uses_v3(routing: &V3RoutingConfig, configured_endpoint: &str) -> bool {
    let mode = routing.endpoints.get(configured_endpoint).unwrap_or(&routing.enabled);
    evaluate_v3_mode(*mode, configured_endpoint)
}

/// Resolves a V3 mode against the endpoint it applies to.
///
/// Only `datadog_only` depends on the endpoint, which is why the mode cannot be reduced to a boolean
/// when it is read.
pub(crate) fn evaluate_v3_mode(mode: V3Mode, configured_endpoint: &str) -> bool {
    match mode {
        V3Mode::Enabled => true,
        V3Mode::Disabled => false,
        V3Mode::DatadogOnly => configured_endpoint_is_datadog_url(configured_endpoint),
    }
}

pub(crate) fn series_v3_config_can_enable_v3(series_config: &V3RoutingConfig) -> bool {
    if series_config
        .endpoints
        .iter()
        .any(|(endpoint, mode)| evaluate_v3_mode(*mode, endpoint))
    {
        return true;
    }

    match series_config.enabled {
        V3Mode::Enabled | V3Mode::DatadogOnly => true,
        V3Mode::Disabled => false,
    }
}

/// Returns `true` if `host` is an official Datadog application host, such as `app.datadoghq.com`,
/// `app.us5.datadoghq.com`, or the Multi-Region Failover host `app.mrf.datadoghq.com`.
///
/// The match ignores case and a trailing dot.
pub(crate) fn is_datadog_host(host: &str) -> bool {
    host_matches(&DD_URL_REGEX, host)
}

/// Returns `true` if `host` is an official Datadog site with no subdomain, such as `datadoghq.com` or `ddog-gov.com`.
///
/// The match ignores case and a trailing dot.
pub(crate) fn is_datadog_site(host: &str) -> bool {
    host_matches(&DD_SITE_REGEX, host)
}

fn host_matches(regex: &Regex, host: &str) -> bool {
    let host = host.trim_end_matches('.');
    if host.bytes().any(|byte| byte.is_ascii_uppercase()) {
        regex.is_match(&host.to_ascii_lowercase())
    } else {
        regex.is_match(host)
    }
}

pub(crate) fn is_datadog_url(url: &Url) -> bool {
    url.host_str().is_some_and(is_datadog_host)
}

/// Extracts the Datadog site from configured or version-prefixed endpoint URLs.
pub(crate) fn extract_datadog_site(url: &Url) -> Option<String> {
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    DD_SITE_SUFFIX_REGEX
        .captures(&host)?
        .name("site")
        .map(|site| site.as_str().to_owned())
}

/// Error type for invalid endpoints.
#[derive(Debug, Snafu)]
#[snafu(context(suffix(false)))]
pub(crate) enum EndpointError {
    Parse {
        source: url::ParseError,
        endpoint: String,
    },

    #[snafu(display("API key contains characters that are invalid in HTTP headers."))]
    InvalidApiKey,
}

/// Returns the resolved endpoints for each configured additional endpoint and API key.
///
/// This generates a [`ResolvedEndpoint`] for each unique endpoint/API key pair, assigning each
/// endpoint an `api_key_index` equal to the position of its key in the configured key list for that
/// URL (the `enumerate()` index, not a post-dedup counter). Empty and duplicate keys are skipped;
/// their positions are consumed but no endpoint is created.
///
/// Like the Agent's `MakeEndpoints`, this skips a URL that has no non-empty API key before it parses the URL. A
/// configuration generated from a template can hold an entry such as `"": [""]`, and that entry doesn't stop the
/// forwarder from starting.
///
/// # Errors
///
/// Returns an error if the URL of an endpoint with a non-empty API key is invalid.
pub(crate) fn resolve_additional_endpoints(
    additional_endpoints: &HashMap<String, Vec<String>>,
) -> Result<Vec<ResolvedEndpoint>, EndpointError> {
    let mut resolved = Vec::new();

    for (raw_endpoint, api_keys) in additional_endpoints {
        if api_keys.iter().all(|api_key| api_key.trim().is_empty()) {
            debug!(
                config_key = "additional_endpoints",
                endpoint = raw_endpoint,
                "Skipping endpoint because it has no API key."
            );
            continue;
        }

        let endpoint = parse_and_normalize_endpoint(raw_endpoint)?;
        let logs_authority = compute_logs_authority(&endpoint);
        let traces_authority = compute_traces_authority(&endpoint);

        // Create a resolved endpoint for each unique, non-empty key. The index is the configured
        // position in the key list so that live lookups can use `vec[index]` directly.
        let mut seen = HashSet::new();
        for (index, api_key) in api_keys.iter().enumerate() {
            let trimmed_api_key = api_key.trim();
            if trimmed_api_key.is_empty() || seen.contains(trimmed_api_key) {
                continue;
            }

            seen.insert(trimmed_api_key);
            let api_key = match ApiKeyCell::new(trimmed_api_key) {
                Ok(api_key) => api_key,
                Err(_) => {
                    error!(
                        config_key = "additional_endpoints",
                        endpoint = raw_endpoint,
                        api_key_index = index,
                        "Skipping API key because it cannot be used as an HTTP header value."
                    );
                    continue;
                }
            };
            resolved.push(ResolvedEndpoint {
                endpoint: endpoint.clone(),
                configured_endpoint: raw_endpoint.to_string(),
                api_key,
                api_key_index: Some(index),
                raw_additional_url: Some(raw_endpoint.to_string()),
                logs_authority: logs_authority.clone(),
                traces_authority: traces_authority.clone(),
            });
        }
    }

    Ok(resolved)
}

/// How a configured endpoint URL becomes the URL that requests go to.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum EndpointResolution {
    /// Treats the URL as a possible Datadog intake.
    ///
    /// An official Datadog application host gets the data plane version prefix. A request for logs or traces goes to
    /// the intake host that a version-prefixed host implies, without the base path of the URL.
    #[default]
    Datadog,

    /// Sends every request to the URL as provided, with its base path.
    Exact,
}

/// A single destination that replaces every configured Datadog intake endpoint.
///
/// Multi-Region Failover and the Cluster Agent each send to one destination that the operator did
/// not configure as a Datadog intake, so the configured primary endpoint, additional endpoints, and
/// OPW/Vector metrics override do not apply to them.
#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct SingleDestination {
    /// Endpoint URL, used as provided.
    pub(crate) url: String,

    /// API key or token presented to the destination.
    pub(crate) api_key: String,

    /// Whether the destination accepts V3 series and sketch payloads.
    pub(crate) accepts_v3_metrics: bool,

    /// How the URL becomes the URL that requests go to.
    pub(crate) resolution: EndpointResolution,
}

/// Endpoint configuration for sending payloads to the Datadog platform.
///
/// `Debug` includes endpoint URLs but omits API keys.
#[derive(Clone, PartialEq)]
pub struct EndpointConfiguration {
    /// The API key to use.
    api_key: String,

    /// The primary endpoint to send payloads to, as configured and not altered in any way.
    primary_endpoint: String,

    /// Additional endpoints to dual-ship to, keyed by endpoint URL with their API keys.
    additional_endpoints: HashMap<String, Vec<String>>,

    /// Whether payloads skip the primary endpoint and go only to the additional endpoints.
    skip_primary: bool,

    /// How the primary endpoint becomes the URL that requests go to.
    primary_resolution: EndpointResolution,
}

impl EndpointConfiguration {
    /// Creates a new `EndpointConfiguration`.
    ///
    /// `primary_endpoint` is the effective endpoint, already chosen by the caller. It is normalized when the endpoint
    /// is built.
    pub fn new(api_key: String, primary_endpoint: String, additional_endpoints: HashMap<String, Vec<String>>) -> Self {
        Self {
            api_key,
            primary_endpoint,
            additional_endpoints,
            skip_primary: false,
            primary_resolution: EndpointResolution::Datadog,
        }
    }

    /// Sends payloads only to the additional endpoints, skipping the primary endpoint.
    ///
    /// The caller is responsible for configuring at least one additional endpoint, or nothing is sent.
    pub fn without_primary(mut self) -> Self {
        self.skip_primary = true;
        self
    }

    /// Returns whether payloads go to the primary endpoint.
    pub(crate) const fn sends_to_primary(&self) -> bool {
        !self.skip_primary
    }

    /// Creates a new `EndpointConfiguration` that targets a single destination.
    ///
    /// The destination is the only endpoint: dual shipping does not apply to it.
    pub(crate) fn for_single_destination(destination: &SingleDestination) -> Self {
        Self {
            api_key: destination.api_key.clone(),
            primary_endpoint: destination.url.clone(),
            additional_endpoints: HashMap::new(),
            skip_primary: false,
            primary_resolution: destination.resolution,
        }
    }

    /// Builds the resolved primary endpoint.
    ///
    /// # Errors
    ///
    /// If the primary endpoint isn't a valid URL, or a valid URL couldn't be constructed after applying the
    /// necessary normalization / modifications to the endpoint, an error will be returned.
    pub(crate) fn build_primary_endpoint(&self) -> Result<ResolvedEndpoint, GenericError> {
        ResolvedEndpoint::resolve(&self.primary_endpoint, &self.api_key, self.primary_resolution)
            .error_context("Failed parsing/resolving the primary destination endpoint.")
    }

    /// Builds the resolved primary endpoint from a URL override.
    pub(crate) fn build_primary_endpoint_override(&self, url: &str) -> Result<ResolvedEndpoint, EndpointError> {
        ResolvedEndpoint::from_raw_endpoint(url, &self.api_key)
    }

    /// Builds the resolved additional endpoints.
    ///
    /// # Errors
    ///
    /// If any additional endpoint isn't a valid URL, or a valid URL couldn't be constructed after applying the
    /// necessary normalization / modifications to a particular endpoint, an error will be returned.
    pub(crate) fn build_additional_endpoints(&self) -> Result<Vec<ResolvedEndpoint>, GenericError> {
        resolve_additional_endpoints(&self.additional_endpoints)
            .error_context("Failed parsing/resolving the additional destination endpoints.")
    }
}

impl fmt::Debug for EndpointConfiguration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointConfiguration")
            .field("primary_endpoint", &self.primary_endpoint)
            .field("additional_endpoints", &self.additional_endpoints.keys())
            .finish_non_exhaustive()
    }
}

/// A single API endpoint and its associated API key.
///
/// An endpoint is defined as a unique, fully qualified domain name that metrics will be sent to, such as
/// `https://app.datadoghq.com`.
#[derive(Clone, Debug)]
pub struct ResolvedEndpoint {
    endpoint: Url,
    configured_endpoint: String,
    /// The key this endpoint presents. A forwarder may bind it to a live view through `ApiKeyRefresher`.
    api_key: ApiKeyCell,
    /// Position of this key in the `additional_endpoints` config key list for its URL (raw
    /// `enumerate()` index, not a post-dedup counter). `None` for primary and OPW endpoints.
    api_key_index: Option<usize>,
    /// The raw (pre-normalization) URL string from `additional_endpoints`, used as the HashMap
    /// key for live API key lookups. `None` for primary and OPW endpoints.
    raw_additional_url: Option<String>,
    /// Pre-computed logs intake authority (for example, `agent-http-intake.logs.datadoghq.com`).
    /// This is derived from the endpoint host when it contains `.agent.` marker.
    logs_authority: Option<Authority>,
    /// Pre-computed traces intake authority (for example, `trace.agent.datadoghq.com`).
    /// This is derived from the endpoint host when it contains `.agent.` marker.
    traces_authority: Option<Authority>,
}

/// Routing role for a resolved endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EndpointRoute {
    /// The normal primary Datadog endpoint.
    Primary,
    /// The OPW metrics primary endpoint.
    MetricsPrimary,
    /// A configured dual-shipping endpoint.
    Additional,
}

/// A resolved endpoint with routing metadata.
#[derive(Clone, Debug)]
pub(crate) struct RoutableEndpoint {
    route: EndpointRoute,
    endpoint: ResolvedEndpoint,
    target: Option<RoutingTargetId>,
}

impl RoutableEndpoint {
    /// Creates a new routable endpoint that is not a routing target.
    pub(crate) const fn new(route: EndpointRoute, endpoint: ResolvedEndpoint) -> Self {
        Self {
            route,
            endpoint,
            target: None,
        }
    }

    /// Sets the routing target this endpoint delivers for.
    pub(crate) const fn with_target(mut self, target: Option<RoutingTargetId>) -> Self {
        self.target = target;
        self
    }

    /// Returns the routing role.
    pub(crate) const fn route(&self) -> EndpointRoute {
        self.route
    }

    /// Returns the routing target this endpoint delivers for, if it has one.
    ///
    /// An endpoint without a target receives only payloads that are not addressed to specific targets.
    #[cfg(test)]
    pub(crate) const fn target(&self) -> Option<RoutingTargetId> {
        self.target
    }

    /// Returns the resolved endpoint.
    pub(crate) const fn endpoint(&self) -> &ResolvedEndpoint {
        &self.endpoint
    }

    /// Consumes the routable endpoint and returns its parts.
    pub(crate) fn into_parts(self) -> (EndpointRoute, ResolvedEndpoint, Option<RoutingTargetId>) {
        (self.route, self.endpoint, self.target)
    }
}

impl ResolvedEndpoint {
    /// Creates a new `ResolvedEndpoint` instance from the given endpoint and API key, normalizing and modifying the
    /// endpoint as necessary.
    ///
    /// # Errors
    ///
    /// Returns an error if the endpoint URL is invalid or the API key cannot be used as an HTTP header value.
    pub(crate) fn from_raw_endpoint(raw_endpoint: &str, api_key: &str) -> Result<Self, EndpointError> {
        Self::resolve(raw_endpoint, api_key, EndpointResolution::Datadog)
    }

    /// Creates a new `ResolvedEndpoint` instance from the given endpoint and API key, resolving the endpoint as
    /// `resolution` says.
    ///
    /// # Errors
    ///
    /// Returns an error if the endpoint URL is invalid or the API key cannot be used as an HTTP header value.
    fn resolve(raw_endpoint: &str, api_key: &str, resolution: EndpointResolution) -> Result<Self, EndpointError> {
        let (endpoint, logs_authority, traces_authority) = match resolution {
            EndpointResolution::Datadog => {
                let endpoint = parse_and_normalize_endpoint(raw_endpoint)?;
                let logs_authority = compute_logs_authority(&endpoint);
                let traces_authority = compute_traces_authority(&endpoint);
                (endpoint, logs_authority, traces_authority)
            }
            EndpointResolution::Exact => (parse_endpoint(raw_endpoint)?, None, None),
        };
        Ok(Self {
            endpoint,
            configured_endpoint: raw_endpoint.to_string(),
            api_key: ApiKeyCell::new(api_key).map_err(|_| EndpointError::InvalidApiKey)?,
            api_key_index: None,
            raw_additional_url: None,
            logs_authority,
            traces_authority,
        })
    }

    /// Returns the endpoint of the resolver.
    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// Returns the endpoint string as it was provided by configuration.
    ///
    /// Unlike [`ResolvedEndpoint::endpoint`], this is not rewritten with the data plane version prefix.
    pub fn configured_endpoint(&self) -> &str {
        &self.configured_endpoint
    }

    /// Returns the API key associated with the endpoint.
    ///
    /// The returned key is the one stored for this endpoint. After an
    /// [`ApiKeyRefresher`][super::api_key::ApiKeyRefresher] processes a configuration change, it replaces
    /// the stored key. An endpoint not bound to a refresher, such as one presenting a token that
    /// configuration does not own, keeps the key it was built with.
    pub fn api_key(&self) -> MetaString {
        self.api_key.load()
    }

    /// Returns the cell holding this endpoint's API key, for a refresher to write.
    pub(crate) const fn api_key_cell(&self) -> &ApiKeyCell {
        &self.api_key
    }

    /// Returns the position of this endpoint's API key in the `additional_endpoints` config list for
    /// its URL. `None` for primary and OPW endpoints.
    #[cfg(test)]
    pub(crate) fn api_key_index(&self) -> Option<usize> {
        self.api_key_index
    }

    /// Returns the raw (pre-normalization) URL and key index for additional endpoints.
    ///
    /// Using the raw URL in queue IDs prevents collisions when two different raw URLs (for example,
    /// `app.datadoghq.com` and `https://app.datadoghq.com`) normalize to the same host.
    /// Returns `None` for primary and OPW endpoints.
    pub(crate) fn additional_endpoint_queue_key(&self) -> Option<(&str, usize)> {
        match (self.raw_additional_url.as_deref(), self.api_key_index) {
            (Some(raw_url), Some(index)) => Some((raw_url, index)),
            _ => None,
        }
    }

    /// Returns the pre-computed logs intake authority, if available.
    ///
    /// This authority is derived from the endpoint host when it contains the `.agent.` marker,
    /// and is used for routing log payloads to the appropriate logs intake host.
    pub fn logs_authority(&self) -> Option<&Authority> {
        self.logs_authority.as_ref()
    }

    /// Returns the pre-computed traces intake authority, if available.
    pub fn traces_authority(&self) -> Option<&Authority> {
        self.traces_authority.as_ref()
    }
}

/// Returns `raw_endpoint` with the `https` scheme if it has neither `http` nor `https`.
pub(crate) fn endpoint_with_default_scheme(raw_endpoint: &str) -> String {
    if !raw_endpoint.starts_with("http://") && !raw_endpoint.starts_with("https://") {
        format!("https://{}", raw_endpoint)
    } else {
        raw_endpoint.to_string()
    }
}

/// Parses `raw_endpoint` as a URL. If no scheme is present, we assume HTTPS.
fn parse_endpoint(raw_endpoint: &str) -> Result<Url, EndpointError> {
    let raw_endpoint = endpoint_with_default_scheme(raw_endpoint);
    Url::parse(&raw_endpoint).context(Parse { endpoint: raw_endpoint })
}

fn parse_and_normalize_endpoint(raw_endpoint: &str) -> Result<Url, EndpointError> {
    let endpoint = parse_endpoint(raw_endpoint)?;

    // With our valid endpoint URL, we'll optionally prefix it with a subdomain that represents the data plane version,
    // which differentiates the traffic between different versions of the data plane application.
    //
    // This prefixing only occurs for official Datadog API endpoints.
    add_data_plane_version_prefix(endpoint)
}

/// Returns a specialized domain prefix based on the versioning of the current application.
///
/// This generates a prefix that's similar in format to the one generated by Datadog Agent for determining the endpoint
/// to send metrics to.
fn get_data_plane_version_prefix() -> String {
    let app_details = saluki_metadata::get_app_details();
    let version = app_details.version();
    format!(
        "{}-{}-{}-{}.agent",
        version.major(),
        version.minor(),
        version.patch(),
        app_details.identifier(),
    )
}

/// Prefixes the given API endpoint with the version of the data plane process.
///
/// If the endpoint doesn't represent an official Datadog API endpoint, it won't be modified.
///
/// # Errors
///
/// If the given API endpoint has no host, an error will be returned.
fn add_data_plane_version_prefix(endpoint: Url) -> Result<Url, EndpointError> {
    add_version_prefix(endpoint, &get_data_plane_version_prefix())
}

/// Returns the base path of `endpoint`, without trailing slashes.
///
/// A request path, which starts with `/`, is appended to the base path as is: `https://proxy.example.com/prefix/` and
/// `/api/v2/series` give `/prefix/api/v2/series`. An endpoint with no path, or only `/`, gives an empty base path.
pub(crate) fn endpoint_base_path(endpoint: &Url) -> &str {
    endpoint.path().trim_end_matches('/')
}

/// Replaces the leftmost label of the host of `endpoint` with `prefix`, if it is an official Datadog application host.
///
/// This differentiates traffic between versions of the sending application: `app.datadoghq.com` becomes
/// `{prefix}.datadoghq.com`. Any other endpoint is returned unmodified.
///
/// # Errors
///
/// If `endpoint` has no host, or the prefixed host is invalid, an error will be returned.
pub(crate) fn add_version_prefix(mut endpoint: Url, prefix: &str) -> Result<Url, EndpointError> {
    let new_host = match endpoint.host_str() {
        Some(host) => {
            // Do not update non-official Datadog URLs.
            if !DD_URL_REGEX.is_match(host) {
                debug!("Configured endpoint '{}' appears to be a non-Datadog endpoint. Utilizing endpoint without modification.", host);
                return Ok(endpoint);
            }

            // We expect to be getting a domain that has at least one subdomain portion (i.e., `app.datadoghq.com`) if
            // not more. We're aiming to simply replace the leftmost subdomain portion with the version prefix.
            let leftmost_segment = host.split('.').next().unwrap_or("");
            host.replacen(leftmost_segment, prefix, 1)
        }
        None => {
            return Err(EndpointError::Parse {
                source: url::ParseError::EmptyHost,
                endpoint: endpoint.to_string(),
            })
        }
    };

    // Update the host with the prefixed version.
    if let Err(e) = endpoint.set_host(Some(new_host.as_str())) {
        return Err(EndpointError::Parse {
            source: e,
            endpoint: endpoint.to_string(),
        });
    }

    Ok(endpoint)
}

/// Computes the logs intake authority from a resolved endpoint URL.
///
/// If the endpoint host contains the `.agent.` marker (for example, `7-52-0-adp.agent.datadoghq.com`),
/// this extracts the site suffix and constructs the logs intake host in the form
/// `agent-http-intake.logs.{site}`.
///
/// Returns `None` if the host doesn't contain the marker or if the authority can't be parsed.
fn compute_logs_authority(endpoint: &Url) -> Option<Authority> {
    const AGENT_HOST_MARKER: &str = ".agent.";

    let host = endpoint.host_str()?;
    let idx = host.find(AGENT_HOST_MARKER)?;
    let site = &host[idx + AGENT_HOST_MARKER.len()..];
    let logs_host = format!("agent-http-intake.logs.{}", site);

    Authority::from_str(&logs_host).ok()
}

/// Computes the traces intake authority from a resolved endpoint URL.
///
/// Only a host that this crate version-prefixed, which has the form `{prefix}.agent.{site}` with an official Datadog
/// site, gets one. A configured host that merely contains `.agent.` is the operator's own and is used as is.
///
/// Returns `None` if the host isn't of that form or if the authority can't be parsed.
fn compute_traces_authority(endpoint: &Url) -> Option<Authority> {
    const AGENT_HOST_MARKER: &str = ".agent.";

    let host = endpoint.host_str()?;
    let idx = host.find(AGENT_HOST_MARKER)?;
    let site = &host[idx + AGENT_HOST_MARKER.len()..];
    if !host_matches(&DD_AGENT_SITE_REGEX, site) {
        return None;
    }
    let traces_host = format!("trace.agent.{}", site);

    Authority::from_str(&traces_host).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the V3 series settings the Agent's schema defaults resolve to.
    fn agent_series_config() -> V3RoutingConfig {
        V3RoutingConfig {
            enabled: V3Mode::DatadogOnly,
            endpoints: HashMap::new(),
        }
    }

    fn additional_endpoints(endpoints: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        endpoints
            .iter()
            .map(|(url, api_keys)| {
                (
                    url.to_string(),
                    api_keys.iter().map(|api_key| api_key.to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn extracts_datadog_sites_from_endpoint_urls() {
        for (url, expected) in [
            ("https://app.datadoghq.com", Some("datadoghq.com")),
            ("https://APP.DATADOGHQ.COM./", Some("datadoghq.com")),
            ("https://agent.datad0g.com.", Some("datad0g.com")),
            ("https://1-9-0-adp.agent.us3.datadoghq.com", Some("us3.datadoghq.com")),
            ("https://app.datadoghq.eu", Some("datadoghq.eu")),
            ("https://app.ddog-gov.com", Some("ddog-gov.com")),
            ("https://notdatadoghq.com", None),
            ("https://app.datadoghq.com.example.org", None),
        ] {
            assert_eq!(
                extract_datadog_site(&Url::parse(url).unwrap()).as_deref(),
                expected,
                "{url}"
            );
        }
    }

    #[test]
    fn endpoint_configuration_debug_omits_api_keys() {
        let config = EndpointConfiguration::new(
            "primary-secret".to_string(),
            "https://primary.example.com".to_string(),
            additional_endpoints(&[(
                "https://additional.example.com",
                &["additional-secret", "another-secret"],
            )]),
        );

        for debug in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(debug.contains("https://primary.example.com"), "{debug}");
            assert!(debug.contains("https://additional.example.com"), "{debug}");
            for key in ["primary-secret", "additional-secret", "another-secret"] {
                assert!(!debug.contains(key), "API key exposed in Debug output");
            }
        }
    }

    #[test]
    fn additional_endpoints_api_key_index_uses_raw_config_position() {
        // Keys at positions 0, 1 are valid; position 2 is empty (skipped); position 3 is a
        // duplicate of position 0 (skipped); position 4 is valid. Only positions 0, 1, 4 produce
        // ResolvedEndpoints, and their api_key_index should be 0, 1, 4 respectively.
        let endpoints = additional_endpoints(&[("app.datadoghq.com", &["key-a", "key-b", "", "key-a", "key-c"])]);

        let resolved = resolve_additional_endpoints(&endpoints).expect("should resolve");

        assert_eq!(
            resolved.len(),
            3,
            "should have 3 endpoints (skipping empty and duplicate)"
        );
        assert_eq!(&*resolved[0].api_key(), "key-a");
        assert_eq!(resolved[0].api_key_index(), Some(0));
        assert_eq!(&*resolved[1].api_key(), "key-b");
        assert_eq!(resolved[1].api_key_index(), Some(1));
        assert_eq!(&*resolved[2].api_key(), "key-c");
        assert_eq!(
            resolved[2].api_key_index(),
            Some(4),
            "index 4 — not 2 — because original positions are used"
        );

        // Two URLs have independent index spaces (both start from 0).
        let endpoints2 = additional_endpoints(&[("app.datadoghq.eu", &["eu-key-a", "eu-key-b"])]);
        let resolved2 = resolve_additional_endpoints(&endpoints2).expect("should resolve");
        assert_eq!(resolved2[0].api_key_index(), Some(0));
        assert_eq!(resolved2[1].api_key_index(), Some(1));
    }

    #[test]
    fn header_invalid_additional_api_keys_are_skipped() {
        let endpoints = additional_endpoints(&[("app.datadoghq.com", &["key-a", "key\nvalue", "key-b"])]);

        let resolved = resolve_additional_endpoints(&endpoints).expect("should resolve");

        assert_eq!(resolved.len(), 2);
        assert_eq!(&*resolved[0].api_key(), "key-a");
        assert_eq!(resolved[0].api_key_index(), Some(0));
        assert_eq!(&*resolved[1].api_key(), "key-b");
        assert_eq!(resolved[1].api_key_index(), Some(2));
    }

    #[test]
    fn an_additional_endpoint_without_an_api_key_is_skipped_before_its_url_is_parsed() {
        // Configurations generated from a template can hold an empty entry. The Agent's `MakeEndpoints` drops a URL with no
        // non-empty API key before it validates the URL, so an invalid URL there doesn't stop the forwarder.
        let no_keys: &[&str] = &[];
        let endpoints = additional_endpoints(&[
            ("", &[""]),
            ("https://", no_keys),
            ("http://", &["  "]),
            ("app.datadoghq.eu", &["eu-key"]),
        ]);

        let resolved = resolve_additional_endpoints(&endpoints).expect("should resolve");

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].configured_endpoint(), "app.datadoghq.eu");

        // A URL with a usable API key must still be valid.
        let endpoints = additional_endpoints(&[("", &["key"])]);
        assert!(resolve_additional_endpoints(&endpoints).is_err());
    }

    #[test]
    fn add_version_prefix() {
        let input_urls = [
            "https://app.datadoghq.com",     // US
            "https://app.datadoghq.eu",      // EU
            "app.ddog-gov.com",              // Gov
            "app.us2.datadoghq.com",         // Additional Site
            "https://app.xx9.datadoghq.com", // Arbitrary site
        ];
        let expected_hosts = [
            "datadoghq.com",
            "datadoghq.eu",
            "ddog-gov.com",
            "us2.datadoghq.com",
            "xx9.datadoghq.com",
        ]
        .iter()
        .map(|s| format!("{}.{}", get_data_plane_version_prefix(), s))
        .collect::<Vec<_>>();

        for (input_url, expected_host) in input_urls.iter().zip(expected_hosts) {
            let resolved =
                ResolvedEndpoint::from_raw_endpoint(input_url, "fake_api_key").expect("error resolving endpoint");
            assert_eq!(
                expected_host,
                resolved.endpoint().host_str().expect("error getting host")
            );
        }
    }

    #[test]
    fn datadog_sites_have_no_subdomain() {
        for site in [
            "datadoghq.com",
            "datadoghq.eu",
            "datad0g.com",
            "ddog-gov.com",
            "DATADOGHQ.COM",
            "datadoghq.com.",
        ] {
            assert!(is_datadog_site(site), "{site}");
        }
        for host in [
            "app.datadoghq.com",
            "us3.datadoghq.com",
            "datadoghq.internal",
            "example.com",
        ] {
            assert!(!is_datadog_site(host), "{host}");
        }
    }

    #[test]
    fn skip_version_prefix() {
        let input_urls = [
            "https://custom.datadoghq.com",       // Custom
            "https://custom.agent.datadoghq.com", // Custom with 'agent' subdomain
            "https://app.custom.datadoghq.com",   // Custom
            "https://app.datadoghq.internal",     // Custom top-level domain
            "https://app.myproxy.com",            // Proxy
        ];
        let expected_hosts = [
            "custom.datadoghq.com",
            "custom.agent.datadoghq.com",
            "app.custom.datadoghq.com",
            "app.datadoghq.internal",
            "app.myproxy.com",
        ];

        for (input_url, expected_host) in input_urls.iter().zip(expected_hosts) {
            let resolved =
                ResolvedEndpoint::from_raw_endpoint(input_url, "fake_api_key").expect("error resolving endpoint");
            assert_eq!(
                expected_host,
                resolved.endpoint().host_str().expect("error getting host")
            );
        }
    }

    #[test]
    fn the_primary_endpoint_is_version_prefixed_only_for_datadog_endpoints() {
        let prefix = get_data_plane_version_prefix();
        let cases = [
            (
                "Datadog endpoint",
                "https://app.us3.datadoghq.com",
                format!("https://{prefix}.us3.datadoghq.com/"),
            ),
            (
                "non-Datadog endpoint used verbatim",
                "https://dogpound.io/",
                "https://dogpound.io/".to_string(),
            ),
        ];

        for (name, primary_endpoint, expected_endpoint) in cases {
            let config =
                EndpointConfiguration::new("fake-api-key".to_string(), primary_endpoint.to_string(), HashMap::new());

            let resolved = config.build_primary_endpoint().expect(name);
            assert_eq!(expected_endpoint, resolved.endpoint().to_string(), "{name}");
            assert_eq!("fake-api-key", &*resolved.api_key(), "{name}");
        }
    }

    #[test]
    fn a_single_destination_is_the_only_endpoint() {
        let destination = SingleDestination {
            url: "https://cluster-agent.example.com:5005".to_string(),
            api_key: "secret-token".to_string(),
            accepts_v3_metrics: false,
            resolution: EndpointResolution::Datadog,
        };
        let config = EndpointConfiguration::for_single_destination(&destination);

        assert_eq!(
            "https://cluster-agent.example.com:5005",
            config
                .build_primary_endpoint()
                .expect("endpoint should resolve")
                .configured_endpoint()
        );
        assert!(config
            .build_additional_endpoints()
            .expect("additional endpoints should resolve")
            .is_empty());
    }

    #[test]
    fn should_receive_payload_covers_all_documented_branches() {
        // Walks every branch enumerated in `should_receive_payload`'s doc comment:
        // - V2 series: accept if series V3 is disabled
        // - V2 sketches: accept if sketches V3 is disabled
        // - V3 series: accept if series V3 is enabled
        // - V3 sketches: accept if sketches V3 is enabled
        // - Non-metrics payloads (None): always accept
        let cases: [(&str, EndpointV3Settings, Option<MetricsPayloadInfo>, bool); 9] = [
            (
                "v2 series accepted when series v3 disabled",
                EndpointV3Settings::disabled(),
                Some(MetricsPayloadInfo::v2_series()),
                true,
            ),
            (
                "v2 series rejected when series v3 enabled",
                EndpointV3Settings {
                    use_v3_series: true,
                    ..EndpointV3Settings::disabled()
                },
                Some(MetricsPayloadInfo::v2_series()),
                false,
            ),
            (
                "v2 sketches accepted when sketches v3 disabled",
                EndpointV3Settings::disabled(),
                Some(MetricsPayloadInfo::v2_sketches()),
                true,
            ),
            (
                "v2 sketches rejected when sketches v3 enabled",
                EndpointV3Settings {
                    use_v3_sketches: true,
                    ..EndpointV3Settings::disabled()
                },
                Some(MetricsPayloadInfo::v2_sketches()),
                false,
            ),
            (
                "v3 series accepted when series v3 enabled",
                EndpointV3Settings {
                    use_v3_series: true,
                    ..EndpointV3Settings::disabled()
                },
                Some(MetricsPayloadInfo::v3_series()),
                true,
            ),
            (
                "v3 series rejected when series v3 disabled",
                EndpointV3Settings::disabled(),
                Some(MetricsPayloadInfo::v3_series()),
                false,
            ),
            (
                "v3 sketches accepted when sketches v3 enabled",
                EndpointV3Settings {
                    use_v3_sketches: true,
                    ..EndpointV3Settings::disabled()
                },
                Some(MetricsPayloadInfo::v3_sketches()),
                true,
            ),
            (
                "v3 sketches rejected when sketches v3 disabled",
                EndpointV3Settings::disabled(),
                Some(MetricsPayloadInfo::v3_sketches()),
                false,
            ),
            (
                "non-metrics payload always accepted",
                EndpointV3Settings {
                    use_v3_series: true,
                    use_v3_sketches: true,
                },
                None,
                true,
            ),
        ];

        for (name, settings, payload_info, expected) in cases {
            assert_eq!(settings.should_receive_payload(payload_info), expected, "{name}");
        }
    }

    fn v3_endpoint_config<'a>(endpoint: &'a ResolvedEndpoint, use_v3_api: &'a UseV3ApiConfig) -> V3EndpointConfig<'a> {
        V3EndpointConfig {
            configured_endpoint: endpoint.configured_endpoint(),
            use_v3_api,
            metrics_primary_v3_override: None,
            serializer_v3_sketches_endpoints: &[],
        }
    }

    /// Returns V3 routing with the given series settings, and V2 sketches.
    fn series_routing(series: &V3RoutingConfig) -> UseV3ApiConfig {
        UseV3ApiConfig {
            series: series.clone(),
            sketches: V3RoutingConfig::disabled(),
        }
    }

    /// Returns V3 routing with the given sketches settings, and V2 series.
    fn sketches_routing(enabled: V3Mode, endpoints: &[(&str, V3Mode)]) -> UseV3ApiConfig {
        UseV3ApiConfig {
            series: V3RoutingConfig::disabled(),
            sketches: V3RoutingConfig {
                enabled,
                endpoints: endpoints.iter().map(|(url, mode)| (url.to_string(), *mode)).collect(),
            },
        }
    }

    #[test]
    fn v3_sketches_follow_the_agent_decision_order() {
        // https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/serializer/metrics.go#L44-L68
        const DATADOG: &str = "https://app.datadoghq.com";
        const CUSTOM: &str = "https://custom.example.com";
        let listed = [CUSTOM.to_string()];
        let cases: [(&str, &str, UseV3ApiConfig, &[String], bool); 9] = [
            (
                "datadog_only, Datadog URL",
                DATADOG,
                sketches_routing(V3Mode::DatadogOnly, &[]),
                &[],
                true,
            ),
            (
                "datadog_only, other URL",
                CUSTOM,
                sketches_routing(V3Mode::DatadogOnly, &[]),
                &[],
                false,
            ),
            ("enabled", CUSTOM, sketches_routing(V3Mode::Enabled, &[]), &[], true),
            ("disabled", DATADOG, sketches_routing(V3Mode::Disabled, &[]), &[], false),
            (
                "the endpoint mode wins over enabled",
                DATADOG,
                sketches_routing(V3Mode::Enabled, &[(DATADOG, V3Mode::Disabled)]),
                &[],
                false,
            ),
            (
                "the endpoint mode wins over disabled",
                CUSTOM,
                sketches_routing(V3Mode::Disabled, &[(CUSTOM, V3Mode::Enabled)]),
                &[],
                true,
            ),
            (
                "datadog_only as an endpoint mode",
                CUSTOM,
                sketches_routing(V3Mode::Enabled, &[(CUSTOM, V3Mode::DatadogOnly)]),
                &[],
                false,
            ),
            (
                "the mode of another endpoint",
                CUSTOM,
                sketches_routing(V3Mode::Disabled, &[(DATADOG, V3Mode::Enabled)]),
                &[],
                false,
            ),
            (
                "the serializer list wins over the endpoint mode",
                CUSTOM,
                sketches_routing(V3Mode::Disabled, &[(CUSTOM, V3Mode::Disabled)]),
                &listed,
                true,
            ),
        ];

        for (name, raw, use_v3_api, serializer_v3_sketches_endpoints, expected) in cases {
            let resolved = ResolvedEndpoint::from_raw_endpoint(raw, "fake-api-key").expect("endpoint should resolve");
            let settings = EndpointV3Settings::from_v3_config(V3EndpointConfig {
                serializer_v3_sketches_endpoints,
                ..v3_endpoint_config(&resolved, &use_v3_api)
            });

            assert_eq!(settings.use_v3_sketches, expected, "{name}");
            assert!(!settings.use_v3_series, "{name}");
        }
    }

    #[test]
    fn opw_and_vector_never_get_v3_sketches() {
        const OPW: &str = "https://opw.example.com";
        let resolved = ResolvedEndpoint::from_raw_endpoint(OPW, "fake-api-key").expect("endpoint should resolve");
        let listed = [OPW.to_string()];
        let use_v3_api = sketches_routing(V3Mode::Enabled, &[(OPW, V3Mode::Enabled)]);

        for use_v3_series in [false, true] {
            let settings = EndpointV3Settings::from_v3_config(V3EndpointConfig {
                metrics_primary_v3_override: Some(use_v3_series),
                serializer_v3_sketches_endpoints: &listed,
                ..v3_endpoint_config(&resolved, &use_v3_api)
            });

            assert_eq!(settings.use_v3_series, use_v3_series);
            assert!(!settings.use_v3_sketches);
        }
    }

    #[test]
    fn agent_v3_default_enables_authoritative_v3() {
        let resolved = ResolvedEndpoint::from_raw_endpoint("https://app.datadoghq.com", "fake-api-key")
            .expect("endpoint should resolve");
        let series_config = agent_series_config();

        let settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&resolved, &series_routing(&series_config)));
        assert!(settings.use_v3_series);
    }

    #[test]
    fn agent_v3_endpoint_overrides_win_over_global_default() {
        let resolved = ResolvedEndpoint::from_raw_endpoint("https://app.datadoghq.com", "fake-api-key")
            .expect("endpoint should resolve");
        let mut series_config = agent_series_config();
        series_config
            .endpoints
            .insert(resolved.configured_endpoint().to_string(), V3Mode::Disabled);

        let settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&resolved, &series_routing(&series_config)));
        assert!(!settings.use_v3_series);

        series_config = V3RoutingConfig {
            enabled: V3Mode::Disabled,
            endpoints: HashMap::new(),
        };
        series_config
            .endpoints
            .insert(resolved.configured_endpoint().to_string(), V3Mode::Enabled);

        let settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&resolved, &series_routing(&series_config)));
        assert!(settings.use_v3_series);
    }

    #[test]
    fn agent_v3_datadog_only_matches_datadog_intake_urls() {
        let datadog = ResolvedEndpoint::from_raw_endpoint("https://app.datadoghq.com", "fake-api-key")
            .expect("endpoint should resolve");
        let custom = ResolvedEndpoint::from_raw_endpoint("https://example.com", "fake-api-key")
            .expect("endpoint should resolve");
        // A plain-HTTP intake with a port, such as the fake intake of a correctness case.
        let intake =
            ResolvedEndpoint::from_raw_endpoint("http://intake:2049", "fake-api-key").expect("endpoint should resolve");
        let series_config = V3RoutingConfig {
            enabled: V3Mode::DatadogOnly,
            endpoints: HashMap::new(),
        };

        let datadog_settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&datadog, &series_routing(&series_config)));
        let custom_settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&custom, &series_routing(&series_config)));
        let intake_settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&intake, &series_routing(&series_config)));

        assert!(datadog_settings.use_v3_series);
        assert!(!custom_settings.use_v3_series);
        assert!(!intake_settings.use_v3_series);
    }

    #[test]
    fn serializer_v3_sketches_endpoints_match_the_configured_endpoint_exactly() {
        // The Agent compares the list with the configured name of the resolver, as a string
        // (`pkg/serializer/metrics.go:53-55` at `92824ec3d3`).
        let series_config = V3RoutingConfig {
            enabled: V3Mode::Disabled,
            endpoints: HashMap::new(),
        };
        let listed = ["http://intake:2049".to_string()];
        let cases = [
            ("http://intake:2049", true),
            ("http://intake:2049/", false),
            ("http://intake:2050", false),
            ("http://other:2049", false),
        ];

        for (raw, expected) in cases {
            let resolved = ResolvedEndpoint::from_raw_endpoint(raw, "fake-api-key").expect("endpoint should resolve");
            let settings = EndpointV3Settings::from_v3_config(V3EndpointConfig {
                serializer_v3_sketches_endpoints: &listed,
                ..v3_endpoint_config(&resolved, &series_routing(&series_config))
            });

            assert_eq!(settings.use_v3_sketches, expected, "{raw}");
        }
    }

    #[test]
    fn v3_sketches_do_not_depend_on_the_series_mode() {
        let resolved =
            ResolvedEndpoint::from_raw_endpoint("http://intake:2049", "fake-api-key").expect("endpoint should resolve");
        let listed = ["http://intake:2049".to_string()];

        let series_enabled = V3RoutingConfig {
            enabled: V3Mode::Enabled,
            endpoints: HashMap::new(),
        };
        let settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&resolved, &series_routing(&series_enabled)));
        assert!(settings.use_v3_series);
        assert!(!settings.use_v3_sketches);

        let series_disabled = V3RoutingConfig {
            enabled: V3Mode::Disabled,
            endpoints: HashMap::new(),
        };
        let settings = EndpointV3Settings::from_v3_config(V3EndpointConfig {
            serializer_v3_sketches_endpoints: &listed,
            ..v3_endpoint_config(&resolved, &series_routing(&series_disabled))
        });
        assert!(!settings.use_v3_series);
        assert!(settings.use_v3_sketches);
    }

    #[test]
    fn agent_v3_datadog_only_config_viability_matches_core_agent_url_rules() {
        let mut series_config = V3RoutingConfig {
            enabled: V3Mode::Disabled,
            endpoints: HashMap::new(),
        };
        for endpoint in [
            "https://app.datadoghq.com",
            "https://APP.DATADOGHQ.COM",
            "https://app.datadoghq.com.:443",
            "https://app.us12.datadoghq.com",
            "https://app.apne1.datadoghq.com",
        ] {
            series_config.endpoints = HashMap::from([(endpoint.to_string(), V3Mode::DatadogOnly)]);
            assert!(series_v3_config_can_enable_v3(&series_config), "{endpoint}");
        }

        for endpoint in ["app.datadoghq.com", "app.datadoghq.com:443", "example.com"] {
            series_config.endpoints = HashMap::from([(endpoint.to_string(), V3Mode::DatadogOnly)]);
            assert!(!series_v3_config_can_enable_v3(&series_config), "{endpoint}");
        }
    }

    #[test]
    fn agent_v3_datadog_only_endpoint_override_rejects_schemeless_host_port() {
        let resolved = ResolvedEndpoint::from_raw_endpoint("app.datadoghq.com:443", "fake-api-key")
            .expect("endpoint should resolve");
        let mut series_config = V3RoutingConfig {
            enabled: V3Mode::Disabled,
            endpoints: HashMap::new(),
        };
        series_config
            .endpoints
            .insert(resolved.configured_endpoint().to_string(), V3Mode::DatadogOnly);

        let settings =
            EndpointV3Settings::from_v3_config(v3_endpoint_config(&resolved, &series_routing(&series_config)));

        assert!(!settings.use_v3_series);
    }

    #[test]
    fn metrics_primary_v3_uses_route_specific_override() {
        let resolved = ResolvedEndpoint::from_raw_endpoint("https://vector.example.com", "fake-api-key")
            .expect("endpoint should resolve");
        let series_config = agent_series_config();

        let settings = EndpointV3Settings::from_v3_config(V3EndpointConfig {
            metrics_primary_v3_override: Some(false),
            ..v3_endpoint_config(&resolved, &series_routing(&series_config))
        });
        assert!(!settings.use_v3_series);

        let settings = EndpointV3Settings::from_v3_config(V3EndpointConfig {
            metrics_primary_v3_override: Some(true),
            ..v3_endpoint_config(&resolved, &series_routing(&series_config))
        });
        assert!(settings.use_v3_series);
    }

    #[test]
    fn only_official_datadog_hosts_get_a_traces_authority() {
        let cases = [
            ("https://app.datadoghq.com", Some("trace.agent.datadoghq.com")),
            ("https://app.us5.datadoghq.com", Some("trace.agent.us5.datadoghq.com")),
            ("https://app.datadoghq.eu", Some("trace.agent.datadoghq.eu")),
            ("https://trace.agent.datadoghq.com", Some("trace.agent.datadoghq.com")),
            // Hosts the operator wrote are used as is, even when they contain the marker.
            ("https://foo.agent.corp.example", None),
            ("http://opw.agent.internal:8080", None),
            ("https://custom.example.com", None),
        ];

        for (raw, expected) in cases {
            let endpoint = ResolvedEndpoint::from_raw_endpoint(raw, "fake-api-key").expect("endpoint should resolve");
            assert_eq!(expected, endpoint.traces_authority().map(Authority::as_str), "{raw}");
        }
    }

    #[test]
    fn the_configured_endpoint_keeps_the_agent_endpoint_shape() {
        // The configured endpoint is matched against V3 endpoint lists, so it must stay in the shape
        // the Agent uses, before version prefixing.
        let config = EndpointConfiguration::new(String::new(), "https://app.datadoghq.com".to_string(), HashMap::new());

        assert_eq!(
            "https://app.datadoghq.com",
            config
                .build_primary_endpoint()
                .expect("endpoint should resolve")
                .configured_endpoint()
        );
    }
}
