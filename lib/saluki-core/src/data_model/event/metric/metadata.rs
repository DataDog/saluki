use std::{fmt, sync::Arc};

use stringtheory::MetaString;

// The Datadog metrics intake defines these numbers, and reads them from the origin metadata of each series and sketch to
// attribute usage. The product is the software that sent the metric. The subproduct is the way that the metric entered
// that software. The product detail is the integration or receiver that produced the metric.
const ORIGIN_PRODUCT_AGENT: u32 = 10;
const ORIGIN_PRODUCT_DATADOG_EXPORTER: u32 = 19;
const ORIGIN_SUBPRODUCT_NONE: u32 = 0;
const ORIGIN_SUBPRODUCT_DOGSTATSD: u32 = 10;
const ORIGIN_SUBPRODUCT_INTEGRATION: u32 = 11;
const ORIGIN_PRODUCT_DETAIL_NONE: u32 = 0;

/// Metric metadata.
///
/// Metadata includes all information that's not specifically related to the context or value of the metric itself,
/// such as sample rate and timestamp.
#[must_use]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MetricMetadata {
    /// The metric origin.
    // TODO: only optional so we can default? seems like we always have one
    pub origin: Option<MetricOrigin>,

    /// The unit of the metric values, if known.
    ///
    /// The DogStatsD source sets this to `"millisecond"` for timing metrics (`ms` type) when configured to. Otherwise,
    /// the unit is empty.
    pub unit: MetaString,
}

impl MetricMetadata {
    /// Returns the metric origin.
    pub fn origin(&self) -> Option<&MetricOrigin> {
        self.origin.as_ref()
    }

    /// Set the metric origin to the given source type.
    ///
    /// Indicates the source of the metric, such as the product or service that emitted it, or the source component
    /// itself that emitted it.
    ///
    /// This variant is specifically for use in builder-style APIs.
    pub fn with_source_type(mut self, source_type: impl Into<Option<Arc<str>>>) -> Self {
        self.origin = source_type.into().map(MetricOrigin::SourceType);
        self
    }

    /// Set the metric origin to the given source type.
    ///
    /// Indicates the source of the metric, such as the product or service that emitted it, or the source component
    /// itself that emitted it.
    pub fn set_source_type(&mut self, source_type: impl Into<Option<Arc<str>>>) {
        self.origin = source_type.into().map(MetricOrigin::SourceType);
    }

    /// Set the metric origin to the given origin.
    ///
    /// Indicates the source of the metric, such as the product or service that emitted it, or the source component
    /// itself that emitted it.
    ///
    /// This variant is specifically for use in builder-style APIs.
    pub fn with_origin(mut self, origin: impl Into<Option<MetricOrigin>>) -> Self {
        self.origin = origin.into();
        self
    }

    /// Set the metric origin to the given origin.
    ///
    /// Indicates the source of the metric, such as the product or service that emitted it, or the source component
    /// itself that emitted it.
    pub fn set_origin(&mut self, origin: impl Into<Option<MetricOrigin>>) {
        self.origin = origin.into();
    }

    /// Returns the unit of the metric values, if set.
    pub fn unit(&self) -> Option<&str> {
        if self.unit.is_empty() {
            None
        } else {
            Some(&self.unit)
        }
    }

    /// Set the unit of the metric values.
    ///
    /// This variant is specifically for use in builder-style APIs.
    pub fn with_unit(mut self, unit: impl Into<MetaString>) -> Self {
        self.unit = unit.into();
        self
    }

    /// Set the unit of the metric values.
    pub fn set_unit(&mut self, unit: impl Into<MetaString>) {
        self.unit = unit.into();
    }
}

impl fmt::Display for MetricMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(origin) = &self.origin {
            write!(f, " origin={}", origin)?;
        }

        if !self.unit.is_empty() {
            write!(f, " unit={}", self.unit)?;
        }

        Ok(())
    }
}

// TODO: This is not technically right.
//
// In practice, the Datadog Agent _does_ ship metrics with both source type name and origin metadata, although perhaps
// luckily, that is only the case for check metrics. The checks IPC source receives check metrics, but it sets no metric
// origin.
//
// Eventually, we likely will have to consider exposing both of these fields.

/// Categorical origin of a metric.
///
/// This is used to describe, in high-level terms, where a metric originated from, such as the specific software package
/// or library that emitted. This is distinct from [`RawOrigin`](crate::data_model::origin::RawOrigin), which describes
/// the specific sender of the metric.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MetricOrigin {
    /// Originated from a generic source.
    ///
    /// This is used to set the origin of a metric as the source component type itself, such as `dogstatsd` or `otel`,
    /// when richer origin metadata isn't available.
    SourceType(Arc<str>),

    /// Originated from a specific product/subproduct, with product-specific detail.
    OriginMetadata {
        /// Product.
        product: u32,

        /// Subproduct.
        subproduct: u32,

        /// Product detail.
        product_detail: u32,
    },
}

impl MetricOrigin {
    /// Creates a `MetricOrigin` for any metric ingested via DogStatsD.
    pub fn dogstatsd() -> Self {
        Self::OriginMetadata {
            product: ORIGIN_PRODUCT_AGENT,
            subproduct: ORIGIN_SUBPRODUCT_DOGSTATSD,
            product_detail: ORIGIN_PRODUCT_DETAIL_NONE,
        }
    }

