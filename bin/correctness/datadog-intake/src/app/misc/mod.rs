use axum::{
    routing::{get, post},
    Router,
};

use crate::app::{body_read_timeout_layer, events::EventsState};

mod handlers;
use self::handlers::*;

pub fn build_misc_router(events_state: EventsState) -> Router {
    Router::new()
        .route("/api/v1/validate", get(handle_validate_v1))
        .route(
            "/api/v1/metadata",
            post(handle_metadata_v1).layer(body_read_timeout_layer()),
        )
        .route("/api/v1/events", post(handle_events_v1))
        .route("/intake/", post(handle_intake))
        .with_state(events_state)
}
