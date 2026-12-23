//! Live API keys for resolved endpoints.
//!
//! An endpoint's API key can change while the process runs: an operator rotates it, or the Core Agent
//! resolves a secret and sends the result. Each endpoint therefore holds its key in an [`ApiKeyCell`]
//! instead of a plain `String`. The request path reads the cell, and an [`ApiKeyRefresher`] task
//! writes it when typed configuration reports a new key. The write is an atomic pointer swap, so a
//! request reads either the previous key or the new one.
//!
//! Splitting the read from the write keeps the policy in one place. Trimming and input validation
//! happen where the key is written. Missing, blank, or invalid updates leave the last usable key in
//! place.
//!
//! The refresher signals each write through [`ApiKeyChanges`], so a reader that has to act on a new
//! key waits for the write rather than racing it.
//!
//! A refresher task follows its view forever and has no terminal condition of its own, so it is spawned as a
//! [`Brutal`][saluki_core::runtime::ShutdownStrategy::Brutal] child: waiting for it at shutdown would hold the drain
//! open until the supervisor's budget elapsed, and there is nothing in flight to preserve.

use std::collections::HashMap;
use std::future;
use std::sync::Arc;

use arc_swap::ArcSwap;
use http::{header::InvalidHeaderValue, HeaderValue};
use saluki_common::sync::live::Live;
use saluki_core::runtime::{self, ShutdownStrategy};
use stringtheory::MetaString;
use tokio::sync::watch;
use tracing::{debug, error, warn};

use super::endpoints::RoutableEndpoint;

/// The API key one endpoint presents, shared between the request path and the task that updates it.
///
/// Cloning shares the cell: an endpoint, the validation task's copy of that endpoint, and the
/// refresher all read and write the same key.
#[derive(Clone, Debug)]
pub(crate) struct ApiKeyCell {
    /// Marked as sensitive, so `Debug` output does not contain the key.
    current: Arc<ArcSwap<HeaderValue>>,
}

impl ApiKeyCell {
    /// Creates a cell holding `api_key`, trimmed.
    ///
    /// # Errors
    ///
    /// Returns an error if the key cannot be used as an HTTP header value.
    pub(crate) fn new(api_key: &str) -> Result<Self, InvalidHeaderValue> {
        Ok(Self {
            current: Arc::new(ArcSwap::from_pointee(sensitive_header_value(api_key.trim())?)),
        })
    }

    /// Returns the current API key as a string.
    ///
    /// This copies the key. To send the key in a request, use [`load_header_value`][Self::load_header_value].
    pub(crate) fn load(&self) -> MetaString {
        let current = self.current.load();
        MetaString::from(
            simdutf8::basic::from_utf8(current.as_bytes())
                .expect("a header value made from a string should be valid UTF-8"),
        )
    }

    /// Returns the current API key as an HTTP header value.
    ///
    /// The value shares the storage of the cell, so this does not copy or check the key. The value is
    /// marked as sensitive.
    pub(crate) fn load_header_value(&self) -> HeaderValue {
        HeaderValue::clone(&self.current.load())
    }

    /// Replaces the current API key with `api_key`, unless it is blank or not a valid header value.
    ///
    /// `source` names what the key is for in the logs.
    pub(crate) fn refresh(&self, source: &str, api_key: &str) {
        let _ = self.store(source, Some(api_key));
    }

    /// Replaces the current API key, and reports whether it changed.
    ///
    /// `api_key` is trimmed here so that a caller cannot install a key that differs from the
    /// configured one only by surrounding whitespace. A missing, blank, or header-invalid key leaves
    /// the cell alone, so the last usable key stays in place.
    fn store(&self, endpoint: &str, api_key: Option<&str>) -> StoreOutcome {
        let Some(api_key) = api_key else {
            warn!(endpoint, reason = "missing", "Ignoring an invalid API key update.");
            return StoreOutcome::InvalidKey;
        };

        let api_key = api_key.trim();
        if api_key.is_empty() {
            warn!(endpoint, reason = "blank", "Ignoring an invalid API key update.");
            return StoreOutcome::InvalidKey;
        }

        let api_key = match sensitive_header_value(api_key) {
            Ok(api_key) => api_key,
            Err(error) => {
                error!(endpoint, reason = %error, "Ignoring an invalid API key update.");
                return StoreOutcome::InvalidKey;
            }
        };

        if **self.current.load() == api_key {
            return StoreOutcome::Unchanged;
        }

        self.current.store(Arc::new(api_key));
        debug!(endpoint, "Refreshed endpoint API key.");
        StoreOutcome::Replaced
    }
}