    /// Creates a `MetricOrigin` for any metric that originated via a JMX check integration.
    pub fn jmx_check(check_name: &str) -> Self {
        let product_detail = jmx_check_name_to_product_detail(check_name);

        Self::OriginMetadata {
            product: ORIGIN_PRODUCT_AGENT,
            subproduct: ORIGIN_SUBPRODUCT_INTEGRATION,
            product_detail,
        }
    }

    /// Creates a `MetricOrigin` for any metric ingested via OTLP.
    ///
    /// `product_detail` identifies the OpenTelemetry Collector receiver that produced the metric. It is `0` when the
    /// receiver is not known.
    pub fn otlp(product_detail: u32) -> Self {
        Self::OriginMetadata {
            product: ORIGIN_PRODUCT_DATADOG_EXPORTER,
            subproduct: ORIGIN_SUBPRODUCT_NONE,
            product_detail,
        }
    }

    /// Returns `true` if the metric was ingested via DogStatsD, including a metric from a JMX check integration.
    pub fn is_from_dogstatsd_source(&self) -> bool {
        matches!(
            self,
            Self::OriginMetadata {
                product: ORIGIN_PRODUCT_AGENT,
                subproduct: ORIGIN_SUBPRODUCT_DOGSTATSD | ORIGIN_SUBPRODUCT_INTEGRATION,
                ..
            }
        )
    }

    /// Returns `true` if the origin of the metric is DogStatsD.
    pub fn is_dogstatsd(&self) -> bool {
        matches!(self, Self::OriginMetadata { subproduct, .. } if *subproduct == ORIGIN_SUBPRODUCT_DOGSTATSD)
    }
}

impl fmt::Display for MetricOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceType(source_type) => write!(f, "source_type={}", source_type),
            Self::OriginMetadata {
                product,
                subproduct,
                product_detail,
            } => write!(
                f,
                "product={} subproduct={} product_detail={}",
                product_id_to_str(*product),
                subproduct_id_to_str(*subproduct),
                product_detail_id_to_str(*product_detail),
            ),
        }
    }
}

fn jmx_check_name_to_product_detail(check_name: &str) -> u32 {
    // Taken from Datadog Agent mappings:
    // https://github.com/DataDog/datadog-agent/blob/fd3a119bda125462d578e0004f1370ee019ce2d5/pkg/serializer/internal/metrics/origin_mapping.go#L41
    match check_name {
        "jmx-custom-check" => 9,
        "activemq" => 12,
        "cassandra" => 28,
        "confluent_platform" => 40,
        "hazelcast" => 70,
        "hive" => 73,
        "hivemq" => 74,
        "hudi" => 76,
        "ignite" => 83,
        "jboss_wildfly" => 87,
        "kafka" => 90,
        "presto" => 130,
        "solr" => 147,
        "sonarqube" => 148,
        "tomcat" => 163,
        "weblogic" => 172,
        _ => 0,
    }
}

fn product_id_to_str(product_id: u32) -> &'static str {
    match product_id {
        ORIGIN_PRODUCT_AGENT => "agent",
        ORIGIN_PRODUCT_DATADOG_EXPORTER => "datadog_exporter",
        _ => "unknown_product",
    }
}

fn subproduct_id_to_str(subproduct_id: u32) -> &'static str {
    match subproduct_id {
        ORIGIN_SUBPRODUCT_NONE => "none",
        ORIGIN_SUBPRODUCT_DOGSTATSD => "dogstatsd",
        ORIGIN_SUBPRODUCT_INTEGRATION => "integration",
        _ => "unknown_subproduct",
    }
}

fn product_detail_id_to_str(product_detail_id: u32) -> &'static str {
    match product_detail_id {
        // TODO: Map the JMX check integration product detail IDs to their respective names.
        ORIGIN_PRODUCT_DETAIL_NONE => "none",
        _ => "unknown_product_detail",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otlp_origin_is_the_datadog_exporter_with_the_receiver_as_detail() {
        let origin = MetricOrigin::otlp(224);

        // The Datadog Agent sends the same product and category for its OTLP metrics:
        // https://github.com/DataDog/datadog-agent/blob/a74ab72e6d8d6753b3cb43c4bef55f4a7baf7633/pkg/serializer/internal/metrics/origin_mapping.go#L12-L19
        assert_eq!(
            origin,
            MetricOrigin::OriginMetadata {
                product: 19,
                subproduct: 0,
                product_detail: 224,
            }
        );
        assert_eq!(
            MetricOrigin::otlp(0).to_string(),
            "product=datadog_exporter subproduct=none product_detail=none"
        );
    }

    #[test]
    fn only_dogstatsd_and_jmx_check_origins_are_from_the_dogstatsd_source() {
        for (origin, expected) in [
            (MetricOrigin::dogstatsd(), true),
            (MetricOrigin::jmx_check("kafka"), true),
            (MetricOrigin::jmx_check("unlisted"), true),
            (MetricOrigin::otlp(0), false),
            (MetricOrigin::otlp(224), false),
            (MetricOrigin::SourceType(Arc::from("System")), false),
        ] {
            assert_eq!(origin.is_from_dogstatsd_source(), expected, "{}", origin);
        }
    }
}
