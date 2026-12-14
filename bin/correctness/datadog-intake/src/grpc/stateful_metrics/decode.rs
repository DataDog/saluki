//! Reads the batches of a stateful metrics stream with the decoder of the Foldspace server.
//!
//! The library reads the wire format: the compression, the definitions that the call has made, and the series. A
//! [`Decoder`] belongs to one call, and fits the library to the intake: it takes the encoding and the limits from the
//! headers of the call, and turns what the library returns into the metrics that the HTTP routes keep. The host
//! resource of a series becomes a `host:<name>` tag, as the parsers of the other wire formats do. The other
//! resources, the origin, the unit and the source type are not part of a [`Metric`], so they are not kept.

use foldspace_core::{proto::stateful::StatefulBatch, LogicalMetricSeries, MetricSeriesType};
use foldspace_server::{ContentEncoding, StatefulMetricsDecoder};
use saluki_error::{generic_error, GenericError};
use stele::{Metric, MetricValue};

use super::BatchDecoder;
use crate::grpc::method::Headers;

/// The most that a batch may be once decompressed, and that a call may define, as the protocol says.
const MAX_BYTES: usize = 5 * 1024 * 1024;

/// The decoder of one call.
pub struct Decoder {
    /// How the batches are compressed, or why the call cannot be read, which every batch is answered with.
    encoding: Result<ContentEncoding, String>,
    decoder: StatefulMetricsDecoder,
}

impl Decoder {
    /// Makes the decoder of a call from its headers.
    ///
    /// `dd-content-encoding` says how the batches are compressed, and is zstd when the call has none.
    /// `dd-state-request-bytes` is how much the call may define, which is at most what the protocol allows.
    pub fn from_headers(headers: &Headers) -> Self {
        let encoding = headers
            .get("dd-content-encoding")
            .map_or(Ok(ContentEncoding::DEFAULT), |value| {
                ContentEncoding::from_header(value)
            })
            .map_err(|error| error.to_string());

        Self {
            encoding,
            decoder: StatefulMetricsDecoder::with_limits(state_limit(headers), MAX_BYTES),
        }
    }
}

/// How much the call may define: what `dd-state-request-bytes` asks for, up to what the protocol allows.
fn state_limit(headers: &Headers) -> usize {
    headers
        .get("dd-state-request-bytes")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map_or(MAX_BYTES, |requested| requested.min(MAX_BYTES))
}

impl BatchDecoder for Decoder {
    fn decode_batch(&mut self, batch: &StatefulBatch) -> Result<Vec<Metric>, GenericError> {
        let encoding = self.encoding.clone().map_err(|message| generic_error!("{message}"))?;
        self.decoder
            .decode_batch(batch, encoding)?
            .into_series()
            .into_iter()
            .map(metric)
            .collect()
    }
}

/// Turns a series of the library into the metric that the HTTP routes would keep.
fn metric(series: LogicalMetricSeries) -> Result<Metric, GenericError> {
    let tagset = series.tags();
    let mut tags: Vec<String> = tagset
        .prefix
        .iter()
        .chain(tagset.values.iter())
        .map(str::to_string)
        .collect();
    if let Some(host) = series.resources().iter().find(|resource| resource.kind == "host") {
        tags.push(format!("host:{}", host.name));
    }

    let interval = series.interval();
    let values = series
        .points()
        .iter()
        .map(|point| {
            let timestamp = u64::try_from(point.timestamp)
                .map_err(|_| generic_error!("The timestamp {} is negative.", point.timestamp))?;
            let value = point.value;
            let value = match series.metric_type() {
                MetricSeriesType::Count => MetricValue::Count { value },
                MetricSeriesType::Rate => MetricValue::Rate { interval, value },
                MetricSeriesType::Gauge => MetricValue::Gauge { value },
            };
            Ok((timestamp, value))
        })
        .collect::<Result<Vec<_>, GenericError>>()?;

    Ok(Metric::new(series.name(), tags, values))
}

#[cfg(test)]
pub(super) mod tests {
    use std::{io::Write as _, time::Instant};

