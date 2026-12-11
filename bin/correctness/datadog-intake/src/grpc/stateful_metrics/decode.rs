//! Reads the batches of a stateful metrics stream back into metrics.
//!
//! A stream defines each string once and refers to it by number afterwards, so a [`Decoder`] belongs to one call: it
//! remembers every definition the call made and reads each batch against them. The wire format is the one in
//! `stateful_encoding.proto` of Foldspace:
//!
//! - A batch's `data` is a `MetricDatumSequence`, compressed as `dd-content-encoding` says.
//! - A datum is a definition or a series batch. A definition gives an id to a string, or to a tagset, resource set or
//!   origin built from earlier definitions. Each kind has its own ids, and `0` means none.
//! - A series batch holds the columns of a V3 metrics payload without its dictionaries. References and timestamps are
//!   delta encoded within the batch.
//!
//! Anything that does not add up is an error: a reference that was never defined, columns that disagree on the number
//! of series, or values that no series uses. The metrics are those of the HTTP routes: the host resource becomes a
//! `host:<name>` tag, and the other resources, the origin, the unit and the source type are not kept.

use std::{
    collections::{HashMap, HashSet},
    io::Read as _,
};

use datadog_protos::metrics::v3::MetricData;
use foldspace_core::proto::stateful::{metric_datum::Data, MetricDatumSequence, StatefulBatch};
use prost::Message as _;
use protobuf::Message as _;
use saluki_error::{generic_error, GenericError};
use stele::{Metric, MetricValue};

use super::BatchDecoder;
use crate::grpc::method::Headers;

/// The most that a batch may be once decompressed, as the protocol says.
const MAX_BATCH_BYTES: usize = 5 * 1024 * 1024;

/// The most that the definitions of a call may take, as the protocol says.
const MAX_STATE_BYTES: usize = 5 * 1024 * 1024;

/// What a definition takes beyond its strings, so that many small ones count as the memory they use.
const ENTRY_OVERHEAD_BYTES: usize = 48;

/// The most that the metrics of one batch may take, as a multiple of the largest batch. A few bytes of references can
/// stand for long tag lists, and this keeps one batch from turning into more than the intake can hold.
const OUTPUT_EXPANSION: usize = 16;

// The V3 `types` column: the metric type in the low four bits, the value type in the next four, and flags above.
const TYPE_MASK: u64 = 0x0F;
const VALUE_TYPE_MASK: u64 = 0xF0;
const FLAG_HAS_UNIT: u64 = 0x200;

const METRIC_COUNT: u64 = 1;
const METRIC_RATE: u64 = 2;
const METRIC_GAUGE: u64 = 3;

const VALUE_ZERO: u64 = 0x00;
const VALUE_SINT64: u64 = 0x10;
const VALUE_FLOAT32: u64 = 0x20;
const VALUE_FLOAT64: u64 = 0x30;

/// How the `data` of a batch is compressed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Encoding {
    Zstd,
    Gzip,
    Identity,
}

impl Encoding {
    /// Reads `dd-content-encoding`, which is zstd when the call has none.
    fn from_header(value: Option<&str>) -> Result<Self, GenericError> {
        match value.map(|value| value.trim().to_ascii_lowercase()).as_deref() {
            None | Some("zstd") => Ok(Self::Zstd),
            Some("gzip") => Ok(Self::Gzip),
            Some("identity") => Ok(Self::Identity),
            Some(other) => Err(generic_error!(
                "The content encoding '{other}' is not one of zstd, gzip and identity."
            )),
        }
    }

    /// Decompresses `data`, and refuses to produce more than `limit` bytes.
    fn decompress(self, data: &[u8], limit: usize) -> Result<Vec<u8>, GenericError> {
        let read = |reader: &mut dyn std::io::Read| -> Result<Vec<u8>, GenericError> {
            let mut decompressed = Vec::new();
            // One byte more than the limit is enough to tell that the data is over it.
            reader
                .take(limit as u64 + 1)
                .read_to_end(&mut decompressed)
                .map_err(|e| generic_error!("The batch is not valid {self:?} data: {e}."))?;
            Ok(decompressed)
        };

        let decompressed = match self {
            Self::Identity => data.to_vec(),
            Self::Gzip => read(&mut flate2::read::GzDecoder::new(data))?,
            Self::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::new(data)
                    .map_err(|e| generic_error!("The batch is not valid Zstd data: {e}."))?;
                read(&mut decoder)?
            }
        };

        if decompressed.len() > limit {
            return Err(generic_error!(
                "The batch is more than {limit} bytes once decompressed."
            ));
        }
        Ok(decompressed)
    }
}

/// The decoder of one call: the definitions that its batches made so far.
pub struct Decoder {
    /// How the batches are compressed, or why the call cannot be read, which the first batch is answered with.
    encoding: Result<Encoding, String>,
    names: HashMap<u64, String>,
    tag_strings: HashMap<u64, String>,
    source_types: HashMap<u64, String>,
    units: HashMap<u64, String>,
    resource_strings: HashMap<u64, String>,
    /// Each resource set, as its (type, name) pairs.
    resources: HashMap<u64, Vec<(String, String)>>,
    /// The origins that were defined. A series that names one is accepted, and nothing here reads what it holds.
    origins: HashSet<u64>,
    /// Each tagset, as all of its tags: the ones of its prefix first, and then its own.
    tagsets: HashMap<u64, Vec<String>>,
    state_bytes: usize,
    max_state_bytes: usize,
    max_batch_bytes: usize,
}