/// Returns `api_key` as a header value that is marked as sensitive.
fn sensitive_header_value(api_key: &str) -> Result<HeaderValue, InvalidHeaderValue> {
    let mut value = HeaderValue::from_str(api_key)?;
    value.set_sensitive(true);
    Ok(value)
}

/// What a store did to the cell.
#[derive(Debug, Eq, PartialEq)]
enum StoreOutcome {
    /// The cell rejected an invalid key.
    InvalidKey,

    /// Configuration supplied the key the cell already holds.
    Unchanged,

    /// The cell now holds a new key.
    Replaced,
}

/// Notifies a reader that an endpoint's API key changed.
///
/// API key validation follows this instead of the configuration update that drove the change: the
/// refresher installs the new key before it signals, so validation cannot validate a key the request
/// path has already stopped using.
#[derive(Clone, Debug)]
pub(crate) struct ApiKeyChanges {
    changed: watch::Receiver<()>,
}

impl ApiKeyChanges {
    /// Waits until at least one endpoint holds a new API key.
    ///
    /// Once the refresher stops, no key can change again, so this never returns.
    pub(crate) async fn changed(&mut self) {
        if self.changed.changed().await.is_err() {
            future::pending().await
        }
    }
}

/// A live view of the configured additional endpoints, keyed by intake URL as configuration spells it.
type AdditionalEndpointsView = Live<HashMap<String, Vec<String>>>;

/// A live view of one configured API key.
///
/// Configuration always resolves the primary intake's key to a string, while a failover region's key
/// can be left unset. The two shapes are kept apart so that neither view has to invent a value.
#[derive(Clone, Debug)]
pub(crate) enum ApiKeyView {
    /// A key configuration always resolves, such as the primary intake's key.
    Required(Live<String>),

    /// A key configuration can leave unset, such as a failover region's key.
    Optional(Live<Option<String>>),
}

impl ApiKeyView {
    /// Returns the key the view has projected so far.
    fn current(&self) -> Option<&str> {
        match self {
            Self::Required(view) => Some(view.as_str()),
            Self::Optional(view) => view.as_deref(),
        }
    }

    /// Waits for the configured key to change and returns it.
    async fn changed(&mut self) -> Option<String> {
        match self {
            Self::Required(view) => Some(view.changed().await),
            Self::Optional(view) => view.changed().await,
        }
    }
}

/// The live configuration views a forwarder's endpoints take their API keys from.
///
/// Both views are optional, and each forwarder supplies the combination it needs:
///
/// - The Datadog forwarder supplies both: primary and metrics-primary share the primary view because
///   the metrics override changes the URL, not the credential; additional endpoints follow their lists.
/// - A failover forwarder supplies only `primary`, holding the failover region's key, because a
///   single destination does not dual-ship.
/// - The Cluster Agent forwarder supplies neither: it presents a bearer token, which is not a
///   configured API key, so nothing refreshes it.
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveApiKeys {
    /// The key the primary and metrics-primary endpoints follow.
    pub(crate) primary: Option<ApiKeyView>,

    /// The configured additional endpoints, keyed by intake URL as configuration spells it.
    pub(crate) additional: Option<AdditionalEndpointsView>,
}

/// An endpoint that follows the one primary key.
struct PrimaryTarget {
    /// Resolved endpoint URL, to name the endpoint in a log line.
    endpoint: String,

    cell: ApiKeyCell,
}

/// An endpoint that follows one position in one configured key list.
struct AdditionalTarget {
    /// Intake URL, as configuration spells it and before normalization.
    url: String,

    /// Position of this endpoint's key in the key list configured for that URL. This is the configured
    /// position, not a post-deduplication counter.
    index: usize,

