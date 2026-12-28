//! `send_otlp_logs`: one OTLP logs request, written in the case, sent to each of the step's destinations.
//!
//! The step builds an `ExportLogsServiceRequest` from `resources`, and sends it as protobuf in a `POST` to `/v1/logs`
//! of each endpoint in `to`, once. Every destination gets the same request, so both sides of a comparison get the same
//! logs.
//! The strings of `resources` take references, so a log can name a workload that exists only once the case runs, such
//! as `{{ load.container_id }}`. Wait for each endpoint with an earlier step, such as `port_listening`.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use otlp_protos::opentelemetry::proto::collector::logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse};
use otlp_protos::opentelemetry::proto::common::v1::{any_value, AnyValue, InstrumentationScope, KeyValue};
use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use otlp_protos::opentelemetry::proto::resource::v1::Resource;
use prost::Message as _;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use reqwest::Method;
use serde::Deserialize;
use tokio::time::Instant;

use super::stopped;
use crate::core::case::Timeout;
use crate::core::handle::{HandleError, HttpReply, HttpRequestSpec};
use crate::core::record::StepStatus;
use crate::core::step::{EndpointOperation, Need, Step, StepContext, StepFactory, StepFields, StepPurpose, StepReport};
use crate::core::template::Template;

/// The path of the OTLP/HTTP logs export.
const LOGS_PATH: &str = "/v1/logs";

/// The content type of an OTLP/HTTP protobuf request and of its reply.
const PROTOBUF: &str = "application/x-protobuf";

/// The most of a reply body that a failure shows.
const MAX_SHOWN_BODY_BYTES: usize = 200;

pub(super) struct SendOtlpLogsFactory;

impl StepFactory for SendOtlpLogsFactory {
    fn name(&self) -> &'static str {
        "send_otlp_logs"
    }

    fn purpose(&self) -> StepPurpose {
        StepPurpose::Action
    }

    fn template_fields(&self) -> &'static [&'static str] {
        &["resources"]
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        Ok(Box::new(SendOtlpLogs::new(fields.decode()?)?))
    }
}

/// The step as a case writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendOtlpLogsFields {
    to: Vec<String>,
    resources: Vec<ResourceFields>,
    timeout: Timeout,
}

/// A resource: its attributes, and its log records, which share one instrumentation scope with no name.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceFields {
    #[serde(default)]
    attributes: BTreeMap<String, Template>,
    records: Vec<RecordFields>,
}

/// A log record with a string body, string attributes, and an optional severity. Only `severity_number` cannot hold
/// references.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordFields {
    body: Template,
    #[serde(default)]
    attributes: BTreeMap<String, Template>,
    severity_text: Option<Template>,
    severity_number: Option<i32>,
}

/// Passes once each destination of `to` accepts every record of the request, within `timeout`.
#[derive(Debug)]
struct SendOtlpLogs {
    to: Vec<(String, String)>,
    resources: Vec<ResourceFields>,
    timeout: Timeout,
}