impl Decoder {
    /// Makes the decoder of a call from its headers. `dd-state-request-bytes` is how much the call may define, which
    /// is at most what the protocol allows.
    pub fn from_headers(headers: &Headers) -> Self {
        let encoding = Encoding::from_header(headers.get("dd-content-encoding").map(String::as_str))
            .map_err(|error| error.to_string());
        let max_state = headers
            .get("dd-state-request-bytes")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map_or(MAX_STATE_BYTES, |requested| requested.min(MAX_STATE_BYTES));

        Self::new(encoding, max_state, MAX_BATCH_BYTES)
    }

    fn new(encoding: Result<Encoding, String>, max_state_bytes: usize, max_batch_bytes: usize) -> Self {
        Self {
            encoding,
            names: HashMap::new(),
            tag_strings: HashMap::new(),
            source_types: HashMap::new(),
            units: HashMap::new(),
            resource_strings: HashMap::new(),
            resources: HashMap::new(),
            origins: HashSet::new(),
            tagsets: HashMap::new(),
            state_bytes: 0,
            max_state_bytes,
            max_batch_bytes,
        }
    }

    /// Takes in the definitions of a batch, and returns the metrics of its series.
    fn read(&mut self, sequence: MetricDatumSequence) -> Result<Vec<Metric>, GenericError> {
        let mut metrics = Vec::new();
        let mut output_bytes = 0;
        for datum in sequence.data {
            match datum.data {
                Some(Data::MetricNameDefine(define)) => self.define_string(Kind::Name, define.id, define.value)?,
                Some(Data::MetricTagStringDefine(define)) => {
                    self.define_string(Kind::TagString, define.id, define.value)?;
                }
                Some(Data::MetricSourceTypeNameDefine(define)) => {
                    self.define_string(Kind::SourceType, define.id, define.value)?;
                }
                Some(Data::MetricUnitDefine(define)) => self.define_string(Kind::Unit, define.id, define.value)?,
                Some(Data::MetricResourceStringDefine(define)) => {
                    self.define_string(Kind::ResourceString, define.id, define.value)?;
                }
                Some(Data::MetricResourceDefine(define)) => {
                    self.define_resources(define.id, &define.type_string_ids, &define.name_string_ids)?;
                }
                Some(Data::MetricOriginDefine(define)) => self.define_origin(define.id)?,
                Some(Data::MetricTagsetDefine(define)) => {
                    self.define_tagset(define.id, define.prefix_id, &define.tag_string_ids)?;
                }
                Some(Data::MetricSeriesBatch(series)) => {
                    self.read_series(&series.metric_data, &mut metrics, &mut output_bytes)?;
                }
                None => {
                    return Err(generic_error!(
                        "The batch has a datum of a kind that this intake does not know."
                    ))
                }
            }
        }
        Ok(metrics)
    }

    fn charge(&mut self, bytes: usize) -> Result<(), GenericError> {
        self.state_bytes = self
            .state_bytes
            .saturating_add(bytes)
            .saturating_add(ENTRY_OVERHEAD_BYTES);
        if self.state_bytes > self.max_state_bytes {
            return Err(generic_error!(
                "The definitions of the stream take more than the {} bytes that it may use.",
                self.max_state_bytes
            ));
        }
        Ok(())
    }

    /// Defines a string, or accepts the same definition again. A different value for an id that is taken is an error:
    /// a stream does not take a definition back, so there is nothing that it could mean.
    fn define_string(&mut self, kind: Kind, id: u64, value: String) -> Result<(), GenericError> {
        let id = nonzero(kind.label(), id)?;
        let existing = match kind {
            Kind::Name => self.names.get(&id),
            Kind::TagString => self.tag_strings.get(&id),
            Kind::SourceType => self.source_types.get(&id),
            Kind::Unit => self.units.get(&id),
            Kind::ResourceString => self.resource_strings.get(&id),
        };
        if let Some(existing) = existing {
            return same(kind.label(), id, existing == &value);
        }

        self.charge(value.len())?;
        let table = match kind {
            Kind::Name => &mut self.names,
            Kind::TagString => &mut self.tag_strings,
            Kind::SourceType => &mut self.source_types,
            Kind::Unit => &mut self.units,
            Kind::ResourceString => &mut self.resource_strings,
        };
        table.insert(id, value);
        Ok(())
    }

    fn define_resources(&mut self, id: u64, types: &[u64], names: &[u64]) -> Result<(), GenericError> {
        let id = nonzero("resource set", id)?;
        if types.len() != names.len() {
            return Err(generic_error!(
                "The resource set {id} has {} types and {} names, and they go in pairs.",
                types.len(),
                names.len()
            ));
        }
        let mut pairs = Vec::with_capacity(types.len());
        for (kind, name) in types.iter().zip(names) {
            pairs.push((
                lookup(&self.resource_strings, "resource string", *kind)?.clone(),
                lookup(&self.resource_strings, "resource string", *name)?.clone(),
            ));
        }

        if let Some(existing) = self.resources.get(&id) {
            return same("resource set", id, existing == &pairs);
        }
        self.charge(pairs.iter().map(|(kind, name)| kind.len() + name.len()).sum())?;
        self.resources.insert(id, pairs);
        Ok(())
    }

