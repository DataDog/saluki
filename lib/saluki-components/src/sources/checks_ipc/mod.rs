use std::num::NonZeroUsize;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use datadog_protos::checks::{
    check_data::Data,
    checks_server::{Checks, ChecksServer},
    event::{AlertType as ProtoAlertType, Event as ProtoEvent, Priority as ProtoPriority},
    log::{Log as ProtoLog, LogLevel},
    metric::{Metric as ProtoMetric, MetricType},
    opaque::Opaque as ProtoOpaque,
    service_check::{ServiceCheck as ProtoServiceCheck, Status as ServiceCheckStatus},
    SendCheckPayloadRequest, SendCheckPayloadResponse,
};
use metrics::Counter;
use saluki_common::time::get_unix_timestamp_nanos;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{sources::*, BuildContext},
    data_model::{
        event::{
            eventd::{AlertType, EventD, Priority},
            log::Log,
            metric::{context::Context, Metric},
            opaque::Opaque,
            service_check::{CheckStatus, ServiceCheck},
            Event, EventType,
        },
        tags::{Tag, TagSet},
    },
    observability::ComponentMetricsExt,
    runtime,
    topology::OutputDefinition,
};
use saluki_error::{generic_error, GenericError};
use saluki_io::net::{
    server::http::{Http2Config, HttpServer},
    ListenAddress,
};
use saluki_metrics::MetricsBuilder;
use stringtheory::MetaString;
use tokio::select;
use tokio::sync::mpsc::{self, error::TrySendError};
use tonic::{Response, Status};
use tracing::{debug, trace, warn};

/// The number of requests whose logs can wait for the logs output.
///
/// Each slot holds every log of one request, so this bounds the requests, not the logs or their size. With requests
/// of the maximum message size, a stalled logs output can hold this many times that size in queued logs.
const LOGS_QUEUE_CAPACITY: usize = 16;

/// Checks IPC source.
#[derive(Debug)]
pub struct ChecksIPCConfiguration {
    default_hostname: MetaString,
    grpc_endpoint: ListenAddress,
    max_message_size: NonZeroUsize,
}

impl ChecksIPCConfiguration {
    /// Creates a new `ChecksIPCConfiguration` with the given endpoint, hostname, and request limit in bytes.
    pub fn new(
        grpc_endpoint: ListenAddress, default_hostname: impl Into<MetaString>, max_message_size: NonZeroUsize,
    ) -> Self {
        Self {
            default_hostname: default_hostname.into(),
            grpc_endpoint,
            max_message_size,
        }
    }
}

#[async_trait]
impl SourceBuilder for ChecksIPCConfiguration {
    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: LazyLock<Vec<OutputDefinition<EventType>>> = LazyLock::new(|| {
            vec![
                OutputDefinition::named_output("metrics", EventType::Metric),
                OutputDefinition::named_output("logs", EventType::Log),
                OutputDefinition::named_output("events", EventType::EventD),
                OutputDefinition::named_output("service_checks", EventType::ServiceCheck),
                OutputDefinition::named_output("opaque", EventType::Opaque),
            ]
        });

        &OUTPUTS
    }

    async fn build(&self, _context: BuildContext) -> Result<Box<dyn Source + Send>, GenericError> {
        Ok(Box::new(ChecksIPC {
            grpc_endpoint: self.grpc_endpoint.clone(),
            default_hostname: self.default_hostname.clone(),
            max_message_size: self.max_message_size,
        }))
    }
}

impl MemoryBounds for ChecksIPCConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // Capture the size of the heap allocation when the component is built.
        builder.minimum().with_single_value::<ChecksIPC>("checks_ipc");
    }
}

struct ChecksIPC {
    grpc_endpoint: ListenAddress,
    default_hostname: MetaString,
    max_message_size: NonZeroUsize,
}

