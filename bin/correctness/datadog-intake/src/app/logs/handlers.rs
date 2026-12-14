use axum::{
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use stele::{Log, LogsRequest};
use tracing::{error, info};

use super::LogsState;
use crate::app::{requests::After, RequestHead};

pub async fn handle_logs_dump(
    State(state): State<LogsState>, Query(After { after }): Query<After>,
) -> Json<Vec<LogsRequest>> {
    info!("Got request to dump logs.");
    Json(state.dump_requests_after(after))
}

pub async fn handle_logs(State(state): State<LogsState>, head: RequestHead, body: Bytes) -> StatusCode {
    let logs = match Log::try_from_payload(&body) {
        Ok(logs) => logs,
        Err(e) => {
            error!(error = %e, path = head.path(), "Failed to parse logs payload.");
            return StatusCode::BAD_REQUEST;
        }
    };

    state.merge_request(head, logs);
    StatusCode::ACCEPTED
}
