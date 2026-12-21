use super::{RemapperRule, API_KEY_VALIDATION_TAG};
use crate::telemetry_names::internal_metric_name;

pub fn get_transaction_remappings() -> Vec<RemapperRule> {
    let rules = vec![
        // Transaction metrics.
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_input_bytes_total"),
            "transactions.input_bytes",
        )
        .with_original_tags(["domain", "endpoint"])
        .with_help_text("Incoming transaction sizes in bytes"),
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_input_total"),
            "transactions.input_count",
        )
        .with_original_tags(["domain", "endpoint"])
        .with_help_text("Incoming transaction count"),
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_failed_total"),
            "transactions.dropped",
        )
        .with_original_tags(["domain", "endpoint"])
        .with_help_text("Transaction drop count"),
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_retries_total"),
            "transactions.retries",
        )
        .with_original_tags(["domain", "endpoint"])
        .with_help_text("Transaction retry count"),
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_requeued_total"),
            "transactions.requeued",
        )
        .with_original_tags(["domain", "endpoint"])
        .with_help_text("Transaction requeue count"),
        // Only match per-domain gauges: the untagged aggregate is emitted once per forwarder, and those would
        // collide once remapped. Forwarders that share a domain, such as the shared and the traces forwarder, also
        // collide once `component_id` is dropped, so their queues are summed into one total per domain.
        RemapperRule::by_name(
            internal_metric_name!("network_http_retry_queue_size"),
            "transactions.retry_queue_size",
        )
        .with_required_tag_keys(["domain"])
        .with_original_tags(["domain"])
        .with_summed_gauges()
        .with_help_text("Current transaction retry queue size"),
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_success_total"),
            "transactions.success",
        )
        .with_original_tags(["domain", "endpoint", "proto_version"])
        .with_help_text("Successful transaction count"),
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_success_sent_bytes_total"),
            "transactions.success_bytes",
        )
        .with_original_tags(["domain", "endpoint"])
        .with_help_text("Successful transaction sizes in bytes"),
        RemapperRule::by_name(internal_metric_name!("component_data_points_sent_total"), "points.sent")
            .with_original_tags(["domain"]),
        RemapperRule::by_name(
            internal_metric_name!("component_data_points_dropped_total"),
            "points.dropped",
        )
        .with_original_tags(["domain"]),
        RemapperRule::by_name_and_tags(
            internal_metric_name!("network_http_requests_errors_total"),
            &["error_type:client_error"],
            "transactions.http_errors",
        )
        .with_original_tags(["domain", "endpoint", "code"])
        .with_help_text("Count of transactions http errors per http code"),
        RemapperRule::by_name(
            internal_metric_name!("network_http_requests_errors_total"),
            "transactions.errors",
        )
        .with_original_tags(["domain", "endpoint", "error_type"])
        .with_help_text("Count of transactions errored grouped by type of error"),
    ];

    // Exclude validation traffic on every rule, not only the ones that read HTTP client metrics: a series that one rule
    // rejects is offered to the next rule that matches its name, which for `network_http_requests_errors_total` would
    // otherwise count a validation `client_error` series under `transactions.errors`.
    rules
        .into_iter()
        .map(|rule| rule.rejecting_tags([API_KEY_VALIDATION_TAG]))
        .collect()
}
