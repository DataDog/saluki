use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use saluki_common::{collections::PrehashedHashSet, hash::NoopU64BuildHasher, sync::shutdown::ShutdownHandle};
use saluki_error::{generic_error, GenericError};
use saluki_metrics::{static_metrics, Counter, Gauge};
use smallvec::SmallVec;
use stringtheory::{
    interning::{GenericMapInterner, Interner as _, SymbolTable},
    CheapMetaString, MetaString,
};
use tokio::{pin, select, time::sleep};
use tracing::debug;

use super::{
    context_cache::ContextCache,
    hash::{hash_context_with_host_and_seen, ContextKeys, TagSetKey},
    packed::{Domain, Packed, Parts, StrictLease, TagMetadata, INLINE_TAG_CAPACITY},
    Context,
};
use crate::{
    cache::{weight::ItemCountWeighter, Cache, CacheBuilder},
    data_model::{
        origin::{OriginTagsResolver, RawOrigin},
        tags::{SharedTagSet, Tag, TagSet},
    },
    runtime::{self, ScopeGuard},
};

// SAFETY: We know, unquestionably, that this value is not zero.
const DEFAULT_CONTEXT_RESOLVER_CACHED_CONTEXTS_LIMIT: NonZeroUsize = NonZeroUsize::new(500_000).unwrap();

// SAFETY: We know, unquestionably, that this value is not zero.
const DEFAULT_CONTEXT_RESOLVER_INTERNER_CAPACITY_BYTES: NonZeroUsize = NonZeroUsize::new(2 * 1024 * 1024).unwrap();

const SEEN_HASHSET_INITIAL_CAPACITY: usize = 128;

type TagSetCache = Cache<TagSetKey, SharedTagSet, ItemCountWeighter, NoopU64BuildHasher>;

#[static_metrics(prefix = context_resolver, labels(resolver_id))]
#[derive(Clone)]
struct Telemetry {
    interner_capacity_bytes: Gauge,
    interner_len_bytes: Gauge,
    interner_entries: Gauge,
    #[metric(level = debug)]
    intern_fallback_total: Counter,
    #[metric(level = debug)]
    resolved_existing_context_total: Counter,
    #[metric(level = debug)]
    resolved_new_context_total: Counter,
    active_contexts: Gauge,
    #[metric(level = debug)]
    resolved_existing_tagset_total: Counter,
    #[metric(level = debug)]
    resolved_new_tagset_total: Counter,
}

/// Builder for creating a [`ContextResolver`].
///
/// # Missing
///
/// - Support for configuring the size limit of cached contexts. The cache limit counts contexts, not bytes.
pub struct ContextResolverBuilder {
    name: String,
    caching_enabled: bool,
    cached_contexts_limit: Option<NonZeroUsize>,
    idle_context_expiration: Option<Duration>,
    interner_capacity_bytes: Option<NonZeroUsize>,
    allow_heap_allocations: Option<bool>,
    tags_resolver: Option<TagsResolver>,
    interner: Option<GenericMapInterner>,
    symbols: Option<Arc<SymbolTable>>,
    origin_tags_resolver: Option<Arc<dyn OriginTagsResolver>>,
    telemetry_enabled: bool,
}

impl ContextResolverBuilder {
    /// Creates a new `ContextResolverBuilder` with the given resolver name.
    ///
    /// The resolver name _should_ be unique, but it isn't required to be. Metrics for the resolver will be
    /// emitted using the given name, so in cases where the name isn't unique, those metrics will be aggregated
    /// together and it won't be possible to distinguish between the different resolvers.
    ///
    /// # Errors
    ///
    /// If the given resolver name is empty, an error is returned.
    pub fn from_name<S: Into<String>>(name: S) -> Result<Self, GenericError> {
        let name = name.into();
        if name.is_empty() {
            return Err(generic_error!("resolver name must not be empty"));
        }

        Ok(Self {
            name,
            caching_enabled: true,
            cached_contexts_limit: None,
            idle_context_expiration: None,
            interner_capacity_bytes: None,
            allow_heap_allocations: None,
            tags_resolver: None,
            interner: None,
            symbols: None,
            origin_tags_resolver: None,
            telemetry_enabled: true,
        })
    }

    /// Sets whether or not to enable caching of resolved contexts.
    ///
    /// [`ContextResolver`] provides two main benefits: consistent behavior for resolving contexts (interning, origin
    /// tags, etc), and the caching of those resolved contexts to speed up future resolutions. However, caching contexts
    /// means that we pay a memory cost for the cache itself, even if the contexts aren't ever reused or are seen
    /// infrequently.
    ///
    /// Idle expiration and eviction return most of that memory. After a sweep, a cache shard shrinks its storage when
    /// it uses a quarter or less of its capacity, and it keeps twice its current length. Thus, a cache that empties
    /// keeps some spare capacity, so it does not reallocate on each small change in size. An evicted context that
    /// another owner still holds keeps a 16-byte weak entry. After that context drops, the entry keeps its allocation
    /// alive until a later sweep or miss removes the entry.
    ///
    /// Disabling caching allows normal resolving to take place without the overhead of caching the contexts. This can
    /// lead to lower average memory usage, as contexts will only live as long as they're needed, but it will reduce
    /// memory determinism as memory will be allocated for every resolved context (minus interned strings), which means
    /// that resolving the same context ten times in a row will result in ten separate allocations, and so on.
    ///
    /// Defaults to caching enabled.
    pub fn without_caching(mut self) -> Self {
        self.caching_enabled = false;
        self.idle_context_expiration = None;
        self
    }

    /// Sets the limit on the number of cached contexts.
    ///
    /// This is the maximum number of resolved contexts that can be cached at any given time. This limit doesn't affect
    /// the total number of contexts that can be _alive_ at any given time, which is dependent on the interner capacity
    /// and whether or not heap allocations are allowed.
    ///
    /// Caching contexts is beneficial when the same context is resolved frequently, and it's generally worth
    /// allowing for higher limits on cached contexts when heap allocations are allowed, as this can better amortize the
    /// cost of those heap allocations.
    ///
    /// If value is zero, caching will be disabled, and no contexts will be cached. This is equivalent to calling
    /// `without_caching`.
    ///
    /// Defaults to 500,000.
    pub fn with_cached_contexts_limit(mut self, limit: usize) -> Self {
        match NonZeroUsize::new(limit) {
            Some(limit) => {
                self.cached_contexts_limit = Some(limit);
                self
            }
            None => self.without_caching(),
        }
    }

    /// Sets the time before contexts are considered "idle" and eligible for expiration.
    ///
    /// This controls how long a context will be kept in the cache after its last access or creation time. This value is
    /// a lower bound, as contexts eligible for expiration may not be expired immediately. Contexts may still be removed
    /// prior to their natural expiration time if the cache is full and evictions are required to make room for a new
    /// context.
    ///
    /// Defaults to no expiration.
    pub fn with_idle_context_expiration(mut self, time_to_idle: Duration) -> Self {
        self.idle_context_expiration = Some(time_to_idle);
        self
    }

    /// Sets the capacity of the string interner, in bytes.
    ///
    /// This is the maximum number of bytes that the interner will use for interning strings that are present in
    /// contexts being resolved. This capacity may or may not be allocated entirely when the resolver is built, but the
    /// interner won't exceed the configured capacity when allocating any backing storage.
    ///
    /// This capacity applies to the interner that the resolver uses:
    ///
    /// - If heap allocations are allowed, the capacity bounds the [`SymbolTable`] of packed contexts. A string that
    ///   doesn't fit stays inline in the context allocation, so a full table never stops a context from resolving.
    /// - If heap allocations are disallowed, the capacity bounds the [`GenericMapInterner`]. All resolved contexts must
    ///   have values (name or tags) that can be inlined or interned. Once the interner is full, contexts fail to
    ///   resolve.
    ///
    /// The optimal value will almost always be workload-dependent, but a good starting point can be to estimate around
    /// 150 - 200 bytes per context based on empirical measurements around common metric name and tag lengths. This
    /// translate to around 5000 unique contexts per 1 MB of interner size.
    ///
    /// Defaults to 2 MB.
    pub fn with_interner_capacity_bytes(mut self, capacity: NonZeroUsize) -> Self {
        self.interner_capacity_bytes = Some(capacity);
        self
    }

