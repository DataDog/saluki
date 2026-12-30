//! Maps the name of an OTLP instrumentation scope to the product detail of a metric origin.

/// The product detail of a scope that doesn't name a known receiver.
const PRODUCT_DETAIL_UNKNOWN: u32 = 0;

/// The start of the scope name of each OpenTelemetry Collector receiver, which is the path of its Go package.
const COLLECTOR_RECEIVER_PREFIX: &str = "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/";

/// Returns the product detail for the instrumentation scope with the given name.
///
/// The receiver is the path segment after [`COLLECTOR_RECEIVER_PREFIX`]. So `<prefix>hostmetricsreceiver` and
/// `<prefix>hostmetricsreceiver/disk` give the same product detail. The match is exact and case-sensitive. Any other
/// name gives `0`.
///
/// The numbers and the rule are those of the Datadog Agent:
/// <https://github.com/DataDog/datadog-agent/blob/a74ab72e6d8d6753b3cb43c4bef55f4a7baf7633/pkg/opentelemetry-mapping-go/otlp/metrics/origin.go#L66-L215>
pub fn product_detail_from_scope(scope_name: &str) -> u32 {
    let Some(path) = scope_name.strip_prefix(COLLECTOR_RECEIVER_PREFIX) else {
        return PRODUCT_DETAIL_UNKNOWN;
    };
    let receiver = path.split_once('/').map_or(path, |(receiver, _)| receiver);

    match receiver {
        "dockerstatsreceiver" => 217,
        "elasticsearchreceiver" => 218,
        "expvarreceiver" => 219,
        "filestatsreceiver" => 220,
        "flinkmetricsreceiver" => 221,
        "gitproviderreceiver" => 222,
        "haproxyreceiver" => 223,
        "hostmetricsreceiver" => 224,
        "httpcheckreceiver" => 225,
        "iisreceiver" => 226,
        "k8sclusterreceiver" => 227,
        "kafkametricsreceiver" => 228,
        "kubeletstatsreceiver" => 229,
        "memcachedreceiver" => 230,
        "mongodbatlasreceiver" => 231,
        "mongodbreceiver" => 232,
        "mysqlreceiver" => 233,
        "nginxreceiver" => 234,
        "nsxtreceiver" => 235,
        "oracledbreceiver" => 236,
        "postgresqlreceiver" => 237,
        "prometheusreceiver" => 238,
        "rabbitmqreceiver" => 239,
        "redisreceiver" => 240,
        "riakreceiver" => 241,
        "saphanareceiver" => 242,
        "snmpreceiver" => 243,
        "snowflakereceiver" => 244,
        "splunkenterprisereceiver" => 245,
        "sqlserverreceiver" => 246,
        "sshcheckreceiver" => 247,
        "statsdreceiver" => 248,
        "vcenterreceiver" => 249,
        "zookeeperreceiver" => 250,
        "activedirectorydsreceiver" => 251,
        "aerospikereceiver" => 252,
        "apachereceiver" => 253,
        "apachesparkreceiver" => 254,
        "azuremonitorreceiver" => 255,
        "bigipreceiver" => 256,
        "chronyreceiver" => 257,
        "couchdbreceiver" => 258,
        "podmanreceiver" => 521,
        _ => PRODUCT_DETAIL_UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The receivers and numbers of the Datadog Agent, from the source that [`product_detail_from_scope`] links.
    const RECEIVERS: [(&str, u32); 43] = [
        ("dockerstatsreceiver", 217),
        ("elasticsearchreceiver", 218),
        ("expvarreceiver", 219),
        ("filestatsreceiver", 220),
        ("flinkmetricsreceiver", 221),
        ("gitproviderreceiver", 222),
        ("haproxyreceiver", 223),
        ("hostmetricsreceiver", 224),
        ("httpcheckreceiver", 225),
        ("iisreceiver", 226),
        ("k8sclusterreceiver", 227),
        ("kafkametricsreceiver", 228),
        ("kubeletstatsreceiver", 229),
        ("memcachedreceiver", 230),
        ("mongodbatlasreceiver", 231),
        ("mongodbreceiver", 232),
        ("mysqlreceiver", 233),
        ("nginxreceiver", 234),
        ("nsxtreceiver", 235),
        ("oracledbreceiver", 236),
        ("postgresqlreceiver", 237),
        ("prometheusreceiver", 238),
        ("rabbitmqreceiver", 239),
        ("redisreceiver", 240),
        ("riakreceiver", 241),
        ("saphanareceiver", 242),
        ("snmpreceiver", 243),
        ("snowflakereceiver", 244),
        ("splunkenterprisereceiver", 245),
        ("sqlserverreceiver", 246),
        ("sshcheckreceiver", 247),
        ("statsdreceiver", 248),
        ("vcenterreceiver", 249),
        ("zookeeperreceiver", 250),
        ("activedirectorydsreceiver", 251),
        ("aerospikereceiver", 252),
        ("apachereceiver", 253),
        ("apachesparkreceiver", 254),
        ("azuremonitorreceiver", 255),
        ("bigipreceiver", 256),
        ("chronyreceiver", 257),
        ("couchdbreceiver", 258),
        ("podmanreceiver", 521),
    ];

    #[test]
    fn each_known_receiver_gives_its_product_detail() {
        for (receiver, expected) in RECEIVERS {
            let scope_name = format!("{}{}", COLLECTOR_RECEIVER_PREFIX, receiver);
            assert_eq!(product_detail_from_scope(&scope_name), expected, "{}", scope_name);
        }
    }

    #[test]
    fn only_the_exact_receiver_segment_after_the_whole_prefix_is_matched() {
        for (scope_name, expected) in [
            (
                "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/hostmetricsreceiver/disk",
                224,
            ),
            (
                "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/hostmetricsreceiver/",
                224,
            ),
            ("github.com/open-telemetry/opentelemetry-collector-contrib/receiver/", 0),
            (
                "github.com/open-telemetry/opentelemetry-collector-contrib/receiver//hostmetricsreceiver",
                0,
            ),
            (
                "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/HostMetricsReceiver",
                0,
            ),
            (
                "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/notareceiver",
                0,
            ),
            ("github.com/open-telemetry/opentelemetry-collector-contrib/receiver", 0),
            (
                "github.com/open-telemetry/opentelemetry-collector-contrib/processor/hostmetricsreceiver",
                0,
            ),
            ("otelcol/kubeletstatsreceiver", 0),
            ("hostmetricsreceiver", 0),
            ("my-instrument", 0),
            ("", 0),
        ] {
            assert_eq!(product_detail_from_scope(scope_name), expected, "{}", scope_name);
        }
    }
}
