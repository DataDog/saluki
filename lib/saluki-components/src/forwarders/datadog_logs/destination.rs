//! Delivery of logs payloads to one destination.
//!
//! A destination keeps a fixed number of requests in flight. A reliable destination retries a request until the intake
//! accepts it, and drops it only when the intake rejects it for good. All its requests share its retry state, so they
//! back off together. An unreliable destination sends each request once, and never reports that it is retrying.

use std::{fmt, pin::pin, sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use http::{header::HeaderName, HeaderValue, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use saluki_common::{buf::FrozenChunkedBytesBuffer, task::JoinSetExt as _};
use saluki_error::{ErrorChainExt as _, GenericError};
use saluki_io::net::{client::http::HttpClient, util::retry::RetryClassifier as _};
use tokio::{
    select,
    sync::{mpsc, watch, Semaphore},
    task::{JoinError, JoinSet},
    time::{sleep, timeout_at, Instant},
};
use tracing::{debug, info, warn};

use super::{retry::RetryState, telemetry::LogsForwarderTelemetry};
use crate::common::datadog::{
    api_key::ApiKeyCell,
    io::InvalidApiKeyReporter,
    middleware::{with_version_info, UnixMillisClock, DD_API_KEY_HEADER, DD_CURRENT_TIMESTAMP_HEADER},
    retry::SecretsHttpClassifier,
};

/// Number of accepted payloads that wait for a send slot of the destination.
pub(super) const DESTINATION_QUEUE_CAPACITY: usize = 8;

/// Most bytes of a response body that a request keeps, for the warning about a failed request.
///
/// The rest of the body is read and discarded.
pub(super) const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024;

/// Headers of Version 2 of the logs intake API. A Version 1 request doesn't send them.
static LOGS_V2_HEADERS: [HeaderName; 3] = [
    HeaderName::from_static("dd-protocol"),
    HeaderName::from_static("dd-evp-origin"),
    HeaderName::from_static("dd-evp-origin-version"),
];

/// A logs payload that a destination must deliver.
pub(super) struct LogsPayload {
    /// The request that the logs encoder built, with a relative path.
    pub(super) request: Request<FrozenChunkedBytesBuffer>,

    /// Number of logs in the payload.
    pub(super) event_count: usize,

    /// Whether the logs can go to the failover region.
    pub(super) is_mrf: bool,
}

/// The settings of an HTTP logs destination.
pub(super) struct HttpLogsDestinationConfig {
    /// The HTTP client that requests go through.
    pub(super) client: HttpClient,

    /// URL of the intake path, prefix included.
    pub(super) uri: Uri,

    /// Whether requests go to Version 2 of the logs intake API.
    pub(super) use_v2_api: bool,

    /// The API key of the requests, which another task keeps current.
    pub(super) api_key: ApiKeyCell,

    /// The rules that decide which failures are worth a retry.
    pub(super) classifier: SecretsHttpClassifier<()>,

    /// The retry state of the destination.
    pub(super) retry: RetryState,

    /// Whether the destination retries, and so whether it is reliable.
    pub(super) should_retry: bool,

    /// The clock that stamps each attempt.
    pub(super) clock: UnixMillisClock,

    /// Reports a `403 Forbidden` response, so that the Agent can refresh a key that comes from a secret.
    pub(super) invalid_api_key: InvalidApiKeyReporter,

    /// Time limit of each attempt, from the request to the end of the response body. `None` sets no limit.
    pub(super) request_timeout: Option<Duration>,

    /// Number of requests in flight at the same time.
    pub(super) max_concurrent_sends: usize,

    /// Telemetry of the forwarder.
    pub(super) telemetry: LogsForwarderTelemetry,
}

/// A logs destination that sends payloads over HTTP.
pub(super) struct HttpLogsDestination {
    client: HttpClient,
    sender: Arc<HttpSender>,
    max_concurrent_sends: usize,
}

impl HttpLogsDestination {
    /// Creates an HTTP logs destination.
    pub(super) fn new(config: HttpLogsDestinationConfig) -> Self {
        let HttpLogsDestinationConfig {
            client,
            uri,
            use_v2_api,
            api_key,
            classifier,
            retry,
            should_retry,
            clock,
            invalid_api_key,
            request_timeout,
            max_concurrent_sends,
            telemetry,
        } = config;

        Self {
            client,
            sender: Arc::new(HttpSender {
                uri,
                use_v2_api,
                api_key,
                classifier,
                retry,
                should_retry,
                clock,
                invalid_api_key,
                request_timeout,
                telemetry,
                version_info: Box::new(with_version_info()),
            }),
            max_concurrent_sends: max_concurrent_sends.clamp(1, Semaphore::MAX_PERMITS),
        }
    }
}

impl HttpLogsDestination {
    /// Returns a receiver that reports whether the destination is retrying.
    ///
    /// The destination is retrying from an error worth a retry until a request completes without one.
    pub(super) fn is_retrying(&self) -> watch::Receiver<bool> {
        self.sender.retry.subscribe()
    }

    /// Delivers the payloads that `payloads` yields, and returns when the channel is closed and every payload is done.
    pub(super) async fn run(self, payloads: mpsc::Receiver<Arc<LogsPayload>>) {
        let uri = self.sender.uri.clone();
        let mut is_retrying = self.is_retrying();
        let mut deliver = pin!(self.deliver(payloads));

        loop {
            select! {
                Ok(()) = is_retrying.changed() => {
                    if *is_retrying.borrow_and_update() {
                        warn!(%uri, "The logs intake is failing. Logs requests are retrying with a backoff.");
                    } else {
                        info!(%uri, "The logs destination no longer reports that it retries.");
                    }
                }
                () = &mut deliver => break,
            }
        }
    }

    async fn deliver(self, mut payloads: mpsc::Receiver<Arc<LogsPayload>>) {
        let Self {
            client,
            sender,
            max_concurrent_sends,
        } = self;

        let permits = Arc::new(Semaphore::new(max_concurrent_sends));
        let mut in_flight = JoinSet::new();

        loop {
            // Take a send slot before taking a payload, so that a payload waits in the channel and not here.
            let permit = Arc::clone(&permits)
                .acquire_owned()
                .await
                .expect("the semaphore is never closed");
            let Some(payload) = payloads.recv().await else {
                break;
            };

            let sender = Arc::clone(&sender);
            let mut client = client.clone();
            in_flight.spawn_traced(async move {
                let _permit = permit;
                sender.send_payload(&mut client, payload).await
            });

            // Reap the finished requests, so that the set holds only requests in flight.
            while let Some(result) = in_flight.try_join_next() {
                reap(result);
            }
        }

        while let Some(result) = in_flight.join_next().await {
            reap(result);
        }

        sender.retry.clear_retrying();
        debug!("Logs destination stopped.");
    }
}

/// Logs a request that ended abnormally.
fn reap(result: Result<(), JoinError>) {
    if let Err(error) = result {
        warn!(%error, "A logs request ended abnormally.");
    }
}

/// The part of an HTTP logs destination that its requests share.
struct HttpSender {
    uri: Uri,
    use_v2_api: bool,
    api_key: ApiKeyCell,
    classifier: SecretsHttpClassifier<()>,
    retry: RetryState,
    should_retry: bool,
    clock: UnixMillisClock,
    invalid_api_key: InvalidApiKeyReporter,
    request_timeout: Option<Duration>,
    telemetry: LogsForwarderTelemetry,
    version_info: Box<dyn Fn(Request<FrozenChunkedBytesBuffer>) -> Request<FrozenChunkedBytesBuffer> + Send + Sync>,
}

impl HttpSender {
    /// Sends `payload` until the intake accepts it or rejects it for good.
    ///
    /// After each error worth a retry, the request waits for the backoff of the destination before its next attempt. An
    /// unreliable destination drops the payload instead.
    async fn send_payload(&self, client: &mut HttpClient, payload: Arc<LogsPayload>) {
        loop {
            let failure = match self.send_once(client, &payload).await {
                Ok(()) => {
                    self.retry.record_completion();
                    self.telemetry
                        .track_sent(payload.event_count, payload.request.body().len());
                    debug!(event_count = payload.event_count, "Sent a logs payload.");
                    return;
                }
                Err(failure) => failure,
            };

            self.telemetry.track_failed_attempt();
            let worth_a_retry =
                failure.is_beyond_standard_status() || self.classifier.should_retry(&failure.classifier_input());
            if worth_a_retry && !self.should_retry {
                // Every payload fails during an outage, so this isn't a warning.
                self.telemetry.track_not_retried(payload.event_count);
                debug!(
                    uri = %self.uri,
                    reason = %failure,
                    event_count = payload.event_count,
                    "Dropping a logs payload that an unreliable destination could not send."
                );
                return;
            }
            if worth_a_retry {
                warn!(uri = %self.uri, reason = %failure, "Could not send a logs payload. Retrying.");
                let (errors, backoff) = self.retry.record_retryable_error();
                debug!(
                    errors,
                    backoff_ms = backoff.as_millis() as u64,
                    "Waiting before the next logs request."
                );
                sleep(backoff).await;
                self.telemetry.track_retry();
                continue;
            }

            self.retry.record_completion();
            self.telemetry.track_rejected(payload.event_count);
            warn!(
                uri = %self.uri,
                reason = %failure,
                event_count = payload.event_count,
                "Dropping a logs payload that the intake rejected."
            );
            return;
        }
    }

    /// Sends one request for `payload`.
    ///
    /// Like the Agent, a status below `400` counts as delivered. Like the timeout of the Agent's HTTP client, the
    /// request timeout also limits the time to read the response body.
    ///
    /// The HTTP client doesn't follow redirects, so a redirect counts as delivered. The Agent's HTTP client follows
    /// them instead. Issue #4136 tracks this difference.
    async fn send_once(&self, client: &mut HttpClient, payload: &LogsPayload) -> Result<(), AttemptFailure> {
        // A timeout too long for the clock sets no deadline.
        let deadline = self.request_timeout.and_then(|limit| Instant::now().checked_add(limit));
        let request = self.build_request(payload);
        let response = client.send(request).await.map_err(AttemptFailure::Transport)?;
        let status = response.status();
        if status == StatusCode::FORBIDDEN {
            self.invalid_api_key.report();
        }
        if status.as_u16() < 400 {
            read_body(response, deadline, 0).await;
            return Ok(());
        }

        let body = read_body(response, deadline, MAX_RESPONSE_BODY_BYTES).await;

        Err(AttemptFailure::Status { status, body })
    }

    /// Builds the request of one attempt.
    ///
    /// Each attempt starts from the request that the encoder built, and carries the API key that is current and the
    /// time of the attempt.
    fn build_request(&self, payload: &LogsPayload) -> Request<FrozenChunkedBytesBuffer> {
        let mut request = (self.version_info)(payload.request.clone());
        *request.uri_mut() = self.uri.clone();

        let headers = request.headers_mut();
        if !self.use_v2_api {
            for header in &LOGS_V2_HEADERS {
                headers.remove(header);
            }
        }
        headers.insert(DD_CURRENT_TIMESTAMP_HEADER.clone(), HeaderValue::from((self.clock)()));
        let api_key = self.api_key.load();
        let api_key = HeaderValue::from_str(&api_key).expect("the API key cell holds only valid header values");
        headers.insert(DD_API_KEY_HEADER.clone(), api_key);

        request
    }
}

/// Reads the body of `response`, and returns its first `max_kept` bytes.
///
/// The read stops if it fails or `deadline` comes first. Reading the whole body lets the connection serve the next
/// request.
async fn read_body(response: Response<Incoming>, deadline: Option<Instant>, max_kept: usize) -> Bytes {
    let mut body = response.into_body();
    let mut kept = BytesMut::new();
    let read = async {
        while let Some(Ok(frame)) = body.frame().await {
            if let Ok(data) = frame.into_data() {
                let room = max_kept - kept.len();
                let data = &data[..data.len().min(room)];
                // Allocate the whole limit at once, so the buffer doesn't grow past the limit as it fills.
                if kept.is_empty() && !data.is_empty() {
                    kept = BytesMut::with_capacity(max_kept);
                }
                kept.extend_from_slice(data);
            }
        }
    };
    match deadline {
        Some(deadline) => {
            let _ = timeout_at(deadline, read).await;
        }
        None => read.await,
    }
    kept.freeze()
}

/// A failed attempt.
enum AttemptFailure {
    /// The intake answered with a status of `400` or more.
    Status { status: StatusCode, body: Bytes },

    /// The request got no answer.
    Transport(GenericError),
}

impl AttemptFailure {
    /// Returns whether the intake answered a status above 599.
    ///
    /// The Agent retries every status above 400 that it doesn't drop. The shared classifier only knows the statuses
    /// up to 599, so the destination retries the statuses above them itself.
    fn is_beyond_standard_status(&self) -> bool {
        matches!(self, Self::Status { status, .. } if status.as_u16() >= 600)
    }

    /// Returns the attempt in the shape that the retry classifier reads.
    fn classifier_input(&self) -> Result<Response<()>, ()> {
        match self {
            Self::Status { status, .. } => {
                let mut response = Response::new(());
                *response.status_mut() = *status;
                Ok(response)
            }
            Self::Transport(_) => Err(()),
        }
    }
}

impl fmt::Display for AttemptFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status { status, body } => {
                write!(f, "the intake answered {status}: {:?}", String::from_utf8_lossy(body))
            }
            // The chain shows the causes of the error, such as a DNS, TLS, or connection failure, on one line. It leaves
            // out the debug data that an HTTP/2 peer can send with a GOAWAY frame.
            Self::Transport(error) => write!(f, "the request failed: {}", error.display_chain()),
        }
    }
}