    /// Sets whether or not to allow heap allocations when interning strings.
    ///
    /// In cases where the interner is full, this setting determines whether or not we refuse to resolve a context, or
    /// if we allow it be resolved by allocating strings on the heap. When heap allocations are enabled, the amount of
    /// memory that can be used by the interner is effectively unlimited, as contexts that can't be interned will be
    /// simply spill to the heap instead of being limited in any way.
    ///
    /// This setting also selects how the resolver stores strings:
    ///
    /// - If heap allocations are allowed, for both this resolver and its tags resolver, the resolver builds packed
    ///   contexts. A packed context copies each string into its own allocation, or refers to a shared
    ///   [`SymbolTable`] symbol for a recurring string of 8 bytes or more. Packed contexts don't use the tag set cache.
    /// - Otherwise, the resolver interns each string in the [`GenericMapInterner`]. Each context holds a lease on its
    ///   interned strings, so their interner reservations last as long as the context.
    ///
    /// Defaults to `true`.
    pub fn with_heap_allocations(mut self, allow: bool) -> Self {
        self.allow_heap_allocations = Some(allow);
        self
    }

    /// Sets the tags resolver.
    ///
    /// Defaults to unset.
    pub fn with_tags_resolver(mut self, resolver: Option<TagsResolver>) -> Self {
        self.tags_resolver = resolver;
        self
    }

    /// Sets whether or not to enable telemetry for this resolver.
    ///
    /// Reporting the telemetry of the resolver requires running an asynchronous task to override adding additional
    /// overhead in the hot path of resolving contexts. In some cases, it may be cumbersome to always create the
    /// resolver in an asynchronous context so that the telemetry task can be spawned. This method allows disabling
    /// telemetry reporting in those cases.
    ///
    /// Defaults to telemetry enabled.
    pub fn without_telemetry(mut self) -> Self {
        self.telemetry_enabled = false;
        self
    }

    /// Sets the interner to use for this resolver.
    ///
    /// The resolver interns strings in this interner only when heap allocations are disallowed. The tags resolver that
    /// the builder creates shares this interner.
    ///
    /// If an interner isn't provided, an interner will be created in [`ContextResolverBuilder::build`] with the
    /// configured interner capacity.
    pub fn with_interner(mut self, interner: GenericMapInterner) -> Self {
        self.interner = Some(interner);
        self
    }

    /// Sets the symbol table that packed contexts use for recurring strings.
    ///
    /// Share one table between the resolvers of one component. Then a string that recurs across those resolvers uses
    /// one symbol, and the configured capacity bounds all of them together. The resolver uses the table only when
    /// heap allocations are allowed.
    ///
    /// If a table isn't provided, [`ContextResolverBuilder::build`] creates one with the configured interner capacity.
    pub fn with_symbol_table(mut self, symbols: Arc<SymbolTable>) -> Self {
        self.symbols = Some(symbols);
        self
    }

    /// Configures a [`ContextResolverBuilder`] that's suitable for tests.
    ///
    /// This configures the builder with the following defaults:
    ///
    /// - resolver name of "noop"
    /// - unlimited cache capacity
    /// - no-op interner (all strings are heap-allocated)
    /// - heap allocations allowed
    /// - telemetry disabled
    ///
    /// This is generally only useful for testing purposes, and is exposed publicly in order to be used in cross-crate
    /// testing scenarios.
    pub fn for_tests() -> Self {
        ContextResolverBuilder::from_name("noop")
            .expect("resolver name not empty")
            .with_cached_contexts_limit(usize::MAX)
            .with_interner_capacity_bytes(NonZeroUsize::new(1).expect("not zero"))
            .with_heap_allocations(true)
            .with_tags_resolver(Some(TagsResolverBuilder::for_tests().build()))
            .without_telemetry()
    }

    /// Builds a [`ContextResolver`] from the current configuration.
    pub fn build(self) -> ContextResolver {
        let interner_capacity_bytes = self
            .interner_capacity_bytes
            .unwrap_or(DEFAULT_CONTEXT_RESOLVER_INTERNER_CAPACITY_BYTES);

        let interner = match self.interner {
            Some(interner) => interner,
            None => GenericMapInterner::new(interner_capacity_bytes),
        };

        let cached_context_limit = self
            .cached_contexts_limit
            .unwrap_or(DEFAULT_CONTEXT_RESOLVER_CACHED_CONTEXTS_LIMIT);

        let allow_heap_allocations = self.allow_heap_allocations.unwrap_or(true);

        let telemetry = Telemetry::new(&self.name);
        let symbols = self
            .symbols
            .unwrap_or_else(|| Arc::new(SymbolTable::new(interner_capacity_bytes.get())));
        let domain = Arc::new(Domain {
            symbols,
            active: telemetry.active_contexts().clone(),
        });

        // The background tasks of this resolver run in a scope that the resolver owns. The caches that the resolver
        // builds start their own tasks inside that scope. Thus, all of these tasks appear below the resolver, and they
        // stop when the last copy of the resolver is dropped. A supplied tags resolver can be shared with other
        // resolvers, so it keeps its tasks where it was built.
        //
        // The resolver needs the scope only if something runs in it: the telemetry task of the resolver, or a driver of
        // a cache that it builds. The context cache has drivers if it expires idle contexts or reports telemetry. A tags
        // resolver that this resolver builds always expires idle tagsets. If the resolver is built outside supervision,
        // its tasks run detached.
        let needs_scope = self.telemetry_enabled
            || (self.caching_enabled && self.idle_context_expiration.is_some())
            || self.tags_resolver.is_none();
        let mut drivers =
            needs_scope.then(|| runtime::scope::nested_or_detached(format!("context_resolver_{}", self.name)));

        let build_caches = || {
            // NOTE: We should switch to using a size-based weighter so that we can do more firm bounding of what we
            // cache. The context cache limit counts contexts, not bytes.
            let context_cache = self.caching_enabled.then(|| {
                ContextCache::new(
                    format!("{}/contexts", self.name),
                    cached_context_limit,
                    self.idle_context_expiration,
                    self.telemetry_enabled,
                )
            });

            // If no tags resolver is provided, we need to create one using the same interner used for the context
            // resolver.
            let tags_resolver = match self.tags_resolver {
                Some(tags_resolver) => tags_resolver,
                None => TagsResolverBuilder::new(format!("{}/tags", self.name), interner.clone())
                    .expect("tags resolver name not empty")
                    .with_cached_tagsets_limit(cached_context_limit.get())
                    .with_idle_tagsets_expiration(self.idle_context_expiration.unwrap_or_default())
                    .with_heap_allocations(allow_heap_allocations)
                    .with_origin_tags_resolver(self.origin_tags_resolver.clone())
                    .build(),
            };

            (context_cache, tags_resolver)
        };
        let (context_cache, tags_resolver) = match &drivers {
            Some(drivers) => drivers.enter_sync(build_caches),
            None => build_caches(),
        };
        // Packed contexts can spill strings into their own allocation. Use them only if neither resolver forbids heap
        // allocations. Otherwise, every string goes through the bounded interner.
        let use_packed_strings = allow_heap_allocations && tags_resolver.allow_heap_allocations;
        let capacity = if use_packed_strings {
            domain.symbols.capacity_bytes()
        } else {
            interner.capacity_bytes()
        };
        telemetry.interner_capacity_bytes().set(capacity as f64);

        if let (Some(drivers), true) = (drivers.as_mut(), self.telemetry_enabled) {
            let (interner, telemetry, domain) = (interner.clone(), telemetry.clone(), Arc::clone(&domain));
            drivers.spawn(
                runtime::worker_with_shutdown("telemetry", move |shutdown| {
                    drive_telemetry(interner, domain, use_packed_strings, telemetry, shutdown)
                })
                .build(),
            );
        }

        ContextResolver {
            telemetry,
            interner,
            domain,
            use_packed_strings,
            context_cache,
            hash_seen_buffer: PrehashedHashSet::with_capacity_and_hasher(
                SEEN_HASHSET_INITIAL_CAPACITY,
                NoopU64BuildHasher,
            ),
            allow_heap_allocations,
            tags_resolver,
            _drivers: drivers.map(Arc::new),
        }
    }
}

