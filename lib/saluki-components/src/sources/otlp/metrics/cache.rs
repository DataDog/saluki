use std::hash::{Hash as _, Hasher as _};
use std::time::{Duration, Instant};

use saluki_common::hash::{get_fast_hasher, hash_single_fast};
use saluki_core::cache::{Cache, CacheBuilder};

use super::config::OtlpMetricsTranslatorConfig;
use super::dimensions::Dimensions;

type CacheKey = u64;

/// The time that the shared caches add to `delta_ttl` before they remove an idle entry.
///
/// The shared caches record accesses in whole seconds, so they can remove an entry up to about one second before its
/// idle period ends. This margin keeps each removal after the series expires in `PointsCache`.
const SHARED_CACHE_IDLE_MARGIN: Duration = Duration::from_secs(2);

/// Hashes the dimensions of a series into its cache key.
///
/// The key counts a tag once per occurrence, as the Agent's cache does. A data point attribute that repeats a resource
/// tag thus keeps its series apart from a point without the attribute, even though both series have the same context.
fn cache_key(dimensions: &Dimensions) -> CacheKey {
    let mut hasher = get_fast_hasher();
    dimensions.name.hash(&mut hasher);
    dimensions.host.as_deref().hash(&mut hasher);
    dimensions.origin_id.hash(&mut hasher);

    // A sum of the tag hashes ignores the order of the tags, but not their count.
    let tags_hash = dimensions
        .tags
        .into_iter()
        .fold(0u64, |sum, tag| sum.wrapping_add(hash_single_fast(tag.as_str())));
    hasher.write_u64(tags_hash);

    hasher.finish()
}

/// The state we store for each unique time series.
#[derive(Clone, Debug)]
pub struct NumberCounter {
    pub value: f64,
    pub timestamp: u64,
    pub start_timestamp: u64,
    pub written_at: Instant,
}

/// The state we store for min/max values.
#[derive(Clone, Debug)]
pub struct Extrema {
    pub timestamp: u64,
    pub start_timestamp: u64,
    pub stored_extrema: f64,
    pub written_at: Instant,
}

/// A cache for storing previous data points to calculate deltas for cumulative metrics.
///
/// A series expires `ttl` after the last point that the cache stored for it. A lookup of an expired series is a
/// miss, so the next point starts the series again. Reads and dropped points do not extend the expiry. This matches
/// the Agent, which stores each point with a fixed expiration time and checks it on each read:
/// <https://github.com/patrickmn/go-cache/blob/a3647f8e31d79543b2d0f0ae2fe5c379d72cedc0/cache.go#L120-L136>
///
/// Each call takes `now`, the time that the translator reads the point. A histogram or summary point stores several
/// series, such as its count, sum and buckets. The translator passes one `now` for all of them, so they expire
/// together. The Agent reads the clock on each lookup instead, so the series of one point can expire apart when the
/// point arrives very close to `delta_ttl` after the previous one. See `docs/development/agent-differences.md`.
///
/// The shared caches only bound memory. Their idle period is longer than `ttl`, so they do not remove a series that
/// has not expired.
///
/// The Agent builds its key from the sorted tags plus `name:<name>`, `host:<host>` and `originID:<origin>` entries.
/// So in the Agent, metric `X` with the tag `name:Y` shares one series with metric `Y` with the tag `name:X`. This
/// cache hashes the name, host, origin and tags separately, so it keeps such series apart (#3564).
pub struct PointsCache {
    number_points: Cache<CacheKey, NumberCounter>,
    extrema_points: Cache<CacheKey, Extrema>,
    ttl: Duration,
}

impl PointsCache {
    pub fn from_config(config: OtlpMetricsTranslatorConfig) -> Self {
        let ttl = config.delta_ttl;
        let interval = std::cmp::max(Duration::from_secs(1), ttl / 2);
        let idle_period = ttl + SHARED_CACHE_IDLE_MARGIN;

        let number_points = CacheBuilder::from_identifier("otlp/metrics/number_points")
            .expect("identifier cannot be invalid")
            .with_time_to_idle(Some(idle_period))
            .with_expiration_interval(interval)
            .build();
        let extrema_points = CacheBuilder::from_identifier("otlp/metrics/extrema_points")
            .expect("identifier cannot be invalid")
            .with_time_to_idle(Some(idle_period))
            .with_expiration_interval(interval)
            .build();

        Self {
            number_points,
            extrema_points,
            ttl,
        }
    }

