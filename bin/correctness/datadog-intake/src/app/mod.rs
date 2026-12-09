use std::convert::Infallible;

use axum::{
    extract::{DefaultBodyLimit, FromRequestParts, Request},
    http::{request::Parts, HeaderMap, StatusCode, Uri},
    middleware::{self, Next},
    response::Response,
    routing::get,
    Router,
};
use stele::IntakeRequest;
use tower_http::{compression::CompressionLayer, decompression::RequestDecompressionLayer};
use tracing::info;

mod dogstatsd_forwarding;
mod events;
mod logs;
mod metrics;
mod misc;
mod service_checks;
#[cfg(test)]
mod test_util;
mod traces;

pub use self::{dogstatsd_forwarding::DogStatsDForwardingState, metrics::MetricsState};

pub fn initialize_app_router(
    dogstatsd_forwarding_state: DogStatsDForwardingState, metrics_state: MetricsState,
) -> Router {
    let events_state = events::EventsState::new();
    let logs_state = logs::LogsState::new();
    let service_checks_state = service_checks::ServiceChecksState::new();

    Router::new()
        .route("/ready", get(ready_handler))
        .merge(dogstatsd_forwarding::build_dogstatsd_forwarding_router(
            dogstatsd_forwarding_state,
        ))
        .merge(events::build_events_router(events_state.clone()))
        .merge(logs::build_logs_router(logs_state))
        .merge(metrics::build_metrics_router(metrics_state))
        .merge(service_checks::build_service_checks_router(service_checks_state))
        .merge(traces::build_traces_router())
        .merge(misc::build_misc_router(events_state))
        .fallback(debug_fallback_handler)
        // Ensure we can handle compressed requests.
        .route_layer(RequestDecompressionLayer::new().deflate(true).gzip(true).zstd(true))
        .route_layer(CompressionLayer::new().zstd(true))
        // Decompressed metrics payloads can be large (~62MB for sketches).
        .route_layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        // Outermost, so that handlers can see the headers as sent, before decompression removes `Content-Encoding`.
        .route_layer(middleware::from_fn(capture_original_headers))
}

/// The request headers as the client sent them, before any layer modified them.
#[derive(Clone)]
pub struct OriginalHeaders(pub HeaderMap);

/// The path and headers of a request, with the headers as the client sent them.
pub struct RequestHead {
    path: String,
    headers: HeaderMap,
}

impl RequestHead {
    /// Turns the head into a record of the request that carried `items`.
    pub fn into_request<T>(self, items: T) -> IntakeRequest<T> {
        let headers = self
            .headers
            .iter()
            .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str(), value)));

        IntakeRequest::new(self.path, headers, items)
    }
}

impl<S> FromRequestParts<S> for RequestHead
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Only a request that skipped `capture_original_headers` has no `OriginalHeaders`.
        let headers = match parts.extensions.get::<OriginalHeaders>() {
            Some(OriginalHeaders(headers)) => headers.clone(),
            None => parts.headers.clone(),
        };

        Ok(Self {
            path: parts.uri.path().to_string(),
            headers,
        })
    }
}

async fn capture_original_headers(mut request: Request, next: Next) -> Response {
    let headers = request.headers().clone();
    request.extensions_mut().insert(OriginalHeaders(headers));
    next.run(request).await
}

async fn ready_handler() -> StatusCode {
    StatusCode::OK
}

async fn debug_fallback_handler(uri: Uri) -> StatusCode {
    info!("Got unhandled request: path={}", uri);

    StatusCode::OK
}