#[async_trait]
impl Source for ChecksIPC {
    async fn run(self: Box<Self>, mut context: SourceContext) -> Result<(), GenericError> {
        let ChecksIPC {
            grpc_endpoint,
            default_hostname,
            max_message_size,
        } = *self;

        let mut health = context.take_health_handle();

        let (events_tx, mut events_rx) = mpsc::channel(16);
        // Logs have a queue and a dispatch task of their own, and a request never waits for room in that queue. Thus, a
        // logs output that stopped accepting events never holds up metrics, events, or service checks, even those that
        // share a request with logs.
        let (logs_tx, logs_rx) = mpsc::channel(LOGS_QUEUE_CAPACITY);
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let logs_dropped_full = metrics_builder.register_counter_with_tags(
            "component_events_dropped_total",
            ["intentional:false", "drop_reason:logs_queue_full"],
        );
        let logs_dropped_closed = metrics_builder.register_counter_with_tags(
            "component_events_dropped_total",
            ["intentional:false", "drop_reason:logs_queue_closed"],
        );

        let ListenAddress::Tcp(grpc_socket_addr) = grpc_endpoint else {
            return Err(generic_error!("Checks IPC gRPC endpoint must be a TCP address."));
        };

        // This endpoint only ever speaks gRPC, so it is restricted to HTTP/2: an HTTP/1.1 caller here is a client bug,
        // and rejecting it at the protocol level says so more clearly than routing it and answering with a 404.
        let grpc_server = HttpServer::from_listen_address(ListenAddress::Tcp(grpc_socket_addr))
            .add_grpc_service(
                ChecksServer::new(ChecksService {
                    events_tx,
                    logs_tx,
                    logs_dropped_full,
                    logs_dropped_closed,
                    default_hostname,
                })
                .max_decoding_message_size(max_message_size.get()),
            )
            .with_http2_only()
            .with_http2_config(Http2Config::grpc_defaults())
            .with_worker_pool(context.topology_context().global_thread_pool().clone());
        #[cfg(test)]
        let grpc_server = grpc_server.with_server_id("checks-ipc");

        // The server stops when this source is told to stop, and the channel closes once it exits. Thus, the loop below
        // dispatches every event that the server accepted before it ends.
        runtime::nested_supervisor(grpc_server.into_supervisor())
            .needed()
            .stops_with_owner()
            .spawn();

        // The logs dispatch task ends after the server exits and the logs queue closes. This can take longer than the
        // default timeout of a closure-based child. Thus, the task has no timeout of its own, and the component's
        // shutdown timeout halts it with the source.
        runtime::worker("logs_dispatch", dispatch_logs(logs_rx, context.clone()))
            .with_shutdown_timeout(Duration::MAX)
            .needed()
            .spawn();

        health.mark_ready();
        debug!("Checks IPC source started.");

        loop {
            select! {
                _ = health.live() => continue,
                maybe_event = events_rx.recv() => {
                    let Some(event) = maybe_event else {
                        break;
                    };

                    let output_name = match &event {
                        Event::Metric(_) => "metrics",
                        Event::EventD(_) => "events",
                        Event::ServiceCheck(_) => "service_checks",
                        Event::Opaque(_) => "opaque",
                        _ => continue,
                    };

                    if let Err(e) = context.dispatcher().dispatch_one_named(output_name, event).await {
                        warn!("Failed to dispatch {output_name} event: {:?}", e);
                    }
                },
            }
        }

        debug!("Checks IPC source stopped.");
        Ok(())
    }
}

struct ChecksService {
    events_tx: mpsc::Sender<Event>,
    logs_tx: mpsc::Sender<Vec<Event>>,
    logs_dropped_full: Counter,
    logs_dropped_closed: Counter,
    default_hostname: MetaString,
}

impl ChecksService {
    /// Queues the logs of one request for the logs output, or drops them all if the queue is full.
    fn queue_logs(&self, logs: Vec<Event>) {
        let count = logs.len();
        match self.logs_tx.try_send(logs) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                debug!(count, "Logs queue is full. Dropping check logs.");
                self.logs_dropped_full.increment(count as u64);
            }
            Err(TrySendError::Closed(_)) => {
                warn!(count, "Logs queue is closed. Dropping check logs.");
                self.logs_dropped_closed.increment(count as u64);
            }
        }
    }
}

#[async_trait]
impl Checks for ChecksService {
    async fn send_check_payload(
        &self, request: tonic::Request<SendCheckPayloadRequest>,
    ) -> Result<Response<SendCheckPayloadResponse>, Status> {
        trace!("Received check payload.");

        let payload = request.into_inner();
        let mut logs = Vec::new();
        for check_data in payload.data.into_iter().filter_map(|data| data.data) {
            let Some(event) = check_data_to_event(check_data, &self.default_hostname) else {
                continue;
            };

            if matches!(event, Event::Log(_)) {
                logs.push(event);
                // Logs do not wait on a channel, so a request with many logs yields here to other tasks on the worker.
                tokio::task::consume_budget().await;
            } else if let Err(e) = self.events_tx.send(event).await {
                warn!("Failed to send check event: {:?}", e);
            }
        }

        if !logs.is_empty() {
            self.queue_logs(logs);
        }

        Ok(Response::new(SendCheckPayloadResponse {}))
    }
}

/// Dispatches the queued check logs to the logs output.
async fn dispatch_logs(mut logs_rx: mpsc::Receiver<Vec<Event>>, context: SourceContext) {
    while let Some(logs) = logs_rx.recv().await {
        let result = match context.dispatcher().buffered_named("logs") {
            Ok(dispatcher) => dispatcher.send_all(logs).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            warn!(error = %e, "Failed to dispatch check logs.");
        }
    }

    debug!("Checks IPC logs dispatch stopped.");
}