    // Submits a new value for a given monotonic metric
    //
    // Returns the difference with the last submitted value (ordered by timestamp),
    // whether this is a first point and whether it should be dropped.
    pub fn monotonic_diff(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, value: f64, now: Instant,
    ) -> (f64, bool, bool) {
        self.put_and_get_monotonic(dims, start_timestamp, timestamp, value, false, now)
    }

    // Submits a new value for a given monotonic metric
    //
    // Returns the rate per second since the last submitted value (ordered by timestamp),
    // whether this is a first point and whether it should be dropped.
    pub fn monotonic_rate(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, value: f64, now: Instant,
    ) -> (f64, bool, bool) {
        self.put_and_get_monotonic(dims, start_timestamp, timestamp, value, true, now)
    }

    // Diff submits a new value for a given non-monotonic metric and returns the difference with the
    // last submitted value (ordered by timestamp). The diff value is only valid if `ok` is true.
    pub fn diff(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, value: f64, now: Instant,
    ) -> (f64, bool) {
        self.put_and_get_diff(dims, start_timestamp, timestamp, value, now)
    }

    pub fn put_and_check_min(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, value: f64, now: Instant,
    ) -> bool {
        self.put_and_check_extrema(dims, start_timestamp, timestamp, value, true, now)
    }

    pub fn put_and_check_max(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, value: f64, now: Instant,
    ) -> bool {
        self.put_and_check_extrema(dims, start_timestamp, timestamp, value, false, now)
    }

    /// Returns `true` if a point that the cache stored at `written_at` has expired at `now`.
    ///
    /// A point that is exactly `ttl` old has not expired.
    fn is_expired(&self, written_at: Instant, now: Instant) -> bool {
        now.saturating_duration_since(written_at) > self.ttl
    }

    fn get_number_point(&self, key: &CacheKey, now: Instant) -> Option<NumberCounter> {
        self.number_points
            .get(key)
            .filter(|counter| !self.is_expired(counter.written_at, now))
    }

    fn get_extrema_point(&self, key: &CacheKey, now: Instant) -> Option<Extrema> {
        self.extrema_points
            .get(key)
            .filter(|extrema| !self.is_expired(extrema.written_at, now))
    }

    fn put_and_get_diff(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, value: f64, now: Instant,
    ) -> (f64, bool) {
        let key = cache_key(dims);

        let mut dx = 0.0;
        let mut ok = false;

        if let Some(prev_counter) = self.get_number_point(&key, now) {
            if prev_counter.timestamp > timestamp {
                // Point is older than the one in memory, drop it.
                return (0.0, false);
            }
            dx = value - prev_counter.value;
            ok = is_not_first_point(start_timestamp, timestamp, prev_counter.start_timestamp);
        }

        self.number_points.insert(
            key,
            NumberCounter {
                value,
                timestamp,
                start_timestamp,
                written_at: now,
            },
        );

        (dx, ok)
    }

    fn put_and_get_monotonic(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, value: f64, rate: bool, now: Instant,
    ) -> (f64, bool, bool) {
        // dx, firstPoint, dropPoint
        let mut dx = 0.0;
        let mut first_point = true;
        let drop_point = false;

        let key = cache_key(dims);

        if let Some(prev_counter) = self.get_number_point(&key, now) {
            if prev_counter.timestamp >= timestamp {
                // We were given a point with a timestamp older or equal to the one in the cache. This point
                // should be dropped. We keep the current point in cache.
                return (0.0, false, true);
            }
            dx = value - prev_counter.value;
            if rate {
                let time_delta = Duration::from_nanos(timestamp - prev_counter.timestamp);
                dx /= time_delta.as_secs_f64();
            }
            // If !isNotFirstPoint or dx < 0, there has been a reset. We cache the new value, and firstPoint is true.
            first_point = !is_not_first_point(start_timestamp, timestamp, prev_counter.start_timestamp) || dx < 0.0;
        }

        self.number_points.insert(
            key,
            NumberCounter {
                value,
                timestamp,
                start_timestamp,
                written_at: now,
            },
        );

        (dx, first_point, drop_point)
    }