/// A centralized store for resolved contexts.
///
/// Contexts are the combination of a name and a set of tags. They're used to identify a specific metric series. As
/// contexts are constructed entirely of strings, they're expensive to construct in a way that allows sending between
/// tasks, as this usually requires allocations. Additionally, some context are "hotter" than others, used frequently by
/// the applications/services sending us metrics.
///
/// In order to optimize this, the context resolver is responsible for both interning the strings involved where
/// possible, as well as keeping a map of contexts that can be referred to with a cheap handle. We can cheaply search
/// for an existing context without needing to allocate an entirely new one, and get a clone of the handle to use going
/// forward.
///
/// # Design
///
/// `ContextResolver` specifically manages interning and mapping of contexts. It can be cheaply cloned itself.
///
/// When caching is enabled, `resolve` takes a lock to look for an existing context. We use a read/write lock because
/// lookups happen much more often than inserts. The cache splits its contexts over shards, and each shard has its own
/// lock. A hit takes the read lock of one shard. A miss takes the write lock of that shard, so requests for other shards
/// continue while the resolver creates a context.
///
/// The resolver stores contexts in one of two ways:
///
/// - If heap allocations are allowed, each context is one packed allocation. It holds the name, host, and tags
///   inline, or as IDs in a shared [`SymbolTable`]. Packed contexts bypass the tag set cache.
/// - If heap allocations are disallowed, the resolver interns each string in a bounded [`GenericMapInterner`]. The
///   context holds a lease that keeps those interned strings reserved. Contexts fail to resolve once the interner is
///   full.
///
/// Once a context is resolved, a cheap handle -- `Context` -- is returned. This handle, like `ContextResolver`, can be
/// cheaply cloned. It points directly to the underlying context data (name and tags) and provides access to these
/// components.
pub struct ContextResolver {
    telemetry: Telemetry,
    interner: GenericMapInterner,

    /// The symbol table and active-context gauge that every context from this resolver shares.
    domain: Arc<Domain>,

    /// Whether the resolver builds packed contexts with inline strings and shared symbols.
    ///
    /// This is `true` only if both this resolver and its tags resolver allow heap allocations. If it is `false`, the
    /// resolver interns every string in `interner`, and each context leases its interned strings.
    use_packed_strings: bool,

    pub(super) context_cache: Option<ContextCache>,
    hash_seen_buffer: PrehashedHashSet<u64>,
    allow_heap_allocations: bool,
    tags_resolver: TagsResolver,

    /// The background tasks of the resolver and of the caches that it built, if it has any.
    ///
    /// Every copy of the resolver shares this guard. Thus, the tasks stop when the last copy is dropped. They stop
    /// earlier if the process that owns them stops first.
    _drivers: Option<Arc<ScopeGuard>>,
}

impl ContextResolver {
    fn intern<S>(&self, s: S) -> Option<MetaString>
    where
        S: AsRef<str> + CheapMetaString,
    {
        // Try to cheaply clone the string, and if that fails, try to intern it. If that fails, then we fall back to
        // allocating it on the heap if we allow it.
        s.try_cheap_clone()
            .or_else(|| self.interner.try_intern(s.as_ref()).map(MetaString::from))
            .or_else(|| {
                self.allow_heap_allocations.then(|| {
                    // Heap spill: with `allow_context_heap_allocations` true (the default), a full interner silently
                    // falls back to the heap, so the bounded-memory guarantee no longer holds. Anchor that this path is
                    // reached so the unbounded-growth behavior is observable.
                    saluki_antithesis::sometimes!(
                        true,
                        "context string interner spilled to the heap (unbounded under default config)"
                    );
                    self.telemetry.intern_fallback_total().increment(1);
                    MetaString::from(s.as_ref())
                })
            })
    }

    fn create_context_key_with_host<N, H, I, I2, T, T2>(
        &mut self, name: N, host: Option<&H>, tags: I, origin_tags: I2,
    ) -> ContextKeys
    where
        N: AsRef<str>,
        H: AsRef<str>,
        I: IntoIterator<Item = T>,
        T: AsRef<str>,
        I2: IntoIterator<Item = T2>,
        T2: AsRef<str>,
    {
        hash_context_with_host_and_seen(
            name.as_ref(),
            host.map(AsRef::as_ref),
            tags,
            origin_tags,
            &mut self.hash_seen_buffer,
        )
    }

    fn create_context<N, H, I, T>(
        &self, keys: ContextKeys, name: N, host: Option<H>, tags: I, origin: SharedTagSet,
    ) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        H: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T>,
        T: AsRef<str> + CheapMetaString,
    {
        let ContextKeys {
            context: key,
            tag_set: tagset_key,
            ..
        } = keys;
        let origin = TagSet::from(origin);
        let inner = if self.use_packed_strings {
            // Packed contexts own their tags and bypass the tag-set cache.
            let tags: SmallVec<[T; INLINE_TAG_CAPACITY]> = tags.into_iter().collect();
            Packed::new(
                Parts {
                    key,
                    name: name.as_ref(),
                    host: host.as_ref().map(AsRef::as_ref),
                    origin,
                    domain: Some(&self.domain),
                    tracked: true,
                    metadata: TagMetadata {
                        deduplicate: true,
                        ..TagMetadata::default()
                    },
                    lease: None,
                },
                tags.iter().map(AsRef::as_ref),
            )
        } else {
            // The bounded path interns each string. The tag-set cache works only together with the context cache.
            let use_tagset_cache = self.context_cache.is_some();
            // Try seeing if we have the tagset cached already, and create it if not.
            let context_tags = if let Some(tag_set) = use_tagset_cache
                .then(|| self.tags_resolver.get_tag_set(tagset_key))
                .flatten()
            {
                self.telemetry.resolved_existing_tagset_total().increment(1);
                tag_set
            } else {
                // If the tagset is not cached, we need to create it.
                let tag_set = self.tags_resolver.create_tag_set(tags)?;
                if use_tagset_cache {
                    self.tags_resolver.insert_tag_set(tagset_key, tag_set.clone());
                }
                tag_set
            };
            // The lease keeps the interned name, host, and tags reserved in the bounded interner while the context
            // lives. The packed context still copies their bytes inline and skips the symbol table, so reads never go
            // through the interner.
            let lease = Arc::new(StrictLease {
                name: self.intern(name)?,
                host: match host {
                    Some(host) => Some(self.intern(host)?),
                    None => None,
                },
                tags: context_tags,
            });
            Packed::new(
                Parts {
                    key,
                    name: lease.name.as_ref(),
                    host: lease.host.as_deref(),
                    origin,
                    domain: Some(&self.domain),
                    tracked: true,
                    metadata: TagMetadata::default(),
                    lease: Some(&lease),
                },
                (&lease.tags).into_iter().map(Tag::as_str),
            )
        };
        self.telemetry.resolved_new_context_total().increment(1);
        Some(Context { inner })
    }