fn check_data_to_event(check_data: Data, default_hostname: &MetaString) -> Option<Event> {
    // Each arm exhaustively destructures its proto message (no `..`) so adding a new field
    // upstream becomes a compile error here until it's mapped or explicitly ignored.
    match check_data {
        Data::Metric(metric) => {
            let ProtoMetric {
                r#type,
                name,
                value,
                timestamp,
                tags,
                hostname,
                interval_secs,
            } = metric;

            let metric_type = MetricType::try_from(r#type).ok()?;

            let tags = tags.into_iter().map(Tag::from).collect::<TagSet>();
            let mut context = Context::from_parts(name, tags.into_shared());
            let hostname = if hostname.is_empty() {
                default_hostname.clone()
            } else {
                MetaString::from(hostname)
            };
            context = context.with_host(Some(hostname));
            let metric = match metric_type {
                MetricType::Counter => Metric::counter(context, (timestamp, value)),
                MetricType::Gauge => Metric::gauge(context, (timestamp, value)),
                MetricType::Rate => {
                    if interval_secs == 0 {
                        warn!("Received rate metric from check with interval of zero. Skipping.");
                        return None;
                    }
                    Metric::rate(context, (timestamp, value), Duration::from_secs(interval_secs))
                }
                MetricType::Histogram => Metric::histogram(context, (timestamp, value)),
                MetricType::Unspecified => {
                    warn!("Received metric with unspecified type. Skipping.");
                    return None;
                }
            };
            Some(Event::Metric(metric))
        }
        Data::Log(log) => {
            let ProtoLog { message, level } = log;

            let level = LogLevel::try_from(level).ok()?;
            let status = log_level_to_log_status(level);

            Some(Event::Log(
                Log::new(message)
                    .with_status(status)
                    .with_ingestion_timestamp(get_unix_timestamp_nanos()),
            ))
        }
        Data::Event(event) => {
            let ProtoEvent {
                title,
                text,
                priority,
                hostname,
                tags,
                alert_type,
                aggregation_key,
                source_type_name,
                timestamp,
            } = event;

            let tags = tags.into_iter().map(Tag::from).collect::<TagSet>();
            let mut eventd = EventD::new(title, text)
                .with_timestamp(timestamp)
                .with_tags(tags.into_shared());

            if !hostname.is_empty() {
                eventd.set_hostname(MetaString::from(hostname));
            }
            if !aggregation_key.is_empty() {
                eventd.set_aggregation_key(MetaString::from(aggregation_key));
            }
            if !source_type_name.is_empty() {
                eventd.set_source_type_name(MetaString::from(source_type_name));
            }
            if let Some(p) = ProtoPriority::try_from(priority)
                .ok()
                .and_then(proto_priority_to_priority)
            {
                eventd.set_priority(p);
            }
            if let Some(a) = ProtoAlertType::try_from(alert_type)
                .ok()
                .and_then(proto_alert_type_to_alert_type)
            {
                eventd.set_alert_type(a);
            }
            Some(Event::EventD(eventd))
        }
        Data::ServiceCheck(sc) => {
            let ProtoServiceCheck {
                status,
                name,
                message,
                tags,
                hostname,
            } = sc;

            let Some(status) = ServiceCheckStatus::try_from(status)
                .ok()
                .and_then(service_check_status_to_check_status)
            else {
                warn!(
                    "Received service check with unspecified or invalid status: {}. Skipping.",
                    status
                );
                return None;
            };
            let tags = tags.into_iter().map(Tag::from).collect::<TagSet>();
            let mut service_check = ServiceCheck::new(name, status)
                .with_message(MetaString::from(message))
                .with_tags(tags.into_shared());
            if !hostname.is_empty() {
                service_check.set_hostname(MetaString::from(hostname));
            }
            Some(Event::ServiceCheck(service_check))
        }
        Data::Opaque(opaque) => {
            let ProtoOpaque { type_name, data } = opaque;
            Some(Event::Opaque(Opaque::new(type_name, data)))
        }
    }
}

/// Returns the status of a check log, as one of the lowercase log statuses of the intake protocol.
fn log_level_to_log_status(log_level: LogLevel) -> &'static str {
    match log_level {
        LogLevel::Trace => "trace",
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warning => "warn",
        LogLevel::Error => "error",
        LogLevel::Critical => "emergency",
        _ => "info",
    }
}

fn service_check_status_to_check_status(status: ServiceCheckStatus) -> Option<CheckStatus> {
    match status {
        ServiceCheckStatus::Ok => Some(CheckStatus::Ok),
        ServiceCheckStatus::Warning => Some(CheckStatus::Warning),
        ServiceCheckStatus::Critical => Some(CheckStatus::Critical),
        ServiceCheckStatus::Unknown => Some(CheckStatus::Unknown),
        ServiceCheckStatus::Unspecified => None,
    }
}