    use datadog_protos::metrics::{
        metric_payload::{MetricPoint as ProtoPoint, MetricSeries, Resource},
        MetricPayload, MetricType,
    };
    use foldspace_core::{
        BatchCompressor, BatchEncodeError, LogicalMetricBatch, MetricClientEffect, MetricOrigin, MetricPoint,
        MetricResource, MetricTagSet, MetricTags, NoopBatchCompressor, StatefulMetricsClient, StreamId,
        ZstdBatchCompressor,
    };

    use super::*;

    /// Gzip, which the Foldspace client has no compressor for.
    #[derive(Clone)]
    struct Gzip;

    impl BatchCompressor for Gzip {
        fn content_encoding(&self) -> Option<&'static str> {
            Some("gzip")
        }

        fn compress(&self, serialized: &[u8]) -> Result<Vec<u8>, BatchEncodeError> {
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder
                .write_all(serialized)
                .map_err(|e| BatchEncodeError::Compress(e.to_string()))?;
            encoder.finish().map_err(|e| BatchEncodeError::Compress(e.to_string()))
        }

        fn decompress(&self, _: &[u8]) -> Result<Vec<u8>, BatchEncodeError> {
            unreachable!("the client only decompresses what it keeps to replay")
        }
    }

    /// The Foldspace client that Agent Data Plane uses, which makes the batches a stream sends.
    pub(in crate::grpc::stateful_metrics) struct Client<C: BatchCompressor> {
        client: StatefulMetricsClient<C>,
        stream_id: StreamId,
    }

    impl<C: BatchCompressor> Client<C> {
        pub(in crate::grpc::stateful_metrics) fn new(compressor: C) -> Self {
            let mut client = StatefulMetricsClient::new(Default::default(), compressor);
            let stream_id = match client.start().as_slice() {
                [MetricClientEffect::OpenStream { stream_id, .. }] => *stream_id,
                effects => panic!("the client should open one stream, and it did {effects:?}"),
            };
            assert!(client.handle_stream_opened(stream_id).is_empty());
            Self { client, stream_id }
        }

        /// Sends the series as one batch, and returns the batches that the client made for them.
        pub(in crate::grpc::stateful_metrics) fn send(
            &mut self, series: Vec<LogicalMetricSeries>,
        ) -> Vec<StatefulBatch> {
            let mut effects = self
                .client
                .push_batch(LogicalMetricBatch::new(series), Instant::now())
                .unwrap();
            effects.extend(self.client.flush(Instant::now()).unwrap());

            effects
                .into_iter()
                .filter_map(|effect| match effect {
                    MetricClientEffect::SendPayload { payload, .. } => Some(payload),
                    _ => None,
                })
                .inspect(|payload| {
                    self.client.handle_ack(self.stream_id, u64::from(payload.batch_id));
                })
                .collect()
        }
    }

    pub(in crate::grpc::stateful_metrics) fn series(
        name: &str, kind: MetricSeriesType, tags: &[&str], points: &[(i64, f64)],
    ) -> LogicalMetricSeries {
        let points = points.iter().map(|(ts, value)| MetricPoint::new(*ts, *value)).collect();
        LogicalMetricSeries::new(name, kind, points).with_tags(MetricTagSet::standalone(owned(tags)))
    }

    pub(in crate::grpc::stateful_metrics) fn gauge(
        name: &str, tags: &[&str], points: &[(i64, f64)],
    ) -> LogicalMetricSeries {
        series(name, MetricSeriesType::Gauge, tags, points)
    }

    fn owned(tags: &[&str]) -> Vec<String> {
        tags.iter().map(ToString::to_string).collect()
    }

    pub(in crate::grpc::stateful_metrics) fn metric(
        name: &str, tags: &[&str], values: Vec<(u64, MetricValue)>,
    ) -> Metric {
        Metric::new(name, owned(tags), values)
    }

    fn gauge_value(value: f64) -> MetricValue {
        MetricValue::Gauge { value }
    }

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// A decoder for a call that sets the headers that Agent Data Plane's transport sets.
    fn decoder() -> Decoder {
        Decoder::from_headers(&headers(&[
            ("dd-content-encoding", "zstd"),
            ("dd-state-request-bytes", "5242880"),
        ]))
    }

    /// Reads the batches in order, and returns the metrics of each.
    fn read(decoder: &mut Decoder, batches: &[StatefulBatch]) -> Vec<Metric> {
        batches
            .iter()
            .flat_map(|batch| decoder.decode_batch(batch).expect("the batch should be read"))
            .collect()
    }

    /// Sorts the tags of a metric: their order is not part of what a metric is, and `compare` ignores it.
    fn with_sorted_tags(metric: Metric) -> Metric {
        let values = metric.values().to_vec();
        let (name, mut tags) = metric.context().clone().into_parts();
        tags.sort();
        Metric::new(name, tags, values)
    }

    fn sorted(metrics: Vec<Metric>) -> Vec<Metric> {
        metrics.into_iter().map(with_sorted_tags).collect()
    }

    #[test]
    fn reads_count_rate_and_gauge_series_of_the_foldspace_client() {
        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![
            series(
                "app.requests",
                MetricSeriesType::Count,
                &["env:prod", "service:api"],
                &[(1_700_000_000, 5.0), (1_700_000_010, 7.0)],
            ),
            series(
                "app.rate",
                MetricSeriesType::Rate,
                &["env:prod"],
                &[(1_700_000_000, 0.5)],
            )
            .with_interval(10),
            gauge("app.temperature", &[], &[(1_700_000_000, -3.25)]),
        ]);

        assert_eq!(
            read(&mut decoder(), &batches),
            vec![
                metric(
                    "app.requests",
                    &["env:prod", "service:api"],
                    vec![
                        (1_700_000_000, MetricValue::Count { value: 5.0 }),
                        (1_700_000_010, MetricValue::Count { value: 7.0 }),
                    ],
                ),
                metric(
                    "app.rate",
                    &["env:prod"],
                    vec![(
                        1_700_000_000,
                        MetricValue::Rate {
                            interval: 10,
                            value: 0.5
                        }
                    )],
                ),
                metric("app.temperature", &[], vec![(1_700_000_000, gauge_value(-3.25))]),
            ]
        );
    }

    #[test]
    fn reads_every_kind_of_value_that_the_client_writes() {
        // The client picks the narrowest encoding for a series: zero, a small integer, a large one, 32 bits, or 64.
        let values = [
            ("zero", 0.0),
            ("small_integer", -42.0),
            ("large_integer", 1_234_567_890_123.0),
            ("float32", 0.5),
            ("float64", 0.1),
        ];
        let batches = Client::new(ZstdBatchCompressor::new(3)).send(
            values
                .iter()
                .map(|(name, value)| gauge(&format!("value.{name}"), &[], &[(1_700_000_000, *value)]))
                .collect(),
        );

        let expected: Vec<Metric> = values
            .iter()
            .map(|(name, value)| {
                metric(
                    &format!("value.{name}"),
                    &[],
                    vec![(1_700_000_000, gauge_value(*value))],
                )
            })
            .collect();
        assert_eq!(read(&mut decoder(), &batches), expected);
    }

    #[test]
    fn gives_the_host_as_a_tag_and_drops_the_other_resources() {
        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![
            gauge("with.metadata", &["env:prod"], &[(1_700_000_000, 1.0)])
                .with_resources(vec![
                    MetricResource::new("host", "web-1"),
                    MetricResource::new("device", "eth0"),
                ])
                .with_unit("request")
                .with_source_type_name("docker".to_string())
                .with_origin(MetricOrigin::new(10, 10, 0))
                .with_no_index(true),
            gauge("device.only", &[], &[(1_700_000_000, 3.0)])
                .with_resources(vec![MetricResource::new("device", "eth0")]),
            // The parsers of the other wire formats make a bare `host:` of a host with no name, so `compare` reports it.
            gauge("hostless", &[], &[(1_700_000_000, 2.0)]).with_resources(vec![MetricResource::new("host", "")]),
        ]);

        assert_eq!(
            read(&mut decoder(), &batches),
            vec![
                metric(
                    "with.metadata",
                    &["env:prod", "host:web-1"],
                    vec![(1_700_000_000, gauge_value(1.0))]
                ),
                metric("device.only", &[], vec![(1_700_000_000, gauge_value(3.0))]),
                metric("hostless", &["host:"], vec![(1_700_000_000, gauge_value(2.0))]),
            ]
        );
    }

    #[test]
    fn reads_a_tagset_that_builds_on_a_prefix() {
        let mut prefixed = gauge("prefixed", &[], &[(1_700_000_000, 1.0)]);
        prefixed.set_tags(MetricTagSet {
            prefix: MetricTags::from(owned(&["env:prod", "region:us"])),
            values: MetricTags::from(owned(&["pod:a"])),
        });
        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![prefixed]);

        // This only tests the prefix if the library hands it over apart from the tags of the series.
        let decoded = StatefulMetricsDecoder::new()
            .decode_batch(&batches[0], ContentEncoding::Zstd)
            .unwrap();
        assert_eq!(decoded.series()[0].tags().prefix.len(), 2);

        assert_eq!(
            sorted(read(&mut decoder(), &batches)),
            vec![metric(
                "prefixed",
                &["env:prod", "pod:a", "region:us"],
                vec![(1_700_000_000, gauge_value(1.0))],
            )]
        );
    }

    #[test]
    fn reuses_what_earlier_batches_defined() {
        let mut client = Client::new(ZstdBatchCompressor::new(3));
        let tags = ["env:prod", "service:api", "region:us"];
        let batches: Vec<StatefulBatch> = (1..=3)
            .flat_map(|i| {
                client.send(vec![gauge(
                    "reused",
                    &tags,
                    &[(1_700_000_000 + (i - 1) * 10, i as f64)],
                )])
            })
            .collect();
        assert_eq!(batches.len(), 3);

        let expected: Vec<Metric> = (1..=3)
            .map(|i| {
                metric(
                    "reused",
                    &["env:prod", "region:us", "service:api"],
                    vec![(1_700_000_000 + (i - 1) * 10, gauge_value(i as f64))],
                )
            })
            .collect();
        assert_eq!(sorted(read(&mut decoder(), &batches)), expected);

        // The later batches depend on what the first one defined, so a call that did not read it cannot read them.
        assert!(decoder().decode_batch(&batches[2]).is_err());
    }

    #[test]
    fn a_new_call_starts_from_nothing() {
        let mut client = Client::new(ZstdBatchCompressor::new(3));
        let first = client.send(vec![gauge("defined.once", &["a:b"], &[(1, 1.0)])]);
        let second = client.send(vec![gauge("defined.once", &["a:b"], &[(2, 2.0)])]);

        let mut old_call = decoder();
        assert_eq!(read(&mut old_call, &first).len(), 1);
        assert_eq!(read(&mut old_call, &second).len(), 1);

        // A new call makes a new decoder, and what the old call defined is not in it.
        assert!(decoder().decode_batch(&second[0]).is_err());
    }

    #[test]
    fn reads_the_encoding_that_the_header_names_and_zstd_when_it_names_none() {
        fn batch_of<C: BatchCompressor>(compressor: C) -> Vec<StatefulBatch> {
            Client::new(compressor).send(vec![gauge("encoded", &["k:v"], &[(7, 1.5)])])
        }

        let expected = vec![metric("encoded", &["k:v"], vec![(7, gauge_value(1.5))])];
        let cases = [
            (Some("zstd"), batch_of(ZstdBatchCompressor::new(3))),
            (Some("gzip"), batch_of(Gzip)),
            (Some(" IDENTITY "), batch_of(NoopBatchCompressor)),
            (None, batch_of(ZstdBatchCompressor::new(3))),
        ];
        for (header, batches) in cases {
            let headers: Headers = header
                .into_iter()
                .map(|value| ("dd-content-encoding".to_string(), value.to_string()))
                .collect();
            assert_eq!(
                read(&mut Decoder::from_headers(&headers), &batches),
                expected,
                "{header:?}"
            );
        }
    }

    #[test]
    fn a_header_that_names_an_unknown_encoding_is_an_error_on_every_batch() {
        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![gauge("any", &[], &[(1, 1.0)])]);
        let mut decoder = Decoder::from_headers(&headers(&[("dd-content-encoding", "brotli")]));

        for batch in batches.iter().chain(&batches) {
            let error = decoder.decode_batch(batch).unwrap_err().to_string();
            assert!(error.contains("brotli"), "{error}");
        }
    }

    #[test]
    fn limits_what_a_call_defines_to_what_the_client_asked_for_and_the_protocol_allows() {
        let cases = [
            (None, MAX_BYTES),
            (Some("1024"), 1024),
            (Some(" 100 "), 100),
            (Some("5242880"), MAX_BYTES),
            (Some("99999999999"), MAX_BYTES),
            (Some("many"), MAX_BYTES),
        ];
        for (header, expected) in cases {
            let headers: Headers = header
                .into_iter()
                .map(|value| ("dd-state-request-bytes".to_string(), value.to_string()))
                .collect();
            assert_eq!(state_limit(&headers), expected, "{header:?}");
        }

        // A call that asks for less than its definitions take is refused.
        let batches =
            Client::new(ZstdBatchCompressor::new(3)).send(vec![gauge("defined", &["a:b", "c:d"], &[(1, 1.0)])]);
        let mut small = Decoder::from_headers(&headers(&[("dd-state-request-bytes", "16")]));
        assert!(small.decode_batch(&batches[0]).is_err());
        assert_eq!(read(&mut decoder(), &batches).len(), 1);
    }

    #[test]
    fn a_batch_that_cannot_be_read_ends_the_call_for_good() {
        let mut client = Client::new(ZstdBatchCompressor::new(3));
        let first = client.send(vec![gauge("first", &["a:b"], &[(1, 1.0)])]);
        let second = client.send(vec![gauge("second", &["a:b"], &[(2, 2.0)])]);

        // A call that reads the batches in order reads both.
        let mut healthy = decoder();
        assert_eq!(read(&mut healthy, &first).len(), 1);
        assert_eq!(read(&mut healthy, &second).len(), 1);

        // A batch that is not valid zstd fails the one that has its id, and the batch that is valid after it fails too.
        let mut broken = decoder();
        assert_eq!(read(&mut broken, &first).len(), 1);
        let corrupt = StatefulBatch {
            batch_id: second[0].batch_id,
            data: b"not zstd".to_vec(),
        };
        assert!(broken.decode_batch(&corrupt).is_err());
        assert!(broken.decode_batch(&second[0]).is_err());
    }

    #[test]
    fn reads_what_the_http_routes_make_of_the_same_series() {
        // The reader of a V2 payload is the oracle: a stateful stream and an HTTP request give the same metric.
        let mut proto_series = MetricSeries::new();
        proto_series.set_metric("oracle.requests".into());
        proto_series.set_type(MetricType::RATE);
        proto_series.interval = 10;
        proto_series.tags = vec!["env:prod".into(), "service:api".into()];
        let mut host = Resource::new();
        host.set_type("host".into());
        host.set_name("web-1".into());
        proto_series.resources.push(host);
        let mut point = ProtoPoint::new();
        point.timestamp = 1_700_000_000;
        point.value = 0.75;
        proto_series.points.push(point);
        let mut payload = MetricPayload::new();
        payload.series.push(proto_series);
        let expected = sorted(Metric::try_from_series_v2(payload).unwrap());

        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![series(
            "oracle.requests",
            MetricSeriesType::Rate,
            &["env:prod", "service:api"],
            &[(1_700_000_000, 0.75)],
        )
        .with_interval(10)
        .with_resources(vec![MetricResource::new("host", "web-1")])]);

        assert_eq!(sorted(read(&mut decoder(), &batches)), expected);
    }
}