    /// Evicts all cached contexts that have no other strong owners.
    pub fn evict_idle_for_budget(&self) -> usize {
        self.context_cache
            .as_ref()
            .map_or(0, ContextCache::evict_idle_for_budget)
    }

    /// Resolves the given context.
    ///
    /// If the context hasn't yet been resolved, the name and tags are interned and a new context is created and
    /// stored. Otherwise, the existing context is returned. If an origin tags resolver is configured, and origin info
    /// is available, any enriched tags will be added to the context.
    ///
    /// `None` may be returned if the interner is full and outside allocations are disallowed. See
    /// `allow_heap_allocations` for more information.
    pub fn resolve<N, I, T>(&mut self, name: N, tags: I, maybe_origin: Option<RawOrigin<'_>>) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        // Try and resolve our origin tags from the provided origin information, if any.
        let origin_tags = self.tags_resolver.resolve_origin_tags(maybe_origin);

        self.resolve_inner(name, tags, origin_tags)
    }

    /// Resolves the given context using the provided origin tags.
    ///
    /// If the context hasn't yet been resolved, the name and tags are interned and a new context is created and
    /// stored. Otherwise, the existing context is returned. The provided origin tags are used to enrich the context.
    ///
    /// `None` may be returned if the interner is full and outside allocations are disallowed. See
    /// `allow_heap_allocations` for more information.
    ///
    /// ## Origin tags resolver mismatch
    ///
    /// When passing in origin tags, they will be inherently tied to a specific `OriginTagsResolver`, which may
    /// differ from the configured origin tags resolver in this context resolver. This means that the context that's
    /// generated and cached may not be reused in the future if an attempt is made to resolve it using the raw origin
    /// information instead.
    ///
    /// This method is intended primarily to allow for resolving contexts in a consistent way while _reusing_ the origin
    /// tags from another context, such as when remapping the name and/or instrumented tags of a given metric, while
    /// maintaining its origin association.
    pub fn resolve_with_origin_tags<N, I, T>(
        &mut self, name: N, tags: I, origin_tags: impl Into<SharedTagSet>,
    ) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        self.resolve_inner(name, tags, origin_tags.into())
    }

    /// Resolves the given context using the provided host and origin tags.
    pub fn resolve_with_host_and_origin_tags<N, H, I, T>(
        &mut self, name: N, host: H, tags: I, origin_tags: impl Into<SharedTagSet>,
    ) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        H: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        self.resolve_inner_with_host(name, Some(host), tags, origin_tags.into())
    }

    /// Resolves the given context using the provided optional host and origin tags.
    pub fn resolve_with_optional_host_and_origin_tags<N, H, I, T>(
        &mut self, name: N, host: Option<H>, tags: I, origin_tags: impl Into<SharedTagSet>,
    ) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        H: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        self.resolve_inner_with_host(name, host, tags, origin_tags.into())
    }

    /// Resolves the given context with an explicit host dimension.
    ///
    /// The host participates in context identity but is not part of the visible tag set.
    pub fn resolve_with_host<N, H, I, T>(
        &mut self, name: N, host: H, tags: I, maybe_origin: Option<RawOrigin<'_>>,
    ) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        H: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        self.resolve_with_optional_host(name, Some(host), tags, maybe_origin)
    }

    /// Resolves the given context with an optional host dimension.
    pub fn resolve_with_optional_host<N, H, I, T>(
        &mut self, name: N, host: Option<H>, tags: I, maybe_origin: Option<RawOrigin<'_>>,
    ) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        H: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        let origin_tags = self.tags_resolver.resolve_origin_tags(maybe_origin);

        self.resolve_inner_with_host(name, host, tags, origin_tags)
    }

    fn resolve_inner<N, I, T>(&mut self, name: N, tags: I, origin_tags: SharedTagSet) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        self.resolve_inner_with_host(name, None::<&str>, tags, origin_tags)
    }

    fn resolve_inner_with_host<N, H, I, T>(
        &mut self, name: N, host: Option<H>, tags: I, origin_tags: SharedTagSet,
    ) -> Option<Context>
    where
        N: AsRef<str> + CheapMetaString,
        H: AsRef<str> + CheapMetaString,
        I: IntoIterator<Item = T> + Clone,
        T: AsRef<str> + CheapMetaString,
    {
        let keys = self.create_context_key_with_host(&name, host.as_ref(), tags.clone(), &origin_tags);
        let context_key = keys.context;
        let create = || self.create_context(keys, name, host, tags, origin_tags);

        // Fast path to avoid looking up the context in the cache if caching is disabled.
        let Some(cache) = &self.context_cache else {
            let context = create()?;

            debug!(?context_key, ?context, "Resolved new non-cached context.");
            return Some(context);
        };

        let (context, existing) = cache.get_or_insert_with(keys.cache, create)?;
        if existing {
            self.telemetry.resolved_existing_context_total().increment(1);
        } else {
            debug!(?context_key, ?context, "Resolved new context.");
        }
        Some(context)
    }
}

impl Clone for ContextResolver {
    fn clone(&self) -> Self {
        Self {
            telemetry: self.telemetry.clone(),
            interner: self.interner.clone(),
            domain: Arc::clone(&self.domain),
            use_packed_strings: self.use_packed_strings,
            context_cache: self.context_cache.clone(),
            hash_seen_buffer: PrehashedHashSet::with_capacity_and_hasher(
                SEEN_HASHSET_INITIAL_CAPACITY,
                NoopU64BuildHasher,
            ),
            allow_heap_allocations: self.allow_heap_allocations,
            tags_resolver: self.tags_resolver.clone(),
            _drivers: self._drivers.clone(),
        }
    }
}

async fn drive_telemetry(
    interner: GenericMapInterner, domain: Arc<Domain>, use_packed_strings: bool, telemetry: Telemetry,
    shutdown: ShutdownHandle,
) {
    pin!(shutdown);

    loop {
        select! {
            _ = &mut shutdown => break,
            _ = sleep(Duration::from_secs(1)) => {}
        }

        let (entries, len_bytes) = if use_packed_strings {
            (domain.symbols.len(), domain.symbols.len_bytes())
        } else {
            (interner.len(), interner.len_bytes())
        };
        telemetry.interner_entries().set(entries as f64);
        telemetry.interner_len_bytes().set(len_bytes as f64);
    }
}

/// A builder for a tag resolver.
pub struct TagsResolverBuilder {
    name: String,
    caching_enabled: bool,
    cached_tagset_limit: Option<NonZeroUsize>,
    idle_tagset_expiration: Option<Duration>,
    allow_heap_allocations: Option<bool>,
    origin_tags_resolver: Option<Arc<dyn OriginTagsResolver>>,
    telemetry_enabled: bool,
    interner: GenericMapInterner,
}

impl TagsResolverBuilder {
    /// Creates a new [`TagsResolverBuilder`] with the given name and interner.
    pub fn new<S: Into<String>>(name: S, interner: GenericMapInterner) -> Result<Self, GenericError> {
        let name = name.into();
        if name.is_empty() {
            return Err(generic_error!("resolver name must not be empty"));
        }

        Ok(Self {
            name,
            caching_enabled: true,
            cached_tagset_limit: None,
            idle_tagset_expiration: None,
            allow_heap_allocations: None,
            origin_tags_resolver: None,
            telemetry_enabled: true,
            interner,
        })
    }

    /// Sets the interner to use for this resolver.
    ///
    /// This is used when we want to use a separate internet for tagsets, different from the one used for contexts.
    ///
    /// Defaults to using the interner passed to the builder.
    pub fn with_interner(mut self, interner: GenericMapInterner) -> Self {
        self.interner = interner;
        self
    }