    fn put_and_check_extrema(
        &mut self, dims: &Dimensions, start_timestamp: u64, timestamp: u64, current_extrema: f64, is_min: bool,
        now: Instant,
    ) -> bool {
        let key = cache_key(dims);
        let mut from_last_window = false;

        if let Some(prev_extrema) = self.get_extrema_point(&key, now) {
            if prev_extrema.timestamp > timestamp {
                return false;
            }

            let is_not_first = is_not_first_point(start_timestamp, timestamp, prev_extrema.start_timestamp);
            if is_min {
                from_last_window = (is_not_first && current_extrema < prev_extrema.stored_extrema)
                    || (current_extrema > prev_extrema.stored_extrema);
            } else {
                from_last_window = (is_not_first && current_extrema > prev_extrema.stored_extrema)
                    || (current_extrema < prev_extrema.stored_extrema);
            }
        }

        self.extrema_points.insert(
            key,
            Extrema {
                stored_extrema: current_extrema,
                timestamp,
                start_timestamp,
                written_at: now,
            },
        );

        from_last_window
    }

    /// Creates a new `PointsCache` for tests, with a `delta_ttl` of one hour.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self::for_tests_with_ttl(Duration::from_secs(3600))
    }

    /// Creates a new `PointsCache` for tests, with the given `delta_ttl`.
    ///
    /// The shared caches do not remove entries, so only `ttl` decides when a series expires.
    #[cfg(test)]
    pub fn for_tests_with_ttl(ttl: Duration) -> Self {
        Self {
            number_points: CacheBuilder::for_tests().build(),
            extrema_points: CacheBuilder::for_tests().build(),
            ttl,
        }
    }
}

