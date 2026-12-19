use std::{
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use base64::Engine as _;
use hyper::header::HeaderValue;
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(try_from = "String")]
pub enum TargetAddress {
    /// TCP socket.
    ///
    /// Stored as a `host:port` string so that Docker network aliases (for example, `baseline:8125`)
    /// are resolved at connection time rather than at config-parse time.
    Tcp(String),

    /// UDP socket.
    ///
    /// Stored as a `host:port` string so that Docker network aliases (for example, `baseline:8125`)
    /// are resolved at connection time rather than at config-parse time.
    Udp(String),

    /// Unix Domain Socket in SOCK_DGRAM mode.
    UnixDatagram(PathBuf),

    /// Unix Domain Socket in SOCK_STREAM mode.
    Unix(PathBuf),

    /// gRPC endpoint with service/method path.
    Grpc(String),

    /// HTTP endpoint that each payload is `POST`ed to.
    ///
    /// Stored as the full URL (for example, `http://baseline:8126/v0.4/traces`) so that Docker network aliases are
    /// resolved at connection time rather than at config-parse time.
    Http(String),
}

impl TargetAddress {
    /// Returns the name of the transport this address uses.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Tcp(_) => "tcp",
            Self::Udp(_) => "udp",
            Self::UnixDatagram(_) => "unixgram",
            Self::Unix(_) => "unix",
            Self::Grpc(_) => "grpc",
            Self::Http(_) => "http",
        }
    }
}

impl TryFrom<String> for TargetAddress {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        // Try to parse the value as a URI first, where the scheme indicates the socket type.
        if let Some((scheme, addr_data)) = value.split_once("://") {
            match scheme {
                "tcp" => {
                    // Validate that the address looks like host:port without forcing DNS
                    // resolution at parse time. Docker network aliases such as `baseline:8125`
                    // are only resolvable inside the container network, not on the host.
                    if addr_data.contains(':') {
                        Ok(Self::Tcp(addr_data.to_string()))
                    } else {
                        Err(format!("invalid TCP address '{}': expected host:port", addr_data))
                    }
                }
                "udp" => {
                    // Same rationale as TCP above.
                    if addr_data.contains(':') {
                        Ok(Self::Udp(addr_data.to_string()))
                    } else {
                        Err(format!("invalid UDP address '{}': expected host:port", addr_data))
                    }
                }
                "unixgram" => Ok(Self::UnixDatagram(PathBuf::from(addr_data))),
                "unix" => Ok(Self::Unix(PathBuf::from(addr_data))),
                "grpc" => Ok(Self::Grpc(addr_data.to_string())),
                "http" => {
                    // Validate the URL shape only; the host is resolved when sending, for the same reason as TCP.
                    let uri = value
                        .parse::<hyper::Uri>()
                        .map_err(|e| format!("invalid HTTP address '{}': {}", value, e))?;
                    if uri.authority().is_some() {
                        Ok(Self::Http(value))
                    } else {
                        Err(format!(
                            "invalid HTTP address '{}': expected http://host:port/path",
                            value
                        ))
                    }
                }
                _ => Err(format!("invalid scheme '{}' for target address '{}'", scheme, value)),
            }
        } else {
            Err(format!("invalid target address '{}': missing scheme", value))
        }
    }
}

#[derive(Clone, Deserialize)]
pub enum Payload {
    /// DogStatsD-encoded metrics.
    #[serde(rename = "dogstatsd")]
    DogStatsD(Box<lading_payload::dogstatsd::Config>),

    /// Static UTF-8 payload bytes embedded directly in the config.
    #[serde(rename = "static")]
    Static(String),

    /// Static payload bytes embedded directly in the config as base64.
    #[serde(rename = "static_base64")]
    StaticBase64(String),

    /// OpenTelemetry-encoded metrics.
    #[serde(rename = "opentelemetry_metrics")]
    OpenTelemetryMetrics(lading_payload::opentelemetry::metric::Config),

    /// OpenTelemetry-encoded traces.
    #[serde(rename = "opentelemetry_traces")]
    OpenTelemetryTraces(lading_payload::opentelemetry::trace::Config),

