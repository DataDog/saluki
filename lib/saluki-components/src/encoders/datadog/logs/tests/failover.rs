//! Tests of the batches that the logs encoder keeps for the failover region.

use std::time::Duration;

use http_body_util::BodyExt as _;
use saluki_common::sync::live::{self, Live};
use saluki_core::{
    accounting::{ComponentBounds, ComponentRegistry},
    components::{encoders::*, test_util::TestComponentDriver, BuildContext},
    data_model::event::{log::Log, Event},
    support::SubsystemIdentifier,
    topology::{OutputName, PayloadsBuffer, PayloadsDispatcher},
};
use stringtheory::MetaString;
use tokio::sync::mpsc;

use super::super::*;
use crate::encoders::BufferedIncrementalConfiguration;

/// Number of logs that a payload holds in these tests.
const MAX_LOGS_PER_PAYLOAD: usize = 6;

/// Size, in bytes, of the encoded logs that a payload holds in these tests.
const MAX_CONTENT_SIZE: usize = 2_500;

/// A logs encoder that a test drives as `BufferedIncremental` does.
struct Driver {
    encoder: DatadogLogs,
    dispatcher: PayloadsDispatcher,
    payloads: mpsc::Receiver<PayloadsBuffer>,
}

impl Driver {
    async fn new(config: DatadogLogsConfiguration) -> Self {
        let context = BuildContext::test_encoder("logs");
        let mut dispatcher = PayloadsDispatcher::new(context.component_context().clone());
        dispatcher.add_output(OutputName::Default).unwrap();
        let (payloads_tx, payloads) = mpsc::channel(16);
        dispatcher
            .attach_sender_to_output(&OutputName::Default, payloads_tx)
            .unwrap();
        Self {
            encoder: config.build(context).await.unwrap(),
            dispatcher,
            payloads,
        }
    }

    /// Encodes a log of `service` that fits in its batch, and flushes the encoder when the log fills the batch.
    async fn encode(&mut self, service: &str, message: &str) {
        match self.encoder.process_event(log(service, message)).await.unwrap() {
            ProcessResult::Continue => {}
            ProcessResult::FlushNow => {
                self.flush().await;
            }
            ProcessResult::FlushRequired(_) => panic!("the log doesn't fit"),
        }
    }

    async fn flush(&mut self) -> usize {
        self.encoder.flush(&self.dispatcher).await.unwrap()
    }

    /// Returns whether each dispatched payload can go to the failover region, and its messages.
    async fn payloads(&mut self) -> Vec<(bool, Vec<String>)> {
        let mut payloads = Vec::new();
        while let Ok(payload) = self.payloads.try_recv() {
            payloads.push(decode(payload).await);
        }
        payloads
    }
}

/// Returns whether `payload` can go to the failover region, and its messages.
async fn decode(payload: PayloadsBuffer) -> (bool, Vec<String>) {
    let (meta, request) = payload.try_into_http_payload().unwrap().into_parts();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let body = zstd::stream::decode_all(body.as_ref()).unwrap();
    let logs: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    assert_eq!(meta.event_count(), logs.len());
    (
        meta.get::<MrfLogsPayload>().is_some(),
        logs.iter()
            .map(|log| log["message"].as_str().unwrap().to_string())
            .collect(),
    )
}

fn log(service: &str, message: &str) -> Event {
    Event::Log(Log::new(message.to_string()).with_service(MetaString::from(service)))
}

fn config() -> DatadogLogsConfiguration {
    DatadogLogsConfiguration::new(
        LogsCompression::Zstd { level: 3 },
        MAX_LOGS_PER_PAYLOAD,
        MAX_CONTENT_SIZE,
    )
}

fn filter(active: bool, services: &[&str]) -> LogsFailoverFilter {
    LogsFailoverFilter {
        active,
        service_allowlist: services.iter().map(|service| service.to_string()).collect(),
    }
}

fn batch(is_mrf: bool, messages: &[&str]) -> (bool, Vec<String>) {
    (is_mrf, messages.iter().map(|message| message.to_string()).collect())
}

#[tokio::test]
async fn logs_are_split_before_compression_by_whether_they_can_fail_over() {
    let everything = [("web", "1"), ("db", "2"), ("web", "3"), ("Web", "4"), ("", "5")];
    // (name, filter, expected payloads)
    let cases = [
        (
            "without a failover region",
            None,
            vec![batch(false, &["1", "2", "3", "4", "5"])],
        ),
        (
            "while the failover is not active",
            Some(filter(false, &["web"])),
            vec![batch(false, &["1", "2", "3", "4", "5"])],
        ),
        (
            "without an allowlist",
            Some(filter(true, &[])),
            vec![batch(true, &["1", "2", "3", "4", "5"])],
        ),
        (
            "with an allowlist that matches exactly",
            Some(filter(true, &["web"])),
            vec![batch(false, &["2", "4", "5"]), batch(true, &["1", "3"])],
        ),
        (
            "with an allowlist that matches nothing",
            Some(filter(true, &["cache"])),
            vec![batch(false, &["1", "2", "3", "4", "5"])],
        ),
    ];

    for (name, filter, expected) in cases {
        let mut config = config();
        if let Some(filter) = filter {
            config = config.with_failover(Live::new_fixed(filter));
        }
        let mut driver = Driver::new(config).await;

        for (service, message) in everything {
            driver.encode(service, message).await;
        }

        assert_eq!(everything.len(), driver.flush().await, "{name}");
        assert_eq!(expected, driver.payloads().await, "{name}");
    }
}

