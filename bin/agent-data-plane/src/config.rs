use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use agent_data_plane_config::{domains::otlp, ConfigValue, SalukiConfiguration};
use datadog_agent_commons::ipc::config::{IpcAuthConfiguration, RemoteAgentClientConfiguration};
use datadog_agent_config::classifier::Pipeline;
use datadog_agent_runtime::env::{HostSettings, WorkloadSettings};
use saluki_components::sources::{listener_reached_by, OtlpProxyDestinations, OtlpRoute, OtlpRoutes};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_io::net::ListenAddress;

use crate::component_inputs::{otlp_proxy_destinations, otlp_receiver};

/// General data plane configuration.
///
/// This wrapper provides orchestration-level accessors and pipeline decisions over the typed configuration. It lives
/// during bootstrap and topology construction and is then discarded.
#[derive(Clone, Debug)]
pub struct DataPlaneConfiguration<'a> {
    config: &'a SalukiConfiguration,
}

/// The OTLP signals that ADP accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OtlpSignals {
    /// Whether OTLP metrics are accepted.
    pub metrics: bool,

    /// Whether OTLP logs are accepted.
    pub logs: bool,

    /// Whether OTLP traces are accepted.
    pub traces: bool,
}

/// Translates typed IPC settings into client configuration.
pub(crate) fn remote_agent_client_configuration(
    config: &SalukiConfiguration,
) -> Result<RemoteAgentClientConfiguration, GenericError> {
    let ipc = &config.control.ipc;
    let auth = DataPlaneConfiguration::from_configuration(config).ipc_auth_configuration();
    RemoteAgentClientConfiguration::from_parts(
        &ipc.cmd_host,
        ipc.cmd_port,
        auth,
        ipc.grpc_max_message_size,
        &ipc.vsock_addr,
    )
    .error_context(
        "Invalid Datadog Agent IPC configuration. Check `cmd_host` (or the deprecated `ipc_address`) and `vsock_addr`.",
    )
}

/// Translates the typed workload settings into the workload provider's settings.
///
/// Paths are only carried over when they were set explicitly, so that defaulted values select automatic detection.
pub(crate) fn workload_settings(config: &SalukiConfiguration) -> WorkloadSettings {
    let environment = &config.shared.environment;

    let mut settings = WorkloadSettings::new(config.control.ipc.remote_agent_string_interner_size_bytes);
    settings.containerd_socket_path = explicit(&environment.containerd.socket_path);
    settings.containerd_connection_timeout = environment.containerd.connection_timeout;
    settings.containerd_query_timeout = environment.containerd.query_timeout;
    settings.proc_root = explicit(&environment.container_roots.proc_root);
    settings.cgroup_root = explicit(&environment.container_roots.cgroup_root);
    settings
}

/// Translates the typed hostname into the host provider's settings.
///
/// The hostname is only carried over when it was set explicitly.
pub(crate) fn host_settings(config: &SalukiConfiguration) -> HostSettings {
    let mut settings = HostSettings::default();
    settings.hostname = explicit(&config.shared.environment.hostname);
    settings
}

fn explicit<T: Clone>(value: &ConfigValue<T>) -> Option<T> {
    value.is_explicit().then(|| value.value.clone())
}

impl<'a> DataPlaneConfiguration<'a> {
    /// Creates a new `DataPlaneConfiguration` instance from the given configuration.
    pub fn from_configuration(config: &'a SalukiConfiguration) -> Self {
        Self { config }
    }

    /// Builds the resolved Agent IPC authentication configuration.
    pub(crate) fn ipc_auth_configuration(&self) -> IpcAuthConfiguration {
        IpcAuthConfiguration::new(
            self.config.control.ipc.auth_token_file_path.clone(),
            self.config.control.ipc.ipc_cert_file_path.clone(),
        )
    }

    /// Returns `true` if the data plane is enabled.
    pub const fn enabled(&self) -> bool {
        self.config.control.enabled
    }

    /// Returns `true` if the data plane is running in standalone mode.
    pub const fn standalone_mode(&self) -> bool {
        self.config.control.standalone_mode
    }

    /// Returns the topology shutdown timeout.
    ///
    /// This is `data_plane.stop_timeout` when it is set explicitly. Otherwise, it is
    /// `aggregator_stop_timeout + forwarder_stop_timeout`, but never less than 10 seconds. See
    /// [`SalukiConfiguration::stop_timeout`].
    pub fn stop_timeout(&self) -> Duration {
        self.config.stop_timeout()
    }

    /// Resolves the API listen address.
    ///
    /// This is also referred to as the "unprivileged" API.
    ///
    /// # Errors
    ///
    /// Returns an error if the configured value is not a valid listen address.
    pub fn api_listen_address(&self) -> Result<ListenAddress, GenericError> {
        ListenAddress::try_from(self.config.control.api_listen_address.as_str())
            .map_err(|e| generic_error!("Invalid listen address for `data_plane.api_listen_address`: {}", e))
    }

    /// Resolves the secure, or privileged, API listen address.
    ///
    /// Every HTTP and gRPC client must present the exact configured Agent IPC certificate during the TLS handshake.
    ///
    /// # Errors
    ///
    /// Returns an error if the configured value is not a valid listen address.
    pub fn secure_api_listen_address(&self) -> Result<ListenAddress, GenericError> {
        ListenAddress::try_from(self.config.control.secure_api_listen_address.as_str()).map_err(|e| {
            generic_error!(
                "Invalid listen address for `data_plane.secure_api_listen_address`: {}",
                e
            )
        })
    }

    /// Returns `true` if Checks is enabled.
    pub const fn checks_enabled(&self) -> bool {
        self.config.control.checks
    }

    /// Returns `true` if DogStatsD is enabled.
    pub const fn dogstatsd_enabled(&self) -> bool {
        self.config.control.dogstatsd
    }

    /// Returns `true` if the experimental single-region programmable metrics engine is enabled.
    ///
    /// The engine needs the `programmable-metrics` build feature. Without it, this always returns `false`.
    pub const fn programmable_metrics_enabled(&self) -> bool {
        cfg!(feature = "programmable-metrics") && self.config.control.programmable_metrics
    }

    /// Returns `true` if the OTLP pipeline is enabled but no OTLP signal (metrics, logs, or traces) is accepted.
    ///
    /// Like the Agent, ADP then runs without OTLP ingest instead of failing startup. It is `false` when receiver TLS
    /// or a disabled logs agent blocks OTLP ingest, so a blocked pipeline gets one error.
    pub const fn otlp_enabled_without_signals(&self) -> bool {
        self.config.control.otlp
            && !self.otlp_tls_blocked()
            && !self.otlp_logs_agent_blocked()
            && !self.otlp_signals_enabled()
    }

    /// Returns `true` if OTLP is enabled and any proxy flag is set, even for a signal that isn't accepted.
    ///
    /// The flags select OTLP proxy mode, in which the Agent moves its OTLP receiver to the endpoints that ADP proxies
    /// to. ADP proxies a signal only when it accepts it and the signal's own flag is set: see [`OtlpPlan`].
    pub const fn otlp_proxy_mode(&self) -> bool {
        self.config.control.otlp && self.config.domains.otlp.proxy.enabled()
    }

    /// Returns `true` if ADP is in OTLP proxy mode and a receiver sets `tls`.
    ///
    /// A proxy flag counts even for a disabled signal, as in the Agent.
    ///
    /// ADP rejects TLS here because the Agent and ADP can't easily use the same customer TLS configuration to set up
    /// both sides. ADP reads the canonical configuration locations to set up its own listener, which would leave the
    /// Agent listening for the proxied signals in plaintext. That would violate the customer's intended security
    /// configuration, so ADP rejects a configuration that asks for TLS.
    const fn otlp_tls_blocked(&self) -> bool {
        let receiver = &self.config.domains.otlp.receiver;
        self.otlp_proxy_mode() && (receiver.grpc.tls_configured || receiver.http.tls_configured)
    }

    /// Returns `true` if OTLP logs are enabled but the logs agent isn't.
    ///
    /// Like the Agent, ADP then starts no OTLP receiver at all, so OTLP metrics and traces stop too. The Agent checks
    /// this after its receiver TLS check, so this is `false` when receiver TLS blocks OTLP ingest.
    const fn otlp_logs_agent_blocked(&self) -> bool {
        self.config.control.otlp
            && !self.otlp_tls_blocked()
            && self.config.domains.otlp.receiver.logs_enabled
            && !self.config.control.logs_enabled
    }

    /// Returns `true` if OTLP logs are enabled but `otlp_config.logs.batch` is invalid.
    ///
    /// Like the Agent, whose OTLP pipeline then fails to start, ADP then starts no OTLP receiver at all, so OTLP metrics
    /// and traces stop too. The Agent checks this when its pipeline starts, after the checks of its configuration, so
    /// this is `false` when another block applies.
    const fn otlp_logs_batch_blocked(&self) -> bool {
        self.config.control.otlp
            && !self.otlp_tls_blocked()
            && !self.otlp_logs_agent_blocked()
            && !self.otlp_without_endpoints()
            && self.config.domains.otlp.receiver.logs_enabled
            && self.config.domains.otlp.logs.batch.is_err()
    }

    /// Returns `true` if ADP accepts an OTLP signal, but the gRPC and HTTP receiver endpoints are both empty.
    ///
    /// It is `false` when receiver TLS or a disabled logs agent blocks OTLP ingest, or no signal is accepted, so ADP
    /// logs one error.
    const fn otlp_without_endpoints(&self) -> bool {
        let receiver = &self.config.domains.otlp.receiver;
        self.config.control.otlp
            && !self.otlp_tls_blocked()
            && !self.otlp_logs_agent_blocked()
            && self.otlp_signals_enabled()
            && receiver.grpc.endpoint.is_empty()
            && receiver.http.endpoint.is_empty()
    }