    /// OpenTelemetry-encoded logs.
    #[serde(rename = "opentelemetry_logs")]
    OpenTelemetryLogs(lading_payload::opentelemetry::log::Config),

    /// Datadog trace-agent traces (for example, v0.4 MessagePack), as sent by Datadog tracing libraries.
    ///
    /// The lading generator configuration is keyed by its format: `v0.1`, `v0.4`, `v0.4_json`, `v0.5`, `v0.7` or
    /// `v1.0`.
    #[serde(rename = "datadog_traces")]
    DatadogTraces(lading_payload::trace_agent::Config),
}

impl Payload {
    /// Returns the name of the payload type.
    pub fn name(&self) -> &'static str {
        match self {
            Self::DogStatsD(_) => "DogStatsD",
            Self::Static(_) => "Static",
            Self::StaticBase64(_) => "Static Base64",
            Self::OpenTelemetryMetrics(_) => "OpenTelemetry Metrics",
            Self::OpenTelemetryTraces(_) => "OpenTelemetry Traces",
            Self::OpenTelemetryLogs(_) => "OpenTelemetry Logs",
            Self::DatadogTraces(_) => "Datadog Traces",
        }
    }

    /// Returns the headers to send along with each payload when the target is HTTP.
    ///
    /// The first header is always `Content-Type`.
    pub fn http_headers(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            // OTLP/HTTP receivers reject protobuf bodies that are not labeled as such.
            Self::OpenTelemetryMetrics(_) | Self::OpenTelemetryTraces(_) | Self::OpenTelemetryLogs(_) => {
                &[("content-type", "application/x-protobuf")]
            }
            // Mimic a tracing library: the trace-agent reads the tracer's language and version from these headers.
            Self::DatadogTraces(config) => match config.content_type() {
                "application/json" => &[
                    ("content-type", "application/json"),
                    ("datadog-meta-lang", "millstone"),
                    ("datadog-meta-tracer-version", "0.1.0"),
                ],
                _ => &[
                    ("content-type", "application/msgpack"),
                    ("datadog-meta-lang", "millstone"),
                    ("datadog-meta-tracer-version", "0.1.0"),
                ],
            },
            _ => &[("content-type", "application/octet-stream")],
        }
    }
}

#[derive(Clone, Deserialize)]
pub struct CorpusBlueprint {
    /// The number of payloads to generate.
    pub size: NonZeroUsize,

    /// The payload configuration.
    pub payload: Payload,
}

impl CorpusBlueprint {
    /// Validates the corpus configuration, ensuring that all settings are valid for generating payloads.
    pub fn validate(&self) -> Result<(), GenericError> {
        match &self.payload {
            Payload::DogStatsD(config) => config
                .valid()
                .map_err(|e| generic_error!("Invalid DogStatsD payload configuration: {}", e)),
            Payload::Static(payload) => {
                if payload.is_empty() {
                    Err(generic_error!("Invalid static payload: payload must not be empty"))
                } else {
                    Ok(())
                }
            }
            Payload::StaticBase64(payload) => {
                if payload.is_empty() {
                    Err(generic_error!(
                        "Invalid static_base64 payload: payload must not be empty"
                    ))
                } else {
                    base64::engine::general_purpose::STANDARD
                        .decode(payload.trim())
                        .map(|_| ())
                        .map_err(|e| generic_error!("Invalid static_base64 payload: {}", e))
                }
            }
            Payload::OpenTelemetryMetrics(config) => config
                .valid()
                .map_err(|e| generic_error!("Invalid OpenTelemetry Metrics payload configuration: {}", e)),
            Payload::OpenTelemetryTraces(_) => Ok(()),
            Payload::OpenTelemetryLogs(config) => config
                .valid()
                .map_err(|e| generic_error!("Invalid OpenTelemetry Logs payload configuration: {}", e)),
            Payload::DatadogTraces(config) => config
                .valid()
                .map_err(|e| generic_error!("Invalid Datadog Traces payload configuration: {}", e)),
        }
    }
}