    fn define_origin(&mut self, id: u64) -> Result<(), GenericError> {
        let id = nonzero("origin", id)?;
        if self.origins.insert(id) {
            self.charge(0)?;
        }
        Ok(())
    }

    fn define_tagset(&mut self, id: u64, prefix: u64, own: &[u64]) -> Result<(), GenericError> {
        let id = nonzero("tagset", id)?;
        if prefix == id {
            return Err(generic_error!("The tagset {id} names itself as its prefix."));
        }
        let mut tags = if prefix == 0 {
            Vec::new()
        } else {
            lookup(&self.tagsets, "tagset", prefix)?.clone()
        };
        for tag in own {
            tags.push(lookup(&self.tag_strings, "tag string", *tag)?.clone());
        }

        if let Some(existing) = self.tagsets.get(&id) {
            return same("tagset", id, existing == &tags);
        }
        self.charge(tags.iter().map(String::len).sum())?;
        self.tagsets.insert(id, tags);
        Ok(())
    }

    /// Reads the columns of one series batch, which are a V3 `MetricData` without its dictionaries.
    fn read_series(
        &self, metric_data: &[u8], out: &mut Vec<Metric>, output_bytes: &mut usize,
    ) -> Result<(), GenericError> {
        let data = MetricData::parse_from_bytes(metric_data)
            .map_err(|e| generic_error!("The series of the batch are not valid columns: {e}."))?;

        // A stream keeps its dictionaries in definitions, so a batch that brings its own, or sketches, is not one of
        // this protocol.
        let dictionaries = [
            data.dictNameStr.len(),
            data.dictTagStr.len(),
            data.dictTagsets.len(),
            data.dictResourceStr.len(),
            data.dictResourceLen.len(),
            data.dictResourceType.len(),
            data.dictResourceName.len(),
            data.dictSourceTypeName.len(),
            data.dictOriginInfo.len(),
            data.dictUnitStr.len(),
        ];
        if dictionaries.iter().any(|len| *len != 0) {
            return Err(generic_error!("The series carry a dictionary of their own."));
        }
        if !data.sketchNumBins.is_empty() || !data.sketchBinKeys.is_empty() || !data.sketchBinCnts.is_empty() {
            return Err(generic_error!(
                "The series carry sketches, which this protocol does not have.",
            ));
        }

        let series = data.types.len();
        let expect = |column: &str, len: usize, want: usize| -> Result<(), GenericError> {
            if len == want {
                Ok(())
            } else {
                Err(generic_error!(
                    "The column {column} has {len} entries, and the batch has {want} series."
                ))
            }
        };
        expect("nameRefs", data.nameRefs.len(), series)?;
        expect("tagsetRefs", data.tagsetRefs.len(), series)?;
        expect("resourcesRefs", data.resourcesRefs.len(), series)?;
        expect("intervals", data.intervals.len(), series)?;
        expect("numPoints", data.numPoints.len(), series)?;
        expect("sourceTypeNameRefs", data.sourceTypeNameRefs.len(), series)?;
        expect("originInfoRefs", data.originInfoRefs.len(), series)?;
        let with_unit = data.types.iter().filter(|kind| **kind & FLAG_HAS_UNIT != 0).count();
        expect("unitRefs", data.unitRefs.len(), with_unit)?;
        let points = data
            .numPoints
            .iter()
            .try_fold(0_usize, |total, count| {
                usize::try_from(*count).ok().and_then(|count| total.checked_add(count))
            })
            .ok_or_else(|| generic_error!("The batch has more points than can be counted."))?;
        expect("timestamps", data.timestamps.len(), points)?;

        let name_refs = delta_decode(&data.nameRefs);
        let tagset_refs = delta_decode(&data.tagsetRefs);
        let resources_refs = delta_decode(&data.resourcesRefs);
        let source_type_refs = delta_decode(&data.sourceTypeNameRefs);
        let origin_refs = delta_decode(&data.originInfoRefs);
        let unit_refs = delta_decode(&data.unitRefs);
        let timestamps = delta_decode(&data.timestamps);

        let mut cursor = Cursor::default();
        let (mut unit, mut point) = (0, 0);
        out.reserve(series);
        for i in 0..series {
            let kind = data.types[i];
            let metric_type = kind & TYPE_MASK;
            let value_type = kind & VALUE_TYPE_MASK;
            if !matches!(metric_type, METRIC_COUNT | METRIC_RATE | METRIC_GAUGE) {
                return Err(generic_error!(
                    "The series {i} has the type {metric_type}, which is not a count, a rate or a gauge."
                ));
            }

            let name = match reference(name_refs[i], "name")? {
                0 => String::new(),
                id => lookup(&self.names, "name", id)?.clone(),
            };
            let mut tags = match reference(tagset_refs[i], "tagset")? {
                0 => Vec::new(),
                id => lookup(&self.tagsets, "tagset", id)?.clone(),
            };
            // The host is a resource, and a metric carries it as a tag, as the readers of the other wire formats do.
            if let id @ 1.. = reference(resources_refs[i], "resource set")? {
                let resources = lookup(&self.resources, "resource set", id)?;
                if let Some((_, host)) = resources.iter().find(|(kind, name)| kind == "host" && !name.is_empty()) {
                    tags.push(format!("host:{host}"));
                }
            }
            // The source type, the origin and the unit are not part of what a metric is here, but a reference to one
            // that was never defined is as wrong as any other.
            if let id @ 1.. = reference(source_type_refs[i], "source type")? {
                lookup(&self.source_types, "source type", id)?;
            }
            if let id @ 1.. = reference(origin_refs[i], "origin")? {
                if !self.origins.contains(&id) {
                    return Err(generic_error!("The origin {id} was never defined."));
                }
            }
            if kind & FLAG_HAS_UNIT != 0 {
                if let id @ 1.. = reference(unit_refs[unit], "unit")? {
                    lookup(&self.units, "unit", id)?;
                }
                unit += 1;
            }

            let count = usize::try_from(data.numPoints[i]).expect("the total was counted");
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                let timestamp = u64::try_from(timestamps[point])
                    .map_err(|_| generic_error!("The timestamp {} is negative.", timestamps[point]))?;
                point += 1;
                let value = cursor.read(value_type, &data)?;
                values.push((
                    timestamp,
                    match metric_type {
                        METRIC_COUNT => MetricValue::Count { value },
                        METRIC_RATE => MetricValue::Rate {
                            interval: data.intervals[i],
                            value,
                        },
                        _ => MetricValue::Gauge { value },
                    },
                ));
            }

            *output_bytes += name.len() + tags.iter().map(String::len).sum::<usize>() + values.len() * 16;
            if *output_bytes > OUTPUT_EXPANSION * self.max_batch_bytes {
                return Err(generic_error!(
                    "The series of the batch are too large once their references are read.",
                ));
            }
            out.push(Metric::new(name, tags, values));
        }