#[tokio::test]
async fn a_change_to_the_failover_settings_applies_to_the_next_log() {
    let (mut publisher, source) = live::channel(filter(false, &[]));
    let mut driver = Driver::new(config().with_failover(source.live(|filter| filter))).await;

    driver.encode("web", "before").await;
    publisher.publish(filter(true, &["web"]));
    driver.encode("web", "active").await;
    driver.encode("db", "other service").await;
    publisher.publish(filter(true, &["db"]));
    driver.encode("db", "new allowlist").await;
    publisher.publish(filter(false, &["db"]));
    driver.encode("db", "after").await;
    driver.flush().await;

    assert_eq!(
        vec![
            batch(false, &["before", "other service", "after"]),
            batch(true, &["active", "new allowlist"]),
        ],
        driver.payloads().await
    );
}

#[tokio::test]
async fn a_full_batch_leaves_the_other_batch_alone() {
    let mut driver = Driver::new(config().with_failover(Live::new_fixed(filter(true, &["web"])))).await;

    driver.encode("db", "main 1").await;
    for _ in 0..MAX_LOGS_PER_PAYLOAD {
        driver.encode("web", "failover").await;
    }
    // Only the failover batch was full.
    assert_eq!(
        vec![batch(true, &["failover"; MAX_LOGS_PER_PAYLOAD])],
        driver.payloads().await
    );

    // The batch that filled doesn't get the next log of another service.
    driver.encode("db", "main 2").await;
    driver.encode("web", "failover").await;
    driver.flush().await;
    assert_eq!(
        vec![batch(false, &["main 1", "main 2"]), batch(true, &["failover"])],
        driver.payloads().await
    );
}

#[tokio::test]
async fn a_change_during_a_flush_keeps_the_batch_of_the_log_that_waits() {
    let (mut publisher, source) = live::channel(filter(true, &["web"]));
    let mut driver = Driver::new(config().with_failover(source.live(|filter| filter))).await;
    // Two of these logs fit in a payload, and three don't.
    let long = "a".repeat(1_000);
    driver.encode("db", "main").await;
    driver.encode("web", &long).await;
    driver.encode("web", &long).await;

    let ProcessResult::FlushRequired(waiting) = driver.encoder.process_event(log("web", &long)).await.unwrap() else {
        panic!("the failover batch has no room for the log");
    };
    driver.flush().await;
    assert_eq!(vec![batch(true, &[&long, &long])], driver.payloads().await);

    // The failover ends before the encoder gets the log again.
    publisher.publish(filter(false, &[]));
    assert!(matches!(
        driver.encoder.process_event(waiting).await.unwrap(),
        ProcessResult::Continue
    ));
    driver.encode("web", "after").await;

    driver.flush().await;
    assert_eq!(
        vec![batch(false, &["main", "after"]), batch(true, &[&long])],
        driver.payloads().await
    );
}

/// A full batch goes out alone. The timer, or the shutdown, then sends what both batches hold.
#[tokio::test(start_paused = true)]
async fn the_running_encoder_sends_both_batches_after_a_full_one() {
    const FLUSH_INTERVAL: Duration = Duration::from_secs(5);

    for by_timer in [true, false] {
        let config = config().with_failover(Live::new_fixed(filter(true, &["web"])));
        let config = BufferedIncrementalConfiguration::new(config, FLUSH_INTERVAL).with_periodic_flush();
        let (encoder, mut output) = TestComponentDriver::options()
            .with_wait_timeout(Duration::from_secs(60))
            .encoder(config)
            .await
            .unwrap();

        encoder.send_event(log("db", "main 1")).await;
        for message in ["1", "2", "3", "4", "5", "6", "7"] {
            encoder.send_event(log("web", message)).await;
        }
        encoder.send_event(log("db", "main 2")).await;
        let mut payloads = vec![decode(output.next().await.unwrap()).await];
        if by_timer {
            for _ in 0..2 {
                payloads.push(decode(output.next().await.unwrap()).await);
            }
        }
        encoder.shutdown().await.unwrap();
        for payload in output.collect().await {
            payloads.push(decode(payload).await);
        }

        assert_eq!(batch(true, &["1", "2", "3", "4", "5", "6"]), payloads[0], "{by_timer}");
        payloads[1..].sort();
        assert_eq!(
            [batch(false, &["main 1", "main 2"]), batch(true, &["7"])],
            payloads[1..],
            "{by_timer}"
        );
    }
}

#[test]
fn only_a_failover_region_adds_a_batch_to_the_memory_bounds() {
    let bounds = |config: DatadogLogsConfiguration| -> ComponentBounds {
        let registry = ComponentRegistry::default();
        config.specify_bounds(&mut registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
        registry.as_bounds()
    };
    let without = bounds(config());
    let with = bounds(config().with_failover(Live::new_fixed(filter(false, &[]))));

    let batch_minimum = std::mem::size_of::<FailoverBatch>() + TAGS_BUFFER_RETENTION_LIMIT_BYTES;
    assert_eq!(
        without.total_minimum_required_bytes() + batch_minimum,
        with.total_minimum_required_bytes()
    );
    // The batch holds the logs, and the payload that they encode to.
    let batch_firm =
        MAX_LOGS_PER_PAYLOAD * std::mem::size_of::<Log>() + payload_buffer_size(config().max_uncompressed_len());
    assert_eq!(
        without.total_firm_limit_bytes() + batch_minimum + batch_firm,
        with.total_firm_limit_bytes()
    );
}
