//! Reads the batches of one stateful metrics stream back into metrics.
//!
//! A stream defines the strings that its series use once, and every batch after that refers to them by number. So a
//! [`StreamDecoder`] belongs to one stream: it remembers each definition that the stream made, and reads a batch
//! against them.
//!
//! The wire format is the one in `stateful_encoding.proto` of the Foldspace protocol, which `proto/` holds a copy of:
//!
//! - A batch's `data` is a `MetricDatumSequence`, compressed as the `dd-content-encoding` header of the call says.
//! - A datum is a definition or a series batch. A definition gives an `id` to a string, or to a tagset, a resource set
//!   or an origin that is built from earlier definitions. Each kind has its own numbers, and `0` is never defined: it
//!   means that the series has none.
//! - A series batch holds the columns of a V3 metrics payload, with the dictionary columns left out. Its reference
//!   columns and its timestamps are delta encoded across the batch, and the encoding starts again with each batch.
//!
//! This is written from that description, and checked against what the Foldspace client produces, which the tests keep
//! as fixtures. It
//! asks for the same of every batch: a definition that is not complete, a reference to something that was never
//! defined, columns that do not agree on how many series there are, and a series that no column accounts for are all
//! errors, because a decoder that guesses would hide the very mistakes that this intake is here to find.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::Read as _,
};

use datadog_protos::metrics::v3::MetricData;
use prost::Message as _;
use protobuf::Message as _;
use stele::{Metric, MetricValue};

use super::proto::{metric_datum::Data, MetricDatumSequence};

/// The most that a batch may be once decompressed, as the protocol says.
pub const MAX_BATCH_BYTES: usize = 5 * 1024 * 1024;

/// The most that the definitions of a stream may take, as the protocol says.
pub const MAX_STATE_BYTES: usize = 5 * 1024 * 1024;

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
pub enum Encoding {
    /// zstd, which is what a call that says nothing gets.
    Zstd,
    /// Gzip.
    Gzip,
    /// Not compressed.
    Identity,
}

impl Encoding {
    /// Reads the value of the `dd-content-encoding` header, or the default when the call has none.
    ///
    /// # Errors
    ///
    /// If the header names an encoding that the protocol does not have.
    pub fn from_header(value: Option<&str>) -> Result<Self, DecodeError> {
        match value.map(|value| value.trim().to_ascii_lowercase()).as_deref() {
            None | Some("zstd") => Ok(Self::Zstd),
            Some("gzip") => Ok(Self::Gzip),
            Some("identity") => Ok(Self::Identity),
            Some(other) => Err(DecodeError::new(format!(
                "The content encoding '{other}' is not one of zstd, gzip and identity."
            ))),
        }
    }

    /// Decompresses `data`, and refuses to produce more than `limit` bytes.
    fn decompress(self, data: &[u8], limit: usize) -> Result<Vec<u8>, DecodeError> {
        let read = |reader: &mut dyn std::io::Read| -> Result<Vec<u8>, DecodeError> {
            let mut decompressed = Vec::new();
            // One byte more than the limit is enough to tell that the data is over it, without reading all of it.
            reader
                .take(limit as u64 + 1)
                .read_to_end(&mut decompressed)
                .map_err(|e| DecodeError::new(format!("The batch is not valid {self:?} data: {e}.")))?;
            Ok(decompressed)
        };

        let decompressed = match self {
            Self::Identity => data.to_vec(),
            Self::Gzip => read(&mut flate2::read::GzDecoder::new(data))?,
            Self::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::new(data)
                    .map_err(|e| DecodeError::new(format!("The batch is not valid Zstd data: {e}.")))?;
                read(&mut decoder)?
            }
        };

        if decompressed.len() > limit {
            return Err(DecodeError::new(format!(
                "The batch is more than {limit} bytes once decompressed."
            )));
        }
        Ok(decompressed)
    }
}

/// A batch that cannot be read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodeError(String);