    /// Sets whether or not to enable caching of resolved tag sets.
    ///
    /// [`TagsResolver`] provides two main benefits: consistent behavior for resolving tag sets (interning, origin
    /// tags, etc), and the caching of those resolved tag sets to speed up future resolutions. However, caching tag
    /// sets means that we pay a memory cost for the cache itself, even if the tag sets aren't ever reused or are seen
    /// infrequently. While expiration can help free up cache capacity, it can't help recover the memory used by the
    /// underlying cache data structure once they have expanded to hold the tag sets.
    ///
    /// Disabling caching allows normal resolving to take place without the overhead of caching the tag sets. This can
    /// lead to lower average memory usage, as tag sets will only live as long as they're needed, but it will reduce
    /// memory determinism as memory will be allocated for every resolved tag set (minus interned strings), which means
    /// that resolving the same tag set ten times in a row will result in ten separate allocations, and so on.
    ///
    /// Defaults to caching enabled.
    pub fn without_caching(mut self) -> Self {
        self.caching_enabled = false;
        self.idle_tagset_expiration = None;
        self
    }

    /// Sets the limit on the number of cached tagsets.
    ///
    /// This is the maximum number of resolved tag sets that can be cached at any given time. This limit doesn't affect
    /// the total number of tag sets that can be _alive_ at any given time, which is dependent on the interner capacity
    /// and whether or not heap allocations are allowed.
    ///
    /// Caching tag sets is beneficial when the same tag set is resolved frequently, and it's generally worth
    /// allowing for higher limits on cached tag sets when heap allocations are allowed, as this can better amortize the
    /// cost of those heap allocations.
    ///
    /// If value is zero, caching will be disabled, and no tag sets will be cached. This is equivalent to calling
    /// `without_caching`.
    ///
    /// Defaults to 500,000.
    pub fn with_cached_tagsets_limit(mut self, limit: usize) -> Self {
        match NonZeroUsize::new(limit) {
            Some(limit) => {
                self.cached_tagset_limit = Some(limit);
                self
            }
            None => self.without_caching(),
        }
    }

    /// Sets the time before tag sets are considered "idle" and eligible for expiration.
    ///
    /// This controls how long a tag set will be kept in the cache after its last access or creation time. This value is
    /// a lower bound, as tag sets eligible for expiration may not be expired immediately. Tag sets may still be removed
    /// prior to their natural expiration time if the cache is full and evictions are required to make room for a new
    /// context.
    ///
    /// Defaults to no expiration.
    pub fn with_idle_tagsets_expiration(mut self, time_to_idle: Duration) -> Self {
        self.idle_tagset_expiration = Some(time_to_idle);
        self
    }

    /// Sets whether or not to allow heap allocations when interning strings.
    ///
    /// In cases where the interner is full, this setting determines whether or not we refuse to resolve a context, or
    /// if we allow it be resolved by allocating strings on the heap. When heap allocations are enabled, the amount of
    /// memory that can be used by the interner is effectively unlimited, as contexts that can't be interned will be
    /// simply spill to the heap instead of being limited in any way.
    ///
    /// Defaults to `true`.
    pub fn with_heap_allocations(mut self, allow: bool) -> Self {
        self.allow_heap_allocations = Some(allow);
        self
    }

    /// Sets the origin tags resolver to use when building a context.
    ///
    /// In some cases, metrics, events, and service checks may have enriched tags based on their origin -- the
    /// application/host/container/etc that emitted the metric -- which has to be considered when building the context
    /// itself. As this can be expensive, it's useful to split the logic of actually grabbing the enriched tags based
    /// on the available origin info into a separate phase, and implementation, that can run separately from the
    /// initial hash-based approach of checking if a context has already been resolved.
    ///
    /// When set, any origin information provided will be considered during hashing when looking up a context, and any
    /// enriched tags attached to the detected origin will be accessible from the context.
    ///
    /// Defaults to unset.
    pub fn with_origin_tags_resolver(mut self, resolver: Option<Arc<dyn OriginTagsResolver>>) -> Self {
        self.origin_tags_resolver = resolver;
        self
    }

    /// Sets whether or not to enable telemetry for this resolver.
    ///
    /// Reporting the telemetry of the resolver requires running an asynchronous task to override adding additional
    /// overhead in the hot path of resolving contexts. In some cases, it may be cumbersome to always create the
    /// resolver in an asynchronous context so that the telemetry task can be spawned. This method allows disabling
    /// telemetry reporting in those cases.
    ///
    /// Defaults to telemetry enabled.
    pub fn without_telemetry(mut self) -> Self {
        self.telemetry_enabled = false;
        self
    }

    /// Builds a [`TagsResolver`] from the current configuration.
    pub fn build(self) -> TagsResolver {
        let cached_tagsets_limit = self
            .cached_tagset_limit
            .unwrap_or(DEFAULT_CONTEXT_RESOLVER_CACHED_CONTEXTS_LIMIT);

        let allow_heap_allocations = self.allow_heap_allocations.unwrap_or(true);

        let telemetry = Telemetry::new(self.name.clone());
        telemetry
            .interner_capacity_bytes()
            .set(self.interner.capacity_bytes() as f64);

        let tagset_cache = CacheBuilder::from_identifier(format!("{}/tagsets", self.name))
            .expect("cache identifier cannot possibly be empty")
            .with_capacity(cached_tagsets_limit)
            .with_time_to_idle(self.idle_tagset_expiration)
            .with_hasher::<NoopU64BuildHasher>()
            .with_telemetry(self.telemetry_enabled)
            .build();

        TagsResolver {
            telemetry,
            interner: self.interner,
            caching_enabled: self.caching_enabled,
            tagset_cache,
            origin_tags_resolver: self.origin_tags_resolver,
            allow_heap_allocations,
        }
    }

    /// Configures a [`TagsResolverBuilder`] that's suitable for tests.
    ///
    /// This configures the builder with the following defaults:
    ///
    /// - resolver name of "noop"
    /// - unlimited cache capacity
    /// - no-op interner (all strings are heap-allocated)
    /// - heap allocations allowed
    /// - telemetry disabled
    ///
    /// This is generally only useful for testing purposes, and is exposed publicly in order to be used in cross-crate
    /// testing scenarios.
    pub fn for_tests() -> Self {
        TagsResolverBuilder::new("noop", GenericMapInterner::new(NonZeroUsize::new(1).expect("not zero")))
            .expect("resolver name not empty")
            .with_cached_tagsets_limit(usize::MAX)
            .with_heap_allocations(true)
            .without_telemetry()
    }
}

/// A resolver for tags.
pub struct TagsResolver {
    telemetry: Telemetry,
    interner: GenericMapInterner,
    caching_enabled: bool,
    tagset_cache: TagSetCache,
    origin_tags_resolver: Option<Arc<dyn OriginTagsResolver>>,
    allow_heap_allocations: bool,
}

impl TagsResolver {
    fn intern<S>(&self, s: S) -> Option<MetaString>
    where
        S: AsRef<str> + CheapMetaString,
    {
        // Try to cheaply clone the string, and if that fails, try to intern it. If that fails, then we fall back to
        // allocating it on the heap if we allow it.
        s.try_cheap_clone()
            .or_else(|| self.interner.try_intern(s.as_ref()).map(MetaString::from))
            .or_else(|| {
                self.allow_heap_allocations.then(|| {
                    // Heap spill: with `allow_context_heap_allocations` true (the default), a full interner silently
                    // falls back to the heap, so the bounded-memory guarantee no longer holds. Anchor that this path is
                    // reached so the unbounded-growth behavior is observable.
                    saluki_antithesis::sometimes!(
                        true,
                        "tag string interner spilled to the heap (unbounded under default config)"
                    );
                    self.telemetry.intern_fallback_total().increment(1);
                    MetaString::from(s.as_ref())
                })
            })
    }