fn proto_priority_to_priority(priority: ProtoPriority) -> Option<Priority> {
    match priority {
        ProtoPriority::Normal => Some(Priority::Normal),
        ProtoPriority::Low => Some(Priority::Low),
        ProtoPriority::Unspecified => None,
    }
}

fn proto_alert_type_to_alert_type(alert_type: ProtoAlertType) -> Option<AlertType> {
    match alert_type {
        ProtoAlertType::Info => Some(AlertType::Info),
        ProtoAlertType::Error => Some(AlertType::Error),
        ProtoAlertType::Warning => Some(AlertType::Warning),
        ProtoAlertType::Success => Some(AlertType::Success),
        ProtoAlertType::Unspecified => None,
    }
}

#[cfg(test)]
mod logs_on_the_wire;

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use datadog_agent_event_platform::{EventPlatformEvent, Origin, TRACKS};
    use datadog_protos::checks::{
        check_data::Data,
        checks_client::ChecksClient,
        event::Event as ProtoEvent,
        log::Log as ProtoLog,
        metric::{Metric as ProtoMetric, MetricType as ProtoMetricType},
        service_check::{ServiceCheck as ProtoServiceCheck, Status as ProtoServiceCheckStatus},
        CheckData,
    };
    use prost::Message as _;
    use saluki_core::components::test_util::TestComponentDriver;
    use saluki_core::data_model::event::metric::MetricValues;
    use saluki_core::runtime::{
        state::{DataspaceUpdate, IdentifierFilter},
        test_util::TestSupervisor,
    };
    use saluki_io::net::BoundListenAddress;
    use saluki_metrics::test::TestRecorder;
    use tonic::transport::{Channel, Endpoint};
    use tonic::Code;

    use super::*;

    fn metric_data(
        r#type: i32, name: &str, value: f64, timestamp: u64, interval_secs: u64, tags: &[&str], hostname: &str,
    ) -> Data {
        Data::Metric(ProtoMetric {
            r#type,
            name: name.to_string(),
            value,
            timestamp,
            tags: tags.iter().map(|t| (*t).to_string()).collect(),
            hostname: hostname.to_string(),
            interval_secs,
        })
    }

    fn log_data(level: i32, message: &str) -> Data {
        Data::Log(ProtoLog {
            message: message.to_string(),
            level,
        })
    }

    fn event_data(title: &str, text: &str, timestamp: u64, tags: &[&str], hostname: &str) -> Data {
        Data::Event(ProtoEvent {
            title: title.to_string(),
            text: text.to_string(),
            priority: 0,
            hostname: hostname.to_string(),
            tags: tags.iter().map(|t| (*t).to_string()).collect(),
            alert_type: 0,
            aggregation_key: String::new(),
            source_type_name: String::new(),
            timestamp,
        })
    }

    fn service_check_data(status: i32, name: &str, message: &str, tags: &[&str], hostname: &str) -> Data {
        Data::ServiceCheck(ProtoServiceCheck {
            status,
            name: name.to_string(),
            message: message.to_string(),
            tags: tags.iter().map(|t| (*t).to_string()).collect(),
            hostname: hostname.to_string(),
        })
    }

    fn check_data_to_event_for_tests(check_data: Data) -> Option<Event> {
        check_data_to_event(check_data, &MetaString::from_static("default-host"))
    }

    async fn connect(supervisor: &TestSupervisor) -> Channel {
        let mut subscription = supervisor
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-checks-ipc"));
        let address = match tokio::time::timeout(Duration::from_secs(5), subscription.recv()).await {
            Ok(Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(address)))) => address,
            update => panic!("expected a bound TCP address, got {update:?}"),
        };
        Endpoint::from_shared(format!("http://{address}"))
            .expect("endpoint should parse")
            .connect_timeout(Duration::from_secs(5))
            .connect()
            .await
            .expect("checks IPC client should connect")
    }

    #[test]
    fn metric_counter_conversion() {
        let event = check_data_to_event_for_tests(metric_data(
            ProtoMetricType::Counter as i32,
            "my_counter",
            1.0,
            1234,
            0,
            &["tag1:value1", "tag2:value2"],
            "",
        ))
        .expect("counter should convert");

        let Event::Metric(metric) = event else {
            panic!("expected Metric event");
        };
        assert_eq!(metric.context().name(), "my_counter");
        assert!(metric.context().tags().has_tag("tag1:value1"));
        assert!(metric.context().tags().has_tag("tag2:value2"));
        assert!(matches!(metric.values(), MetricValues::Counter(_)));
    }

    #[test]
    fn metric_gauge_conversion() {
        let event = check_data_to_event_for_tests(metric_data(
            ProtoMetricType::Gauge as i32,
            "my_gauge",
            42.0,
            1234,
            0,
            &[],
            "",
        ))
        .expect("gauge should convert");
        let Event::Metric(metric) = event else {
            panic!("expected Metric event");
        };
        assert!(matches!(metric.values(), MetricValues::Gauge(_)));
    }

    #[test]
    fn metric_histogram_conversion() {
        let event = check_data_to_event_for_tests(metric_data(
            ProtoMetricType::Histogram as i32,
            "my_hist",
            1.0,
            1234,
            0,
            &[],
            "",
        ))
        .expect("histogram should convert");
        let Event::Metric(metric) = event else {
            panic!("expected Metric event");
        };
        assert!(matches!(metric.values(), MetricValues::Histogram(_)));
    }

    #[test]
    fn metric_rate_conversion_uses_interval() {
        let event = check_data_to_event_for_tests(metric_data(
            ProtoMetricType::Rate as i32,
            "my_rate",
            10.0,
            1234,
            60,
            &[],
            "",
        ))
        .expect("rate should convert");
        let Event::Metric(metric) = event else {
            panic!("expected Metric event");
        };
        match metric.values() {
            MetricValues::Rate(_, interval) => assert_eq!(*interval, Duration::from_secs(60)),
            other => panic!("expected Rate values, got {other:?}"),
        }
    }

    #[test]
    fn metric_rate_with_zero_interval_is_skipped() {
        let event = check_data_to_event_for_tests(metric_data(
            ProtoMetricType::Rate as i32,
            "my_rate",
            10.0,
            1234,
            0,
            &[],
            "",
        ));
        assert!(event.is_none(), "rate with zero interval must be skipped");
    }

    #[test]
    fn metric_unspecified_type_is_skipped() {
        let event = check_data_to_event_for_tests(metric_data(
            ProtoMetricType::Unspecified as i32,
            "x",
            1.0,
            1234,
            0,
            &[],
            "",
        ));
        assert!(event.is_none(), "unspecified metric type must be skipped");
    }

    #[test]
    fn metric_unknown_type_is_skipped() {
        // Any i32 outside the proto enum range fails MetricType::try_from.
        let event = check_data_to_event_for_tests(metric_data(99, "x", 1.0, 1234, 0, &[], ""));
        assert!(event.is_none(), "unknown metric type must be skipped");
    }

    #[test]
    fn log_unknown_level_is_skipped() {
        // 99 is not part of the LogLevel proto enum, so try_from returns Err.
        let event = check_data_to_event_for_tests(log_data(99, "hello"));
        assert!(event.is_none(), "unknown log level must be skipped");
    }

    #[test]
    fn event_conversion_preserves_fields() {
        let event = check_data_to_event_for_tests(event_data("title", "body", 1234, &["env:prod", "team:foo"], ""))
            .expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.title(), "title");
        assert_eq!(ev.text(), "body");
        assert_eq!(ev.timestamp(), Some(1234));
        assert!(ev.tags().has_tag("env:prod"));
        assert!(ev.tags().has_tag("team:foo"));
    }

    #[test]
    fn service_check_status_mapping() {
        let cases = [
            (ProtoServiceCheckStatus::Ok, CheckStatus::Ok),
            (ProtoServiceCheckStatus::Warning, CheckStatus::Warning),
            (ProtoServiceCheckStatus::Critical, CheckStatus::Critical),
            (ProtoServiceCheckStatus::Unknown, CheckStatus::Unknown),
        ];

        for (proto_status, expected) in cases {
            let event = check_data_to_event_for_tests(service_check_data(proto_status as i32, "n", "m", &[], ""))
                .unwrap_or_else(|| panic!("status {proto_status:?} should convert"));
            let Event::ServiceCheck(sc) = event else {
                panic!("expected ServiceCheck event for {proto_status:?}");
            };
            assert_eq!(sc.status(), expected, "status {proto_status:?}");
        }
    }

    #[test]
    fn service_check_unspecified_status_is_skipped() {
        let event = check_data_to_event_for_tests(service_check_data(
            ProtoServiceCheckStatus::Unspecified as i32,
            "n",
            "m",
            &[],
            "",
        ));
        assert!(event.is_none(), "service check with unspecified status must be skipped");
    }

    #[test]
    fn service_check_unknown_status_value_is_skipped() {
        // 99 is outside the proto Status enum, so try_from returns Err.
        let event = check_data_to_event_for_tests(service_check_data(99, "n", "m", &[], ""));
        assert!(
            event.is_none(),
            "service check with out-of-range status must be skipped"
        );
    }

    #[test]
    fn service_check_preserves_name_message_and_tags() {
        let event = check_data_to_event_for_tests(service_check_data(
            ProtoServiceCheckStatus::Ok as i32,
            "my.check",
            "all good",
            &["env:prod"],
            "",
        ))
        .expect("service check should convert");
        let Event::ServiceCheck(sc) = event else {
            panic!("expected ServiceCheck event");
        };
        assert_eq!(sc.name(), "my.check");
        assert_eq!(sc.status(), CheckStatus::Ok);
        assert_eq!(sc.message(), Some("all good"));
        assert!(sc.tags().has_tag("env:prod"));
    }

    #[test]
    fn metric_hostname_propagates() {
        let event = check_data_to_event_for_tests(metric_data(
            ProtoMetricType::Counter as i32,
            "n",
            1.0,
            0,
            0,
            &[],
            "host-a",
        ))
        .expect("metric should convert");
        let Event::Metric(m) = event else {
            panic!("expected Metric event");
        };
        assert_eq!(m.context().host(), Some("host-a"));
    }

    #[test]
    fn metric_empty_hostname_uses_default_host() {
        let event =
            check_data_to_event_for_tests(metric_data(ProtoMetricType::Counter as i32, "n", 1.0, 0, 0, &[], ""))
                .expect("metric should convert");
        let Event::Metric(m) = event else {
            panic!("expected Metric event");
        };
        assert_eq!(m.context().host(), Some("default-host"));
    }

    #[test]
    fn eventd_hostname_propagates() {
        let event =
            check_data_to_event_for_tests(event_data("title", "body", 0, &[], "host-b")).expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.hostname(), Some("host-b"));
    }

    #[test]
    fn eventd_empty_hostname_stays_unset() {
        let event =
            check_data_to_event_for_tests(event_data("title", "body", 0, &[], "")).expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.hostname(), None);
    }

    #[test]
    fn service_check_hostname_propagates() {
        let event = check_data_to_event_for_tests(service_check_data(
            ProtoServiceCheckStatus::Ok as i32,
            "n",
            "m",
            &[],
            "host-c",
        ))
        .expect("service check should convert");
        let Event::ServiceCheck(sc) = event else {
            panic!("expected ServiceCheck event");
        };
        assert_eq!(sc.hostname(), Some("host-c"));
    }

    #[test]
    fn service_check_empty_hostname_stays_unset() {
        let event = check_data_to_event_for_tests(service_check_data(
            ProtoServiceCheckStatus::Ok as i32,
            "n",
            "m",
            &[],
            "",
        ))
        .expect("service check should convert");
        let Event::ServiceCheck(sc) = event else {
            panic!("expected ServiceCheck event");
        };
        assert_eq!(sc.hostname(), None);
    }

    #[test]
    fn eventd_priority_propagates() {
        let event = check_data_to_event_for_tests(Data::Event(ProtoEvent {
            priority: ProtoPriority::Low as i32,
            ..Default::default()
        }))
        .expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.priority(), Some(Priority::Low));
    }

    #[test]
    fn eventd_alert_type_propagates() {
        let event = check_data_to_event_for_tests(Data::Event(ProtoEvent {
            alert_type: ProtoAlertType::Warning as i32,
            ..Default::default()
        }))
        .expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.alert_type(), Some(AlertType::Warning));
    }

    #[test]
    fn eventd_aggregation_key_propagates() {
        let event = check_data_to_event_for_tests(Data::Event(ProtoEvent {
            aggregation_key: "agg-key-1".to_string(),
            ..Default::default()
        }))
        .expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.aggregation_key(), Some("agg-key-1"));
    }

    #[test]
    fn eventd_source_type_name_propagates() {
        let event = check_data_to_event_for_tests(Data::Event(ProtoEvent {
            source_type_name: "my-source".to_string(),
            ..Default::default()
        }))
        .expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.source_type_name(), Some("my-source"));
    }

    #[test]
    fn eventd_unspecified_proto_keeps_saluki_defaults() {
        // A default-initialized ProtoEvent has priority=0 (Unspecified), alert_type=0 (Unspecified),
        // and all strings empty. Our mapping treats Unspecified as "source did not set it", so
        // `EventD::new`'s defaults (priority=Normal, alert_type=Info) survive, while the empty
        // string fields stay unset.
        let event = check_data_to_event_for_tests(Data::Event(ProtoEvent::default())).expect("event should convert");
        let Event::EventD(ev) = event else {
            panic!("expected EventD event");
        };
        assert_eq!(ev.priority(), Some(Priority::Normal));
        assert_eq!(ev.alert_type(), Some(AlertType::Info));
        assert_eq!(ev.aggregation_key(), None);
        assert_eq!(ev.source_type_name(), None);
        assert_eq!(ev.hostname(), None);
    }

    #[tokio::test]
    async fn accepted_events_are_dispatched_before_the_source_stops() {
        // More than the internal channel holds.
        const METRICS: usize = 64;

        // The output holds one buffer, so the request is still being handled when the source is told to stop.
        let (mut control, mut outputs) = TestComponentDriver::options()
            .with_interconnect_capacity(NonZeroUsize::MIN)
            .source(ChecksIPCConfiguration::new(
                ListenAddress::tcp_loopback(0),
                "test-host",
                NonZeroUsize::new(64 * 1024).unwrap(),
            ))
            .await
            .expect("source should build");
        let mut metrics = outputs.take_named_output("metrics");
        let channel = connect(control.supervisor()).await;

        let request = SendCheckPayloadRequest {
            data: (0..METRICS)
                .map(|i| CheckData {
                    data: Some(metric_data(
                        ProtoMetricType::Gauge as i32,
                        &format!("metric_{i}"),
                        1.0,
                        0,
                        0,
                        &[],
                        "",
                    )),
                })
                .collect(),
        };
        let response = tokio::spawn(async move { ChecksClient::new(channel).send_check_payload(request).await });

        let first = metrics.next().await.expect("the first metric should arrive");
        control.signal_shutdown();
        let (result, rest) = tokio::join!(control.wait(), metrics.collect_events());
        result.expect("source should stop cleanly");
        response
            .await
            .expect("request task should not panic")
            .expect("request should succeed");
        assert_eq!(
            first.len() + rest.len(),
            METRICS,
            "every accepted metric must be dispatched"
        );
    }

    #[tokio::test]
    async fn a_stalled_logs_output_does_not_hold_up_other_signals_in_the_same_request() {
        // More log requests than the logs output, the logs dispatch task, and the logs queue together hold.
        const LOG_REQUESTS: usize = LOGS_QUEUE_CAPACITY + 8;
        // More logs per request than the internal events channel holds.
        const LOGS_PER_REQUEST: usize = 32;

        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let (mut control, mut outputs) = TestComponentDriver::options()
            .with_component_id("checks_ipc_test")
            .with_interconnect_capacity(NonZeroUsize::MIN)
            .source(ChecksIPCConfiguration::new(
                ListenAddress::tcp_loopback(0),
                "test-host",
                NonZeroUsize::new(64 * 1024).unwrap(),
            ))
            .await
            .expect("source should build");
        let mut metrics = outputs.take_named_output("metrics");
        let mut events = outputs.take_named_output("events");
        let mut service_checks = outputs.take_named_output("service_checks");
        // Held open and never read, so the logs output stops accepting events.
        let logs_output = outputs.take_named_output("logs");
        let mut client = ChecksClient::new(connect(control.supervisor()).await);

        let logs = |request: usize| {
            (0..LOGS_PER_REQUEST).map(move |i| CheckData {
                data: Some(log_data(LogLevel::Info as i32, &format!("log {request}.{i}"))),
            })
        };

        // Every request has logs first, then a metric, an event, and a service check. The logs fill the logs output and
        // then the logs queue, and each request must still return and deliver its other signals.
        for request in 0..LOG_REQUESTS {
            let data = logs(request)
                .chain([
                    CheckData {
                        data: Some(metric_data(ProtoMetricType::Gauge as i32, "m", 1.0, 0, 0, &[], "")),
                    },
                    CheckData {
                        data: Some(event_data("title", "text", 0, &[], "")),
                    },
                    CheckData {
                        data: Some(service_check_data(
                            ProtoServiceCheckStatus::Ok as i32,
                            "sc",
                            "",
                            &[],
                            "",
                        )),
                    },
                ])
                .collect();
            tokio::time::timeout(
                Duration::from_secs(5),
                client.send_check_payload(SendCheckPayloadRequest { data }),
            )
            .await
            .unwrap_or_else(|_| panic!("request {request} should not wait for the logs output"))
            .expect("the checks server should accept the request");

            for (name, output) in [
                ("metrics", &mut metrics),
                ("events", &mut events),
                ("service_checks", &mut service_checks),
            ] {
                let buffer = tokio::time::timeout(Duration::from_secs(5), output.next())
                    .await
                    .unwrap_or_else(|_| panic!("request {request} should reach the {name} output"))
                    .expect("the output should stay open");
                assert_eq!(
                    buffer.len(),
                    1,
                    "expected one event on the {name} output, got {buffer:?}"
                );
            }
        }

        let tags: &[(&str, &str)] = &[
            ("component_id", "checks_ipc_test"),
            ("component_type", "source"),
            ("drop_reason", "logs_queue_full"),
            ("intentional", "false"),
        ];
        let dropped = recorder
            .counter(("component_events_dropped_total", tags))
            .expect("dropped logs should be counted");
        assert!(dropped > 0, "the logs queue should have overflowed");
        assert_eq!(
            dropped % LOGS_PER_REQUEST as u64,
            0,
            "a request's logs are dropped together"
        );

        // Dropping the logs output releases the logs dispatch task, so the source can stop.
        drop(logs_output);
        control.signal_shutdown();
        control.wait().await.expect("source should stop cleanly");
    }

    #[tokio::test]
    async fn queued_logs_are_dispatched_before_the_source_stops() {
        // Fewer requests than the logs queue holds, so no logs are dropped.
        const REQUESTS: usize = 4;
        const LOGS_PER_REQUEST: usize = 4;

        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        // The logs output holds one buffer, so most logs are still queued when the source is told to stop.
        let (mut control, mut outputs) = TestComponentDriver::options()
            .with_component_id("checks_ipc_test")
            .with_interconnect_capacity(NonZeroUsize::MIN)
            .source(ChecksIPCConfiguration::new(
                ListenAddress::tcp_loopback(0),
                "test-host",
                NonZeroUsize::new(64 * 1024).unwrap(),
            ))
            .await
            .expect("source should build");
        let mut logs = outputs.take_named_output("logs");
        let mut client = ChecksClient::new(connect(control.supervisor()).await);

        for request in 0..REQUESTS {
            let data = (0..LOGS_PER_REQUEST)
                .map(|i| CheckData {
                    data: Some(log_data(LogLevel::Info as i32, &format!("log {request}.{i}"))),
                })
                .collect();
            client
                .send_check_payload(SendCheckPayloadRequest { data })
                .await
                .expect("the checks server should accept the request");
        }

        control.signal_shutdown();
        let (result, dispatched) = tokio::join!(control.wait(), logs.collect_events());
        result.expect("source should stop cleanly");
        assert_eq!(
            dispatched.len(),
            REQUESTS * LOGS_PER_REQUEST,
            "every queued log must be dispatched"
        );

        let tags: &[(&str, &str)] = &[
            ("component_id", "checks_ipc_test"),
            ("component_type", "source"),
            ("output", "logs"),
        ];
        assert_eq!(
            recorder.counter(("component_events_sent_total", tags)),
            Some((REQUESTS * LOGS_PER_REQUEST) as u64),
            "each dispatched log must be counted once"
        );
    }

    #[tokio::test]
    async fn the_server_enforces_the_configured_message_size() {
        let request = SendCheckPayloadRequest {
            data: vec![CheckData {
                data: Some(log_data(LogLevel::Info as i32, "test log")),
            }],
        };
        let limit = NonZeroUsize::new(request.encoded_len()).unwrap();
        let (mut control, _outputs) = TestComponentDriver::source(ChecksIPCConfiguration::new(
            ListenAddress::tcp_loopback(0),
            "test-host",
            limit,
        ))
        .await
        .expect("source should build");
        let mut client = ChecksClient::new(connect(control.supervisor()).await);

        let mut oversized = request.clone();
        oversized.data.push(CheckData::default());
        let error = client
            .send_check_payload(oversized)
            .await
            .expect_err("the server should reject a request above the limit");
        assert_eq!(error.code(), Code::OutOfRange);
        client
            .send_check_payload(request)
            .await
            .expect("the server should accept a request exactly at the limit");

        control.signal_shutdown();
        control.wait().await.expect("source should stop cleanly");
    }

    #[tokio::test]
    async fn the_largest_event_platform_event_reaches_the_opaque_output() {
        // The largest event that the Datadog Agent forwards by default. It is larger than the default limit of gRPC.
        let track = TRACKS
            .iter()
            .max_by_key(|track| track.default_batch_max_content_size)
            .expect("should have tracks");
        let origin = Origin {
            product: "datadog-agent",
            version: "7.70.0",
            hostname: "test-host",
            ecs_task_arn: None,
        };
        let body = Bytes::from(vec![b'x'; track.default_batch_max_content_size]);
        let opaque = Opaque::encode(&EventPlatformEvent::new(track.event_type, track.headers(&origin), body));

        let (mut control, mut outputs) = TestComponentDriver::source(ChecksIPCConfiguration::new(
            ListenAddress::tcp_loopback(0),
            "test-host",
            NonZeroUsize::new(32 * 1024 * 1024).unwrap(),
        ))
        .await
        .expect("source should build");
        let mut opaque_output = outputs.take_named_output("opaque");

        let request = SendCheckPayloadRequest {
            data: vec![CheckData {
                data: Some(Data::Opaque(ProtoOpaque {
                    type_name: opaque.type_name().to_string(),
                    data: opaque.data().clone(),
                })),
            }],
        };
        ChecksClient::new(connect(control.supervisor()).await)
            .send_check_payload(request)
            .await
            .expect("the server should accept the event");

        let events = opaque_output.next().await.expect("the event should arrive");
        assert_eq!(events.into_iter().collect::<Vec<_>>(), vec![Event::Opaque(opaque)]);

        control.signal_shutdown();
        control.wait().await.expect("source should stop cleanly");
    }
}