impl SendOtlpLogs {
    fn new(fields: SendOtlpLogsFields) -> Result<Self, String> {
        let SendOtlpLogsFields { to, resources, timeout } = fields;
        if to.is_empty() {
            return Err("`to` names no destination".to_string());
        }
        if resources.iter().all(|resource| resource.records.is_empty()) {
            return Err("`resources` hold no record: the step would send no log".to_string());
        }
        let to = to
            .iter()
            .map(|destination| match destination.split_once('.') {
                Some((participant, endpoint)) if !participant.is_empty() && !endpoint.is_empty() => {
                    Ok((participant.to_string(), endpoint.to_string()))
                }
                _ => Err(format!("`to` entry '{}' is not <participant>.<endpoint>", destination)),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { to, resources, timeout })
    }

    /// Builds the request, with `fill` filling in references and every record stamped with `now_nanos`.
    fn request<E>(
        &self, now_nanos: u64, fill: &mut impl FnMut(&Template) -> Result<String, E>,
    ) -> Result<ExportLogsServiceRequest, E> {
        let mut resource_logs = Vec::new();
        for resource in &self.resources {
            let mut log_records = Vec::new();
            for record in &resource.records {
                log_records.push(LogRecord {
                    time_unix_nano: now_nanos,
                    observed_time_unix_nano: now_nanos,
                    severity_number: record.severity_number.unwrap_or_default(),
                    severity_text: match &record.severity_text {
                        Some(text) => fill(text)?,
                        None => String::new(),
                    },
                    body: Some(string_value(fill(&record.body)?)),
                    attributes: attributes(&record.attributes, fill)?,
                    ..Default::default()
                });
            }
            resource_logs.push(ResourceLogs {
                resource: Some(Resource {
                    attributes: attributes(&resource.attributes, fill)?,
                    ..Default::default()
                }),
                scope_logs: vec![ScopeLogs {
                    scope: Some(InstrumentationScope::default()),
                    log_records,
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        Ok(ExportLogsServiceRequest { resource_logs })
    }

    /// The number of records the request holds.
    fn records(&self) -> usize {
        self.resources.iter().map(|resource| resource.records.len()).sum()
    }
}

/// The string attributes `attributes`, with `fill` filling in references.
fn attributes<E>(
    attributes: &BTreeMap<String, Template>, fill: &mut impl FnMut(&Template) -> Result<String, E>,
) -> Result<Vec<KeyValue>, E> {
    attributes
        .iter()
        .map(|(key, value)| Ok(string_attribute(key, fill(value)?)))
        .collect()
}

fn string_value(value: String) -> AnyValue {
    AnyValue {
        value: Some(any_value::Value::StringValue(value)),
    }
}

fn string_attribute(key: &str, value: String) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: Some(string_value(value)),
    }
}

/// The failure for a reply that does not accept every record, or `None` when it does.
///
/// As OTLP/HTTP requires, a 2xx reply must have the status 200 and hold a protobuf `ExportLogsServiceResponse`, which
/// must reject no record.
fn refused(destination: &str, reply: &HttpReply) -> Option<String> {
    if (200..300).contains(&reply.status) {
        let content_type = reply
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if reply.status != 200 || content_type.split(';').next().map(str::trim) != Some(PROTOBUF) {
            return Some(format!(
                "POST {} to '{}' got status {} with the content type {:?}, not 200 with {}",
                LOGS_PATH, destination, reply.status, content_type, PROTOBUF
            ));
        }
        return match ExportLogsServiceResponse::decode(reply.body.as_slice()) {
            Ok(response) => response
                .partial_success
                .filter(|partial| partial.rejected_log_records > 0)
                .map(|partial| {
                    format!(
                        "POST {} to '{}' rejected {} log record(s): {:?}",
                        LOGS_PATH, destination, partial.rejected_log_records, partial.error_message
                    )
                }),
            Err(e) => Some(format!(
                "POST {} to '{}' got status {}, with a body that is not an export response: {}",
                LOGS_PATH, destination, reply.status, e
            )),
        };
    }
    let shown = &reply.body[..reply.body.len().min(MAX_SHOWN_BODY_BYTES)];
    let mut message = format!(
        "POST {} to '{}' got status {}, with the body {:?}",
        LOGS_PATH,
        destination,
        reply.status,
        String::from_utf8_lossy(shown)
    );
    if reply.body.len() > MAX_SHOWN_BODY_BYTES {
        message.push_str(&format!(
            " (the first {} of {} bytes)",
            MAX_SHOWN_BODY_BYTES,
            reply.body.len()
        ));
    }
    Some(message)
}

#[async_trait]
impl Step for SendOtlpLogs {
    fn name(&self) -> &'static str {
        "send_otlp_logs"
    }

    fn needs(&self) -> Vec<Need> {
        self.to
            .iter()
            .map(|(participant, endpoint)| {
                Need::Endpoint(participant.clone(), endpoint.clone(), EndpointOperation::Exchange)
            })
            .collect()
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let sent = async {
            let now_nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos() as u64)
                .unwrap_or_default();
            let body = self
                .request(now_nanos, &mut |text| cx.fill(text, false))?
                .encode_to_vec();
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(PROTOBUF));
            let request = HttpRequestSpec {
                method: Method::POST,
                path: LOGS_PATH.to_string(),
                headers,
                body,
            };
            for (participant, endpoint) in &self.to {
                let destination = format!("{}.{}", participant, endpoint);
                let handle = cx.handle(participant)?;
                let limit = cx.deadline.saturating_duration_since(Instant::now());
                let reply = handle
                    .http_request(endpoint, &request, limit)
                    .await
                    .map_err(|e| match e {
                        HandleError::Software(message) => HandleError::Software(format!(
                            "POST {} to '{}' got no reply: {}",
                            LOGS_PATH, destination, message
                        )),
                        HandleError::Harness(message) => HandleError::Harness(format!(
                            "POST {} to '{}' got no reply: {}",
                            LOGS_PATH, destination, message
                        )),
                    })?;
                if let Some(message) = refused(&destination, &reply) {
                    return Ok(StepReport {
                        status: StepStatus::Failed,
                        message,
                    });
                }
            }
            let destinations = self
                .to
                .iter()
                .map(|(participant, endpoint)| format!("'{}.{}'", participant, endpoint))
                .collect::<Vec<_>>();
            Ok::<_, HandleError>(StepReport {
                status: StepStatus::Passed,
                message: format!(
                    "Sent {} log record(s) in {} resource(s) to {}.",
                    self.records(),
                    self.resources.len(),
                    destinations.join(" and ")
                ),
            })
        };
        sent.await.unwrap_or_else(stopped)
    }
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::collector::logs::v1::ExportLogsPartialSuccess;
    use otlp_protos::opentelemetry::proto::common::v1::any_value::Value;

    use super::*;

    fn build(fields: &str) -> Result<SendOtlpLogs, String> {
        SendOtlpLogs::new(StepFields::of(serde_saphyr::from_str(fields).unwrap()).decode()?)
    }

    fn text(value: &Option<AnyValue>) -> &str {
        match value.as_ref().and_then(|value| value.value.as_ref()) {
            Some(Value::StringValue(text)) => text,
            other => panic!("not a string: {:?}", other),
        }
    }

    #[test]
    fn the_request_holds_each_resource_and_record_with_filled_strings() {
        let step = build(
            "{to: [a.otlp_http], timeout: 5s, resources: [
                {attributes: {container.id: '{{ load.container_id }}', host.name: h},
                 records: [{body: one, attributes: {fixture_id: f1}}, {body: 'two {{ load.container_id }}', severity_text: 'WARN {{ load.container_id }}', severity_number: 13}]},
                {records: [{body: three}]}]}",
        )
        .unwrap();
        let request = step
            .request(42, &mut |template| {
                Ok::<_, ()>(template.text().replace("{{ load.container_id }}", "abc"))
            })
            .unwrap();
        let decoded = ExportLogsServiceRequest::decode(request.encode_to_vec().as_slice()).unwrap();