    cell: ApiKeyCell,
}

/// Updates endpoint API keys as typed configuration changes.
pub(crate) struct ApiKeyRefresher {
    primary: Option<(ApiKeyView, Vec<PrimaryTarget>)>,
    additional: Option<(AdditionalEndpointsView, Vec<AdditionalTarget>)>,

    // Both refresh tasks signal through the one sender, so a reader sees a single stream of changes.
    changed: Arc<watch::Sender<()>>,
}

impl ApiKeyRefresher {
    /// Binds endpoint API key cells to the supplied live views.
    ///
    /// An additional endpoint is bound to its configured URL and key position when an additional-endpoints
    /// view is supplied. Any other endpoint is bound to the primary view when one is supplied. Returns
    /// `None` when no supplied view has an endpoint to follow.
    pub(crate) fn new(endpoints: &[RoutableEndpoint], api_keys: &LiveApiKeys) -> Option<Self> {
        let mut primary_targets = Vec::new();
        let mut additional_targets = Vec::new();

        for routable in endpoints {
            let endpoint = routable.endpoint();
            let cell = endpoint.api_key_cell().clone();

            match endpoint.additional_endpoint_queue_key() {
                Some((url, index)) => additional_targets.push(AdditionalTarget {
                    url: url.to_string(),
                    index,
                    cell,
                }),
                None => primary_targets.push(PrimaryTarget {
                    endpoint: endpoint.endpoint().to_string(),
                    cell,
                }),
            }
        }

        let primary = match &api_keys.primary {
            Some(view) if !primary_targets.is_empty() => Some((view.clone(), primary_targets)),
            _ => None,
        };
        let additional = match &api_keys.additional {
            Some(view) if !additional_targets.is_empty() => Some((view.clone(), additional_targets)),
            _ => None,
        };

        if primary.is_none() && additional.is_none() {
            return None;
        }

        // An endpoint's starting key came from a configuration snapshot read before these views were
        // created. A configuration store in between leaves the view's baseline ahead of the endpoint,
        // and `changed` reports a value only once it differs from that baseline, so the endpoint would
        // keep the older key until some later rotation. Storing what the views project now closes
        // that gap here, while the forwarder is still being built and no request can be sent.
        if let Some((view, targets)) = &primary {
            let api_key = view.current();
            for target in targets {
                target.cell.store(&target.endpoint, api_key);
            }
        }

        if let Some((view, targets)) = &additional {
            for target in targets {
                target.cell.store(&target.url, additional_api_key(view, target));
            }
        }

        Some(Self {
            primary,
            additional,
            changed: Arc::new(watch::channel(()).0),
        })
    }

    /// Returns a handle that reports when an endpoint's API key changes.
    pub(crate) fn changes(&self) -> ApiKeyChanges {
        ApiKeyChanges {
            changed: self.changed.subscribe(),
        }
    }

    /// Spawns one supervised child per bound view.
    ///
    /// The two views are independent, so a change to one does not re-read the other.
    ///
    /// # Panics
    ///
    /// Panics if called outside of a supervision tree.
    pub(crate) fn spawn(self) {
        if let Some((view, targets)) = self.primary {
            runtime::worker(
                "api_key_refresher_primary",
                refresh_primary(view, targets, Arc::clone(&self.changed)),
            )
            .with_shutdown_strategy(ShutdownStrategy::Brutal)
            .spawn();
        }

        if let Some((view, targets)) = self.additional {
            runtime::worker(
                "api_key_refresher_additional",
                refresh_additional(view, targets, self.changed),
            )
            .with_shutdown_strategy(ShutdownStrategy::Brutal)
            .spawn();
        }
    }
}

async fn refresh_primary(mut view: ApiKeyView, targets: Vec<PrimaryTarget>, changed: Arc<watch::Sender<()>>) {
    loop {
        let api_key = view.changed().await;
        let mut replaced = false;
        for target in &targets {
            replaced |= target.cell.store(&target.endpoint, api_key.as_deref()) == StoreOutcome::Replaced;
        }

        // Signalling after the writes is what lets a reader act on keys the endpoints already hold.
        if replaced {
            let _ = changed.send(());
        }
    }
}