#[derive(Deserialize)]
pub struct Config {
    /// A fixed source of entropy for the random number generator (RNG) that's used to generated payloads to send to
    /// the configured target.
    ///
    /// When the same configuration is used multiple times, with an identical seed, the same exact payloads will be
    /// generated no matter how many times the application is run.
    pub seed: [u8; 32],

    /// Width of the target's aggregation buckets, in seconds.
    ///
    /// In some cases, correctness of certain metric types can only be asserted if they're all present within a single
    /// aggregation bucket, as the way they're emitted makes it impossible to compensate for after the fact. When this
    /// value is set, Millstone will delay sending payloads until crossing over the next aggregation bucket boundary,
    /// which is calculated by taking the modulo of the current time using this value.
    ///
    /// For example, when this value is set to 10, and the current time is 14, the result of `14 % 10` is 4, which means
    /// Millstone would wait 6 seconds, until the current time was 20 (20 % 10 == 0) before starting to send.
    pub aggregation_bucket_width_secs: Option<u64>,

    /// Delay before sending the first payload, in seconds, counted from when the target is ready.
    ///
    /// An HTTP target is ready once it answers with anything other than a server error, so a proxy only is once its
    /// upstream is up. The delay is useful when the target accepts payloads before it has finished starting up: for
    /// example, the trace-agent's tagger connects to the Core Agent after the trace-agent starts listening, and the
    /// trace-agent sends payloads that arrive before then without container tags. Applied before aligning to an aggregation bucket, so that
    /// alignment still holds.
    ///
    /// Defaults to `0` (no delay).
    #[serde(default)]
    pub start_delay_secs: u64,

    /// The target to send payloads to.
    pub target: TargetAddress,

    /// HTTP request path to `POST` each payload to over a `unix://` target.
    ///
    /// When set, the socket is spoken to as an HTTP/1.1 server (for example, the trace-agent's `apm.socket`) instead of
    /// written to as a raw stream. Only valid with a `unix://` target, and must start with `/`.
    #[serde(default)]
    pub http_path: Option<String>,

    /// `Content-Type` to send with each payload over an HTTP target, instead of the one the payload type implies.
    ///
    /// Needed for payloads that millstone can't tell the encoding of, such as OTLP bytes in a `static_base64`
    /// payload. Only valid with an HTTP target.
    #[serde(default)]
    pub content_type: Option<String>,

    /// Output volume.
    ///
    /// This controls the number of payloads to send. If this number is larger than the corpus size, then the entire
    /// corpus will be sent multiple times, repeatedly cycling through it, until the target volume is reached.
    pub volume: NonZeroUsize,

    /// Delay between individual payload sends, in microseconds.
    ///
    /// When set to a nonzero value, millstone sleeps for this many microseconds after each send. This is
    /// primarily useful for UDP targets, where the kernel socket receive buffer is small (typically ~208 KiB
    /// on Linux) and a zero-delay blast of payloads will overflow the buffer and cause packet loss before the
    /// receiver has a chance to drain it.
    ///
    /// For example, a value of `500` (500 µs) limits the send rate to ~2,000 payloads/s, which is well within
    /// what a DogStatsD agent can drain. At 8 KiB per payload, that's ~16 MB/s—low enough that the 208 KiB
    /// buffer never accumulates more than a handful of packets at any moment, and all 10,000 payloads are
    /// delivered in ~5 seconds—well within a single 10-second aggregation bucket.
    ///
    /// Defaults to `0` (no delay).
    #[serde(default)]
    pub send_delay_us: u64,

    /// Number of payloads to send over a connection before closing it.
    ///
    /// After the connection sends this many payloads, it closes, and the next payload opens a new connection. The
    /// payload is written as soon as the new connection opens. A value of `1` gives each payload its own connection,
    /// which exercises how the target handles data that arrives at the same time as it accepts a connection: for
    /// example, whether it attaches the sender's credentials to the first bytes of a Unix stream connection. Only valid
    /// with a raw `unix://` target, without `http_path`.
    ///
    /// Defaults to unset, which sends every payload over one connection.
    #[serde(default)]
    pub reconnect_after_payloads: Option<NonZeroUsize>,

