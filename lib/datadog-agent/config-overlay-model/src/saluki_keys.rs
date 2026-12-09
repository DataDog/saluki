//! Descriptions and displayed defaults for documented Saluki-only configuration keys.

pub struct SalukiKey {
    pub yaml_path: &'static str,
    pub description: &'static str,
    pub default: &'static str,
    /// Multi-line documentation rendered as a prose section below the ADP-Only table.
    /// If the text starts with `#`, the heading is taken from the text itself.
    pub documentation: Option<&'static str>,
}

pub static SALUKI_KEYS: &[SalukiKey] = &[
    SalukiKey {
        yaml_path: "data_plane.checks.max_message_size",
        description: "Maximum checks IPC gRPC request size in bytes",
        default: "33554432",
        documentation: Some(
            "Set a positive number of bytes. The checks IPC server rejects gRPC messages larger than this limit. \
             Increase the limit only if checks send larger payloads, which can increase memory use. \
             Restart ADP to apply a change.",
        ),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.apm.enabled",
        description: "Run the experimental APM proxy in front of the trace-agent",
        default: "false",
        documentation: Some(
            "### `data_plane.experimental.apm.*`

\
             With `data_plane.experimental.apm.enabled` set, ADP takes over the trace-agent's receiver. It \
             listens where the trace-agent normally does (`apm_config.receiver_port`, \
             `apm_config.receiver_socket`, `apm_config.apm_non_local_traffic`, and `bind_host`) and forwards \
             requests for endpoints it does not handle itself to the trace-agent at \
             `data_plane.experimental.apm.proxy_destination`. The Datadog \
             Agent moves the trace-agent's receiver to that address.

\
             `data_plane.experimental.apm.proxy_destination` accepts either an HTTP endpoint \
             (`http://host:port`, such as the default `http://127.0.0.1:8127`) or a Unix domain socket \
             (`unix:///path/to/socket`, such as `unix:///var/run/datadog/trace-agent.socket`).

\
             Prefer an `http://` destination. Over a `unix://` destination, the trace-agent attributes requests \
             that carry no container headers, and whose container ADP couldn't resolve, to ADP's own container.

\
             > [!WARNING]
\
             > Settings under `experimental` are unstable and may change, move, or be removed. Do not rely on \
             backward compatibility.",
        ),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.apm.proxy_destination",
        description: "HTTP or Unix socket URL of the relocated trace-agent",
        default: "http://127.0.0.1:8127",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.apm.native_trace_intake",
        description: "Serve the trace intake endpoints in ADP",
        default: "false",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_allow_context_heap_allocs",
        description: "Allow heap allocations for contexts",
        default: "true",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_autoscale_udp_listeners",
        description: "Bind multiple UDP sockets via SO_REUSEPORT",
        default: "false",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_buffer_count",
        description: "Baseline receive buffers",
        default: "128",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_buffer_count_max",
        description: "Maximum receive buffer count",
        default: "32768",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_cached_contexts_limit",
        description: "Max cached metric contexts",
        default: "500000",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_cached_tagsets_limit",
        description: "Max cached tagsets",
        default: "500000",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_minimum_sample_rate",
        description: "Floor for metric sample rates",
        default: "0.000000003845",
        documentation: Some(
            "ADP enforces a minimum sample rate on incoming metrics to prevent memory exhaustion \
             from extremely low sample rates on histograms and sketches. Sending metrics with a \
             very high inverse sample rate (for example `@0.0000001`) can cause unbounded memory \
             growth in a sketch; this setting prevents that. The default is conservative enough \
             that normal clients are unaffected.",
        ),
    },
    SalukiKey {
        yaml_path: "metric_tag_value_allowlist",
        description: "Per-metric tag value allow-list",
        default: "[]",
        documentation: Some(concat!(
            "### `metric_tag_value_allowlist`\n\n",
            "Use `metric_tag_value_allowlist` to bound metric cardinality by retaining selected values for a tag. ",
            "Configure each list item with a `metric_prefix`, a `tag_name`, and the `values` to retain. The rule ",
            "applies to every metric whose name starts with the prefix. Values not in the list lose the tag by default. To aggregate them under a sentinel instead, set ",
            "`on_miss: replace` and configure `replacement`; the replacement defaults to `other`.\n\n",
            "```yaml\n",
            "metric_tag_value_allowlist:\n",
            "  - metric_prefix: requests.\n",
            "    tag_name: customer_id\n",
            "    values: [customer-1, customer-2]\n",
            "    on_miss: replace\n",
            "    replacement: other\n",
            "```\n\n",
            "This ADP-only key is independent from `metric_tag_filterlist`. Remote Config updates to ",
            "`metric_tag_filterlist` therefore do not replace locally configured value allow-lists. Value allow-list ",
            "changes require an ADP restart in this initial implementation. Rules apply to counters and sketch-backed ",
            "metrics before aggregation, including instrumented and origin tags. Like `metric_tag_filterlist`, value ",
            "rules apply only to metrics that ADP aggregates. Metrics that carry an explicit client timestamp go ",
            "through the no-aggregation pipeline (`dogstatsd_no_aggregation_pipeline`) and keep their tags unchanged. ",
            "ADP matches `metric_prefix` after DogStatsD mapper rewrites and `statsd_metric_namespace` prefixing, so ",
            "configure the final metric name produced by those steps.\n\n",
            "Whole-tag filtering runs first. If `metric_tag_filterlist` uses `action: include`, add the value-filtered ",
            "tag key to its `tags` list or the whole-tag rule removes it before value filtering. Value rules do not ",
            "operate on bare tags such as `customer_id`, because they have no value. An empty string in a key/value ",
            "tag such as `customer_id:` is a value and is subject to the allow-list; include `\"\"` in `values` to ",
            "retain it. An empty `values` list treats every key/value tag as a mismatch.\n\n",
            "Like `metric_tag_filterlist`, ADP compares `tag_name` with tag keys as Datadog stores them, normalizing ",
            "both, so `tag_name: Customer ID` applies to `customer_id:top-1` and `CUSTOMER_ID:top-1`. ",
            "Values are still matched exactly, so `customer_id:Top-1` does not match a configured `top-1`. A ",
            "replacement tag uses the normalized tag name, such as `customer_id:other`. See ",
            "`SPEC.md` in the `datadog-agent-tag-normalization` crate (`lib/datadog-agent/tag-normalization/`) for ",
            "the rules.\n\n",
            "Multiple rules may use the same prefix when they target different tags. Metric prefixes are compared ",
            "exactly, without normalization. ADP rejects the configuration at startup when:\n\n",
            "- distinct metric prefixes overlap, even when the rules target different tags, so that each metric ",
            "matches at most one prefix\n",
            "- a metric prefix or tag name is empty\n",
            "- a tag name contains `:`\n\n",
            "ADP ignores, with a warning:\n\n",
            "- a rule whose tag name is 200 bytes or more once normalized, since Datadog never stores such a tag ",
            "with a value\n",
            "- a rule whose tag name normalizes to the same key as an earlier rule for the same prefix, such as ",
            "`Customer ID` after `customer_id`\n\n",
            "ADP does not trim configured strings: prefixes, ",
            "values, and replacements preserve whitespace and match exactly. Whitespace in a tag name is normalized ",
            "like any other character, so a trailing space becomes `_`. Configure a replacement that cannot collide ",
            "with a real tag value.",
        )),
    },
    SalukiKey {
        yaml_path: "dogstatsd_permissive_decoding",
        description: "Relaxes decoder strictness",
        default: "true",
        documentation: Some(
            "By default, ADP parses DogStatsD packets with the same leniency as the core agent, \
             accepting packets that technically violate the spec. Setting this to `false` enables \
             strict mode, which rejects non-conformant packets. Strict mode is not available in \
             the core agent.",
        ),
    },
    SalukiKey {
        yaml_path: "dogstatsd_string_interner_size_bytes",
        description: "Explicit byte budget for context interner",
        default: "",
        documentation: Some(
            "Accepts a bare integer number of bytes or a human-readable byte-size string such as `12MiB`. \
             When unset, ADP derives the byte budget from `dogstatsd_string_interner_size`.",
        ),
    },
    SalukiKey {
        yaml_path: "dogstatsd_tcp_port",
        description: "DogStatsD TCP listen port; 0 disables TCP",
        default: "0",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "otlp_config.traces.enable_otlp_compute_top_level_by_span_kind",
        description: "Enable OTLP top-level-by-span-kind",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "otlp_config.traces.string_interner_size",
        description: "OTLP trace string interner capacity",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "otlp_config.receiver.protocols.http.transport",
        description: "OTLP HTTP receiver transport",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "otlp_allow_context_heap_allocs",
        description: "Allow heap allocations for OTLP contexts",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "otlp_cached_contexts_limit",
        description: "Max cached OTLP metric contexts",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "otlp_cached_tagsets_limit",
        description: "Max cached OTLP tagsets",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "otlp_string_interner_size",
        description: "OTLP context interner capacity",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "aggregate_window_duration_seconds",
        description: "Aggregation window size",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "aggregate_flush_interval",
        description: "Aggregator flush period",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "aggregate_context_limit",
        description: "Max contexts per aggregation window",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "aggregate_passthrough_idle_flush_timeout",
        description: "Passthrough buffer flush delay",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "apm_config.obfuscation.sql.dbms",
        description: "SQL obfuscation DBMS dialect",
        default: "",
        documentation: Some(
            "SQL dialect to use when a span has neither `db.type` nor `db.system`. Per-span hints take precedence.",
        ),
    },
    SalukiKey {
        yaml_path: "apm_config.obfuscation.sql.dollar_quoted_func",
        description: "Preserve dollar-quoted SQL functions",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "apm_config.obfuscation.sql.keep_sql_alias",
        description: "Preserve SQL aliases in obfuscation",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "apm_config.obfuscation.sql.replace_digits",
        description: "Replace digits in SQL obfuscation",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "apm_config.obfuscation.sql.table_names",
        description: "Collect table names during obfuscation",
        default: "",
        documentation: Some(
            "ADP ignores this key, and the `table_names` entry of `apm_config.features`, and logs a warning when \
             either is set. The SQL obfuscator can't collect table names yet, so ADP doesn't set the `sql.tables` \
             tag.",
        ),
    },
    SalukiKey {
        yaml_path: "flush_timeout_secs",
        description: "Encoder flush timeout (secs)",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "serializer_max_metrics_per_payload",
        description: "Max metrics per payload",
        default: "",
        documentation: None,
    },
    SalukiKey {
        yaml_path: "dogstatsd_mapper_string_interner_size",
        description: "Mapper string interner byte capacity",
        default: "64KiB",
        documentation: Some(
            "Controls the pre-allocated byte capacity for interning mapped metric names and tags. The default is \
             `64KiB`. Set this to a nonzero byte count; you can use a bare number of bytes or a human-readable \
             byte-size string such as `64KiB`. Larger values increase memory usage.",
        ),
    },
    SalukiKey {
        yaml_path: "memory_limit",
        description: "Process memory limit",
        default: "",
        documentation: Some(
            "### `memory_limit` / `memory_slop_factor`

\
             ADP uses an explicit process memory limit (`memory_limit`) rather than relying on \
             Go's garbage collector. The `memory_slop_factor` reserves a fraction of the limit \
             to account for allocations not tracked by ADP's internal accounting. When memory \
             usage approaches `memory_limit`, ADP's global limiter begins exerting backpressure \
             (see `enable_global_limiter`).",
        ),
    },
    SalukiKey {
        yaml_path: "memory_slop_factor",
        description: "Memory accounting slop fraction",
        default: "0.25",
        documentation: Some("See `memory_limit` above."),
    },
    SalukiKey {
        yaml_path: "enable_global_limiter",
        description: "Global memory limiter toggle",
        default: "true",
        documentation: Some(
            "Controls whether the global memory limiter exerts backpressure as memory usage \
             approaches `memory_limit`. The default is `true`. When set to `false`, the limiter \
             becomes a no-op and only the memory bounds of the running components influence \
             memory usage.",
        ),
    },
    SalukiKey {
        yaml_path: "memory_mode",
        description: "Memory bounds validation mode",
        default: "disabled",
        documentation: Some(
            "Controls how the calculated memory bounds are reconciled against `memory_limit`. The \
             default is `disabled`. Accepted values: `disabled` skips bounds validation and applies \
             no memory limiting; `permissive` logs a warning when the bounds do not fit within the \
             limit and starts anyway; `strict` refuses to start. Under `permissive` and `strict`, \
             the global memory limiter is active only when a limit is in effect (configured or \
             detected from cgroups) and `enable_global_limiter` is `true`.",
        ),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.stateful_metrics.retry_max_bytes",
        description: "Stateful metrics retry byte budget for the sender",
        default: "8MiB",
        documentation: Some("Byte budget for unacknowledged payloads Foldspace keeps, compressed, to retry itself, for the stateful metrics sender, default 8MiB (8388608). Covers the compressed payloads plus dictionary definitions kept only for them. Past it, the oldest payloads still waiting for an endpoint move to the retry queue as logical batches. Accepts a bare byte count or a byte-size string such as 4MiB; 0 moves every waiting payload to the retry queue at once. Requires a restart."),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.stateful_metrics.retry_max_age",
        description: "Longest a stateful payload waits in Foldspace",
        default: "2m",
        documentation: Some("Duration such as 2m, default 2m. A payload still waiting for an endpoint this long after it was encoded moves to the retry queue as a logical batch, where it can spill to disk. 0 disables the limit; a bare number is nanoseconds. Requires a restart."),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.stateful_metrics.retry_max_attempts",
        description: "Stateful payload sends before the retry queue",
        default: "8",
        documentation: Some("Non-negative integer, default 8. A payload sent this many times on streams that ended without acknowledging it moves to the retry queue instead of being replayed again; 0 is treated as 1. Requires a restart."),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.stateful_metrics.dictionary_max_entries",
        description: "Stateful metrics dictionary entry cap for the sender",
        default: "60000",
        documentation: Some("Positive entry cap for the stateful metrics sender's dictionary, default 60000. Eviction starts near the cap, but entries younger than the 30-second grace period are protected. A cap below the live series working set re-sends many definitions on every flush. Dictionary memory grows with the series the sender sees, not with the cap. Requires a restart."),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.stateful_metrics.dictionary_max_bytes",
        description: "Stateful metrics dictionary byte cap for the sender",
        default: "256MiB",
        documentation: Some("Positive estimated-byte cap for the stateful metrics sender's dictionary, default 256MiB (268435456). Accepts a bare byte count or a byte-size string such as 128MiB. The estimate excludes allocator slack and buffered or inflight metrics, so actual memory use is higher. Requires a restart."),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.stateful_metrics.additional_endpoints",
        description: "Further stateful series gRPC intake endpoints",
        default: "[]",
        documentation: Some("List of distinct http://host:port endpoints that also receive every stateful metrics payload, using the primary API key. Requires data_plane.experimental.stateful_metrics.endpoint and a restart. Retry memory and disk budgets are split between a shared queue and one retry lane per endpoint. Removing an additional endpoint discards its persisted retries at startup with a warning."),
    },
    SalukiKey {
        yaml_path: "data_plane.experimental.stateful_metrics.endpoint",
        description: "Experimental stateful series gRPC intake endpoint",
        default: "unset (disabled)",
        documentation: Some("Set an http://host:port endpoint for stateful metrics integration testing. Sketches continue over HTTP. Requires a restart; unset preserves existing delivery."),
    },
];