async fn refresh_additional(
    mut view: AdditionalEndpointsView, targets: Vec<AdditionalTarget>, changed: Arc<watch::Sender<()>>,
) {
    loop {
        let configured = view.changed().await;
        let mut replaced = false;
        for target in &targets {
            replaced |=
                target.cell.store(&target.url, additional_api_key(&configured, target)) == StoreOutcome::Replaced;
        }

        if replaced {
            let _ = changed.send(());
        }
    }
}

/// Returns the key configured for `target`'s URL and position, if there is one.
fn additional_api_key<'a>(configured: &'a HashMap<String, Vec<String>>, target: &AdditionalTarget) -> Option<&'a str> {
    configured
        .get(&target.url)
        .and_then(|api_keys| api_keys.get(target.index))
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use saluki_core::runtime::test_util::TestSupervisor;

    use super::*;
    use crate::common::datadog::{
        config::ForwarderConfiguration,
        endpoints::{EndpointConfiguration, EndpointResolution, ResolvedEndpoint, SingleDestination},
        test_util::{forwarder_configuration, LiveConfiguration, LiveRoot},
    };

    const PRIMARY_URL: &str = "http://primary.example.com";
    const ADDITIONAL_URL: &str = "http://additional.example.com";

    fn additional_endpoints(additional: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        additional
            .iter()
            .map(|(url, api_keys)| {
                (
                    (*url).to_string(),
                    api_keys.iter().map(|api_key| (*api_key).to_string()).collect(),
                )
            })
            .collect()
    }

    /// Returns live values whose primary key is `api_key` and whose additional endpoints are `additional`.
    fn config(api_key: &str, additional: &[(&str, &[&str])]) -> LiveRoot {
        LiveRoot {
            api_key: api_key.to_string(),
            additional_endpoints: additional_endpoints(additional),
            ..LiveRoot::default()
        }
    }

    /// Returns a forwarder configuration whose primary key is `start-key`.
    fn forwarder_config(additional: &[(&str, &[&str])]) -> ForwarderConfiguration {
        ForwarderConfiguration {
            endpoint: EndpointConfiguration::new(
                "start-key".to_string(),
                PRIMARY_URL.to_string(),
                additional_endpoints(additional),
            ),
            ..forwarder_configuration()
        }
    }

    /// Spawns `refresher` under a running component supervisor, the way a forwarder component does.
    ///
    /// A refresher spawns on the ambient supervisor, so it has to be started inside the supervisor's scope; outside one
    /// it would panic for want of an ambient supervisor. The returned supervisor is what keeps the refresher running,
    /// so a caller has to hold it for as long as the rotation under test needs to land.
    #[must_use]
    async fn spawn_refresher(refresher: ApiKeyRefresher) -> TestSupervisor {
        let supervisor = TestSupervisor::start("test_forwarder").await;
        supervisor.scope(async move { refresher.spawn() }).await;

        supervisor
    }

    /// Returns the endpoints the Datadog forwarder builds for `additional`, with the refresher that
    /// follows `live` already spawned, and the supervisor keeping it running.
    #[must_use]
    async fn spawn_datadog_endpoints(
        live: &LiveConfiguration, additional: &[(&str, &[&str])],
    ) -> (TestSupervisor, Vec<RoutableEndpoint>) {
        let endpoints = datadog_endpoints(additional);

        let refresher =
            ApiKeyRefresher::new(&endpoints, &live.api_keys()).expect("the endpoints should follow the live views");

        (spawn_refresher(refresher).await, endpoints)
    }

    /// Returns the endpoints the Datadog forwarder builds for `additional`.
    fn datadog_endpoints(additional: &[(&str, &[&str])]) -> Vec<RoutableEndpoint> {
        forwarder_config(additional)
            .build_routable_endpoints()
            .expect("endpoints should resolve")
    }

    /// Waits for `endpoint` to present `expected`, failing if it never does.
    async fn await_api_key(endpoint: &ResolvedEndpoint, expected: &str) {
        let observed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let api_key = endpoint.api_key();
                if &*api_key == expected {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;

        assert!(
            observed.is_ok(),
            "endpoint should present {expected:?}, but presents {:?}",
            endpoint.api_key()
        );
    }

    #[test]
    fn a_cell_trims_the_key_it_is_created_with() {
        let cell = ApiKeyCell::new("  key-1  ").expect("the key should be valid");
        assert_eq!("key-1", &*cell.load());
    }

    #[test]
    fn a_cell_rejects_an_initial_key_that_cannot_be_an_http_header() {
        assert!(ApiKeyCell::new("key\nvalue").is_err());
    }

    #[test]
    fn a_header_value_follows_a_refresh() {
        let cell = ApiKeyCell::new("  key-1  ").expect("the key should be valid");
        let before = cell.load_header_value();
        assert_eq!("key-1", before);

        cell.refresh("endpoint", "  key-2  ");
        assert_eq!("key-2", cell.load_header_value());
        assert_eq!("key-1", before, "a request that is already built keeps its key");

        cell.refresh("endpoint", "key\nvalue");
        assert_eq!("key-2", cell.load_header_value());
    }

    #[test]
    fn loading_a_header_value_does_not_copy_the_key() {
        let cell = ApiKeyCell::new("key-1").expect("the key should be valid");
        assert_eq!(
            cell.load_header_value().as_bytes().as_ptr(),
            cell.load_header_value().as_bytes().as_ptr()
        );
    }

    #[test]
    fn debug_output_does_not_contain_the_key() {
        let cell = ApiKeyCell::new("key-1").expect("the key should be valid");
        cell.refresh("endpoint", "key-2");

        for output in [format!("{cell:?}"), format!("{:?}", cell.load_header_value())] {
            assert!(!output.contains("key-"), "{output}");
        }
    }

    #[test]
    fn a_store_replaces_a_key_that_differs() {
        let cell = ApiKeyCell::new("key-1").expect("the key should be valid");
        assert_eq!(StoreOutcome::Replaced, cell.store("endpoint", Some("key-2")));
        assert_eq!("key-2", &*cell.load());
    }

    #[test]
    fn a_store_trims_the_key_before_comparing_it() {
        let cell = ApiKeyCell::new("key-1").expect("the key should be valid");
        assert_eq!(StoreOutcome::Unchanged, cell.store("endpoint", Some("  key-1  ")));
        assert_eq!("key-1", &*cell.load());
    }

    #[test]
    fn a_store_of_a_blank_key_leaves_the_last_usable_key() {
        let cell = ApiKeyCell::new("key-1").expect("the key should be valid");
        assert_eq!(StoreOutcome::InvalidKey, cell.store("endpoint", Some("   ")));
        assert_eq!("key-1", &*cell.load());
    }

    #[test]
    fn a_store_of_a_header_invalid_key_leaves_the_last_usable_key() {
        let cell = ApiKeyCell::new("key-1").expect("the key should be valid");
        assert_eq!(StoreOutcome::InvalidKey, cell.store("endpoint", Some("key\nvalue")));
        assert_eq!("key-1", &*cell.load());
    }

    #[test]
    fn a_store_of_no_key_leaves_the_last_usable_key() {
        let cell = ApiKeyCell::new("key-1").expect("the key should be valid");
        assert_eq!(StoreOutcome::InvalidKey, cell.store("endpoint", None));
        assert_eq!("key-1", &*cell.load());
    }

    #[test]
    fn nothing_refreshes_an_endpoint_whose_forwarder_supplied_no_views() {
        // The Cluster Agent's shape: a bearer token that configuration does not own.
        let destination = SingleDestination {
            url: "http://cluster-agent.example.com".to_string(),
            api_key: "bearer-token".to_string(),
            accepts_v3_series: false,
            resolution: EndpointResolution::Datadog,
        };
        let endpoints = forwarder_configuration()
            .for_single_destination(&destination)
            .build_routable_endpoints()
            .expect("endpoint should resolve");

        assert!(ApiKeyRefresher::new(&endpoints, &LiveApiKeys::default()).is_none());
    }

    #[test]
    fn nothing_refreshes_additional_endpoints_a_forwarder_does_not_have() {
        // A forwarder that supplies both views but configures no additional endpoints leaves the
        // additional view unbound, so no task re-reads it.
        let live = LiveConfiguration::new(config("start-key", &[]));
        let endpoints = forwarder_config(&[])
            .build_routable_endpoints()
            .expect("endpoints should resolve");

        let refresher =
            ApiKeyRefresher::new(&endpoints, &live.api_keys()).expect("the primary endpoint should follow the view");
        assert!(refresher.primary.is_some());
        assert!(refresher.additional.is_none());
    }

    #[tokio::test]
    async fn a_rotated_primary_key_reaches_the_endpoint() {
        let mut live = LiveConfiguration::new(config("start-key", &[]));
        let (_supervisor, endpoints) = spawn_datadog_endpoints(&live, &[]).await;

        live.publisher.publish(config("rotated-key", &[]));

        await_api_key(endpoints[0].endpoint(), "rotated-key").await;
    }

    #[tokio::test]
    async fn a_change_is_signalled_only_once_the_endpoint_holds_the_new_key() {
        let mut live = LiveConfiguration::new(config("start-key", &[]));
        let endpoints = datadog_endpoints(&[]);
        let refresher =
            ApiKeyRefresher::new(&endpoints, &live.api_keys()).expect("the endpoints should follow the live views");
        let mut changes = refresher.changes();
        let _supervisor = spawn_refresher(refresher).await;

        live.publisher.publish(config("rotated-key", &[]));

        tokio::time::timeout(Duration::from_secs(2), changes.changed())
            .await
            .expect("the rotation should signal a change");
        assert_eq!("rotated-key", &*endpoints[0].endpoint().api_key());
    }

    #[tokio::test]
    async fn a_key_the_cell_rejects_signals_nothing() {
        let mut live = LiveConfiguration::new(config("start-key", &[]));
        let endpoints = datadog_endpoints(&[]);
        let refresher =
            ApiKeyRefresher::new(&endpoints, &live.api_keys()).expect("the endpoints should follow the live views");
        let mut changes = refresher.changes();
        let _supervisor = spawn_refresher(refresher).await;

        live.publisher.publish(config("key\nvalue", &[]));

        assert!(
            tokio::time::timeout(Duration::from_millis(100), changes.changed())
                .await
                .is_err(),
            "a rejected key leaves the endpoint's key alone, so there is nothing to revalidate"
        );
        assert_eq!("start-key", &*endpoints[0].endpoint().api_key());
    }

    #[tokio::test]
    async fn a_primary_key_rotated_before_the_views_existed_reaches_the_endpoint() {
        let mut live = LiveConfiguration::new(config("start-key", &[]));
        let endpoints = datadog_endpoints(&[]);

        // The rotation lands after the endpoints were built and before the views exist, so it is
        // already the views' baseline and no later change reports it.
        live.publisher.publish(config("rotated-key", &[]));

        let refresher =
            ApiKeyRefresher::new(&endpoints, &live.api_keys()).expect("the endpoints should follow the live views");
        let _supervisor = spawn_refresher(refresher).await;

        await_api_key(endpoints[0].endpoint(), "rotated-key").await;
    }

    #[tokio::test]
    async fn an_additional_key_rotated_before_the_views_existed_reaches_the_endpoint() {
        let additional: &[(&str, &[&str])] = &[(ADDITIONAL_URL, &["extra-key"])];
        let mut live = LiveConfiguration::new(config("start-key", additional));
        let endpoints = datadog_endpoints(additional);

        live.publisher
            .publish(config("start-key", &[(ADDITIONAL_URL, &["rotated-extra-key"])]));

        let refresher =
            ApiKeyRefresher::new(&endpoints, &live.api_keys()).expect("the endpoints should follow the live views");
        let _supervisor = spawn_refresher(refresher).await;

        let additional_endpoint = endpoints
            .iter()
            .find(|routable| routable.endpoint().additional_endpoint_queue_key().is_some())
            .expect("the additional endpoint should exist");
        await_api_key(additional_endpoint.endpoint(), "rotated-extra-key").await;
    }

    #[tokio::test]
    async fn primary_and_metrics_primary_endpoints_follow_the_same_primary_key() {
        let mut live = LiveConfiguration::new(config("start-key", &[]));
        let mut forwarder = forwarder_config(&[]);
        forwarder.opw_metrics.observability_pipelines_worker.enabled = true;
        forwarder.opw_metrics.observability_pipelines_worker.url = "http://opw.example.com".to_string();

        let endpoints = forwarder.build_routable_endpoints().expect("endpoints should resolve");
        let refresher =
            ApiKeyRefresher::new(&endpoints, &live.api_keys()).expect("both primary endpoints should follow the view");
        let _supervisor = spawn_refresher(refresher).await;

        live.publisher.publish(config("rotated-key", &[]));

        for endpoint in &endpoints {
            await_api_key(endpoint.endpoint(), "rotated-key").await;
        }
    }

    #[tokio::test]
    async fn a_rotated_additional_key_reaches_only_its_own_endpoint() {
        let additional: &[(&str, &[&str])] = &[(ADDITIONAL_URL, &["extra-key-1", "extra-key-2"])];
        let mut live = LiveConfiguration::new(config("start-key", additional));
        let (_supervisor, endpoints) = spawn_datadog_endpoints(&live, additional).await;

        live.publisher.publish(config(
            "start-key",
            &[(ADDITIONAL_URL, &["extra-key-1", "rotated-extra-key"])],
        ));

        let by_position: HashMap<usize, &ResolvedEndpoint> = endpoints
            .iter()
            .filter_map(|routable| {
                let endpoint = routable.endpoint();
                let (_, index) = endpoint.additional_endpoint_queue_key()?;
                Some((index, endpoint))
            })
            .collect();

        await_api_key(by_position[&1], "rotated-extra-key").await;
        assert_eq!("extra-key-1", &*by_position[&0].api_key());
    }

    #[tokio::test]
    async fn a_removed_additional_key_leaves_the_last_usable_key() {
        let additional: &[(&str, &[&str])] = &[(ADDITIONAL_URL, &["extra-key-1", "extra-key-2"])];
        let mut live = LiveConfiguration::new(config("start-key", additional));
        let (_supervisor, endpoints) = spawn_datadog_endpoints(&live, additional).await;

        live.publisher
            .publish(config("start-key", &[(ADDITIONAL_URL, &["rotated-extra-key"])]));

        let by_position: HashMap<usize, &ResolvedEndpoint> = endpoints
            .iter()
            .filter_map(|routable| {
                let endpoint = routable.endpoint();
                let (_, index) = endpoint.additional_endpoint_queue_key()?;
                Some((index, endpoint))
            })
            .collect();

        await_api_key(by_position[&0], "rotated-extra-key").await;
        assert_eq!("extra-key-2", &*by_position[&1].api_key());
    }

    #[tokio::test]
    async fn a_rotated_failover_key_reaches_the_endpoint() {
        let mut live = LiveConfiguration::new(LiveRoot {
            override_api_key: Some("failover-key".to_string()),
            ..LiveRoot::default()
        });

        let destination = SingleDestination {
            url: "http://failover.example.com".to_string(),
            api_key: "failover-key".to_string(),
            accepts_v3_series: true,
            resolution: EndpointResolution::Datadog,
        };
        let endpoints = forwarder_configuration()
            .for_single_destination(&destination)
            .build_routable_endpoints()
            .expect("endpoint should resolve");
        let api_keys = LiveApiKeys {
            primary: Some(ApiKeyView::Optional(live.source.live(|root| &root.override_api_key))),
            additional: None,
        };
        let refresher = ApiKeyRefresher::new(&endpoints, &api_keys).expect("the destination should follow the view");
        let _supervisor = spawn_refresher(refresher).await;

        live.publisher.publish(LiveRoot {
            override_api_key: Some("rotated-failover-key".to_string()),
            ..LiveRoot::default()
        });

        // The optional view must carry configured values even though it can also report absence.
        await_api_key(endpoints[0].endpoint(), "rotated-failover-key").await;
    }
}