    /// Corpus blueprint.
    ///
    /// This controls how payloads are generated, including the type of payload to generate and how many payloads to
    /// generate.
    pub corpus: CorpusBlueprint,
}

impl Config {
    /// Attempts to load a serialized `Config` from the given file path.
    ///
    /// # Errors
    ///
    /// If an error occurs while reading the file, or deserializing the configuration data, it will be returned.
    pub fn try_from_file<P>(config_path: P) -> Result<Self, GenericError>
    where
        P: AsRef<Path>,
    {
        let config_path = config_path.as_ref();
        let config_file_raw =
            std::fs::read_to_string(config_path).error_context("Failed to read configuration file.")?;
        let config: Self =
            serde_saphyr::from_str(&config_file_raw).error_context("Failed to parse configuration file.")?;
        config.validate()?;

        Ok(config)
    }

    /// Validates settings that depend on each other.
    ///
    /// # Errors
    ///
    /// If `http_path` is set without a `unix://` target, or doesn't start with `/`, an error is returned. The same
    /// goes for a `content_type` that isn't a valid header value, or that is set without an HTTP target, and for
    /// `reconnect_after_payloads` with any target other than a raw `unix://` target.
    pub fn validate(&self) -> Result<(), GenericError> {
        if let Some(http_path) = &self.http_path {
            if !matches!(self.target, TargetAddress::Unix(_)) {
                return Err(generic_error!(
                    "`http_path` is only supported with a `unix://` target, not a `{}://` target.",
                    self.target.kind()
                ));
            }
            if !http_path.starts_with('/') {
                return Err(generic_error!("`http_path` must start with '/', got '{}'.", http_path));
            }
        }

        if self.reconnect_after_payloads.is_some() && self.target_kind() != "unix" {
            return Err(generic_error!(
                "`reconnect_after_payloads` is only supported with a raw `unix://` target, not a `{}` target.",
                self.target_kind()
            ));
        }

        if let Some(content_type) = &self.content_type {
            if !matches!(self.target_kind(), "http" | "http+unix") {
                return Err(generic_error!(
                    "`content_type` is only supported with an HTTP target, not a `{}://` target.",
                    self.target.kind()
                ));
            }
            HeaderValue::from_str(content_type)
                .with_error_context(|| format!("`content_type` '{}' is not a valid header value.", content_type))?;
        }

        Ok(())
    }

    /// Returns the headers to send along with each payload when the target is HTTP.
    ///
    /// These are the payload type's headers, with `Content-Type` replaced by `content_type` when that is set.
    pub fn http_headers(&self) -> Vec<(String, String)> {
        self.corpus
            .payload
            .http_headers()
            .iter()
            .map(|&(name, value)| {
                let value = match &self.content_type {
                    Some(content_type) if name == "content-type" => content_type.as_str(),
                    _ => value,
                };
                (name.to_string(), value.to_string())
            })
            .collect()
    }

    /// Returns the name of the transport payloads are sent over.
    pub fn target_kind(&self) -> &'static str {
        match (&self.target, &self.http_path) {
            (TargetAddress::Unix(_), Some(_)) => "http+unix",
            (target, _) => target.kind(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn collect_millstone_configs(dir: &Path, configs: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_millstone_configs(&path, configs);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("millstone") && name.ends_with(".yaml"))
            {
                configs.push(path);
            }
        }
    }

    /// Target addresses of every kind panoramic delivers to millstone, one of which each reference stands for.
    const ADDRESSES: [&str; 5] = [
        "unixgram:///panoramic/reference.sock",
        "unix:///panoramic/reference.sock",
        "udp://reference:1",
        "http://reference:1",
        "grpc://reference:1",
    ];

    /// `text` with each `{{ ... }}` reference, which panoramic fills when it places the file as a template, replaced
    /// by `address`.
    fn filled(text: &str, address: &str) -> String {
        let mut filled = String::new();
        let mut rest = text;
        while let Some((before, after)) = rest.split_once("{{") {
            let (_, after) = after.split_once("}}").expect("a reference ends with }}");
            filled.push_str(before);
            filled.push_str(address);
            rest = after;
        }
        filled.push_str(rest);
        filled
    }