    /// Returns the OTLP signals that the configuration enables, before [`OtlpPlan`] applies the blocks that stop all
    /// OTLP ingest.
    ///
    /// Like the Agent, ADP only accepts a signal whose pipeline it builds, and doesn't serve the others at all.
    /// Metrics and traces follow `otlp_config.metrics.enabled` and `otlp_config.traces.enabled`. Traces also need
    /// `apm_config.enabled` or `apm_config.error_tracking_standalone.enabled`. Logs also need the logs agent,
    /// `logs_enabled`. A block can still disable every signal: for example, OTLP logs enabled without the
    /// logs agent block OTLP ingest, metrics and traces included. See [`OtlpBlock::LogsAgentDisabled`].
    pub const fn otlp_signals(&self) -> OtlpSignals {
        let otlp = &self.config.domains.otlp;
        OtlpSignals {
            metrics: otlp.receiver.metrics_enabled,
            logs: otlp.receiver.logs_enabled && self.config.control.logs_enabled,
            traces: otlp.traces.enabled && self.config.domains.traces.enabled(),
        }
    }

    /// Returns `true` if ADP accepts at least one OTLP signal.
    const fn otlp_signals_enabled(&self) -> bool {
        let signals = self.otlp_signals();
        signals.metrics || signals.logs || signals.traces
    }

    /// Returns `true` if the experimental APM source runs.
    ///
    /// The source feeds the traces pipeline, so it needs `data_plane.experimental.apm.enabled` and the traces switch:
    /// `apm_config.enabled` or `apm_config.error_tracking_standalone.enabled`. Without the switch, ADP binds no receiver
    /// port and subscribes to no APM Remote Configuration products.
    pub const fn apm_enabled(&self) -> bool {
        self.config.control.apm && self.config.domains.traces.enabled()
    }

    /// Returns `true` if any data pipelines are enabled.
    pub const fn data_pipelines_enabled(&self, otlp: &OtlpPlan) -> bool {
        self.checks_enabled() || self.dogstatsd_enabled() || otlp.enabled() || self.apm_enabled()
    }

    /// Returns `true` if the metrics pipeline is required.
    ///
    /// Connected topologies need this pipeline whenever they have a data pipeline so the liveness metric can be
    /// enriched and forwarded, including when the only data pipeline is an OTLP proxy. The trace sampler reports its
    /// sampling telemetry as metric events, so a running traces pipeline also requires this one. Standalone mode
    /// only creates the pipeline for data sources that use it directly.
    pub const fn metrics_pipeline_required(&self, otlp: &OtlpPlan) -> bool {
        self.checks_enabled()
            || self.dogstatsd_enabled()
            || matches!(otlp.routes.metrics, OtlpRoute::Internal)
            || (!self.standalone_mode() && self.data_pipelines_enabled(otlp))
            || self.traces_pipeline_required(otlp)
    }

    /// Returns `true` if the logs pipeline is required.
    ///
    /// This indicates that the "baseline" logs pipeline (encoding, forwarding) is required by higher-level data
    /// pipelines, such as Checks or OTLP. It also decides whether the classifier's `logs` pipeline is active, so the
    /// startup compatibility check follows the topology.
    pub const fn logs_pipeline_required(&self, otlp: &OtlpPlan) -> bool {
        self.checks_enabled() || matches!(otlp.routes.logs, OtlpRoute::Internal)
    }

    /// Returns `true` if the events pipeline is required.
    ///
    /// This indicates that the "baseline" events pipeline (encoding, forwarding) is required by higher-level data
    /// pipelines, such as Checks or DogStatsD.
    pub const fn events_pipeline_required(&self) -> bool {
        self.checks_enabled() || self.dogstatsd_enabled()
    }

    /// Returns `true` if the service checks pipeline is required.
    ///
    /// Connected topologies need this pipeline whenever they have a data pipeline so the liveness service check can
    /// be encoded and forwarded, including when the only data pipeline is an OTLP proxy. Standalone mode only creates
    /// the pipeline for data sources that use it directly.
    pub const fn service_checks_pipeline_required(&self, otlp: &OtlpPlan) -> bool {
        self.checks_enabled()
            || self.dogstatsd_enabled()
            || (!self.standalone_mode() && self.data_pipelines_enabled(otlp))
    }

    /// Returns `true` if the APM source serves the trace intake endpoints itself.
    ///
    /// The intake needs the APM source, so it also follows the traces switch: see [`Self::apm_enabled`].
    pub const fn native_trace_intake_enabled(&self) -> bool {
        self.apm_enabled() && self.config.domains.apm.native_trace_intake
    }

    /// Returns `true` if the traces pipeline is required.
    ///
    /// This indicates that the "baseline" traces pipeline (processing, sampling, encoding, forwarding) is required by
    /// higher-level data pipelines, such as OTLP or native APM trace intake.
    pub const fn traces_pipeline_required(&self, otlp: &OtlpPlan) -> bool {
        matches!(otlp.routes.traces, OtlpRoute::Internal) || self.native_trace_intake_enabled()
    }

    /// Returns `true` if the traces forwarder is required.
    ///
    /// The traces pipeline delivers its traces and stats through it. The APM source proxies to the trace-agent, so it
    /// needs the forwarder only once it feeds the traces pipeline.
    pub const fn traces_forwarder_required(&self, otlp: &OtlpPlan) -> bool {
        self.traces_pipeline_required(otlp)
    }

    /// Returns the set of [`Pipeline`] variants that are active based on our configuration.
    pub fn active_pipelines(&self, otlp: &OtlpPlan) -> HashSet<Pipeline> {
        let mut s = HashSet::new();
        if self.dogstatsd_enabled() {
            s.insert(Pipeline::DogStatsD);
        }
        if self.checks_enabled() {
            s.insert(Pipeline::Checks);
        }
        if otlp.enabled() {
            s.insert(Pipeline::Otlp);
        }
        if self.traces_pipeline_required(otlp) {
            s.insert(Pipeline::Traces);
        }
        if self.logs_pipeline_required(otlp) {
            s.insert(Pipeline::Logs);
        }
        s
    }
}

/// How ADP runs OTLP ingest: the route of each OTLP signal, where it proxies them, and why ingest is blocked, if it is.
///
/// Plans come from [`resolve`](Self::resolve), so every plan has passed the proxy destination checks. The pipeline
/// predicates of [`DataPlaneConfiguration`], the topology, and the Remote Configuration products all follow it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OtlpPlan {
    routes: OtlpRoutes,
    proxy_destinations: Option<OtlpProxyDestinations>,
    blocked: Option<OtlpBlock>,
}

impl OtlpPlan {
    /// Plans OTLP ingest for the configuration of `dp`.
    ///
    /// Like the Agent, a configuration that ADP can't serve safely blocks OTLP ingest instead of failing startup. See
    /// [`OtlpBlock`].
    pub async fn resolve(dp: &DataPlaneConfiguration<'_>) -> Self {
        let plan = Self::without_loop_check(dp);
        if !plan.routes.any_proxied() {
            return plan;
        }

        match check_otlp_proxy_destinations(&dp.config.domains.otlp).await {
            Ok(destinations) => Self {
                proxy_destinations: Some(destinations),
                ..plan
            },
            Err(block) => Self {
                routes: OtlpRoutes::ALL_DISABLED,
                proxy_destinations: None,
                blocked: Some(block),
            },
        }
    }

    /// Plans OTLP ingest without checking the proxy destinations: that they are valid, and that none reaches one of
    /// ADP's own OTLP listeners.
    ///
    /// The plan has no proxy destinations.
    pub(crate) fn without_loop_check(dp: &DataPlaneConfiguration<'_>) -> Self {
        const fn route(accepted: bool, proxied: bool) -> OtlpRoute {
            match (accepted, proxied) {
                (false, _) => OtlpRoute::Disabled,
                (true, true) => OtlpRoute::Proxied,
                (true, false) => OtlpRoute::Internal,
            }
        }

        let otlp = &dp.config.domains.otlp;
        // The Agent's order: receiver TLS fails its configuration, then the logs agent check fails its pipeline before
        // the pipeline is built.
        let blocked = if dp.otlp_tls_blocked() {
            Some(OtlpBlock::tls(otlp))
        } else if dp.otlp_logs_agent_blocked() {
            Some(OtlpBlock::LogsAgentDisabled)
        } else if dp.otlp_without_endpoints() {
            Some(OtlpBlock::NoEndpoints)
        } else if let Some(block) = OtlpBlock::server_ca_file(dp, otlp) {
            Some(block)
        } else if let (true, Err(invalid)) = (dp.otlp_logs_batch_blocked(), &otlp.logs.batch) {
            Some(OtlpBlock::InvalidLogsBatch {
                error: invalid.to_string(),
            })
        } else {
            None
        };
        let enabled = dp.config.control.otlp && blocked.is_none();
        let signals = dp.otlp_signals();
        let proxy = &otlp.proxy;
        Self {
            routes: OtlpRoutes {
                metrics: route(enabled && signals.metrics, proxy.metrics_enabled),
                logs: route(enabled && signals.logs, proxy.logs_enabled),
                traces: route(enabled && signals.traces, proxy.traces_enabled),
            },
            proxy_destinations: None,
            blocked,
        }
    }