        cursor.finish(&data)
    }
}

impl BatchDecoder for Decoder {
    fn decode_batch(&mut self, batch: &StatefulBatch) -> Result<Vec<Metric>, GenericError> {
        let encoding = self.encoding.clone().map_err(|message| generic_error!("{message}"))?;
        let decompressed = encoding.decompress(&batch.data, self.max_batch_bytes)?;
        let sequence = MetricDatumSequence::decode(decompressed.as_slice())
            .map_err(|e| generic_error!("The batch is not a valid sequence of datums: {e}."))?;

        self.read(sequence)
    }
}

/// The kinds of string that a stream defines. Each has its own numbers.
#[derive(Clone, Copy)]
enum Kind {
    Name,
    TagString,
    SourceType,
    Unit,
    ResourceString,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::TagString => "tag string",
            Self::SourceType => "source type",
            Self::Unit => "unit",
            Self::ResourceString => "resource string",
        }
    }
}

/// Where the next value of each of the value columns is.
#[derive(Default)]
struct Cursor {
    sint64: usize,
    float32: usize,
    float64: usize,
}

impl Cursor {
    fn read(&mut self, value_type: u64, data: &MetricData) -> Result<f64, GenericError> {
        fn next<T: Copy>(column: &[T], at: &mut usize, name: &str) -> Result<T, GenericError> {
            let value = column
                .get(*at)
                .copied()
                .ok_or_else(|| generic_error!("The column {name} has fewer values than the series need."))?;
            *at += 1;
            Ok(value)
        }

        match value_type {
            VALUE_ZERO => Ok(0.0),
            VALUE_SINT64 => Ok(next(&data.valsSint64, &mut self.sint64, "valsSint64")? as f64),
            VALUE_FLOAT32 => Ok(f64::from(next(&data.valsFloat32, &mut self.float32, "valsFloat32")?)),
            VALUE_FLOAT64 => next(&data.valsFloat64, &mut self.float64, "valsFloat64"),
            other => Err(generic_error!(
                "The value type {other:#x} is not one that this protocol has."
            )),
        }
    }

    /// Checks that the series used every value that the columns hold.
    fn finish(self, data: &MetricData) -> Result<(), GenericError> {
        for (name, used, held) in [
            ("valsSint64", self.sint64, data.valsSint64.len()),
            ("valsFloat32", self.float32, data.valsFloat32.len()),
            ("valsFloat64", self.float64, data.valsFloat64.len()),
        ] {
            if used != held {
                return Err(generic_error!(
                    "The column {name} has {held} values, and the series use {used}."
                ));
            }
        }
        Ok(())
    }
}

/// Undoes the delta encoding of a column: each entry is the difference from the one before it.
fn delta_decode(column: &[i64]) -> Vec<i64> {
    let mut previous = 0_i64;
    column
        .iter()
        .map(|delta| {
            previous = previous.wrapping_add(*delta);
            previous
        })
        .collect()
}

