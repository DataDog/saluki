use serde::{Deserialize, Serialize};

/// A route of the fake intake that keeps request records.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestRoute {
    /// Metrics, which the intake gets on its series and sketches endpoints.
    Metrics,

    /// Trace spans.
    Spans,

    /// Trace statistics.
    TraceStats,

    /// Logs.
    Logs,

    /// Events.
    Events,

    /// Service checks.
    ServiceChecks,
}

/// The latest request that the intake holds for one route and one `User-Agent`.
///
/// The intake answers one row for each route and `User-Agent` that it holds a record of. A reader can compare `seq`
/// with the one that it saw before, to learn whether the intake got something new, without reading the records.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LatestRequest {
    /// The route that holds the records.
    pub route: RequestRoute,

    /// The `User-Agent` header as the sender sent it, or `None` if the request had none.
    pub user_agent: Option<String>,

    /// How many records the route holds for this `User-Agent`.
    pub requests: u64,

    /// The sequence number of the latest of those records.
    pub seq: u64,

    /// The arrival time of the latest of those records, if it has one.
    pub received_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{LatestRequest, RequestRoute};

    #[test]
    fn a_row_has_the_documented_json_shape() {
        let row = LatestRequest {
            route: RequestRoute::TraceStats,
            user_agent: None,
            requests: 3,
            seq: 12,
            received_at: Some("2026-12-10T09:59:58.311Z".to_string()),
        };

        assert_eq!(
            serde_json::to_string(&row).unwrap(),
            r#"{"route":"trace_stats","user_agent":null,"requests":3,"seq":12,"received_at":"2026-12-10T09:59:58.311Z"}"#
        );
    }
}