    #[test]
    fn every_test_case_config_parses() {
        let test_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../test");
        let mut configs = Vec::new();
        collect_millstone_configs(&test_dir, &mut configs);
        assert!(
            !configs.is_empty(),
            "no millstone configs found under {}",
            test_dir.display()
        );

        for path in configs {
            let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e:?}", path.display()));
            // Best effort: a config passes when any one address validates. Which scheme a reference resolves to is the
            // harness's to know, not this test's, so a reference filled with the wrong scheme still passes here. A
            // config without references parses the same with every address.
            let errors: Vec<String> = ADDRESSES
                .iter()
                .map(|address| {
                    let config: Config =
                        serde_saphyr::from_str(&filled(&text, address)).map_err(|e| format!("{e:?}"))?;
                    config.validate().map_err(|e| format!("{e:?}"))?;
                    config.corpus.validate().map_err(|e| format!("{e:?}"))
                })
                .filter_map(Result::err)
                .collect();
            assert!(
                errors.len() < ADDRESSES.len(),
                "{}: {}",
                path.display(),
                errors.join("; ")
            );
        }
    }

    #[test]
    fn parses_an_http_target() {
        let target = TargetAddress::try_from("http://baseline:8126/v0.4/traces".to_string()).unwrap();

        assert!(matches!(&target, TargetAddress::Http(url) if url == "http://baseline:8126/v0.4/traces"));
        assert_eq!(target.kind(), "http");
    }

    #[test]
    fn rejects_an_http_target_without_a_host() {
        assert!(TargetAddress::try_from("http:///v0.4/traces".to_string()).is_err());
    }

    #[test]
    fn parses_a_datadog_traces_corpus() {
        let config: Config = serde_saphyr::from_str(
            r#"
seed: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
target: "http://baseline:8126/v0.4/traces"
volume: 10
corpus:
  size: 10
  payload:
    datadog_traces:
      v0.4:
        contexts:
          inclusive: { min: 1, max: 2 }
"#,
        )
        .unwrap();

        assert!(matches!(config.corpus.payload, Payload::DatadogTraces(_)));
        assert_eq!(
            config.corpus.payload.http_headers()[0],
            ("content-type", "application/msgpack")
        );
        config.corpus.validate().unwrap();
    }

    fn datadog_traces_config(generator: &str) -> Config {
        serde_saphyr::from_str(&format!(
            r#"
seed: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
target: "http://baseline:8126/v0.4/traces"
volume: 10
corpus:
  size: 10
  payload:
    datadog_traces:
      {generator}: {{}}
"#
        ))
        .unwrap()
    }

    #[test]
    fn parses_every_tracer_datadog_traces_format() {
        for (generator, content_type) in [
            ("v0.1", "application/json"),
            ("v0.4", "application/msgpack"),
            ("v0.4_json", "application/json"),
            ("v0.5", "application/msgpack"),
            ("v0.7", "application/msgpack"),
        ] {
            let config = datadog_traces_config(generator);
            config.corpus.validate().unwrap();
            assert_eq!(
                config.corpus.payload.http_headers()[0],
                ("content-type", content_type),
                "{generator}"
            );
        }
    }

    fn config_with_target(target: &str, http_path: Option<&str>) -> Config {
        config_with_target_and_content_type(target, http_path, None)
    }

    fn config_with_target_and_content_type(
        target: &str, http_path: Option<&str>, content_type: Option<&str>,
    ) -> Config {
        let http_path = http_path
            .map(|path| format!("http_path: \"{path}\"\n"))
            .unwrap_or_default();
        let content_type = content_type
            .map(|content_type| format!("content_type: \"{content_type}\"\n"))
            .unwrap_or_default();
        serde_saphyr::from_str(&format!(
            r#"
seed: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
target: "{target}"
{http_path}{content_type}volume: 10
corpus:
  size: 10
  payload:
    static: "payload"
"#
        ))
        .unwrap()
    }

    #[test]
    fn parses_an_http_over_unix_target() {
        let config = config_with_target("unix:///tmp/apm.socket", Some("/v0.4/traces"));

        config.validate().unwrap();
        assert_eq!(config.http_path.as_deref(), Some("/v0.4/traces"));
        assert_eq!(config.target_kind(), "http+unix");
    }

    #[test]
    fn unix_target_without_http_path_stays_a_raw_stream() {
        let config = config_with_target("unix:///tmp/metrics.sock", None);

        config.validate().unwrap();
        assert_eq!(config.target_kind(), "unix");
    }

    #[test]
    fn rejects_http_path_without_a_unix_target() {
        for target in [
            "tcp://baseline:8126",
            "http://baseline:8126/v0.4/traces",
            "unixgram:///tmp/dsd.sock",
        ] {
            let config = config_with_target(target, Some("/v0.4/traces"));
            assert!(
                config.validate().is_err(),
                "`http_path` should be rejected for '{target}'"
            );
        }
    }

    #[test]
    fn rejects_a_relative_http_path() {
        let config = config_with_target("unix:///tmp/apm.socket", Some("v0.4/traces"));

        assert!(config.validate().is_err());
    }

    #[test]
    fn http_headers_default_to_the_payload_type() {
        let config = config_with_target("http://baseline:8126/v1/metrics", None);

        assert_eq!(
            config.http_headers(),
            [("content-type".to_string(), "application/octet-stream".to_string())]
        );
    }

    #[test]
    fn content_type_replaces_the_payload_type_default() {
        let config = config_with_target_and_content_type(
            "http://baseline:4318/v1/metrics",
            None,
            Some("application/x-protobuf"),
        );

        config.validate().unwrap();
        assert_eq!(
            config.http_headers(),
            [("content-type".to_string(), "application/x-protobuf".to_string())]
        );
    }

    #[test]
    fn content_type_keeps_the_other_headers_of_the_payload_type() {
        let mut config =
            config_with_target_and_content_type("http://baseline:8126/v0.4/traces", None, Some("text/plain"));
        config.corpus.payload = Payload::DatadogTraces(Default::default());

        let headers = config.http_headers();

        assert_eq!(headers[0], ("content-type".to_string(), "text/plain".to_string()));
        assert!(headers.contains(&("datadog-meta-lang".to_string(), "millstone".to_string())));
    }

    #[test]
    fn accepts_a_content_type_with_an_http_over_unix_target() {
        let config =
            config_with_target_and_content_type("unix:///tmp/apm.socket", Some("/v1/traces"), Some("text/plain"));

        config.validate().unwrap();
    }

    #[test]
    fn rejects_a_content_type_without_an_http_target() {
        for target in [
            "tcp://baseline:8126",
            "unix:///tmp/metrics.sock",
            "unixgram:///tmp/dsd.sock",
            "grpc://baseline:4317/test.Service/Call",
        ] {
            let config = config_with_target_and_content_type(target, None, Some("application/x-protobuf"));
            assert!(
                config.validate().is_err(),
                "`content_type` should be rejected for '{target}'"
            );
        }
    }

    #[test]
    fn accepts_reconnect_after_payloads_with_a_raw_unix_target() {
        let mut config = config_with_target("unix:///tmp/metrics.sock", None);
        config.reconnect_after_payloads = NonZeroUsize::new(1);

        config.validate().unwrap();
    }

    #[test]
    fn rejects_reconnect_after_payloads_without_a_raw_unix_target() {
        for (target, http_path) in [
            ("tcp://baseline:8126", None),
            ("unixgram:///tmp/dsd.sock", None),
            ("unix:///tmp/apm.socket", Some("/v0.4/traces")),
        ] {
            let mut config = config_with_target(target, http_path);
            config.reconnect_after_payloads = NonZeroUsize::new(1);
            assert!(
                config.validate().is_err(),
                "`reconnect_after_payloads` should be rejected for '{target}' with `http_path` {http_path:?}"
            );
        }
    }

    #[test]
    fn rejects_a_content_type_that_is_not_a_header_value() {
        let config =
            config_with_target_and_content_type("http://baseline:4318/v1/metrics", None, Some(r"text/plain\n"));

        assert!(config.validate().is_err());
    }
}