/// Turns a decoded reference into an id, which is never negative.
fn reference(value: i64, what: &str) -> Result<u64, GenericError> {
    u64::try_from(value).map_err(|_| generic_error!("A {what} reference is negative: {value}."))
}

fn nonzero(what: &str, id: u64) -> Result<u64, GenericError> {
    if id == 0 {
        Err(generic_error!(
            "A {what} is defined with the id 0, which stands for none."
        ))
    } else {
        Ok(id)
    }
}

fn lookup<'a, T>(table: &'a HashMap<u64, T>, what: &str, id: u64) -> Result<&'a T, GenericError> {
    table
        .get(&id)
        .ok_or_else(|| generic_error!("The {what} {id} was never defined."))
}

fn same(what: &str, id: u64, equal: bool) -> Result<(), GenericError> {
    if equal {
        Ok(())
    } else {
        Err(generic_error!(
            "The {what} {id} is defined again with a different value."
        ))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{io::Write as _, time::Instant};

    use datadog_protos::metrics::{
        metric_payload::{MetricPoint as ProtoPoint, MetricSeries, Resource},
        MetricPayload, MetricType,
    };
    use foldspace_core::{
        proto::stateful::{
            MetricDatum, MetricNameDefine, MetricResourceDefine, MetricResourceStringDefine, MetricSeriesBatch,
            MetricTagStringDefine, MetricTagsetDefine,
        },
        BatchCompressor, BatchEncodeError, LogicalMetricBatch, LogicalMetricSeries, MetricClientEffect, MetricOrigin,
        MetricPoint, MetricResource, MetricSeriesType, MetricTagSet, MetricTags, NoopBatchCompressor,
        StatefulMetricsClient, StreamId, ZstdBatchCompressor,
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

        fn decompress(&self, compressed: &[u8]) -> Result<Vec<u8>, BatchEncodeError> {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(compressed)
                .read_to_end(&mut out)
                .map_err(|e| BatchEncodeError::Decompress(e.to_string()))?;
            Ok(out)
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

    /// A decoder for a call that has this encoding and the limits of the protocol.
    fn decoder(encoding: Encoding) -> Decoder {
        Decoder::new(Ok(encoding), MAX_STATE_BYTES, MAX_BATCH_BYTES)
    }

    /// Reads the batches in order, and returns the metrics of each.
    fn read(decoder: &mut Decoder, batches: &[StatefulBatch]) -> Vec<Metric> {
        batches
            .iter()
            .flat_map(|batch| decoder.decode_batch(batch).expect("the batch should be read"))
            .collect()
    }

    /// What the datums of a zstd batch are.
    fn datums(batch: &StatefulBatch) -> Vec<Data> {
        let bytes = zstd::stream::decode_all(batch.data.as_slice()).unwrap();
        let sequence = MetricDatumSequence::decode(bytes.as_slice()).unwrap();
        sequence.data.into_iter().filter_map(|datum| datum.data).collect()
    }

    /// Sorts the tags of a metric: their order is not part of what a metric is, and `compare` ignores it.
    fn with_sorted_tags(metric: Metric) -> Metric {
        let values = metric.values().to_vec();
        let (name, mut tags) = metric.context().clone().into_parts();
        tags.sort();
        Metric::new(name, tags, values)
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
            read(&mut decoder(Encoding::Zstd), &batches),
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
        assert_eq!(read(&mut decoder(Encoding::Zstd), &batches), expected);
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
            gauge("hostless", &[], &[(1_700_000_000, 2.0)]).with_resources(vec![MetricResource::new("host", "")]),
            gauge("device.only", &[], &[(1_700_000_000, 3.0)])
                .with_resources(vec![MetricResource::new("device", "eth0")]),
        ]);

        assert_eq!(
            read(&mut decoder(Encoding::Zstd), &batches),
            vec![
                metric(
                    "with.metadata",
                    &["env:prod", "host:web-1"],
                    vec![(1_700_000_000, gauge_value(1.0))]
                ),
                metric("hostless", &[], vec![(1_700_000_000, gauge_value(2.0))]),
                metric("device.only", &[], vec![(1_700_000_000, gauge_value(3.0))]),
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

        // This only tests prefixes if the client really made one.
        assert!(datums(&batches[0])
            .iter()
            .any(|datum| matches!(datum, Data::MetricTagsetDefine(define) if define.prefix_id != 0)));
        let actual: Vec<Metric> = read(&mut decoder(Encoding::Zstd), &batches)
            .into_iter()
            .map(with_sorted_tags)
            .collect();
        assert_eq!(
            actual,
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

        // The later batches define nothing, so reading them depends on the first.
        let definitions = |batch: &StatefulBatch| {
            datums(batch)
                .iter()
                .filter(|datum| !matches!(datum, Data::MetricSeriesBatch(_)))
                .count()
        };
        assert!(definitions(&batches[0]) > 0);
        assert_eq!([definitions(&batches[1]), definitions(&batches[2])], [0, 0]);

        let expected: Vec<Metric> = (1..=3)
            .map(|i| {
                metric(
                    "reused",
                    &["env:prod", "region:us", "service:api"],
                    vec![(1_700_000_000 + (i - 1) * 10, gauge_value(i as f64))],
                )
            })
            .collect();
        let actual = read(&mut decoder(Encoding::Zstd), &batches);
        assert_eq!(actual.into_iter().map(with_sorted_tags).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn a_new_call_starts_from_nothing() {
        let mut client = Client::new(ZstdBatchCompressor::new(3));
        let first = client.send(vec![gauge("defined.once", &["a:b"], &[(1, 1.0)])]);
        let second = client.send(vec![gauge("defined.once", &["a:b"], &[(2, 2.0)])]);

        // A new call makes a new decoder, and what the old call defined is not in it.
        let mut old_call = decoder(Encoding::Zstd);
        assert_eq!(read(&mut old_call, &first).len(), 1);
        assert_eq!(read(&mut old_call, &second).len(), 1);

        let error = decoder(Encoding::Zstd).decode_batch(&second[0]).unwrap_err();
        assert!(error.to_string().contains("was never defined"), "{error}");
    }

    #[test]
    fn reads_each_content_encoding() {
        fn batch_of<C: BatchCompressor>(compressor: C) -> Vec<StatefulBatch> {
            Client::new(compressor).send(vec![gauge("encoded", &["k:v"], &[(7, 1.5)])])
        }

        let expected = vec![metric("encoded", &["k:v"], vec![(7, gauge_value(1.5))])];
        for (encoding, batches) in [
            (Encoding::Zstd, batch_of(ZstdBatchCompressor::new(3))),
            (Encoding::Gzip, batch_of(Gzip)),
            (Encoding::Identity, batch_of(NoopBatchCompressor)),
        ] {
            assert_eq!(read(&mut decoder(encoding), &batches), expected, "{encoding:?}");
        }

        // A header gives the encoding, and zstd is what a call without one has.
        for (header, batches) in [
            (Some("gzip"), batch_of(Gzip)),
            (Some(" IDENTITY "), batch_of(NoopBatchCompressor)),
            (None, batch_of(ZstdBatchCompressor::new(3))),
        ] {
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
    fn reads_zstd_when_the_call_names_no_encoding() {
        // The name is long and repeats, so that zstd really compresses the batch. A tiny batch is stored in a raw
        // block, and protobuf skips the frame header as fields it does not know, so reading it as if it were not
        // compressed would work, and this test would not tell the default from none.
        let name = format!("by.default.{}", "x".repeat(2000));
        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![gauge(&name, &[], &[(1, 1.0)])]);
        let mut decoder = Decoder::from_headers(&Headers::new());

        assert_eq!(
            read(&mut decoder, &batches),
            vec![metric(&name, &[], vec![(1, gauge_value(1.0))])]
        );
    }

    #[test]
    fn a_header_that_names_an_unknown_encoding_is_an_error_on_the_first_batch() {
        let headers = Headers::from([("dd-content-encoding".to_string(), "brotli".to_string())]);
        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![gauge("any", &[], &[(1, 1.0)])]);
        let mut decoder = Decoder::from_headers(&headers);

        for batch in batches.iter().chain(&batches) {
            let error = decoder.decode_batch(batch).unwrap_err().to_string();
            assert!(
                error.contains("brotli") && error.contains("zstd, gzip and identity"),
                "{error}"
            );
        }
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
        let expected: Vec<Metric> = Metric::try_from_series_v2(payload)
            .unwrap()
            .into_iter()
            .map(with_sorted_tags)
            .collect();

        let batches = Client::new(ZstdBatchCompressor::new(3)).send(vec![series(
            "oracle.requests",
            MetricSeriesType::Rate,
            &["env:prod", "service:api"],
            &[(1_700_000_000, 0.75)],
        )
        .with_interval(10)
        .with_resources(vec![MetricResource::new("host", "web-1")])]);
        let actual: Vec<Metric> = read(&mut decoder(Encoding::Zstd), &batches)
            .into_iter()
            .map(with_sorted_tags)
            .collect();

        assert_eq!(actual, expected);
    }

    // The batches below are not valid, which a real client never makes, so they are built by hand.

    fn datum(data: Data) -> MetricDatum {
        MetricDatum { data: Some(data) }
    }

    fn define_name(id: u64, value: &str) -> MetricDatum {
        datum(Data::MetricNameDefine(MetricNameDefine {
            id,
            value: value.to_string(),
        }))
    }

    fn define_tag(id: u64, value: &str) -> MetricDatum {
        datum(Data::MetricTagStringDefine(MetricTagStringDefine {
            id,
            value: value.to_string(),
        }))
    }

    fn define_tagset(id: u64, prefix_id: u64, tag_string_ids: &[u64]) -> MetricDatum {
        datum(Data::MetricTagsetDefine(MetricTagsetDefine {
            id,
            prefix_id,
            tag_string_ids: tag_string_ids.to_vec(),
        }))
    }

    fn define_resource_string(id: u64, value: &str) -> MetricDatum {
        datum(Data::MetricResourceStringDefine(MetricResourceStringDefine {
            id,
            value: value.to_string(),
        }))
    }

    fn define_resources(id: u64, types: &[u64], names: &[u64]) -> MetricDatum {
        datum(Data::MetricResourceDefine(MetricResourceDefine {
            id,
            type_string_ids: types.to_vec(),
            name_string_ids: names.to_vec(),
        }))
    }

    /// The columns of one gauge series with one point.
    fn gauge_columns(name_ref: i64, tagset_ref: i64, timestamp: i64, value: f64) -> MetricData {
        let mut columns = MetricData::new();
        columns.types = vec![3 | 0x30];
        columns.nameRefs = vec![name_ref];
        columns.tagsetRefs = vec![tagset_ref];
        columns.resourcesRefs = vec![0];
        columns.intervals = vec![0];
        columns.numPoints = vec![1];
        columns.sourceTypeNameRefs = vec![0];
        columns.originInfoRefs = vec![0];
        columns.timestamps = vec![timestamp];
        columns.valsFloat64 = vec![value];
        columns
    }

    fn series_batch(columns: &MetricData) -> MetricDatum {
        datum(Data::MetricSeriesBatch(MetricSeriesBatch {
            metric_data: columns.write_to_bytes().unwrap(),
        }))
    }

    /// A batch that is not compressed.
    pub(in crate::grpc::stateful_metrics) fn plain(batch_id: u32, datums: Vec<MetricDatum>) -> StatefulBatch {
        StatefulBatch {
            batch_id,
            data: MetricDatumSequence { data: datums }.encode_to_vec(),
        }
    }

    /// What goes wrong when a decoder of a call with no compression reads the datums.
    fn error_of(decoder: &mut Decoder, datums: Vec<MetricDatum>) -> String {
        decoder
            .decode_batch(&plain(1, datums))
            .expect_err("the batch should not be valid")
            .to_string()
    }

    #[test]
    fn refuses_each_way_that_a_batch_can_be_invalid() {
        let defined = || vec![define_name(1, "name"), define_tag(1, "a:b"), define_tagset(1, 0, &[1])];
        let with_series = |change: &dyn Fn(&mut MetricData)| {
            let mut columns = gauge_columns(1, 1, 100, 1.0);
            change(&mut columns);
            let mut datums = defined();
            datums.push(series_batch(&columns));
            datums
        };

        let cases: Vec<(&str, Vec<MetricDatum>, &str)> = vec![
            ("an empty datum", vec![MetricDatum { data: None }], "does not know"),
            ("a definition of id 0", vec![define_name(0, "x")], "id 0"),
            ("a tag of id 0", vec![define_tag(0, "x")], "id 0"),
            (
                "a tagset of a tag that was never defined",
                vec![define_tagset(1, 0, &[9])],
                "The tag string 9 was never defined",
            ),
            (
                "a tagset whose prefix was never defined",
                vec![define_tag(1, "a:b"), define_tagset(2, 7, &[1])],
                "The tagset 7 was never defined",
            ),
            (
                "a tagset that is its own prefix",
                vec![define_tag(1, "a:b"), define_tagset(2, 2, &[1])],
                "names itself as its prefix",
            ),
            (
                "a resource set that does not pair its types with names",
                vec![define_resource_string(1, "host"), define_resources(1, &[1, 1], &[1])],
                "go in pairs",
            ),
            (
                "a resource set of a string that was never defined",
                vec![define_resources(1, &[4], &[5])],
                "was never defined",
            ),
            (
                "a series whose name was never defined",
                vec![series_batch(&gauge_columns(5, 0, 100, 1.0))],
                "The name 5 was never defined",
            ),
            (
                "a series whose tagset was never defined",
                vec![define_name(1, "name"), series_batch(&gauge_columns(1, 3, 100, 1.0))],
                "The tagset 3 was never defined",
            ),
            (
                "a series whose resource set was never defined",
                with_series(&|c| c.resourcesRefs = vec![2]),
                "The resource set 2 was never defined",
            ),
            (
                "a series whose source type was never defined",
                with_series(&|c| c.sourceTypeNameRefs = vec![4]),
                "The source type 4 was never defined",
            ),
            (
                "a series whose origin was never defined",
                with_series(&|c| c.originInfoRefs = vec![6]),
                "The origin 6 was never defined",
            ),
            (
                "a series whose unit was never defined",
                with_series(&|c| {
                    c.types = vec![3 | 0x30 | 0x200];
                    c.unitRefs = vec![8];
                }),
                "The unit 8 was never defined",
            ),
            (
                "a negative reference",
                with_series(&|c| c.nameRefs = vec![-1]),
                "negative",
            ),
            (
                "a column with fewer entries than there are series",
                with_series(&|c| c.nameRefs = vec![]),
                "The column nameRefs has 0 entries, and the batch has 1 series",
            ),
            (
                "a column with more entries than there are series",
                with_series(&|c| c.intervals = vec![0, 0]),
                "The column intervals has 2 entries",
            ),
            (
                "a unit column that does not match the series with a unit",
                with_series(&|c| c.unitRefs = vec![1]),
                "The column unitRefs has 1 entries",
            ),
            (
                "timestamps that do not match the points",
                with_series(&|c| c.timestamps = vec![1, 1]),
                "The column timestamps has 2 entries",
            ),
            (
                "a negative timestamp",
                with_series(&|c| c.timestamps = vec![-5]),
                "is negative",
            ),
            (
                "a sketch",
                with_series(&|c| c.types = vec![4 | 0x10]),
                "not a count, a rate or a gauge",
            ),
            (
                "a type that does not exist",
                with_series(&|c| c.types = vec![9 | 0x30]),
                "not a count, a rate or a gauge",
            ),
            (
                "a value type that does not exist",
                with_series(&|c| c.types = vec![3 | 0x50]),
                "is not one that this protocol has",
            ),
            (
                "fewer values than the points need",
                with_series(&|c| c.valsFloat64 = vec![]),
                "fewer values",
            ),
            (
                "more values than the points use",
                with_series(&|c| c.valsFloat64 = vec![1.0, 2.0]),
                "the series use 1",
            ),
            (
                "a dictionary inside the series",
                with_series(&|c| c.dictNameStr = vec![3, b'a', b'b', b'c']),
                "dictionary of their own",
            ),
            (
                "sketch columns",
                with_series(&|c| c.sketchNumBins = vec![1]),
                "sketches",
            ),
        ];

        for (label, datums, expected) in cases {
            let error = error_of(&mut decoder(Encoding::Identity), datums);
            assert!(error.contains(expected), "{label}: expected '{expected}' in '{error}'");
        }
    }

    #[test]
    fn takes_a_definition_again_only_with_the_value_it_had() {
        let mut decoder = decoder(Encoding::Identity);
        let first = plain(1, vec![define_name(1, "name"), define_tag(1, "a:b")]);
        // The same definition again, as a client that sent it twice would, says nothing new.
        let again = plain(
            2,
            vec![
                define_name(1, "name"),
                define_tagset(1, 0, &[1]),
                define_tagset(1, 0, &[1]),
            ],
        );
        decoder.decode_batch(&first).unwrap();
        decoder.decode_batch(&again).unwrap();

        // A different value for the same id says that the client and the intake no longer agree on what it means.
        for datum in [define_name(1, "other"), define_tag(1, "c:d"), define_tagset(1, 0, &[])] {
            let error = error_of(&mut decoder, vec![datum]);
            assert!(error.contains("defined again with a different value"), "{error}");
        }
    }

    #[test]
    fn refuses_data_that_is_not_what_the_encoding_says() {
        let garbage = StatefulBatch {
            batch_id: 1,
            data: vec![0xff; 32],
        };

        for (encoding, expected) in [
            (Encoding::Identity, "not a valid sequence of datums"),
            (Encoding::Zstd, "not valid"),
            (Encoding::Gzip, "not valid"),
        ] {
            let error = decoder(encoding).decode_batch(&garbage).unwrap_err().to_string();
            assert!(error.contains(expected), "{encoding:?}: {error}");
        }
    }

    #[test]
    fn limits_a_batch_to_what_the_protocol_allows_once_decompressed() {
        // A batch that is exactly the limit is read, and one byte over is refused, whatever its compressed size.
        let limit = 256;
        let batch_of_len = |len: usize| {
            let value_len = (0..len)
                .rev()
                .find(|n| plain(1, vec![define_name(1, &"x".repeat(*n))]).data.len() == len)
                .expect("a name of some length makes a sequence of this length");
            plain(1, vec![define_name(1, &"x".repeat(value_len))])
        };
        let mut limited = Decoder::new(Ok(Encoding::Identity), MAX_STATE_BYTES, limit);
        assert!(limited.decode_batch(&batch_of_len(limit)).is_ok());
        let error = limited.decode_batch(&batch_of_len(limit + 1)).unwrap_err().to_string();
        assert!(error.contains("more than 256 bytes once decompressed"), "{error}");

        // Data that expands to far more than the limit is refused without reading all of it.
        let bomb = StatefulBatch {
            batch_id: 1,
            data: zstd::stream::encode_all(vec![0_u8; 8 * 1024 * 1024].as_slice(), 3).unwrap(),
        };
        let error = decoder(Encoding::Zstd).decode_batch(&bomb).unwrap_err().to_string();
        assert!(error.contains("once decompressed"), "{error}");
    }

    #[test]
    fn limits_what_a_call_defines_to_what_the_client_asked_for_and_the_protocol_allows() {
        let big = plain(1, vec![define_name(1, &"x".repeat(2000))]);
        let headers = |requested: &str| {
            Headers::from([
                ("dd-content-encoding".to_string(), "identity".to_string()),
                ("dd-state-request-bytes".to_string(), requested.to_string()),
            ])
        };

        // A client may ask for less than the protocol allows.
        let error = Decoder::from_headers(&headers("1000"))
            .decode_batch(&big)
            .unwrap_err()
            .to_string();
        assert!(error.contains("take more than the 1000 bytes"), "{error}");
        assert!(Decoder::from_headers(&headers("5000")).decode_batch(&big).is_ok());

        // It cannot ask for more, and what it asks that is not a number is not read.
        assert_eq!(
            Decoder::from_headers(&headers("999999999999")).max_state_bytes,
            MAX_STATE_BYTES
        );
        assert_eq!(Decoder::from_headers(&headers("lots")).max_state_bytes, MAX_STATE_BYTES);
        assert_eq!(Decoder::from_headers(&Headers::new()).max_state_bytes, MAX_STATE_BYTES);
    }
}