        assert_eq!(decoded.resource_logs.len(), 2);
        let first = &decoded.resource_logs[0];
        let attributes = &first.resource.as_ref().unwrap().attributes;
        assert_eq!(
            attributes
                .iter()
                .map(|kv| (kv.key.as_str(), text(&kv.value)))
                .collect::<Vec<_>>(),
            vec![("container.id", "abc"), ("host.name", "h")]
        );
        let records = &first.scope_logs[0].log_records;
        assert_eq!(text(&records[0].body), "one");
        assert_eq!(records[0].attributes[0].key, "fixture_id");
        assert_eq!(text(&records[0].attributes[0].value), "f1");
        assert_eq!(
            (records[0].time_unix_nano, records[0].observed_time_unix_nano),
            (42, 42)
        );
        assert_eq!(text(&records[1].body), "two abc");
        assert_eq!(
            (records[1].severity_text.as_str(), records[1].severity_number),
            ("WARN abc", 13)
        );
        assert_eq!(
            text(&decoded.resource_logs[1].scope_logs[0].log_records[0].body),
            "three"
        );
        assert_eq!(step.records(), 3);
    }

    /// A reply of `status` with `content_type`, if any, and `body`.
    fn reply(status: u16, content_type: Option<&'static str>, body: &[u8]) -> HttpReply {
        let mut headers = HeaderMap::new();
        if let Some(content_type) = content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        }
        HttpReply {
            status,
            headers,
            body: body.to_vec(),
        }
    }

    #[test]
    fn a_200_protobuf_reply_that_rejects_no_record_is_accepted() {
        let accepted = ExportLogsServiceResponse {
            partial_success: Some(Default::default()),
        };
        assert_eq!(refused("a.b", &reply(200, Some(PROTOBUF), b"")), None);
        assert_eq!(
            refused("a.b", &reply(200, Some(PROTOBUF), &accepted.encode_to_vec())),
            None
        );
        let with_parameter = reply(200, Some("application/x-protobuf; charset=binary"), b"");
        assert_eq!(refused("a.b", &with_parameter), None);
    }

    #[test]
    fn a_2xx_reply_that_is_not_a_200_protobuf_response_is_refused() {
        for (status, content_type) in [(204, Some(PROTOBUF)), (200, None), (200, Some("application/json"))] {
            let message = refused("a.b", &reply(status, content_type, b"")).unwrap();
            assert!(message.contains("not 200 with application/x-protobuf"), "{}", message);
        }
        let message = refused("a.b", &reply(200, Some(PROTOBUF), &[0xff])).unwrap();
        assert!(message.contains("not an export response"), "{}", message);
    }

    #[test]
    fn a_reply_that_rejects_records_is_refused() {
        let rejecting = ExportLogsServiceResponse {
            partial_success: Some(ExportLogsPartialSuccess {
                rejected_log_records: 2,
                error_message: "too old".to_string(),
            }),
        };
        let message = refused("a.b", &reply(200, Some(PROTOBUF), &rejecting.encode_to_vec())).unwrap();
        assert!(
            message.contains("'a.b' rejected 2 log record(s)") && message.contains("\"too old\""),
            "{}",
            message
        );
    }

    #[test]
    fn a_reply_that_is_not_2xx_is_refused_with_its_status_and_body() {
        let message = refused("a.b", &reply(400, None, b"bad request")).unwrap();
        assert!(
            message.contains("'a.b' got status 400") && message.contains("\"bad request\""),
            "{}",
            message
        );
        let long = vec![b'x'; MAX_SHOWN_BODY_BYTES + 1];
        assert!(refused("a.b", &reply(500, None, &long))
            .unwrap()
            .contains("the first 200 of 201 bytes"));
    }

    #[test]
    fn fields_that_cannot_be_sent_do_not_build() {
        let cases = [
            (
                "{to: [], resources: [{records: [{body: a}]}], timeout: 1s}",
                "names no destination",
            ),
            ("{to: [a.b], resources: [{records: []}], timeout: 1s}", "hold no record"),
            (
                "{to: [a], resources: [{records: [{body: a}]}], timeout: 1s}",
                "is not <participant>.<endpoint>",
            ),
            (
                "{to: [a.b], resources: [{records: [{body: a, kind: x}]}], timeout: 1s}",
                "unknown field `kind`",
            ),
        ];
        for (fields, expected) in cases {
            let error = SendOtlpLogsFactory
                .build(&StepFields::of(serde_saphyr::from_str(fields).unwrap()))
                .unwrap_err();
            assert!(error.contains(expected), "{}: {}", fields, error);
        }
    }

    /// Plans a case with an `agent-adp` participant `adp` and an `agent` participant `agent`, on `os`, with the one step
    /// `step`. Returns the problems the plan finds.
    fn plan_with(os: &str, step: &str) -> Result<(), Vec<String>> {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir(&dir).unwrap();
        let agent = if os == "linux" { "\n  agent: {type: agent}" } else { "" };
        let config = format!(
            "
timeout: 1m
subject_os: [{}]
participants:
  adp:
    type: agent-adp
    subject: true
    env:
      DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT: \"0.0.0.0:{{{{ self.endpoints.otlp_http.port }}}}\"{}
procedure:
  - {}
",
            os, agent, step
        );
        std::fs::write(dir.join(crate::core::case::CASE_FILE), config).unwrap();
        crate::load_and_plan(&dir, &BTreeMap::new())
            .map(|_| ())
            .map_err(|errors| errors.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn the_plan_checks_each_destination_and_the_references() {
        let records = "resources: [{attributes: {id: '{{ adp.container_id }}'}, records: [{body: a}]}]";
        assert_eq!(
            plan_with(
                "linux",
                &format!(
                    "{{step: send_otlp_logs, to: [adp.otlp_http, agent.agent_otlp_http], {}, timeout: 5s}}",
                    records
                )
            ),
            Ok(())
        );

        for (step, expected) in [
            (
                format!("{{step: send_otlp_logs, to: [adp.dogstatsd_udp], {}, timeout: 5s}}", records),
                "dogstatsd_udp",
            ),
            (
                format!("{{step: send_otlp_logs, to: [nobody.otlp_http], {}, timeout: 5s}}", records),
                "nobody",
            ),
            (
                "{step: send_otlp_logs, to: [adp.otlp_http], resources: [{records: [{body: '{{ nobody.container_id }}'}]}], \
                 timeout: 5s}"
                    .to_string(),
                "nobody",
            ),
        ] {
            let errors = plan_with("linux", &step).unwrap_err();
            assert!(errors.iter().any(|error| error.contains(expected)), "{}: {:#?}", step, errors);
        }

        let errors = plan_with(
            "windows",
            "{step: send_otlp_logs, to: [adp.otlp_http], resources: [{records: [{body: a}]}], timeout: 5s}",
        )
        .unwrap_err();
        assert_eq!(errors.len(), 1, "{:#?}", errors);
        assert!(errors[0].contains("goes through the courier"), "{}", errors[0]);
    }
}
