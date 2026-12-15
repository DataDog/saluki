use std::convert::Infallible;

use axum::{
    body::{to_bytes, Body},
    extract::{DefaultBodyLimit, FromRequestParts, Request},
    http::{request::Parts, HeaderMap, StatusCode, Uri},
    middleware::{self, Next},
    response::Response,
    routing::get,
    Router,
};
use stele::{IntakeRequest, Log, LogsRequest};
use tower_http::{compression::CompressionLayer, decompression::RequestDecompressionLayer};
use tracing::info;

mod dogstatsd_forwarding;
mod events;
mod logs;
mod metrics;
mod misc;
mod requests;
mod service_checks;
#[cfg(test)]
mod test_util;
mod traces;

use self::requests::{handle_requests_latest, Arrival};
pub use self::{dogstatsd_forwarding::DogStatsDForwardingState, metrics::MetricsState, requests::RequestStates};

/// Builds the routes of the intake, which keep what they receive in `states`.
///
/// The states are given, so that something that does not arrive through these routes, such as a gRPC protocol, can
/// write to the same places that the dumps read from.
pub fn initialize_app_router(dogstatsd_forwarding_state: DogStatsDForwardingState, states: RequestStates) -> Router {
    Router::new()
        .route("/ready", get(ready_handler))
        .route(
            "/requests/latest",
            get(handle_requests_latest).with_state(states.clone()),
        )
        .merge(dogstatsd_forwarding::build_dogstatsd_forwarding_router(
            dogstatsd_forwarding_state,
        ))
        .merge(events::build_events_router(states.events.clone()))
        .merge(logs::build_logs_router(states.logs))
        .merge(metrics::build_metrics_router(states.metrics))
        .merge(service_checks::build_service_checks_router(states.service_checks))
        .merge(traces::build_traces_router(states.traces))
        .merge(misc::build_misc_router(states.events))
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
    pub fn into_request<T>(self, items: T, arrival: Arrival) -> IntakeRequest<T> {
        IntakeRequest::new(self.path.as_str(), self.header_pairs(), items)
            .with_arrival(arrival.seq, arrival.received_at)
    }

    /// Turns the head into a record of the request that carried `logs`.
    pub fn into_logs_request(self, logs: Vec<Log>, arrival: Arrival) -> LogsRequest {
        LogsRequest::new(self.path.as_str(), self.header_pairs(), logs).with_arrival(arrival.seq, arrival.received_at)
    }

    /// Returns the request path.
    pub fn path(&self) -> &str {
        &self.path
    }

    fn header_pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers
            .iter()
            .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str(), value)))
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

/// Accepts a request that no route handles, and keeps nothing of it.
///
/// The handler reads the whole body before it answers, as `handle_metadata_v1` does. The route layers, including the
/// body limit, do not apply to the fallback, so the handler reads the body with no limit.
async fn debug_fallback_handler(uri: Uri, body: Body) -> StatusCode {
    match to_bytes(body, usize::MAX).await {
        Ok(body) => info!("Got unhandled request: path={} bytes={}", uri, body.len()),
        Err(e) => info!("Got unhandled request: path={} error={}", uri, e),
    }

    StatusCode::OK
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    use async_stream::stream;
    use axum::{
        body::{Body, Bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt as _;

    use super::test_util::router;

    /// Returns a body of several chunks, and a flag that is set once a reader asks for more after the last chunk.
    fn tracked_body() -> (Body, Arc<AtomicBool>) {
        let read_to_end = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&read_to_end);
        let chunks = stream! {
            for _ in 0..4 {
                yield Ok::<_, Infallible>(Bytes::from(vec![b'x'; 16 * 1024]));
            }
            flag.store(true, Ordering::SeqCst);
        };
        (Body::from_stream(chunks), read_to_end)
    }

    #[tokio::test]
    async fn routes_that_keep_nothing_and_the_fallback_read_the_whole_body() {
        // The HTTP server closes a keep-alive connection when the handler answers before it reads the whole body. A
        // client that reuses that connection for its next request gets an error, and the Agent then sends that payload
        // again out of order.
        for path in ["/api/v1/metadata", "/api/v2/unrouted"] {
            let (body, read_to_end) = tracked_body();
            let request = Request::post(path).body(body).unwrap();
            let status = router().oneshot(request).await.unwrap().status();

            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                read_to_end.load(Ordering::SeqCst),
                "{path} answered before it read the whole body"
            );
        }
    }
}