impl DecodeError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The definitions that a stream has made so far, and what it takes to read the next batch against them.
#[derive(Debug)]
pub struct StreamDecoder {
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

impl Default for StreamDecoder {
    fn default() -> Self {
        Self::with_limits(MAX_STATE_BYTES, MAX_BATCH_BYTES)
    }
}

impl StreamDecoder {
    /// Creates a decoder for a stream that has defined nothing, which refuses a batch of more than `max_batch_bytes`
    /// once decompressed, and definitions that take more than `max_state_bytes`.
    pub fn with_limits(max_state_bytes: usize, max_batch_bytes: usize) -> Self {
        Self {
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

    /// Reads one batch: takes in its definitions, and returns the metrics of its series.
    ///
    /// A batch with only definitions, as the first batch of a stream may be, returns none.
    ///
    /// # Errors
    ///
    /// If the batch is not valid. The stream cannot be read on after that, because what it defined is not known.
    pub fn decode_batch(&mut self, data: &[u8], encoding: Encoding) -> Result<DecodedBatch, DecodeError> {
        let decompressed = encoding.decompress(data, self.max_batch_bytes)?;
        let sequence = MetricDatumSequence::decode(decompressed.as_slice())
            .map_err(|e| DecodeError::new(format!("The batch is not a valid sequence of datums: {e}.")))?;

        let mut batch = DecodedBatch::default();
        let mut output_bytes = 0;
        for datum in sequence.data {
            match datum.data {
                Some(Data::MetricNameDefine(define)) => {
                    self.define_string(Kind::Name, define.id, define.value)?;
                }
                Some(Data::MetricTagStringDefine(define)) => {
                    self.define_string(Kind::TagString, define.id, define.value)?;
                }
                Some(Data::MetricSourceTypeNameDefine(define)) => {
                    self.define_string(Kind::SourceType, define.id, define.value)?;
                }
                Some(Data::MetricUnitDefine(define)) => {
                    self.define_string(Kind::Unit, define.id, define.value)?;
                }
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
                    batch.has_series_batch = true;
                    self.read_series(&series.metric_data, &mut batch.metrics, &mut output_bytes)?;
                }
                None => {
                    return Err(DecodeError::new(
                        "The batch has a datum of a kind that this intake does not know.",
                    ))
                }
            }
        }
        Ok(batch)
    }

    fn charge(&mut self, bytes: usize) -> Result<(), DecodeError> {
        self.state_bytes = self
            .state_bytes
            .saturating_add(bytes)
            .saturating_add(ENTRY_OVERHEAD_BYTES);
        if self.state_bytes > self.max_state_bytes {
            return Err(DecodeError::new(format!(
                "The definitions of the stream take more than the {} bytes that it may use.",
                self.max_state_bytes
            )));
        }
        Ok(())
    }

    /// Defines a string, or accepts the same definition again. A different value for an id that is taken is an error:
    /// a stream does not take a definition back, so there is nothing that it could mean.
    fn define_string(&mut self, kind: Kind, id: u64, value: String) -> Result<(), DecodeError> {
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

    fn define_resources(&mut self, id: u64, types: &[u64], names: &[u64]) -> Result<(), DecodeError> {
        let id = nonzero("resource set", id)?;
        if types.len() != names.len() {
            return Err(DecodeError::new(format!(
                "The resource set {id} has {} types and {} names, and they go in pairs.",
                types.len(),
                names.len()
            )));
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

    fn define_origin(&mut self, id: u64) -> Result<(), DecodeError> {
        let id = nonzero("origin", id)?;
        if self.origins.insert(id) {
            self.charge(0)?;
        }
        Ok(())
    }

    fn define_tagset(&mut self, id: u64, prefix: u64, own: &[u64]) -> Result<(), DecodeError> {
        let id = nonzero("tagset", id)?;
        if prefix == id {
            return Err(DecodeError::new(format!("The tagset {id} names itself as its prefix.")));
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
    ) -> Result<(), DecodeError> {
        let data = MetricData::parse_from_bytes(metric_data)
            .map_err(|e| DecodeError::new(format!("The series of the batch are not valid columns: {e}.")))?;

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
            return Err(DecodeError::new("The series carry a dictionary of their own."));
        }
        if !data.sketchNumBins.is_empty() || !data.sketchBinKeys.is_empty() || !data.sketchBinCnts.is_empty() {
            return Err(DecodeError::new(
                "The series carry sketches, which this protocol does not have.",
            ));
        }

        let series = data.types.len();
        let expect = |column: &str, len: usize, want: usize| -> Result<(), DecodeError> {
            if len == want {
                Ok(())
            } else {
                Err(DecodeError::new(format!(
                    "The column {column} has {len} entries, and the batch has {want} series."
                )))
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
            .ok_or_else(|| DecodeError::new("The batch has more points than can be counted."))?;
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
                return Err(DecodeError::new(format!(
                    "The series {i} has the type {metric_type}, which is not a count, a rate or a gauge."
                )));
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
                    return Err(DecodeError::new(format!("The origin {id} was never defined.")));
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
                    .map_err(|_| DecodeError::new(format!("The timestamp {} is negative.", timestamps[point])))?;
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
                return Err(DecodeError::new(
                    "The series of the batch are too large once their references are read.",
                ));
            }
            out.push(Metric::new(name, tags, values));
        }

        cursor.finish(&data)
    }
}

/// What a batch gave back.
#[derive(Debug, Default)]
pub struct DecodedBatch {
    /// The metrics of its series, in order.
    pub metrics: Vec<Metric>,
    /// Whether it had a series batch, which a batch of only definitions does not.
    pub has_series_batch: bool,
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
    fn read(&mut self, value_type: u64, data: &MetricData) -> Result<f64, DecodeError> {
        fn next<T: Copy>(column: &[T], at: &mut usize, name: &str) -> Result<T, DecodeError> {
            let value = column
                .get(*at)
                .copied()
                .ok_or_else(|| DecodeError::new(format!("The column {name} has fewer values than the series need.")))?;
            *at += 1;
            Ok(value)
        }

        match value_type {
            VALUE_ZERO => Ok(0.0),
            VALUE_SINT64 => Ok(next(&data.valsSint64, &mut self.sint64, "valsSint64")? as f64),
            VALUE_FLOAT32 => Ok(f64::from(next(&data.valsFloat32, &mut self.float32, "valsFloat32")?)),
            VALUE_FLOAT64 => next(&data.valsFloat64, &mut self.float64, "valsFloat64"),
            other => Err(DecodeError::new(format!(
                "The value type {other:#x} is not one that this protocol has."
            ))),
        }
    }

    /// Checks that the series used every value that the columns hold.
    fn finish(self, data: &MetricData) -> Result<(), DecodeError> {
        for (name, used, held) in [
            ("valsSint64", self.sint64, data.valsSint64.len()),
            ("valsFloat32", self.float32, data.valsFloat32.len()),
            ("valsFloat64", self.float64, data.valsFloat64.len()),
        ] {
            if used != held {
                return Err(DecodeError::new(format!(
                    "The column {name} has {held} values, and the series use {used}."
                )));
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
fn reference(value: i64, what: &str) -> Result<u64, DecodeError> {
    u64::try_from(value).map_err(|_| DecodeError::new(format!("A {what} reference is negative: {value}.")))
}

fn nonzero(what: &str, id: u64) -> Result<u64, DecodeError> {
    if id == 0 {
        Err(DecodeError::new(format!(
            "A {what} is defined with the id 0, which stands for none."
        )))
    } else {
        Ok(id)
    }
}

fn lookup<'a, T>(table: &'a HashMap<u64, T>, what: &str, id: u64) -> Result<&'a T, DecodeError> {
    table
        .get(&id)
        .ok_or_else(|| DecodeError::new(format!("The {what} {id} was never defined.")))
}

fn same(what: &str, id: u64, equal: bool) -> Result<(), DecodeError> {
    if equal {
        Ok(())
    } else {
        Err(DecodeError::new(format!(
            "The {what} {id} is defined again with a different value."
        )))
    }
}