/// isNotFirstPoint determines if this isn't the first point on a cumulative series:
/// https://github.com/open-telemetry/opentelemetry-specification/blob/v1.19.0/specification/metrics/data-model.md#resets-and-gaps
fn is_not_first_point(start_ts: u64, ts: u64, old_start_ts: u64) -> bool {
    if start_ts == 0 {
        // We don't know the start time, assume the sequence has not been restarted.
        return true;
    } else if start_ts != ts && start_ts == old_start_ts {
        // Since startTs != 0 we know the start time, thus we apply the following rules from the spec:
        //  - "When StartTimeUnixNano equals TimeUnixNano, a new unbroken sequence of observations begins with a reset at an unknown start time."
        //  - "[for cumulative series] the StartTimeUnixNano of each point matches the StartTimeUnixNano of the initial observation."
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    // These tests port the `monotonic`/extrema behavior verified by the Go opentelemetry-mapping-go
    // point cache (`TestMonotonicDiff`, `TestDiff`, `TestPutAndGetExtrema` in `ttlcache_test.go`):
    // https://github.com/DataDog/datadog-agent/blob/main/pkg/opentelemetry-mapping-go/otlp/metrics/internal/utils/ttlcache_test.go
    use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, KeyValue};
    use saluki_core::data_model::tags::{Tag, TagSet};

    use super::*;
    use crate::sources::otlp::metrics::dimensions::Dimensions;

    struct Point {
        start_ts: u64,
        ts: u64,
        val: f64,
        expect_first_point: bool,
        expect_drop_point: bool,
        message: &'static str,
    }

    fn test_dims() -> Dimensions {
        Dimensions {
            name: "test".to_string(),
            tags: Default::default(),
            host: None,
            origin_id: None,
            origin_product_detail: 0,
        }
    }

    /// Feeds each point through `monotonic_diff`, asserting the documented first-point/drop-point
    /// flags per point, and returns the diff of the last non-dropped point.
    #[track_caller]
    fn run_monotonic_diff(cache: &mut PointsCache, dims: &Dimensions, points: &[Point]) -> f64 {
        let mut dx = 0.0;
        for point in points {
            let (result_dx, first_point, drop_point) =
                cache.monotonic_diff(dims, point.start_ts, point.ts, point.val, Instant::now());
            assert_eq!(point.expect_first_point, first_point, "{}", point.message);
            assert_eq!(point.expect_drop_point, drop_point, "{}", point.message);
            if !drop_point {
                dx = result_dx;
            }
        }
        dx
    }

    fn dims_with_tags(tags: &[&str]) -> Dimensions {
        Dimensions {
            name: "http.request.duration".to_string(),
            tags: tags.iter().map(|tag| Tag::from(*tag)).collect::<TagSet>().into_shared(),
            host: None,
            origin_id: None,
            origin_product_detail: 0,
        }
    }

    #[test]
    fn cache_key_is_independent_of_tag_order() {
        assert_eq!(
            cache_key(&dims_with_tags(&["service:web", "env:prod"])),
            cache_key(&dims_with_tags(&["env:prod", "service:web"]))
        );
    }

    // The Agent keeps the product detail out of its key too, so two scopes that send one cumulative series share its
    // state:
    // https://github.com/DataDog/datadog-agent/blob/a74ab72e6d8d6753b3cb43c4bef55f4a7baf7633/pkg/opentelemetry-mapping-go/otlp/metrics/dimensions.go#L150-L157
    #[test]
    fn cache_key_ignores_the_origin_product_detail() {
        let dims = dims_with_tags(&["env:prod"]);
        let other_scope = Dimensions {
            origin_product_detail: 224,
            ..dims.clone()
        };

        assert_eq!(cache_key(&dims), cache_key(&other_scope));
    }

    #[test]
    fn cache_key_counts_repeated_tags() {
        let resource = dims_with_tags(&["env:prod"]);
        let attribute = KeyValue {
            key: "env".to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue("prod".to_string())),
            }),
        };
        let repeated = resource.with_attribute_map(&[attribute], None);

        assert_ne!(cache_key(&resource), cache_key(&repeated));
    }

    fn dimensions_with_origin_id(origin_id: &str) -> Dimensions {
        Dimensions {
            name: "http.request.duration".to_string(),
            tags: Default::default(),
            host: Some("host-a".into()),
            origin_id: Some(origin_id.to_string()),
            origin_product_detail: 0,
        }
    }

    fn assert_origins_use_independent_differential_cache_entries(first_origin_id: &str, second_origin_id: &str) {
        let first = dimensions_with_origin_id(first_origin_id);
        let second = dimensions_with_origin_id(second_origin_id);
        let mut cache = PointsCache::for_tests();

        assert_ne!(cache_key(&first), cache_key(&second));
        assert_eq!(
            cache.monotonic_diff(&first, 100, 100, 10.0, Instant::now()),
            (0.0, true, false)
        );
        assert_eq!(
            cache.monotonic_diff(&second, 100, 100, 10.0, Instant::now()),
            (0.0, true, false)
        );
        assert_eq!(
            cache.monotonic_diff(&first, 100, 200, 15.0, Instant::now()),
            (5.0, false, false)
        );
        assert_eq!(
            cache.monotonic_diff(&second, 100, 200, 12.0, Instant::now()),
            (2.0, false, false)
        );
    }

    // These tests check the series expiry against the Agent. The Agent forgets a series when a read comes more than
    // `delta_ttl` after the last write, and only a write sets the expiration time:
    // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/ttlcache.go#L90-L113
    // https://github.com/patrickmn/go-cache/blob/a3647f8e31d79543b2d0f0ae2fe5c379d72cedc0/cache.go#L120-L136
    const TEST_TTL: Duration = Duration::from_secs(10);

    fn just_after_ttl(t0: Instant) -> Instant {
        t0 + TEST_TTL + Duration::from_nanos(1)
    }

    #[test]
    fn monotonic_diff_forgets_a_series_after_delta_ttl() {
        let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
        let dims = test_dims();
        let t0 = Instant::now();

        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 1, 5.0, false, t0),
            (0.0, true, false)
        );
        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 2, 8.0, false, just_after_ttl(t0)),
            (0.0, true, false)
        );
    }

    #[test]
    fn monotonic_diff_keeps_a_series_at_exactly_delta_ttl() {
        let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
        let dims = test_dims();
        let t0 = Instant::now();

        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 1, 5.0, false, t0),
            (0.0, true, false)
        );
        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 2, 8.0, false, t0 + TEST_TTL),
            (3.0, false, false)
        );
    }

    #[test]
    fn dropped_point_does_not_extend_a_series() {
        let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
        let dims = test_dims();
        let t0 = Instant::now();

        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 1, 5.0, false, t0),
            (0.0, true, false)
        );
        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 1, 6.0, false, t0 + Duration::from_secs(6)),
            (0.0, false, true),
            "a point with an equal timestamp is dropped"
        );
        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 2, 8.0, false, just_after_ttl(t0)),
            (0.0, true, false)
        );
    }

    #[test]
    fn accepted_point_extends_a_series() {
        let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
        let dims = test_dims();
        let t0 = Instant::now();

        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 1, 5.0, false, t0),
            (0.0, true, false)
        );
        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 2, 6.0, false, t0 + Duration::from_secs(6)),
            (1.0, false, false)
        );
        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 3, 8.0, false, just_after_ttl(t0)),
            (2.0, false, false)
        );
    }

    #[test]
    fn older_point_after_expiry_is_a_first_point() {
        let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
        let dims = test_dims();
        let t0 = Instant::now();

        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 5, 5.0, false, t0),
            (0.0, true, false)
        );
        assert_eq!(
            cache.put_and_get_monotonic(&dims, 0, 3, 8.0, false, just_after_ttl(t0)),
            (0.0, true, false)
        );
    }

    #[test]
    fn diff_forgets_a_series_after_delta_ttl() {
        let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
        let dims = test_dims();
        let t0 = Instant::now();

        assert_eq!(cache.put_and_get_diff(&dims, 0, 1, 5.0, t0), (0.0, false));
        assert_eq!(
            cache.put_and_get_diff(&dims, 0, 2, 8.0, just_after_ttl(t0)),
            (0.0, false)
        );
    }

    #[test]
    fn diff_dropped_point_does_not_extend_a_series() {
        let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
        let dims = test_dims();
        let t0 = Instant::now();

        assert_eq!(cache.put_and_get_diff(&dims, 0, 5, 5.0, t0), (0.0, false));
        assert_eq!(
            cache.put_and_get_diff(&dims, 0, 4, 6.0, t0 + Duration::from_secs(6)),
            (0.0, false),
            "an older point is dropped"
        );
        assert_eq!(
            cache.put_and_get_diff(&dims, 0, 6, 8.0, just_after_ttl(t0)),
            (0.0, false)
        );
    }

    #[test]
    fn extrema_forget_a_series_after_delta_ttl() {
        for is_min in [true, false] {
            let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
            let dims = test_dims();
            let t0 = Instant::now();

            // The second value is outside the first window in both directions, so a live series reports it.
            let first = if is_min { 5.0 } else { 1.0 };
            let second = if is_min { 1.0 } else { 5.0 };
            assert!(!cache.put_and_check_extrema(&dims, 1, 2, first, is_min, t0));
            assert!(
                !cache.put_and_check_extrema(&dims, 1, 3, second, is_min, just_after_ttl(t0)),
                "is_min: {is_min}"
            );
        }
    }

    #[test]
    fn extrema_dropped_point_does_not_extend_a_series() {
        for is_min in [true, false] {
            let mut cache = PointsCache::for_tests_with_ttl(TEST_TTL);
            let dims = test_dims();
            let t0 = Instant::now();

            let first = if is_min { 5.0 } else { 1.0 };
            let second = if is_min { 1.0 } else { 5.0 };
            assert!(!cache.put_and_check_extrema(&dims, 1, 5, first, is_min, t0));
            assert!(
                !cache.put_and_check_extrema(&dims, 1, 4, second, is_min, t0 + Duration::from_secs(6)),
                "is_min: {is_min}: an older point is dropped"
            );
            assert!(
                !cache.put_and_check_extrema(&dims, 1, 6, second, is_min, just_after_ttl(t0)),
                "is_min: {is_min}"
            );
        }
    }

    // The Agent mixes the metric name, host and origin into the tags of its key, so a tag such as `name:Y` on metric `X`
    // and `name:X` on metric `Y` give one key there. This key keeps them apart (#3564).
    #[test]
    fn cache_key_keeps_identity_tags_apart_from_identity_fields() {
        let dims = |name: &str, host: &str, origin_id: &str, tag: &str| Dimensions {
            name: name.to_string(),
            tags: std::iter::once(Tag::from(tag)).collect::<TagSet>().into_shared(),
            host: Some(host.into()),
            origin_id: Some(origin_id.to_string()),
            origin_product_detail: 0,
        };

        assert_ne!(
            cache_key(&dims("X", "A", "o1", "name:Y")),
            cache_key(&dims("Y", "A", "o1", "name:X"))
        );
        assert_ne!(
            cache_key(&dims("X", "A", "o1", "host:B")),
            cache_key(&dims("X", "B", "o1", "host:A"))
        );
        assert_ne!(
            cache_key(&dims("X", "A", "o1", "originID:o2")),
            cache_key(&dims("X", "A", "o2", "originID:o1"))
        );
    }

    #[test]
    fn container_origins_use_independent_differential_cache_entries() {
        assert_origins_use_independent_differential_cache_entries(
            "container_id://container-a",
            "container_id://container-b",
        );
    }

    #[test]
    fn kubernetes_pod_origins_use_independent_differential_cache_entries() {
        assert_origins_use_independent_differential_cache_entries(
            "kubernetes_pod_uid://pod-a",
            "kubernetes_pod_uid://pod-b",
        );
    }

    fn unknown_start_points() -> Vec<Point> {
        vec![
            Point {
                start_ts: 0,
                ts: 1,
                val: 5.0,
                expect_first_point: true,
                expect_drop_point: false,
                message: "first point",
            },
            Point {
                start_ts: 0,
                ts: 1,
                val: 6.0,
                expect_first_point: false,
                expect_drop_point: true,
                message: "new ts == old ts",
            },
            Point {
                start_ts: 0,
                ts: 0,
                val: 0.0,
                expect_first_point: false,
                expect_drop_point: true,
                message: "new ts < old ts",
            },
            Point {
                start_ts: 0,
                ts: 2,
                val: 2.0,
                expect_first_point: true,
                expect_drop_point: false,
                message: "new < old => there has been a reset: first point",
            },
            Point {
                start_ts: 0,
                ts: 4,
                val: 6.0,
                expect_first_point: false,
                expect_drop_point: false,
                message: "valid point",
            },
        ]
    }

    fn known_start_initial_points() -> Vec<Point> {
        vec![
            Point {
                start_ts: 1,
                ts: 1,
                val: 5.0,
                expect_first_point: true,
                expect_drop_point: false,
                message: "first point",
            },
            Point {
                start_ts: 1,
                ts: 1,
                val: 6.0,
                expect_first_point: false,
                expect_drop_point: true,
                message: "new ts == old ts",
            },
            Point {
                start_ts: 1,
                ts: 0,
                val: 0.0,
                expect_first_point: false,
                expect_drop_point: true,
                message: "new ts < old ts",
            },
            Point {
                start_ts: 1,
                ts: 2,
                val: 2.0,
                expect_first_point: true,
                expect_drop_point: false,
                message: "new < old => there has been a reset: first point",
            },
            Point {
                start_ts: 1,
                ts: 3,
                val: 6.0,
                expect_first_point: false,
                expect_drop_point: false,
                message: "valid point",
            },
        ]
    }

    fn known_start_reset_points() -> Vec<Point> {
        vec![
            Point {
                start_ts: 4,
                ts: 4,
                val: 8.0,
                expect_first_point: true,
                expect_drop_point: false,
                message: "first point: startTs = ts, there has been a reset",
            },
            Point {
                start_ts: 4,
                ts: 6,
                val: 12.0,
                expect_first_point: false,
                expect_drop_point: false,
                message: "same startTs, old >= new",
            },
        ]
    }

    fn known_start_second_reset_points() -> Vec<Point> {
        vec![
            Point {
                start_ts: 8,
                ts: 9,
                val: 1.0,
                expect_first_point: true,
                expect_drop_point: false,
                message: "first point",
            },
            Point {
                start_ts: 8,
                ts: 12,
                val: 10.0,
                expect_first_point: false,
                expect_drop_point: false,
                message: "same startTs, old >= new",
            },
        ]
    }

    #[test]
    fn monotonic_diff_unknown_start_computes_final_delta() {
        let mut cache = PointsCache::for_tests();
        let dx = run_monotonic_diff(&mut cache, &test_dims(), &unknown_start_points());
        assert_eq!(4.0, dx, "expected diff 4.0");
    }

    #[test]
    fn monotonic_diff_known_start_computes_final_delta() {
        let mut cache = PointsCache::for_tests();
        let dx = run_monotonic_diff(&mut cache, &test_dims(), &known_start_initial_points());
        assert_eq!(4.0, dx, "expected diff 4.0");
    }

    #[test]
    fn monotonic_diff_known_start_recovers_after_reset() {
        let mut cache = PointsCache::for_tests();
        let dims = test_dims();
        // Prime the cache with the initial series so a cached point exists before the reset.
        run_monotonic_diff(&mut cache, &dims, &known_start_initial_points());
        let dx = run_monotonic_diff(&mut cache, &dims, &known_start_reset_points());
        assert_eq!(4.0, dx, "expected diff 4.0 after reset");
    }

    #[test]
    fn monotonic_diff_known_start_recovers_after_second_reset() {
        let mut cache = PointsCache::for_tests();
        let dims = test_dims();
        run_monotonic_diff(&mut cache, &dims, &known_start_initial_points());
        run_monotonic_diff(&mut cache, &dims, &known_start_reset_points());
        let dx = run_monotonic_diff(&mut cache, &dims, &known_start_second_reset_points());
        assert_eq!(9.0, dx, "expected diff 9.0 after second reset");
    }

    #[test]
    fn diff_unknown_start_reports_deltas() {
        let start_ts = 0;
        let mut prev_pts = PointsCache::for_tests();
        let dims = test_dims();

        let (_, ok) = prev_pts.diff(&dims, start_ts, 1, 5.0, Instant::now());
        assert!(!ok, "expected no diff: first point");

        let (_, ok) = prev_pts.diff(&dims, start_ts, 0, 0.0, Instant::now());
        assert!(!ok, "expected no diff: old point");

        let (dx, ok) = prev_pts.diff(&dims, start_ts, 2, 2.0, Instant::now());
        assert!(ok, "expected diff: no startTs, not monotonic");
        assert_eq!(-3.0, dx, "expected diff -3.0 with (0,1,5) value");

        let (dx, ok) = prev_pts.diff(&dims, start_ts, 3, 4.0, Instant::now());
        assert!(ok, "expected diff: no startTs, old >= new");
        assert_eq!(2.0, dx, "expected diff 2.0 with (0,2,2) value");
    }

    #[test]
    fn diff_known_start_reports_deltas() {
        let mut start_ts = 1;
        let mut prev_pts = PointsCache::for_tests();
        let dims = test_dims();

        let (_, ok) = prev_pts.diff(&dims, start_ts, 1, 5.0, Instant::now());
        assert!(!ok, "expected no diff: first point");

        let (_, ok) = prev_pts.diff(&dims, start_ts, 0, 0.0, Instant::now());
        assert!(!ok, "expected no diff: old point");

        let (dx, ok) = prev_pts.diff(&dims, start_ts, 2, 2.0, Instant::now());
        assert!(ok, "expected diff: same startTs, not monotonic");
        assert_eq!(-3.0, dx, "expected diff -3.0 with (1,1,5) point");

        let (dx, ok) = prev_pts.diff(&dims, start_ts, 3, 4.0, Instant::now());
        assert!(ok, "expected diff: same startTs, not monotonic");
        assert_eq!(2.0, dx, "expected diff 2.0 with (0,2,2) value");

        // simulate reset with startTs = ts
        start_ts = 4;
        let (_, ok) = prev_pts.diff(&dims, start_ts, start_ts, 8.0, Instant::now());
        assert!(!ok, "expected no diff: reset with unknown start");
        let (dx, ok) = prev_pts.diff(&dims, start_ts, 5, 9.0, Instant::now());
        assert!(ok, "expected diff: same startTs, not monotonic");
        assert_eq!(1.0, dx, "expected diff 1.0 with (4,4,8) value");

        // simulate reset with known start
        start_ts = 6;
        let (_, ok) = prev_pts.diff(&dims, start_ts, 7, 1.0, Instant::now());
        assert!(!ok, "expected no diff: reset with known start");
        let (dx, ok) = prev_pts.diff(&dims, start_ts, 8, 10.0, Instant::now());
        assert!(ok, "expected diff: same startTs, not monotonic");
        assert_eq!(9.0, dx, "expected diff 9.0 with (6,7,1) value");
    }

    /// A single extrema case: submits `val` at `(start_ts, ts)` and asserts whether the cache reports
    /// the extrema as carried over from a prior time window (`from_last_window`).
    struct ExtremaCase {
        start_ts: u64,
        ts: u64,
        val: f64,
        expected: bool,
        message: &'static str,
    }

    #[track_caller]
    fn run_min(cache: &mut PointsCache, dims: &Dimensions, cases: &[ExtremaCase]) {
        for case in cases {
            let result = cache.put_and_check_min(dims, case.start_ts, case.ts, case.val, Instant::now());
            assert_eq!(case.expected, result, "{}", case.message);
        }
    }

    #[track_caller]
    fn run_max(cache: &mut PointsCache, dims: &Dimensions, cases: &[ExtremaCase]) {
        for case in cases {
            let result = cache.put_and_check_max(dims, case.start_ts, case.ts, case.val, Instant::now());
            assert_eq!(case.expected, result, "{}", case.message);
        }
    }

    #[test]
    fn put_and_check_min_tracks_extrema_across_windows() {
        let mut cache = PointsCache::for_tests();
        run_min(
            &mut cache,
            &test_dims(),
            &[
                ExtremaCase {
                    start_ts: 1,
                    ts: 1,
                    val: 5.0,
                    expected: false,
                    message: "first point has no prior extrema",
                },
                ExtremaCase {
                    start_ts: 1,
                    ts: 2,
                    val: 3.0,
                    expected: true,
                    message: "a lower min within the same series is flagged",
                },
                ExtremaCase {
                    start_ts: 4,
                    ts: 4,
                    val: 10.0,
                    expected: true,
                    message: "after a reset, the lower prior-window min is flagged",
                },
                ExtremaCase {
                    start_ts: 4,
                    ts: 5,
                    val: 8.0,
                    expected: true,
                    message: "a lower min after the reset is flagged",
                },
                ExtremaCase {
                    start_ts: 4,
                    ts: 6,
                    val: 8.0,
                    expected: false,
                    message: "an unchanged min is not flagged",
                },
                ExtremaCase {
                    start_ts: 4,
                    ts: 3,
                    val: 1.0,
                    expected: false,
                    message: "an out-of-order timestamp is dropped",
                },
            ],
        );
    }

    #[test]
    fn put_and_check_max_tracks_extrema_across_windows() {
        let mut cache = PointsCache::for_tests();
        run_max(
            &mut cache,
            &test_dims(),
            &[
                ExtremaCase {
                    start_ts: 1,
                    ts: 1,
                    val: 5.0,
                    expected: false,
                    message: "first point has no prior extrema",
                },
                ExtremaCase {
                    start_ts: 1,
                    ts: 2,
                    val: 7.0,
                    expected: true,
                    message: "a higher max within the same series is flagged",
                },
                ExtremaCase {
                    start_ts: 4,
                    ts: 4,
                    val: 2.0,
                    expected: true,
                    message: "after a reset, the higher prior-window max is flagged",
                },
                ExtremaCase {
                    start_ts: 4,
                    ts: 5,
                    val: 2.0,
                    expected: false,
                    message: "an unchanged max is not flagged",
                },
                ExtremaCase {
                    start_ts: 4,
                    ts: 3,
                    val: 100.0,
                    expected: false,
                    message: "an out-of-order timestamp is dropped",
                },
            ],
        );
    }
}