    /// Returns how ADP serves each OTLP signal.
    ///
    /// Every signal is disabled when the OTLP pipeline isn't enabled or is blocked. Otherwise, a signal that ADP
    /// doesn't accept is disabled, an accepted signal whose proxy flag is set is proxied to the Agent, and the other
    /// signals are internal.
    pub const fn routes(&self) -> OtlpRoutes {
        self.routes
    }

    /// Returns where ADP proxies the signals that it proxies to the Agent, or `None` if it proxies none.
    ///
    /// A protocol whose receiver has no endpoint has no destination.
    pub const fn proxy_destinations(&self) -> Option<&OtlpProxyDestinations> {
        self.proxy_destinations.as_ref()
    }

    /// Returns why ADP doesn't start OTLP ingest, or `None` if it isn't blocked.
    pub const fn blocked(&self) -> Option<&OtlpBlock> {
        self.blocked.as_ref()
    }

    /// Returns `true` if ADP runs OTLP ingest, that is, if it serves at least one OTLP signal.
    pub const fn enabled(&self) -> bool {
        !matches!(self.routes, OtlpRoutes::ALL_DISABLED)
    }
}

/// Why ADP doesn't start OTLP ingest although OTLP is enabled.
///
/// The other pipelines keep running.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OtlpBlock {
    /// ADP is in OTLP proxy mode and a receiver sets `tls`.
    ///
    /// Like the Agent, ADP refuses to proxy OTLP signals from a receiver that sets TLS: the connection to the Agent is
    /// plaintext.
    Tls {
        /// Configuration keys of the receivers that set `tls`.
        receiver_keys: Vec<&'static str>,

        /// Configuration keys of the proxy flags that are `true`.
        proxy_keys: Vec<&'static str>,
    },

    /// A receiver sets `ca_file`, which is not a server-side TLS setting. ADP does not support `client_ca_file`.
    ServerCaFile {
        /// Configuration keys of the receivers that set `ca_file`.
        keys: Vec<&'static str>,
    },

    /// OTLP logs are enabled, but the logs agent isn't.
    ///
    /// Like the Agent, ADP then starts no OTLP receiver at all, in native and proxy mode, so OTLP metrics and traces
    /// stop too.
    LogsAgentDisabled,

    /// The gRPC and HTTP receiver endpoints are both empty, so no OTLP server can start.
    ///
    /// The Agent also runs without OTLP ingest when its OTLP receiver has no protocol.
    NoEndpoints,

    /// A proxy destination reaches one of ADP's own OTLP listeners, so ADP would proxy OTLP requests to itself.
    Loop {
        /// Configuration key of the proxy destination.
        destination_key: &'static str,

        /// Address of the proxy destination, as configured.
        destination: String,

        /// Configuration key of the listener.
        listener_key: &'static str,

        /// Address of the listener.
        listener: ListenAddress,
    },

    /// OTLP logs are enabled, but `otlp_config.logs.batch` is invalid.
    ///
    /// The Agent's OTLP pipeline then fails to start. Like the Agent, ADP then starts no OTLP receiver at all, in native
    /// and proxy mode, so OTLP metrics and traces stop too.
    InvalidLogsBatch {
        /// Why the settings are invalid.
        error: String,
    },

    /// A proxy destination of a protocol with a listener isn't valid, so ADP can't proxy to the Agent.
    InvalidDestination {
        /// Why the destination isn't valid.
        error: String,
    },
}

impl OtlpBlock {
    /// Returns the block for receivers that set `ca_file`, if OTLP ingest is enabled with a signal and any receiver
    /// sets it.
    fn server_ca_file(dp: &DataPlaneConfiguration<'_>, otlp: &otlp::Domain) -> Option<Self> {
        if !(dp.config.control.otlp && dp.otlp_signals_enabled()) {
            return None;
        }
        // TODO: Verify that this is permanent behavior in the Agent. The collector rejects `ca_file` only while the
        // `pkg.configtls.ValidateServerCAFile` feature gate is enabled, and the gate can be disabled:
        // https://github.com/open-telemetry/opentelemetry-collector/blob/4dccf43b584079dac758d402948213a91d34bb04/config/configtls/configtls.go#L120-L124
        let receiver = &otlp.receiver;
        let keys: Vec<_> = [
            (
                "otlp_config.receiver.protocols.grpc.tls.ca_file",
                &receiver.grpc.tls.ca_file,
            ),
            (
                "otlp_config.receiver.protocols.http.tls.ca_file",
                &receiver.http.tls.ca_file,
            ),
        ]
        .into_iter()
        .filter_map(|(key, value)| (!value.is_empty()).then_some(key))
        .collect();
        (!keys.is_empty()).then_some(Self::ServerCaFile { keys })
    }

    fn tls(otlp: &otlp::Domain) -> Self {
        let receiver_keys = [
            ("otlp_config.receiver.protocols.grpc", otlp.receiver.grpc.tls_configured),
            ("otlp_config.receiver.protocols.http", otlp.receiver.http.tls_configured),
        ];
        let proxy_keys = [
            ("data_plane.experimental.otlp.proxy.logs", otlp.proxy.logs_enabled),
            ("data_plane.experimental.otlp.proxy.metrics", otlp.proxy.metrics_enabled),
            ("data_plane.experimental.otlp.proxy.traces", otlp.proxy.traces_enabled),
        ];
        let set = |keys: &[(&'static str, bool)]| keys.iter().filter(|(_, set)| *set).map(|(key, _)| *key).collect();
        Self::Tls {
            receiver_keys: set(&receiver_keys),
            proxy_keys: set(&proxy_keys),
        }
    }
}

impl fmt::Display for OtlpBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // Worded like the Agent's `ErrDataPlaneProxyTLS`.
            Self::Tls {
                receiver_keys,
                proxy_keys,
            } => write!(
                f,
                "OTLP receiver TLS is not supported when ADP proxies OTLP signals to the Agent: remove tls from {}, or \
                set {} to false",
                receiver_keys.join(" and "),
                proxy_keys.join(" and ")
            ),
            Self::ServerCaFile { keys } => write!(
                f,
                "OTLP server TLS does not accept ca_file: {}. The Agent uses client_ca_file for client certificate \
                verification, which ADP does not support.",
                keys.join(" and ")
            ),
            // Worded like the Agent's pipeline error.
            Self::LogsAgentDisabled => write!(
                f,
                "OTLP logs is enabled but logs agent is not enabled: set `logs_enabled` to true, or set \
                `otlp_config.logs.enabled` to false"
            ),
            Self::NoEndpoints => write!(
                f,
                "The OTLP gRPC and HTTP receiver endpoints are both empty, so no OTLP server can start: set \
                `otlp_config.receiver.protocols.grpc.endpoint` or `otlp_config.receiver.protocols.http.endpoint`"
            ),
            Self::Loop {
                destination_key,
                destination,
                listener_key,
                listener,
            } => write!(
                f,
                "The OTLP proxy destination `{destination_key}` ({destination}) reaches ADP's own OTLP listener \
                `{listener_key}` ({listener}), so ADP would proxy OTLP requests to itself: set `{destination_key}` to \
                the Agent's relocated OTLP receiver, or change `{listener_key}`"
            ),
            // Worded like the Agent's pipeline error.
            Self::InvalidLogsBatch { error } => write!(
                f,
                "Invalid OTLP logs exporter configuration: sending_queue::batch: {error}: fix `otlp_config.logs.batch`, \
                or set `otlp_config.logs.enabled` to false"
            ),
            Self::InvalidDestination { error } => write!(f, "{error}"),
        }
    }
}

/// Returns the OTLP proxy destinations, or the block if one of a served protocol isn't valid or reaches one of ADP's own
/// OTLP listeners.
async fn check_otlp_proxy_destinations(otlp: &otlp::Domain) -> Result<OtlpProxyDestinations, OtlpBlock> {
    let destinations = otlp_proxy_destinations(otlp).map_err(|error| OtlpBlock::InvalidDestination {
        error: format!("{error:#}"),
    })?;

    match find_otlp_proxy_loop(otlp, &destinations).await {
        Some(block) => Err(block),
        None => Ok(destinations),
    }
}