    /// Creates a new tag set from the given tags.
    ///
    /// This interns each tag, and then returns a shared tag set. It doesn't cache the tag set.
    ///
    /// Returns `None` if the interner is full and heap allocations are not allowed.
    pub fn create_tag_set<I, T>(&self, tags: I) -> Option<SharedTagSet>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<str> + CheapMetaString,
    {
        let mut tag_set = TagSet::default();
        for tag in tags {
            let tag = self.intern(tag)?;
            tag_set.insert_tag(tag);
        }

        self.telemetry.resolved_new_tagset_total().increment(1);

        Some(tag_set.into_shared())
    }

    /// Resolves the origin tags for the given origin.
    ///
    /// This will return the origin tags for the given origin, or an empty tag set if no origin tags resolver is set.
    pub fn resolve_origin_tags(&self, maybe_origin: Option<RawOrigin<'_>>) -> SharedTagSet {
        self.origin_tags_resolver
            .as_ref()
            .and_then(|resolver| maybe_origin.map(|origin| resolver.resolve_origin_tags(origin)))
            .unwrap_or_default()
    }

    fn get_tag_set(&self, key: TagSetKey) -> Option<SharedTagSet> {
        self.tagset_cache.get(&key)
    }

    fn insert_tag_set(&self, key: TagSetKey, tag_set: SharedTagSet) {
        self.tagset_cache.insert(key, tag_set);
    }
}

impl Clone for TagsResolver {
    fn clone(&self) -> Self {
        Self {
            telemetry: self.telemetry.clone(),
            interner: self.interner.clone(),
            caching_enabled: self.caching_enabled,
            tagset_cache: self.tagset_cache.clone(),
            origin_tags_resolver: self.origin_tags_resolver.clone(),
            allow_heap_allocations: self.allow_heap_allocations,
        }
    }
}

#[cfg(test)]
mod tests {
    use metrics::{SharedString, Unit};
    use metrics_util::{
        debugging::{DebugValue, DebuggingRecorder},
        CompositeKey,
    };
    use saluki_common::hash::hash_single_fast;

    use super::*;
    use crate::data_model::tags::Tag;

    fn get_gauge_value(metrics: &[(CompositeKey, Option<Unit>, Option<SharedString>, DebugValue)], key: &str) -> f64 {
        metrics
            .iter()
            .find(|(k, _, _, _)| k.key().name() == key)
            .map(|(_, _, _, value)| match value {
                DebugValue::Gauge(value) => value.into_inner(),
                other => panic!("expected a gauge, got: {:?}", other),
            })
            .unwrap_or_else(|| panic!("no metric found with key: {}", key))
    }