/// Returns the block if a proxy destination of a served protocol reaches one of ADP's own OTLP listeners.
///
/// The OTLP source reports invalid listen addresses when it's built, so they don't count here.
async fn find_otlp_proxy_loop(otlp: &otlp::Domain, destinations: &OtlpProxyDestinations) -> Option<OtlpBlock> {
    let receiver = otlp_receiver(&otlp.receiver);
    let grpc_listener = receiver.grpc.listen_address().ok().flatten();
    let http_listener = receiver.http.listen_address().ok().flatten();
    let listeners = [
        ("otlp_config.receiver.protocols.grpc.endpoint", grpc_listener.as_ref()),
        ("otlp_config.receiver.protocols.http.endpoint", http_listener.as_ref()),
    ];
    let proxied = [
        (
            "data_plane.experimental.otlp.proxy.agent_receiver_grpc_endpoint",
            &otlp.proxy.grpc_endpoint,
            destinations.grpc.as_ref(),
            grpc_listener.is_some(),
        ),
        (
            "data_plane.experimental.otlp.proxy.agent_receiver_http_endpoint",
            &otlp.proxy.http_endpoint,
            destinations.http.as_ref(),
            http_listener.is_some(),
        ),
    ];

    for (destination_key, address, destination, served) in proxied {
        // A protocol without a listener proxies nothing.
        let (true, Some(destination)) = (served, destination) else {
            continue;
        };

        let Some(listener) = listener_reached_by(destination, listeners.iter().filter_map(|(_, l)| *l)).await else {
            continue;
        };
        let listener_key = listeners
            .iter()
            .find_map(|(key, l)| (*l == Some(listener)).then_some(*key))?;
        return Some(OtlpBlock::Loop {
            destination_key,
            destination: address.clone(),
            listener_key,
            listener: listener.clone(),
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use agent_data_plane_config::domains::otlp::Proxy;
    use datadog_agent_commons::platform::PlatformSettings;
    #[cfg(unix)]
    use saluki_components::sources::ProxyDestination;

    use super::*;

    /// Returns a default configuration with the IPC host the Datadog witness writes by default.
    fn ipc_configuration() -> SalukiConfiguration {
        let mut config = SalukiConfiguration::default();
        config.control.ipc.cmd_host = "localhost".to_string();
        config
    }

    #[test]
    fn remote_agent_client_configuration_uses_the_ipc_host() {
        let cases = [
            // Like the Datadog Agent's IPC clients, `localhost` is kept as a name and resolved when connecting.
            ("localhost", "https://localhost:5001/"),
            ("::1", "https://[::1]:5001/"),
            ("127.0.0.2", "https://127.0.0.2:5001/"),
        ];
        for (cmd_host, expected) in cases {
            let mut config = ipc_configuration();
            config.control.ipc.cmd_port = 5001;
            config.control.ipc.cmd_host = cmd_host.to_string();

            let client_config = remote_agent_client_configuration(&config).expect("valid IPC configuration");
            assert_eq!(
                client_config.endpoint().to_string(),
                expected,
                "for cmd_host {cmd_host:?}"
            );
        }
    }

    #[test]
    fn remote_agent_client_configuration_rejects_non_loopback_hosts() {
        let mut config = ipc_configuration();
        config.control.ipc.cmd_host = "10.0.0.1".to_string();
        assert!(remote_agent_client_configuration(&config).is_err());
    }

    #[test]
    fn remote_agent_client_configuration_resolves_default_auth_paths() {
        let client_config = remote_agent_client_configuration(&ipc_configuration()).expect("valid IPC configuration");

        assert_eq!(
            client_config.auth.auth_token_file_path(),
            PlatformSettings::get_auth_token_path()
        );
        assert_eq!(
            client_config.auth.ipc_cert_file_path(),
            PlatformSettings::get_config_dir_path().join(PlatformSettings::get_ipc_cert_filename())
        );
    }

    #[test]
    fn otlp_needs_at_least_one_signal() {
        let otlp_enabled = |metrics, logs, traces| {
            let mut config = SalukiConfiguration::default();
            config.control.otlp = true;
            config.domains.otlp.receiver.grpc.endpoint = "localhost:4317".to_string();
            config.domains.otlp.receiver.metrics_enabled = metrics;
            config.domains.otlp.receiver.logs_enabled = logs;
            config.control.logs_enabled = logs;
            config.domains.otlp.traces.enabled = traces;
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);
            (otlp.enabled(), dp.otlp_enabled_without_signals())
        };

        assert_eq!(otlp_enabled(false, false, false), (false, true));
        assert_eq!(otlp_enabled(true, false, false), (true, false));
        assert_eq!(otlp_enabled(false, true, false), (true, false));
        assert_eq!(otlp_enabled(false, false, true), (true, false));
    }

    #[test]
    fn otlp_without_signals_activates_no_otlp_pipelines() {
        let mut config = pipeline_configuration(false, false, true, Proxy::default());
        config.domains.otlp.receiver.metrics_enabled = false;
        config.domains.otlp.receiver.logs_enabled = false;
        config.domains.otlp.traces.enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(!dp.data_pipelines_enabled(&otlp));
        assert!(!dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
        assert!(dp.active_pipelines(&otlp).is_empty());
    }

    #[test]
    fn remote_agent_client_configuration_uses_typed_auth_paths() {
        let mut config = ipc_configuration();
        config.control.ipc.auth_token_file_path = "/secret/auth_token".into();
        config.control.ipc.ipc_cert_file_path = "/secret/ipc_cert.pem".into();

        let client_config = remote_agent_client_configuration(&config).expect("valid IPC configuration");
        assert_eq!(
            client_config.auth.auth_token_file_path(),
            std::path::Path::new("/secret/auth_token")
        );
        assert_eq!(
            client_config.auth.ipc_cert_file_path(),
            std::path::Path::new("/secret/ipc_cert.pem")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remote_agent_client_configuration_resolves_vsock_addresses() {
        for (value, expected_cid) in [
            ("", None),
            ("host", Some(2)),
            ("hypervisor", Some(0)),
            ("local", Some(3)),
        ] {
            let mut config = ipc_configuration();
            config.control.ipc.cmd_port = 5001;
            config.control.ipc.grpc_max_message_size = 4 * 1024 * 1024;
            config.control.ipc.vsock_addr = value.to_string();

            let client_config = remote_agent_client_configuration(&config).expect("valid IPC configuration");
            assert_eq!(client_config.vsock_cid, expected_cid);
            assert_eq!(client_config.cmd_port, 5001);
            assert_eq!(client_config.grpc_max_message_size, 4 * 1024 * 1024);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remote_agent_client_configuration_rejects_invalid_vsock_addresses() {
        let mut config = ipc_configuration();
        config.control.ipc.vsock_addr = "invalid".to_string();

        assert!(remote_agent_client_configuration(&config).is_err());
    }

    #[test]
    fn workload_settings_only_carry_explicit_paths() {
        let mut config = SalukiConfiguration::default();
        config.control.ipc.remote_agent_string_interner_size_bytes = std::num::NonZeroUsize::new(4096).unwrap();
        config.shared.environment.containerd.socket_path = ConfigValue::defaulted("/run/containerd.sock".into());
        config.shared.environment.containerd.connection_timeout = Duration::from_secs(2);
        config.shared.environment.containerd.query_timeout = Duration::from_secs(7);
        config.shared.environment.container_roots.proc_root = ConfigValue::explicit("/host/proc".into());
        config.shared.environment.container_roots.cgroup_root = ConfigValue::defaulted("/host/sys/fs/cgroup".into());

        let settings = workload_settings(&config);
        assert_eq!(settings.string_interner_size_bytes.get(), 4096);
        assert_eq!(settings.containerd_socket_path, None);
        assert_eq!(settings.containerd_connection_timeout, Duration::from_secs(2));
        assert_eq!(settings.containerd_query_timeout, Duration::from_secs(7));
        assert_eq!(settings.proc_root, Some("/host/proc".into()));
        assert_eq!(settings.cgroup_root, None);
    }

    #[test]
    fn host_settings_require_an_explicit_hostname() {
        let mut config = SalukiConfiguration::default();
        config.shared.environment.hostname = ConfigValue::defaulted("defaulted-host".to_string());
        assert_eq!(host_settings(&config).hostname, None);

        config.shared.environment.hostname = ConfigValue::explicit("explicit-host".to_string());
        assert_eq!(host_settings(&config).hostname.as_deref(), Some("explicit-host"));
    }

    /// Returns OTLP proxy settings that proxy the given signals.
    fn proxy(logs: bool, metrics: bool, traces: bool) -> Proxy {
        Proxy {
            logs_enabled: logs,
            metrics_enabled: metrics,
            traces_enabled: traces,
            ..Proxy::default()
        }
    }

    fn pipeline_configuration(
        checks_enabled: bool, dogstatsd_enabled: bool, otlp_enabled: bool, otlp_proxy: Proxy,
    ) -> SalukiConfiguration {
        let mut config = SalukiConfiguration::default();
        config.control.checks = checks_enabled;
        config.control.dogstatsd = dogstatsd_enabled;
        config.control.otlp = otlp_enabled;
        // OTLP needs a receiver endpoint. The configuration defaults it, but `SalukiConfiguration::default` doesn't.
        config.domains.otlp.receiver.grpc.endpoint = "localhost:4317".to_string();
        // Accept every OTLP signal. Logs need both OTLP logs and the logs agent.
        config.domains.otlp.receiver.metrics_enabled = true;
        config.domains.otlp.receiver.logs_enabled = true;
        config.control.logs_enabled = true;
        config.domains.otlp.traces.enabled = true;
        config.domains.otlp.proxy = otlp_proxy;
        config
    }

    #[test]
    fn otlp_logs_are_accepted_only_with_the_logs_agent() {
        let otlp_signals = |otlp_logs, logs_agent| {
            let mut config = pipeline_configuration(false, false, true, Proxy::default());
            config.domains.otlp.receiver.logs_enabled = otlp_logs;
            config.control.logs_enabled = logs_agent;
            config.domains.otlp.traces.enabled = false;
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);
            (dp.otlp_signals(), dp.logs_pipeline_required(&otlp), otlp.enabled())
        };
        let signals = |logs| OtlpSignals {
            metrics: true,
            logs,
            traces: false,
        };

        assert_eq!(otlp_signals(true, true), (signals(true), true, true));
        // Like the Datadog Agent, OTLP logs without the logs agent block OTLP ingest, metrics included.
        assert_eq!(otlp_signals(true, false), (signals(false), false, false));
        // Disabled OTLP logs leave the other signals alone. Both keys default to off.
        assert_eq!(otlp_signals(false, true), (signals(false), false, true));
        assert_eq!(otlp_signals(false, false), (signals(false), false, true));
    }

    #[test]
    fn each_otlp_signal_is_routed_on_its_own() {
        // Every combination of the enabled signals, their proxy flags, OTLP ingest, receiver TLS, and the logs agent.
        // Standalone mode keeps the liveness pipelines out of the predicates.
        for row in 0..512u32 {
            let bit = |n: u32| row & (1 << n) != 0;
            let (enabled_signals, flags) = ([bit(0), bit(1), bit(2)], [bit(3), bit(4), bit(5)]);
            let (otlp_on, tls_configured, logs_agent) = (bit(6), bit(7), bit(8));

            let mut config = pipeline_configuration(false, false, otlp_on, proxy(flags[1], flags[0], flags[2]));
            config.control.standalone_mode = true;
            config.domains.otlp.receiver.metrics_enabled = enabled_signals[0];
            config.domains.otlp.receiver.logs_enabled = enabled_signals[1];
            config.control.logs_enabled = logs_agent;
            config.domains.otlp.traces.enabled = enabled_signals[2];
            config.domains.otlp.receiver.http.tls_configured = tls_configured;
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);

            // Any flag puts ADP in proxy mode, and proxy mode with TLS blocks OTLP ingest. Otherwise, OTLP logs without
            // the logs agent block it.
            let tls_blocked = otlp_on && flags.contains(&true) && tls_configured;
            let logs_agent_blocked = otlp_on && !tls_blocked && enabled_signals[1] && !logs_agent;
            let blocked = tls_blocked || logs_agent_blocked;
            let accepted = [enabled_signals[0], enabled_signals[1] && logs_agent, enabled_signals[2]];
            let enabled = otlp_on && !blocked && accepted.contains(&true);
            let route = |signal: usize| match (enabled && accepted[signal], flags[signal]) {
                (false, _) => OtlpRoute::Disabled,
                (true, true) => OtlpRoute::Proxied,
                (true, false) => OtlpRoute::Internal,
            };
            let expected = OtlpRoutes {
                metrics: route(0),
                logs: route(1),
                traces: route(2),
            };
            let internal = |route: OtlpRoute| route == OtlpRoute::Internal;

            let row = format!(
                "enabled {enabled_signals:?}, flags {flags:?}, otlp {otlp_on}, tls {tls_configured}, logs agent \
                {logs_agent}"
            );
            assert_eq!(otlp.routes(), expected, "{row}");
            assert_eq!(otlp.blocked().is_some(), blocked, "{row}");
            assert_eq!(
                otlp.blocked() == Some(&OtlpBlock::LogsAgentDisabled),
                logs_agent_blocked,
                "{row}"
            );
            assert_eq!(
                dp.otlp_enabled_without_signals(),
                otlp_on && !blocked && !accepted.contains(&true),
                "{row}"
            );
            assert_eq!(otlp.enabled(), enabled, "{row}");
            assert_eq!(dp.traces_pipeline_required(&otlp), internal(expected.traces), "{row}");
            assert_eq!(dp.logs_pipeline_required(&otlp), internal(expected.logs), "{row}");
            // The trace sampler reports its telemetry as metrics.
            assert_eq!(
                dp.metrics_pipeline_required(&otlp),
                internal(expected.metrics) || internal(expected.traces),
                "{row}"
            );

            let pipelines = dp.active_pipelines(&otlp);
            assert_eq!(pipelines.contains(&Pipeline::Otlp), enabled, "{row}");
            assert_eq!(
                pipelines.contains(&Pipeline::Traces),
                internal(expected.traces),
                "{row}"
            );
            assert_eq!(pipelines.contains(&Pipeline::Logs), internal(expected.logs), "{row}");
        }
    }

    #[test]
    fn traces_need_apm_or_error_tracking_standalone() {
        // The native trace intake needs the experimental APM source. The OTLP row has OTLP ingest on and the native
        // row has it off, so each row isolates one way into the traces pipeline.
        for (ingest, otlp_on, native_intake) in [("OTLP", true, false), ("native intake", false, true)] {
            for (apm_enabled, error_tracking_standalone) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let mut config = pipeline_configuration(true, false, otlp_on, Proxy::default());
                config.control.apm = native_intake;
                config.domains.apm.native_trace_intake = native_intake;
                config.domains.traces.apm_enabled = apm_enabled;
                config.domains.traces.error_tracking_standalone_enabled = error_tracking_standalone;
                let dp = DataPlaneConfiguration::from_configuration(&config);
                let otlp = OtlpPlan::without_loop_check(&dp);

                let traces = apm_enabled || error_tracking_standalone;
                let row = format!(
                    "{ingest}, apm_config.enabled {apm_enabled}, error tracking standalone {error_tracking_standalone}"
                );
                assert_eq!(dp.traces_pipeline_required(&otlp), traces, "{row}");
                assert_eq!(dp.traces_forwarder_required(&otlp), traces, "{row}");
                assert_eq!(dp.native_trace_intake_enabled(), native_intake && traces, "{row}");
                assert_eq!(otlp.routes().traces == OtlpRoute::Internal, otlp_on && traces, "{row}");
                assert_eq!(dp.active_pipelines(&otlp).contains(&Pipeline::Traces), traces, "{row}");
                // The other pipelines keep running.
                assert!(dp.metrics_pipeline_required(&otlp), "{row}");
                assert!(dp.active_pipelines(&otlp).contains(&Pipeline::Checks), "{row}");
                assert_eq!(otlp.routes().metrics == OtlpRoute::Internal, otlp_on, "{row}");
                assert_eq!(otlp.routes().logs == OtlpRoute::Internal, otlp_on, "{row}");
            }
        }
    }

    #[test]
    fn proxying_metrics_keeps_logs_and_traces_internal() {
        let config = pipeline_configuration(false, false, true, proxy(false, true, false));
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert_eq!(
            otlp.routes(),
            OtlpRoutes {
                metrics: OtlpRoute::Proxied,
                logs: OtlpRoute::Internal,
                traces: OtlpRoute::Internal,
            }
        );
    }

    #[test]
    fn a_proxy_flag_for_a_signal_that_is_not_accepted_selects_proxy_mode_only() {
        let mut config = pipeline_configuration(false, false, true, proxy(true, false, false));
        config.domains.otlp.receiver.logs_enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.otlp_proxy_mode());
        assert_eq!(
            otlp.routes(),
            OtlpRoutes {
                metrics: OtlpRoute::Internal,
                logs: OtlpRoute::Disabled,
                traces: OtlpRoute::Internal,
            }
        );
    }

    // Pipeline-requirement predicates. Each scenario is chosen to walk one documented branch of the
    // `*_pipeline_required` predicates on `DataPlaneConfiguration`, asserting the full predicate set so that a
    // regression in any single predicate surfaces.

    #[test]
    fn dogstatsd_only_requires_metrics_events_and_service_checks_pipelines() {
        let config = pipeline_configuration(false, true, false, Proxy::default());
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(dp.events_pipeline_required());
        assert!(dp.service_checks_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn checks_enabled_requires_every_pipeline_except_traces() {
        let config = pipeline_configuration(true, false, false, Proxy::default());
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(dp.logs_pipeline_required(&otlp));
        assert!(dp.events_pipeline_required());
        assert!(dp.service_checks_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
        assert!(dp.active_pipelines(&otlp).contains(&Pipeline::Logs));
    }

    #[test]
    fn otlp_without_proxy_requires_metrics_logs_and_traces_pipelines() {
        let config = pipeline_configuration(false, false, true, Proxy::default());
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(dp.service_checks_pipeline_required(&otlp));
        assert!(dp.traces_pipeline_required(&otlp));
        assert!(dp.active_pipelines(&otlp).contains(&Pipeline::Logs));
    }

    #[test]
    fn standalone_otlp_proxy_mode_does_not_require_liveness_baseline_pipelines() {
        // Standalone OTLP proxy mode must only construct the local proxy path, which avoids resolving output endpoints.
        let mut config = pipeline_configuration(false, false, true, proxy(true, true, true));
        config.control.standalone_mode = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(!dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(!dp.service_checks_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn connected_otlp_proxy_mode_requires_liveness_baseline_pipelines() {
        // Connected mode still forwards the liveness metric and service check, so those baselines stay required even
        // when every OTLP signal is proxied.
        let config = pipeline_configuration(false, false, true, proxy(true, true, true));
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(dp.service_checks_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
        assert!(!dp.active_pipelines(&otlp).contains(&Pipeline::Logs));
    }

    #[test]
    fn otlp_proxy_mode_with_local_traces_requires_liveness_and_traces_pipelines() {
        // Proxy mode is enabled but trace proxying is turned off, so ADP must handle traces locally. The liveness
        // metric and service-check baselines remain required regardless of the OTLP routing.
        let config = pipeline_configuration(false, false, true, proxy(true, true, false));
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(dp.service_checks_pipeline_required(&otlp));
        assert!(dp.traces_pipeline_required(&otlp));
        assert!(!dp.active_pipelines(&otlp).contains(&Pipeline::Logs));
    }

    #[test]
    fn otlp_proxy_mode_is_off_when_no_signal_is_proxied() {
        let config = pipeline_configuration(false, false, true, proxy(false, false, false));
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(!dp.otlp_proxy_mode());
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(dp.logs_pipeline_required(&otlp));
        assert!(dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn standalone_otlp_proxy_traces_only_keeps_metrics_and_logs_internal() {
        let mut config = pipeline_configuration(false, false, true, proxy(false, false, true));
        config.control.standalone_mode = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.otlp_proxy_mode());
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(dp.logs_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn standalone_otlp_proxy_metrics_only_processes_traces_and_logs() {
        let mut config = pipeline_configuration(false, false, true, proxy(false, true, false));
        config.control.standalone_mode = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.otlp_proxy_mode());
        assert!(dp.logs_pipeline_required(&otlp));
        assert!(dp.traces_pipeline_required(&otlp));
        // The trace sampler's telemetry needs the metrics pipeline; OTLP metrics themselves are proxied.
        assert!(dp.metrics_pipeline_required(&otlp));
    }

    #[test]
    fn standalone_local_traces_requires_metrics_pipeline_for_sampler_telemetry() {
        // The sampler reports its telemetry as metric events, so a running traces pipeline requires
        // the metrics pipeline even in standalone mode.
        let mut config = pipeline_configuration(false, false, true, proxy(true, true, false));
        config.control.standalone_mode = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.traces_pipeline_required(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
    }

    #[test]
    fn connected_apm_only_requires_liveness_baseline_pipelines() {
        // Without native trace intake, the APM source forwards to the trace-agent what it does not handle itself, so
        // it needs no baseline pipeline of its own, but connected mode still forwards the liveness metric and service
        // check.
        let mut config = pipeline_configuration(false, false, false, Proxy::default());
        config.control.apm = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(dp.service_checks_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn standalone_apm_only_requires_no_baseline_pipelines() {
        // Without native trace intake the APM source emits no traces, so it needs no baseline pipeline to feed.
        let mut config = pipeline_configuration(false, false, false, Proxy::default());
        config.control.apm = true;
        config.control.standalone_mode = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(!dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(!dp.service_checks_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn standalone_apm_native_intake_requires_traces_and_metrics_pipelines() {
        // Native intake feeds Datadog traces into the traces pipeline, whose normalizer and sampler report telemetry
        // through the metrics pipeline, even in standalone mode.
        let mut config = pipeline_configuration(false, false, false, Proxy::default());
        config.control.apm = true;
        config.control.standalone_mode = true;
        config.domains.apm.native_trace_intake = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.native_trace_intake_enabled());
        assert!(dp.data_pipelines_enabled(&otlp));
        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(!dp.service_checks_pipeline_required(&otlp));
        assert!(dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn connected_otlp_trace_proxy_with_apm_native_intake_requires_traces_pipeline() {
        // OTLP traces are proxied to the Core Agent, but Datadog traces are handled locally.
        let mut config = pipeline_configuration(false, false, true, proxy(false, false, true));
        config.control.apm = true;
        config.domains.apm.native_trace_intake = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(dp.metrics_pipeline_required(&otlp));
        assert!(dp.service_checks_pipeline_required(&otlp));
        assert!(dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn apm_source_needs_apm_or_error_tracking_standalone() {
        for experimental_apm in [false, true] {
            for (apm_enabled, error_tracking_standalone) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let mut config = pipeline_configuration(true, false, false, Proxy::default());
                config.control.apm = experimental_apm;
                config.domains.apm.native_trace_intake = true;
                config.domains.traces.apm_enabled = apm_enabled;
                config.domains.traces.error_tracking_standalone_enabled = error_tracking_standalone;
                let dp = DataPlaneConfiguration::from_configuration(&config);
                let otlp = OtlpPlan::without_loop_check(&dp);

                let source = experimental_apm && (apm_enabled || error_tracking_standalone);
                let row = format!(
                    "experimental apm {experimental_apm}, apm_config.enabled {apm_enabled}, error tracking standalone {error_tracking_standalone}"
                );
                assert_eq!(dp.apm_enabled(), source, "{row}");
                assert_eq!(dp.native_trace_intake_enabled(), source, "{row}");
                assert_eq!(dp.traces_pipeline_required(&otlp), source, "{row}");
                // Checks keep running whatever the source does.
                assert!(dp.data_pipelines_enabled(&otlp), "{row}");
            }
        }
    }

    #[test]
    fn apm_source_alone_with_traces_off_leaves_no_data_pipelines() {
        let mut config = pipeline_configuration(false, false, false, Proxy::default());
        config.control.apm = true;
        config.domains.traces.apm_enabled = false;
        config.domains.traces.error_tracking_standalone_enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(!dp.apm_enabled());
        assert!(!dp.data_pipelines_enabled(&otlp));
        assert!(!dp.metrics_pipeline_required(&otlp));
        assert!(!dp.service_checks_pipeline_required(&otlp));
        assert!(dp.active_pipelines(&otlp).is_empty());
    }

    #[test]
    fn native_trace_intake_without_apm_requires_no_traces_pipeline() {
        // The intake flag only takes effect when APM itself is enabled.
        let mut config = pipeline_configuration(false, false, false, Proxy::default());
        config.domains.apm.native_trace_intake = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(!dp.native_trace_intake_enabled());
        assert!(!dp.data_pipelines_enabled(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
    }

    #[test]
    fn no_pipelines_enabled_requires_no_baseline_pipelines() {
        let config = pipeline_configuration(false, false, false, Proxy::default());
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(!dp.data_pipelines_enabled(&otlp));
        assert!(!dp.metrics_pipeline_required(&otlp));
        assert!(!dp.logs_pipeline_required(&otlp));
        assert!(!dp.events_pipeline_required());
        assert!(!dp.service_checks_pipeline_required(&otlp));
        assert!(!dp.traces_pipeline_required(&otlp));
    }

    /// Returns a configuration with OTLP logs enabled and the logs agent disabled, the other OTLP signals enabled, and
    /// DogStatsD enabled.
    fn logs_agent_disabled_configuration(otlp_proxy: Proxy) -> SalukiConfiguration {
        let mut config = pipeline_configuration(false, true, true, otlp_proxy);
        config.control.logs_enabled = false;
        config
    }

    #[test]
    fn otlp_logs_without_the_logs_agent_block_otlp_ingest() {
        // Native mode, proxy mode for every signal, and proxy mode for a signal other than logs.
        for otlp_proxy in [Proxy::default(), proxy(true, true, true), proxy(false, true, false)] {
            let config = logs_agent_disabled_configuration(otlp_proxy.clone());
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);

            assert_eq!(otlp.blocked(), Some(&OtlpBlock::LogsAgentDisabled), "{otlp_proxy:?}");
            assert_eq!(otlp.routes(), OtlpRoutes::ALL_DISABLED, "{otlp_proxy:?}");
            assert!(!dp.otlp_enabled_without_signals());
            // DogStatsD is unaffected.
            assert!(dp.data_pipelines_enabled(&otlp));
            assert_eq!(dp.active_pipelines(&otlp), HashSet::from([Pipeline::DogStatsD]));
        }
    }

    #[tokio::test]
    async fn otlp_logs_without_the_logs_agent_block_otlp_ingest_before_the_proxy_destination_checks() {
        let mut config = logs_agent_disabled_configuration(proxy(true, true, true));
        config.domains.otlp.proxy.grpc_endpoint = "not-an-address".to_string();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::resolve(&dp).await;

        assert_eq!(otlp.blocked(), Some(&OtlpBlock::LogsAgentDisabled));
        assert!(otlp.proxy_destinations().is_none());
    }

    fn invalid_logs_batch_configuration(otlp_proxy: Proxy) -> SalukiConfiguration {
        let mut config = pipeline_configuration(false, true, true, otlp_proxy);
        config.domains.otlp.logs.batch = Err(otlp::InvalidLogsBatch {
            reasons: vec!["flush_timeout value must be greater than 0".to_string()],
        });
        config
    }

    #[test]
    fn an_invalid_otlp_logs_batch_blocks_otlp_ingest() {
        // Native mode, proxy mode for every signal, and proxy mode for a signal other than logs.
        for otlp_proxy in [Proxy::default(), proxy(true, true, true), proxy(false, true, false)] {
            let config = invalid_logs_batch_configuration(otlp_proxy.clone());
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);

            let Some(block @ OtlpBlock::InvalidLogsBatch { .. }) = otlp.blocked() else {
                panic!("expected an invalid logs batch block, got {:?}", otlp.blocked());
            };
            assert_eq!(
                block.to_string(),
                "Invalid OTLP logs exporter configuration: sending_queue::batch: flush_timeout value must be greater \
                 than 0: fix `otlp_config.logs.batch`, or set `otlp_config.logs.enabled` to false"
            );
            assert_eq!(otlp.routes(), OtlpRoutes::ALL_DISABLED, "{otlp_proxy:?}");
            // DogStatsD is unaffected.
            assert_eq!(dp.active_pipelines(&otlp), HashSet::from([Pipeline::DogStatsD]));
        }
    }

    #[test]
    fn an_invalid_otlp_logs_batch_does_not_matter_without_otlp_logs() {
        let mut config = invalid_logs_batch_configuration(Proxy::default());
        config.domains.otlp.receiver.logs_enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert_eq!(otlp.blocked(), None);
        assert_eq!(otlp.routes().logs, OtlpRoute::Disabled);
        assert_eq!(otlp.routes().metrics, OtlpRoute::Internal);
    }

    #[test]
    fn earlier_blocks_apply_before_an_invalid_otlp_logs_batch() {
        let mut config = invalid_logs_batch_configuration(Proxy::default());
        config.control.logs_enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        assert_eq!(
            OtlpPlan::without_loop_check(&dp).blocked(),
            Some(&OtlpBlock::LogsAgentDisabled)
        );

        let mut config = invalid_logs_batch_configuration(Proxy::default());
        config.domains.otlp.receiver.grpc.endpoint.clear();
        config.domains.otlp.receiver.http.endpoint.clear();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        assert_eq!(
            OtlpPlan::without_loop_check(&dp).blocked(),
            Some(&OtlpBlock::NoEndpoints)
        );

        let mut config = invalid_logs_batch_configuration(Proxy::default());
        config.domains.otlp.receiver.grpc.tls.ca_file = "/etc/ca.pem".to_string();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        assert_eq!(
            OtlpPlan::without_loop_check(&dp).blocked(),
            Some(&OtlpBlock::ServerCaFile {
                keys: vec!["otlp_config.receiver.protocols.grpc.tls.ca_file"]
            })
        );
    }

    #[test]
    fn the_logs_agent_blocks_before_missing_endpoints() {
        let mut config = logs_agent_disabled_configuration(Proxy::default());
        config.domains.otlp.receiver.grpc.endpoint.clear();
        config.domains.otlp.receiver.http.endpoint.clear();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert_eq!(otlp.blocked(), Some(&OtlpBlock::LogsAgentDisabled));
    }

    #[test]
    fn otlp_logs_without_the_logs_agent_leave_an_otlp_only_adp_nothing_to_run() {
        // Unlike the Agent, which runs on without OTLP, ADP exits when OTLP is its only pipeline.
        let config = pipeline_configuration(false, false, true, Proxy::default());
        let mut blocked = config.clone();
        blocked.control.logs_enabled = false;

        let dp = DataPlaneConfiguration::from_configuration(&config);
        assert!(dp.data_pipelines_enabled(&OtlpPlan::without_loop_check(&dp)));
        let dp = DataPlaneConfiguration::from_configuration(&blocked);
        assert!(!dp.data_pipelines_enabled(&OtlpPlan::without_loop_check(&dp)));
    }

    /// Returns a configuration that enables OTLP and DogStatsD, accepts only OTLP metrics, proxies the given signals,
    /// and sets TLS on the gRPC receiver.
    fn tls_configuration(logs: bool, metrics: bool, traces: bool) -> SalukiConfiguration {
        let mut config = pipeline_configuration(false, true, true, proxy(logs, metrics, traces));
        config.domains.otlp.receiver.logs_enabled = false;
        config.domains.otlp.traces.enabled = false;
        config.domains.otlp.receiver.grpc.tls_configured = true;
        config
    }

    #[test]
    fn receiver_tls_with_any_proxy_flag_blocks_otlp_ingest() {
        // The proxy flag for the enabled metrics signal, and the flags for the disabled logs and traces signals.
        for (logs, metrics, traces) in [(false, true, false), (true, false, false), (false, false, true)] {
            let config = tls_configuration(logs, metrics, traces);
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);

            assert!(otlp.blocked().is_some(), "{:?}", (logs, metrics, traces));
            assert!(!otlp.enabled());
            assert!(!dp.otlp_enabled_without_signals());
            assert!(!dp.logs_pipeline_required(&otlp));
            assert!(!dp.traces_pipeline_required(&otlp));
            // DogStatsD is unaffected.
            assert!(dp.data_pipelines_enabled(&otlp));
            assert_eq!(dp.active_pipelines(&otlp), HashSet::from([Pipeline::DogStatsD]));
        }
    }

    #[test]
    fn receiver_tls_on_either_protocol_blocks_otlp_ingest() {
        for (grpc, http) in [(true, false), (false, true), (true, true)] {
            let mut config = tls_configuration(true, false, false);
            config.domains.otlp.receiver.grpc.tls_configured = grpc;
            config.domains.otlp.receiver.http.tls_configured = http;
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);

            assert!(otlp.blocked().is_some(), "{:?}", (grpc, http));
        }
    }

    #[test]
    fn receiver_tls_without_a_proxy_flag_allows_otlp_ingest() {
        // With every flag false, ADP handles every signal itself, so the TLS is not proxied.
        let config = tls_configuration(false, false, false);
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(otlp.blocked().is_none());
        assert!(otlp.enabled());
        assert!(dp.active_pipelines(&otlp).contains(&Pipeline::Otlp));
    }

    #[test]
    fn receiver_ca_file_on_either_protocol_blocks_all_otlp_ingest() {
        const GRPC_KEY: &str = "otlp_config.receiver.protocols.grpc.tls.ca_file";
        const HTTP_KEY: &str = "otlp_config.receiver.protocols.http.tls.ca_file";

        for (grpc, http, keys) in [
            ("/ca.pem", "", vec![GRPC_KEY]),
            ("", "/ca.pem", vec![HTTP_KEY]),
            ("/ca.pem", "/ca.pem", vec![GRPC_KEY, HTTP_KEY]),
        ] {
            let mut config = pipeline_configuration(false, true, true, Proxy::default());
            let receiver = &mut config.domains.otlp.receiver;
            receiver.http.endpoint = "localhost:4318".to_string();
            receiver.grpc.tls.ca_file = grpc.to_string();
            receiver.http.tls.ca_file = http.to_string();
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let plan = OtlpPlan::without_loop_check(&dp);

            assert_eq!(plan.blocked(), Some(&OtlpBlock::ServerCaFile { keys }));
            assert_eq!(plan.routes(), OtlpRoutes::ALL_DISABLED);
            assert_eq!(dp.active_pipelines(&plan), HashSet::from([Pipeline::DogStatsD]));

            config.control.otlp = false;
            let dp = DataPlaneConfiguration::from_configuration(&config);
            assert_eq!(OtlpPlan::without_loop_check(&dp).blocked(), None);
        }
    }

    #[test]
    fn receiver_tls_blocks_nothing_while_otlp_is_off() {
        let mut config = tls_configuration(true, true, true);
        config.control.otlp = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(otlp.blocked().is_none());
        assert!(!otlp.enabled());
    }

    #[test]
    fn blocked_message_names_the_protocol_and_the_proxy_flags_that_are_set() {
        let mut config = tls_configuration(true, false, true);
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        assert_eq!(
            otlp.blocked().map(ToString::to_string).as_deref(),
            Some(
                "OTLP receiver TLS is not supported when ADP proxies OTLP signals to the Agent: remove tls from \
                otlp_config.receiver.protocols.grpc, or set data_plane.experimental.otlp.proxy.logs and \
                data_plane.experimental.otlp.proxy.traces to false"
            )
        );

        config.domains.otlp.receiver.grpc.tls_configured = false;
        config.domains.otlp.receiver.http.tls_configured = true;
        config.domains.otlp.proxy.logs_enabled = false;
        config.domains.otlp.proxy.metrics_enabled = true;
        config.domains.otlp.proxy.traces_enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        assert_eq!(
            otlp.blocked().map(ToString::to_string).as_deref(),
            Some(
                "OTLP receiver TLS is not supported when ADP proxies OTLP signals to the Agent: remove tls from \
                otlp_config.receiver.protocols.http, or set data_plane.experimental.otlp.proxy.metrics to false"
            )
        );

        config.domains.otlp.receiver.grpc.tls_configured = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        let message = otlp
            .blocked()
            .map(ToString::to_string)
            .expect("both protocols block OTLP ingest");
        assert!(
            message.contains(
                "remove tls from otlp_config.receiver.protocols.grpc and otlp_config.receiver.protocols.http,"
            ),
            "{message}"
        );
    }

    #[test]
    fn there_is_no_blocked_message_unless_otlp_is_blocked() {
        let config = tls_configuration(false, false, false);
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert_eq!(otlp.blocked().map(ToString::to_string), None);
    }

    #[test]
    fn a_blocked_otlp_pipeline_reports_no_missing_signals() {
        let mut config = tls_configuration(true, false, false);
        config.domains.otlp.receiver.metrics_enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert!(otlp.blocked().is_some());
        assert!(!dp.otlp_enabled_without_signals());
    }

    #[test]
    fn two_empty_receiver_endpoints_block_otlp_ingest() {
        // Like the Agent with no OTLP receiver protocol, ADP runs without OTLP ingest, and DogStatsD keeps running.
        let mut config = pipeline_configuration(false, true, true, Proxy::default());
        config.domains.otlp.receiver.grpc.endpoint = String::new();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);

        assert_eq!(otlp.blocked(), Some(&OtlpBlock::NoEndpoints));
        assert_eq!(
            otlp.blocked().map(ToString::to_string).as_deref(),
            Some(
                "The OTLP gRPC and HTTP receiver endpoints are both empty, so no OTLP server can start: set \
                `otlp_config.receiver.protocols.grpc.endpoint` or `otlp_config.receiver.protocols.http.endpoint`"
            )
        );
        assert_eq!(otlp.routes(), OtlpRoutes::ALL_DISABLED);
        assert!(!dp.otlp_enabled_without_signals());
        assert!(dp.data_pipelines_enabled(&otlp));
        assert_eq!(dp.active_pipelines(&otlp), HashSet::from([Pipeline::DogStatsD]));

        // One endpoint is enough.
        config.domains.otlp.receiver.http.endpoint = "localhost:4318".to_string();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        assert_eq!(otlp.blocked(), None);
        assert!(otlp.enabled());
    }

    #[test]
    fn two_empty_receiver_endpoints_get_one_error() {
        // Receiver TLS in proxy mode takes precedence.
        let mut config = tls_configuration(true, false, false);
        config.domains.otlp.receiver.grpc.endpoint = String::new();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        assert!(matches!(otlp.blocked(), Some(OtlpBlock::Tls { .. })));

        // So does a pipeline without signals, as the Agent rejects it before it reads the receiver.
        let mut config = pipeline_configuration(false, true, true, Proxy::default());
        config.domains.otlp.receiver.grpc.endpoint = String::new();
        config.domains.otlp.receiver.metrics_enabled = false;
        config.domains.otlp.receiver.logs_enabled = false;
        config.domains.otlp.traces.enabled = false;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        assert_eq!(otlp.blocked(), None);
        assert!(dp.otlp_enabled_without_signals());

        // Without OTLP, nothing is reported.
        let mut config = pipeline_configuration(false, true, false, Proxy::default());
        config.domains.otlp.receiver.grpc.endpoint = String::new();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        assert_eq!(otlp.blocked(), None);
    }

    /// Returns a configuration that accepts every OTLP signal, proxies the given signals, and listens on `grpc` and
    /// `http`.
    fn listener_configuration(metrics: bool, traces: bool, grpc: &str, http: &str) -> SalukiConfiguration {
        let mut config = pipeline_configuration(false, false, true, proxy(false, metrics, traces));
        let otlp = &mut config.domains.otlp;
        otlp.receiver.grpc.endpoint = grpc.to_string();
        otlp.receiver.http.endpoint = http.to_string();
        otlp.proxy.grpc_endpoint = "127.0.0.1:4319".to_string();
        otlp.proxy.http_endpoint = "127.0.0.1:4320".to_string();
        config
    }

    async fn otlp_proxy_loop(config: &SalukiConfiguration) -> Option<String> {
        let dp = DataPlaneConfiguration::from_configuration(config);
        OtlpPlan::resolve(&dp).await.blocked().map(ToString::to_string)
    }

    #[tokio::test]
    async fn an_otlp_proxy_destination_that_reaches_an_otlp_listener_blocks_otlp_ingest() {
        // The Agent's default relocation, configured as ADP's own gRPC listener.
        let config = listener_configuration(true, false, "127.0.0.1:4319", "127.0.0.1:4318");
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::resolve(&dp).await;

        assert!(matches!(otlp.blocked(), Some(OtlpBlock::Loop { .. })));
        assert_eq!(
            otlp.blocked().map(ToString::to_string).as_deref(),
            Some(
                "The OTLP proxy destination `data_plane.experimental.otlp.proxy.agent_receiver_grpc_endpoint` \
                (127.0.0.1:4319) reaches ADP's own OTLP listener `otlp_config.receiver.protocols.grpc.endpoint` \
                (tcp://127.0.0.1:4319), so ADP would proxy OTLP requests to itself: set \
                `data_plane.experimental.otlp.proxy.agent_receiver_grpc_endpoint` to the Agent's relocated OTLP \
                receiver, or change `otlp_config.receiver.protocols.grpc.endpoint`"
            )
        );
        assert!(!otlp.enabled());
        assert!(!dp.otlp_enabled_without_signals());
        assert_eq!(
            otlp.routes(),
            OtlpRoutes {
                metrics: OtlpRoute::Disabled,
                logs: OtlpRoute::Disabled,
                traces: OtlpRoute::Disabled,
            }
        );
        assert!(!dp.traces_pipeline_required(&otlp));
        assert!(!dp.active_pipelines(&otlp).contains(&Pipeline::Otlp));
    }

    #[tokio::test]
    async fn the_otlp_proxy_loop_check_resolves_addresses() {
        // A listener on every interface is reached through the loopback address.
        let config = listener_configuration(true, false, "0.0.0.0:4319", "127.0.0.1:4318");
        let message = otlp_proxy_loop(&config)
            .await
            .expect("a loop through the unspecified address");
        assert!(message.contains("(tcp://0.0.0.0:4319)"), "{message}");

        // A destination name resolves to the listener's address. The destination of either protocol counts.
        let mut config = listener_configuration(true, false, "127.0.0.1:4317", "127.0.0.1:4318");
        config.domains.otlp.proxy.http_endpoint = "localhost:4318".to_string();
        let message = otlp_proxy_loop(&config).await.expect("a loop through a host name");
        assert!(
            message.contains("`data_plane.experimental.otlp.proxy.agent_receiver_http_endpoint` (localhost:4318)"),
            "{message}"
        );
        assert!(
            message.contains("`otlp_config.receiver.protocols.http.endpoint`"),
            "{message}"
        );

        // Different ports don't loop.
        let config = listener_configuration(true, false, "0.0.0.0:4317", "0.0.0.0:4318");
        assert_eq!(otlp_proxy_loop(&config).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_otlp_proxy_destination_on_the_listener_socket_blocks_otlp_ingest() {
        let mut config = listener_configuration(false, true, "/run/adp/otlp.sock", "127.0.0.1:4318");
        config.domains.otlp.receiver.grpc.transport = otlp::GrpcTransport::Unix;
        config.domains.otlp.proxy.grpc_endpoint = "/run/adp/otlp.sock".to_string();
        let message = otlp_proxy_loop(&config).await.expect("a loop through the socket");
        assert!(message.contains("(unix:///run/adp/otlp.sock)"), "{message}");

        config.domains.otlp.proxy.grpc_endpoint = "/run/agent/otlp.sock".to_string();
        assert_eq!(otlp_proxy_loop(&config).await, None);
    }

    #[tokio::test]
    async fn the_otlp_proxy_loop_check_needs_a_proxied_signal() {
        // Every signal is internal.
        let config = listener_configuration(false, false, "127.0.0.1:4319", "127.0.0.1:4320");
        assert_eq!(otlp_proxy_loop(&config).await, None);

        // The only proxy flag is for a signal that isn't accepted, so nothing is proxied.
        let mut config = listener_configuration(false, true, "127.0.0.1:4319", "127.0.0.1:4320");
        config.domains.otlp.traces.enabled = false;
        assert_eq!(otlp_proxy_loop(&config).await, None);

        // A protocol without a listener proxies nothing.
        let config = listener_configuration(true, false, "", "127.0.0.1:4319");
        assert_eq!(otlp_proxy_loop(&config).await, None);
    }

    #[tokio::test]
    async fn an_invalid_otlp_proxy_destination_blocks_otlp_ingest() {
        // The destination of a protocol with a listener must be valid.
        let mut config = listener_configuration(true, false, "127.0.0.1:4317", "127.0.0.1:4318");
        config.domains.otlp.proxy.http_endpoint = "4320".to_string();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::resolve(&dp).await;

        assert!(matches!(otlp.blocked(), Some(OtlpBlock::InvalidDestination { .. })));
        assert_eq!(
            otlp.blocked().map(ToString::to_string).as_deref(),
            Some(
                "Invalid OTLP proxy destination \
                `data_plane.experimental.otlp.proxy.agent_receiver_http_endpoint`: Invalid address `4320`: expected a \
                host and a port."
            )
        );
        assert_eq!(otlp.routes(), OtlpRoutes::ALL_DISABLED);
        assert_eq!(otlp.proxy_destinations(), None);
        assert!(!otlp.enabled());
        assert!(!dp.otlp_enabled_without_signals());
        assert!(!dp.active_pipelines(&otlp).contains(&Pipeline::Otlp));

        // The destination of a protocol without a listener proxies nothing, so it isn't checked.
        config.domains.otlp.receiver.http.endpoint = String::new();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::resolve(&dp).await;
        assert_eq!(otlp.blocked(), None);
        assert!(otlp
            .proxy_destinations()
            .is_some_and(|d| d.http.is_none() && d.grpc.is_some()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_unix_grpc_receiver_without_an_endpoint_needs_no_grpc_destination() {
        // The default gRPC destination is a relative path for a Unix receiver, but nothing is proxied over gRPC.
        let mut config = listener_configuration(true, false, "", "127.0.0.1:4318");
        config.domains.otlp.receiver.grpc.transport = otlp::GrpcTransport::Unix;
        config.domains.otlp.proxy.grpc_endpoint = "127.0.0.1:4319".to_string();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::resolve(&dp).await;

        assert_eq!(otlp.blocked(), None);
        assert_eq!(otlp.routes().metrics, OtlpRoute::Proxied);
        assert_eq!(
            otlp.proxy_destinations(),
            Some(&OtlpProxyDestinations {
                grpc: None,
                http: Some(ProxyDestination::Tcp {
                    host: "127.0.0.1".to_string(),
                    port: 4320,
                }),
            })
        );

        // With a gRPC listener, the same destination isn't valid.
        config.domains.otlp.receiver.grpc.endpoint = "/run/adp/otlp.sock".to_string();
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::resolve(&dp).await;
        let message = otlp.blocked().map(ToString::to_string).expect("an invalid destination");
        assert!(
            message.contains("`data_plane.experimental.otlp.proxy.agent_receiver_grpc_endpoint`"),
            "{message}"
        );
        assert!(message.contains("absolute path"), "{message}");
        assert!(!otlp.enabled());
    }

    #[tokio::test]
    async fn an_otlp_plan_without_a_proxied_signal_has_no_proxy_destinations() {
        let config = listener_configuration(false, false, "127.0.0.1:4317", "127.0.0.1:4318");
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::resolve(&dp).await;

        assert!(otlp.enabled());
        assert_eq!(otlp.proxy_destinations(), None);
    }

    #[test]
    fn stop_timeout_is_the_configuration_stop_timeout() {
        let mut config = SalukiConfiguration::default();
        config.control.aggregator_stop_timeout = Duration::from_secs(3);
        config.shared.endpoints.forwarder.stop_timeout = Duration::from_secs(7);
        let dp = DataPlaneConfiguration::from_configuration(&config);
        assert_eq!(dp.stop_timeout(), Duration::from_secs(10));

        config.control.aggregator_stop_timeout = Duration::from_secs(10);
        let dp = DataPlaneConfiguration::from_configuration(&config);
        assert_eq!(dp.stop_timeout(), Duration::from_secs(17));

        config.control.stop_timeout = Some(Duration::ZERO);
        let dp = DataPlaneConfiguration::from_configuration(&config);
        assert_eq!(dp.stop_timeout(), Duration::ZERO);
    }
}