    /// Finds the first node named `name` with a depth-first search.
    fn find<'a>(node: &'a runtime::NodeSnapshot, name: &str) -> Option<&'a runtime::NodeSnapshot> {
        if node.name == name {
            return Some(node);
        }
        node.children.iter().find_map(|child| find(child, name))
    }

    /// Returns the direct child of `node` named `name`.
    fn child<'a>(node: &'a runtime::NodeSnapshot, name: &str) -> Option<&'a runtime::NodeSnapshot> {
        node.children.iter().find(|child| child.name == name)
    }

    /// Runs `owner` as the only worker of a test supervisor.
    ///
    /// Returns a handle to the supervision tree, the sender that stops the supervisor, and the task of the supervisor.
    fn run_owner(
        owner: runtime::ChildSpecification<runtime::WorkerSpec>,
    ) -> (
        runtime::SupervisionTreeHandle,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<Result<(), runtime::SupervisorError>>,
    ) {
        let mut supervisor = runtime::Supervisor::new("resolver-test").expect("valid name");
        let tree = supervisor.tree_handle();
        supervisor.add_worker(owner);

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let run = tokio::spawn(async move { supervisor.run_with_shutdown(shutdown_rx).await });
        (tree, shutdown_tx, run)
    }

    async fn stop(
        shutdown_tx: tokio::sync::oneshot::Sender<()>,
        run: tokio::task::JoinHandle<Result<(), runtime::SupervisorError>>,
    ) {
        shutdown_tx.send(()).expect("supervisor should be running");
        let result = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("supervisor should stop")
            .expect("supervisor task should not panic");
        assert!(result.is_ok(), "every task should have stopped on its own: {result:?}");
    }

    #[tokio::test]
    async fn background_tasks_run_beneath_the_resolver_and_stop_with_its_last_copy() {
        use crate::test_support::wait_until;

        let (drop_first_tx, drop_first_rx) = tokio::sync::oneshot::channel::<()>();
        let (drop_last_tx, drop_last_rx) = tokio::sync::oneshot::channel::<()>();

        let (tree, shutdown_tx, run) = run_owner(
            runtime::worker_with_shutdown("owner", move |shutdown| async move {
                // The resolver builds its own tags resolver, because none is supplied.
                let resolver = ContextResolverBuilder::from_name("test")
                    .expect("valid name")
                    .with_idle_context_expiration(Duration::from_secs(60))
                    .build();
                let copy = resolver.clone();

                let _ = drop_first_rx.await;
                drop(resolver);
                let _ = drop_last_rx.await;
                drop(copy);
                shutdown.await;
            })
            .build(),
        );

        // The telemetry task of the resolver runs in the scope of the resolver, and so do the scopes of the two caches
        // that the resolver built.
        wait_until("the tasks of the resolver run beneath it", || {
            let root = tree.snapshot().root;
            find(&root, "context_resolver_test").is_some_and(|resolver| {
                child(resolver, "telemetry").is_some()
                    && child(resolver, "cache_test/contexts").is_some_and(|cache| child(cache, "expiration").is_some())
                    && child(resolver, "cache_test/tags/tagsets").is_some()
            })
        })
        .await;

        // Every copy of the resolver shares its scope. Thus, the scope stays while one copy remains.
        drop_first_tx.send(()).expect("owner should be waiting");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            find(&tree.snapshot().root, "context_resolver_test").is_some(),
            "the scope of the resolver must stay while a copy of the resolver exists"
        );

        drop_last_tx.send(()).expect("owner should be waiting");
        wait_until("dropping the last copy stops the tasks of the resolver", || {
            find(&tree.snapshot().root, "context_resolver_test").is_none()
        })
        .await;

        stop(shutdown_tx, run).await;
    }

    #[tokio::test]
    async fn a_supplied_tags_resolver_keeps_its_tasks_where_it_was_built() {
        use crate::test_support::wait_until;

        let (tree, shutdown_tx, run) = run_owner(
            runtime::worker_with_shutdown("owner", |shutdown| async move {
                let interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
                let tags_resolver = TagsResolverBuilder::new("shared", interner)
                    .expect("valid name")
                    .build();
                let _resolver = ContextResolverBuilder::from_name("test")
                    .expect("valid name")
                    .with_tags_resolver(Some(tags_resolver))
                    .build();
                shutdown.await;
            })
            .build(),
        );

        // The owner built the tags resolver, and other resolvers can share it. Thus, its cache stays below the owner, and
        // the context resolver holds only its own cache.
        wait_until("each cache runs below the value that built it", || {
            let root = tree.snapshot().root;
            let Some(owner) = find(&root, "owner") else {
                return false;
            };
            child(owner, "cache_shared/tagsets").is_some()
                && child(owner, "context_resolver_test").is_some_and(|resolver| {
                    child(resolver, "cache_test/contexts").is_some() && find(resolver, "cache_shared/tagsets").is_none()
                })
        })
        .await;

        stop(shutdown_tx, run).await;
    }

    struct DummyOriginTagsResolver;

    impl OriginTagsResolver for DummyOriginTagsResolver {
        fn resolve_origin_tags(&self, origin: RawOrigin<'_>) -> SharedTagSet {
            let origin_key = hash_single_fast(origin);

            let mut tags = TagSet::default();
            tags.insert_tag(format!("origin_key:{}", origin_key));
            tags.into_shared()
        }
    }

    #[test]
    fn basic() {
        let mut resolver = ContextResolverBuilder::for_tests().build();

        // Create two distinct contexts with the same name but different tags:
        let name = "metric_name";
        let tags1: [&str; 0] = [];
        let tags2 = ["tag1"];

        assert_ne!(&tags1[..], &tags2[..]);

        let context1 = resolver
            .resolve(name, &tags1[..], None)
            .expect("should not fail to resolve");
        let context2 = resolver
            .resolve(name, &tags2[..], None)
            .expect("should not fail to resolve");

        // The contexts should not be equal to each other, and should have distinct underlying pointers to the shared
        // context state:
        assert_ne!(context1, context2);
        assert!(!context1.ptr_eq(&context2));

        // If we create the context references again, we _should_ get back the same contexts as before:
        let context1_redo = resolver
            .resolve(name, &tags1[..], None)
            .expect("should not fail to resolve");
        let context2_redo = resolver
            .resolve(name, &tags2[..], None)
            .expect("should not fail to resolve");

        assert_ne!(context1_redo, context2_redo);
        assert_eq!(context1, context1_redo);
        assert_eq!(context2, context2_redo);
        assert!(context1.ptr_eq(&context1_redo));
        assert!(context2.ptr_eq(&context2_redo));
    }

    #[test]
    fn tag_order() {
        let mut resolver = ContextResolverBuilder::for_tests().build();

        // Create two distinct contexts with the same name and tags, but with the tags in a different order:
        let name = "metric_name";
        let tags1 = ["tag1", "tag2"];
        let tags2 = ["tag2", "tag1"];

        assert_ne!(&tags1[..], &tags2[..]);

        let context1 = resolver
            .resolve(name, &tags1[..], None)
            .expect("should not fail to resolve");
        let context2 = resolver
            .resolve(name, &tags2[..], None)
            .expect("should not fail to resolve");

        // The contexts should be equal to each other, and should have the same underlying pointer to the shared context
        // state:
        assert_eq!(context1, context2);
        assert!(context1.ptr_eq(&context2));
    }

    #[test]
    fn host_affects_identity_but_not_visible_tags() {
        let mut resolver = ContextResolverBuilder::for_tests().build();

        let context1 = resolver
            .resolve_with_host("metric_name", "host-a", &[] as &[&str], None)
            .expect("should not fail to resolve");
        let context2 = resolver
            .resolve_with_host("metric_name", "host-b", &[] as &[&str], None)
            .expect("should not fail to resolve");
        let context1_redo = resolver
            .resolve_with_host("metric_name", "host-a", &[] as &[&str], None)
            .expect("should not fail to resolve");

        assert_ne!(context1, context2);
        assert_eq!(context1, context1_redo);
        assert!(context1.ptr_eq(&context1_redo));
        assert_eq!(context1.host(), Some("host-a"));
        assert_eq!(context2.host(), Some("host-b"));
        assert!(context1.tags().is_empty());
        assert!(context2.tags().is_empty());

        let mut uncached_resolver = ContextResolverBuilder::for_tests().without_caching().build();
        let uncached1 = uncached_resolver
            .resolve_with_host("metric_name", "host-a", &[] as &[&str], None)
            .expect("should not fail to resolve");
        let uncached2 = uncached_resolver
            .resolve_with_host("metric_name", "host-b", &[] as &[&str], None)
            .expect("should not fail to resolve");

        assert_ne!(uncached1, uncached2);
        assert!(!uncached1.ptr_eq(&uncached2));
    }

    #[test]
    fn host_survives_rewrites() {
        let mut resolver = ContextResolverBuilder::for_tests().build();

        let context1 = resolver
            .resolve_with_host("metric_name", "host-a", &["env:prod"][..], None)
            .expect("should not fail to resolve");
        let context2 = resolver
            .resolve_with_host("metric_name", "host-b", &["env:prod"][..], None)
            .expect("should not fail to resolve");

        assert_ne!(context1, context2);
        let service_tag_set = TagSet::from_iter([Tag::from("service:api")]);
        assert_ne!(context1.with_name("renamed"), context2.with_name("renamed"));
        assert_ne!(
            context1.with_tags(service_tag_set.clone()),
            context2.with_tags(service_tag_set)
        );

        let mut context1_filtered = context1.clone();
        let mut context2_filtered = context2.clone();
        let mut state1 = crate::data_model::event::metric::context::TagSetMutViewState::new();
        let mut state2 = crate::data_model::event::metric::context::TagSetMutViewState::new();
        {
            let mut view = context1_filtered.tags_mut_view(&mut state1);
            view.retain_tags(|_| false);
            view.finish();
        }
        {
            let mut view = context2_filtered.tags_mut_view(&mut state2);
            view.retain_tags(|_| false);
            view.finish();
        }

        assert_ne!(context1_filtered, context2_filtered);
        assert!(context1_filtered.tags().is_empty());
        assert!(context2_filtered.tags().is_empty());
        assert_eq!(context1_filtered.host(), Some("host-a"));
        assert_eq!(context2_filtered.host(), Some("host-b"));
    }

    #[test]
    fn active_contexts() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        // Create our resolver and then create a context, which will have its metrics attached to our local recorder:
        let context = metrics::with_local_recorder(&recorder, || {
            let mut resolver = ContextResolverBuilder::for_tests().build();
            resolver
                .resolve("name", &["tag"][..], None)
                .expect("should not fail to resolve")
        });

        // We should be able to see that the active context count is one, representing the context we created:
        let metrics_before = snapshotter.snapshot().into_vec();
        let active_contexts = get_gauge_value(&metrics_before, Telemetry::active_contexts_name());
        assert_eq!(active_contexts, 1.0);

        // Now drop the context, and observe the active context count is negative one, representing the context we dropped:
        drop(context);
        let metrics_after = snapshotter.snapshot().into_vec();
        let active_contexts = get_gauge_value(&metrics_after, Telemetry::active_contexts_name());
        assert_eq!(active_contexts, -1.0);
    }

    #[test]
    fn unique_context_rewrite_preserves_active_context_count() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let mut context = metrics::with_local_recorder(&recorder, || {
            let mut resolver = ContextResolverBuilder::for_tests().without_caching().build();
            resolver.resolve("name", &["tag"][..], None).unwrap()
        });
        let active_contexts = || get_gauge_value(&snapshotter.snapshot().into_vec(), Telemetry::active_contexts_name());
        assert_eq!(active_contexts(), 1.0);

        context.mutate_tags(|tags| tags.insert_tag("added:yes"));
        assert_eq!(context.tags().get_single_tag("added"), Some("added:yes"));
        // Each snapshot reports the gauge change since the preceding snapshot.
        assert_eq!(active_contexts(), 0.0);

        drop(context);
        assert_eq!(active_contexts(), -1.0);
    }

    #[test]
    fn duplicate_tags() {
        let mut resolver = ContextResolverBuilder::for_tests().build();

        // Two contexts with the same name, but each with a different set of duplicate tags:
        let name = "metric_name";
        let tags1 = ["tag1"];
        let tags1_duplicated = ["tag1", "tag1"];
        let tags2 = ["tag2"];
        let tags2_duplicated = ["tag2", "tag2"];

        let context1 = resolver
            .resolve(name, &tags1[..], None)
            .expect("should not fail to resolve");
        let context1_duplicated = resolver
            .resolve(name, &tags1_duplicated[..], None)
            .expect("should not fail to resolve");
        let context2 = resolver
            .resolve(name, &tags2[..], None)
            .expect("should not fail to resolve");
        let context2_duplicated = resolver
            .resolve(name, &tags2_duplicated[..], None)
            .expect("should not fail to resolve");

        // Each non-duplicated/duplicated context pair should be equal to one another:
        assert_eq!(context1, context1_duplicated);
        assert_eq!(context2, context2_duplicated);

        // Each pair should not be equal to the other pair, however.
        //
        // What we're asserting here is that, if we didn't handle duplicate tags correctly, the XOR hashing of [tag1,
        // tag1] and [tag2, tag2] would result in the same hash value, since the second duplicate hash of tag1/tag2
        // would cancel out the first... and thus all that would be left is the hash of the name itself, which is the
        // same in this test. This would lead to the contexts being equal, which is obviously wrong.
        //
        // If we're handling duplicates properly, then the resulting context hashes _shouldn't_ be equal.
        assert_ne!(context1, context2);
        assert_ne!(context1_duplicated, context2_duplicated);
        assert_ne!(context1, context2_duplicated);
        assert_ne!(context2, context1_duplicated);
    }

    #[test]
    fn differing_origins_with_without_resolver() {
        // Create a regular context resolver, without any origin tags resolver, which should result in contexts being
        // the same so long as the name and tags are the same, disregarding any difference in origin information:
        let mut resolver = ContextResolverBuilder::for_tests().build();

        let name = "metric_name";
        let tags = ["tag1"];
        let mut origin1 = RawOrigin::default();
        origin1.set_local_data("container1");
        let mut origin2 = RawOrigin::default();
        origin2.set_local_data("container2");

        let context1 = resolver
            .resolve(name, &tags[..], Some(origin1.clone()))
            .expect("should not fail to resolve");
        let context2 = resolver
            .resolve(name, &tags[..], Some(origin2.clone()))
            .expect("should not fail to resolve");

        assert_eq!(context1, context2);

        let tags_resolver = TagsResolverBuilder::for_tests()
            .with_origin_tags_resolver(Some(Arc::new(DummyOriginTagsResolver)))
            .build();
        // Now build a context resolver with an origin tags resolver that trivially returns the hash of the origin info
        // as a tag, which should result in differeing sets of origin tags between the two origins, thus no longer
        // comparing as equal:
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_tags_resolver(Some(tags_resolver))
            .build();

        let context1 = resolver
            .resolve(name, &tags[..], Some(origin1))
            .expect("should not fail to resolve");
        let context2 = resolver
            .resolve(name, &tags[..], Some(origin2))
            .expect("should not fail to resolve");

        assert_ne!(context1, context2);
    }

    #[test]
    fn caching_disabled() {
        let tags_resolver = TagsResolverBuilder::for_tests()
            .with_origin_tags_resolver(Some(Arc::new(DummyOriginTagsResolver)))
            .build();
        let mut resolver = ContextResolverBuilder::for_tests()
            .without_caching()
            .with_tags_resolver(Some(tags_resolver))
            .build();

        let name = "metric_name";
        let tags = ["tag1"];
        let mut origin1 = RawOrigin::default();
        origin1.set_local_data("container1");

        // Create a context with caching disabled, and verify that the context is not cached:
        let context1 = resolver
            .resolve(name, &tags[..], Some(origin1.clone()))
            .expect("should not fail to resolve");
        assert!(resolver.context_cache.is_none());

        // Create a second context with the same name and tags, and verify that it is not cached:
        let context2 = resolver
            .resolve(name, &tags[..], Some(origin1))
            .expect("should not fail to resolve");

        // The contexts should be equal to each other, but the underlying `Arc` pointers should be different since
        // they're two distinct contexts in terms of not being cached:
        assert_eq!(context1, context2);
        assert!(!context1.ptr_eq(&context2));
    }

    #[test]
    fn packed_contexts_respect_the_strict_tag_quota() {
        let tags = ["env:prod", "service:more-than-23-bytes-long"];
        for limit in [0, 1] {
            for allow_heap in [false, true] {
                let tags_resolver = TagsResolverBuilder::for_tests()
                    .with_cached_tagsets_limit(0)
                    .with_heap_allocations(allow_heap)
                    .build();
                let mut resolver = ContextResolverBuilder::for_tests()
                    .with_cached_contexts_limit(limit)
                    .with_tags_resolver(Some(tags_resolver))
                    .with_heap_allocations(allow_heap)
                    .build();

                let context = resolver.resolve("metric", tags, None);
                if allow_heap {
                    let context = context.unwrap();
                    assert!(tags.iter().all(|tag| context.tags().has_tag(tag)));
                } else {
                    assert!(context.is_none());
                    let context = resolver.resolve("metric", [tags[0]], None).unwrap();
                    assert!(context.tags().has_tag(tags[0]));
                }
            }
        }
    }

    #[test]
    fn strict_rewrite_releases_replaced_name() {
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_interner_capacity_bytes(NonZeroUsize::new(48).unwrap())
            .with_heap_allocations(false)
            .without_caching()
            .build();
        let initial = resolver
            .resolve("metric.strict.extra-long.name-a", ["tag"], None)
            .unwrap();
        assert!(resolver
            .resolve("metric.strict.extra-long.name-b", ["tag"], None)
            .is_none());
        let rewritten = initial.with_name("renamed");
        drop(initial);
        assert!(resolver
            .resolve("metric.strict.extra-long.name-b", ["tag"], None)
            .is_some());
        assert_eq!(rewritten.name(), "renamed");
    }

    #[test]
    fn cheaply_cloneable_name_and_tags() {
        const BIG_TAG_ONE: &str = "long-tag-that-cannot-be-inlined-just-to-be-doubly-sure-on-top-of-being-static";
        const BIG_TAG_TWO: &str = "another-long-boye-that-we-are-also-sure-wont-be-inlined-and-we-stand-on-that";

        // Create a context resolver with a proper string interner configured:
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_interner_capacity_bytes(NonZeroUsize::new(1024).expect("not zero"))
            .build();

        // Create our context with cheaply cloneable tags, aka static strings:
        let name = MetaString::from_static("long-metric-name-that-shouldnt-be-inlined-and-should-end-up-interned");
        let tags = [
            MetaString::from_static(BIG_TAG_ONE),
            MetaString::from_static(BIG_TAG_TWO),
        ];
        assert!(tags[0].is_cheaply_cloneable());
        assert!(tags[1].is_cheaply_cloneable());

        // Make sure the interner is empty before we resolve the context, and that it's empty afterwards, since we
        // should be able to cheaply clone both the metric name and both tags:
        assert_eq!(resolver.interner.len(), 0);
        assert_eq!(resolver.interner.len_bytes(), 0);

        let context = resolver
            .resolve(&name, &tags[..], None)
            .expect("should not fail to resolve");
        assert_eq!(resolver.interner.len(), 0);
        assert_eq!(resolver.interner.len_bytes(), 0);

        // And just a sanity check that we have the expected name and tags in the context:
        assert_eq!(context.name(), name.as_ref());

        let context_tags = context.tags();
        assert_eq!(context_tags.len(), 2);
        assert!(context_tags.has_tag(&tags[0]));
        assert!(context_tags.has_tag(&tags[1]));
    }

    #[test]
    fn resolved_contexts_keep_the_tags_of_their_caller() {
        // The origin gives both callers the same tag, and only the second caller also sends it. They share one series,
        // but each one must get back the tags that it sent.
        let mut resolver = ContextResolverBuilder::for_tests().build();
        let origin_tags = || TagSet::from(Tag::from_static("cluster:a"));
        let mut resolve = |tags: &[&str]| {
            resolver
                .resolve_with_origin_tags("metric", tags, origin_tags())
                .expect("should not fail to resolve")
        };

        let untagged = resolve(&[]);
        let tagged = resolve(&["cluster:a"]);
        assert!(untagged.tags().is_empty());
        assert!(tagged.tags().has_tag("cluster:a"));
        assert_eq!(untagged, tagged);
    }
}
