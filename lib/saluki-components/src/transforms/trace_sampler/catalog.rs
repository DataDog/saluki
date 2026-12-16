//! Service key catalog for reverse-mapping service signatures to hashes.
//!
//! This module provides an LRU cache that maps `ServiceSignature` (service name + env)
//! to their computed `Signature` hashes. This allows efficient lookup of sampling rates
//! by service when building the rates-by-service response.
use lru_slab::LruSlab;
use saluki_common::collections::FastHashMap;
use stringtheory::MetaString;
use tracing::warn;

use super::signature::{ServiceSignature, Signature};

/// Maximum number of entries in the catalog before eviction.
pub(super) const MAX_CATALOG_ENTRIES: usize = 5000;
/// Initial size of our LRU cache, will grow as needed.
const INITIAL_SIZE: usize = 1024;

/// Entry in the LRU catalog linking a service signature to its hash.
#[derive(Clone)]
struct CatalogEntry {
    key: ServiceSignature,
    sig: Signature,
}

/// LRU cache mapping service signatures to their computed hashes.
///
/// The catalog maintains a bounded cache of service signatures, evicting
/// the least recently used entries when the capacity is exceeded.
pub(super) struct ServiceKeyCatalog {
    /// Map from ServiceSignature to slot token in the LRU slab.
    items: FastHashMap<ServiceSignature, u32>,
    /// LRU list of entries (front = most recently used).
    entries: LruSlab<CatalogEntry>,
    /// Maximum number of entries before eviction.
    max_entries: usize,
}

impl ServiceKeyCatalog {
    /// Creates a new ServiceKeyCatalog with a custom maximum entries limit.
    ///
    /// If `max_entries` is 0, uses the default of 5000.
    pub fn with_max_entries(max_entries: usize) -> Self {
        let max = if max_entries == 0 {
            MAX_CATALOG_ENTRIES
        } else {
            max_entries
        };
        let prealloc = max.min(INITIAL_SIZE) as u32;
        Self {
            items: FastHashMap::with_capacity_and_hasher(INITIAL_SIZE, Default::default()),
            entries: LruSlab::with_capacity(prealloc),
            max_entries: max,
        }
    }

    /// Registers a service signature and returns its hash.
    ///
    /// If the signature already exists, moves it to the front (most recently used)
    /// and returns the cached hash. Otherwise, computes the hash, stores the entry,
    /// and evicts the least recently used entry if at capacity.
    pub fn register(&mut self, svc_sig: ServiceSignature) -> Signature {
        // Check if signature already exists
        if let Some(&slot) = self.items.get(&svc_sig) {
            // Move to front (most recently used) and return cached hash.
            let sig = self.entries.get_mut(slot).sig;
            return sig;
        }

        // New signature - compute hash
        let hash = svc_sig.hash();
        let entry = CatalogEntry {
            key: svc_sig.clone(),
            sig: hash,
        };

        // Add to front
        let slot = self.entries.insert(entry);
        self.items.insert(svc_sig, slot);

        // Evict if over capacity
        if self.entries.len() as usize > self.max_entries {
            if let Some(slot) = self.entries.lru() {
                let evicted = self.entries.remove(slot);
                self.items.remove(&evicted.key);
                warn!(
                    max_entries = self.max_entries,
                    evicted_service = %evicted.key,
                    "Service-rates catalog exceeded capacity, dropping oldest entry"
                );
            }
        }

        hash
    }

    /// Drops every service whose signature has no rate left in `rates`.
    ///
    /// The trace-agent does this as it lists the rates; this catalog does it as a separate step, before
    /// [`rates_by_service`][Self::rates_by_service].
    pub fn remove_unrated(&mut self, rates: &FastHashMap<Signature, f64>) {
        let entries = &mut self.entries;
        self.items.retain(|_, &mut slot| {
            let rated = rates.contains_key(&entries.peek(slot).sig);
            if !rated {
                entries.remove(slot);
            }
            rated
        });
    }

    /// Returns the rate of every cataloged service that has one in `rates`, as the trace-agent does.
    ///
    /// A service in the agent's environment is also given under an empty environment, and the default rate under the
    /// empty service and environment.
    pub fn rates_by_service(
        &self, agent_env: &str, rates: &FastHashMap<Signature, f64>, default_rate: f64,
    ) -> FastHashMap<ServiceSignature, f64> {
        let mut by_service = FastHashMap::with_capacity_and_hasher(self.items.len() + 1, Default::default());
        for (key, &slot) in &self.items {
            let Some(&rate) = rates.get(&self.entries.peek(slot).sig) else {
                continue;
            };
            if key.env() == agent_env {
                by_service.insert(ServiceSignature::new(key.name().clone(), MetaString::empty()), rate);
            }
            by_service.insert(key.clone(), rate);
        }
        by_service.insert(ServiceSignature::default(), default_rate);
        by_service
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_contains(catalog: &ServiceKeyCatalog, expected: &FastHashMap<ServiceSignature, Signature>) {
        assert_eq!(catalog.items.len(), expected.len(), "too many items in map");
        assert_eq!(
            catalog.entries.len() as usize,
            expected.len(),
            "too many elements in list",
        );

        for (key, slot) in &catalog.items {
            let entry = catalog.entries.peek(*slot);
            assert_eq!(&entry.key, key, "list element in map incorrect for key");
            let expected_sig = expected
                .get(key)
                .unwrap_or_else(|| panic!("foreign item in map: {}", key));
            assert_eq!(&entry.sig, expected_sig, "invalid value in list at key {}", key);
        }

        for (key, expected_sig) in expected {
            let slot = catalog
                .items
                .get(key)
                .unwrap_or_else(|| panic!("missing item in map: {}", key));
            let entry = catalog.entries.peek(*slot);
            assert_eq!(&entry.sig, expected_sig, "invalid value in map at key {}", key);
        }
    }

    #[test]
    fn test_new_service_lookup() {
        let catalog = ServiceKeyCatalog::with_max_entries(0);
        assert!(catalog.items.is_empty());
        assert_eq!(catalog.entries.len(), 0);
        assert_eq!(catalog.max_entries, MAX_CATALOG_ENTRIES);
    }

    #[test]
    fn test_service_key_catalog_register() {
        let mut catalog = ServiceKeyCatalog::with_max_entries(0);

        let sig1 = ServiceSignature::new("service1", "testEnv");
        let hash1 = catalog.register(sig1.clone());
        let mut expected = FastHashMap::default();
        expected.insert(sig1.clone(), hash1);
        catalog_contains(&catalog, &expected);

        let sig2 = ServiceSignature::new("service2", "testEnv");
        let hash2 = catalog.register(sig2.clone());
        expected.insert(sig2, hash2);
        catalog_contains(&catalog, &expected);
    }

    #[test]
    fn test_service_key_catalog_lru_size() {
        let mut catalog = ServiceKeyCatalog::with_max_entries(3);

        let _ = catalog.register(ServiceSignature::new("service1", "env1"));
        let sig2 = catalog.register(ServiceSignature::new("service2", "env2"));
        let sig3 = catalog.register(ServiceSignature::new("service3", "env3"));
        let sig4 = catalog.register(ServiceSignature::new("service4", "env4"));

        let mut expected = FastHashMap::default();
        expected.insert(ServiceSignature::new("service2", "env2"), sig2);
        expected.insert(ServiceSignature::new("service3", "env3"), sig3);
        expected.insert(ServiceSignature::new("service4", "env4"), sig4);
        catalog_contains(&catalog, &expected);

        let sig5 = catalog.register(ServiceSignature::new("service5", "env5"));
        expected.clear();
        expected.insert(ServiceSignature::new("service3", "env3"), sig3);
        expected.insert(ServiceSignature::new("service4", "env4"), sig4);
        expected.insert(ServiceSignature::new("service5", "env5"), sig5);
        catalog_contains(&catalog, &expected);
    }

    #[test]
    fn rates_by_service_lists_rated_services() {
        let mut catalog = ServiceKeyCatalog::with_max_entries(0);
        let sig1 = catalog.register(ServiceSignature::new("service1", "testEnv"));
        let sig2 = catalog.register(ServiceSignature::new("service2", "testEnv"));
        let mut rates = FastHashMap::default();
        rates.insert(sig1, 0.3);
        rates.insert(sig2, 0.7);
        let expected = |entries: &[(&str, &str, f64)]| -> FastHashMap<ServiceSignature, f64> {
            entries
                .iter()
                .map(|(name, env, rate)| (ServiceSignature::new(*name, *env), *rate))
                .collect()
        };

        assert_eq!(
            catalog.rates_by_service("testEnv", &rates, 0.2),
            expected(&[
                ("service1", "testEnv", 0.3),
                ("service1", "", 0.3),
                ("service2", "testEnv", 0.7),
                ("service2", "", 0.7),
                ("", "", 0.2),
            ])
        );
        assert_eq!(
            catalog.rates_by_service("", &rates, 0.2),
            expected(&[
                ("service1", "testEnv", 0.3),
                ("service2", "testEnv", 0.7),
                ("", "", 0.2)
            ])
        );

        rates.remove(&sig1);
        catalog.remove_unrated(&rates);
        assert_eq!(
            catalog.rates_by_service("", &rates, 0.2),
            expected(&[("service2", "testEnv", 0.7), ("", "", 0.2)])
        );
        assert_eq!(catalog.items.len(), 1, "a service without a rate leaves the catalog");
        assert_eq!(catalog.entries.len(), 1);

        rates.remove(&sig2);
        catalog.remove_unrated(&rates);
        assert_eq!(catalog.rates_by_service("", &rates, 0.2), expected(&[("", "", 0.2)]));
        assert!(catalog.items.is_empty());
    }

    #[test]
    fn test_service_key_catalog_lru_move() {
        let mut catalog = ServiceKeyCatalog::with_max_entries(3);

        let sig1 = catalog.register(ServiceSignature::new("service1", "env1"));
        let _ = catalog.register(ServiceSignature::new("service2", "env2"));
        let sig3 = catalog.register(ServiceSignature::new("service3", "env3"));
        catalog.register(ServiceSignature::new("service1", "env1"));
        let sig4 = catalog.register(ServiceSignature::new("service4", "env4"));

        let mut expected = FastHashMap::default();
        expected.insert(ServiceSignature::new("service1", "env1"), sig1);
        expected.insert(ServiceSignature::new("service3", "env3"), sig3);
        expected.insert(ServiceSignature::new("service4", "env4"), sig4);
        catalog_contains(&catalog, &expected);
    }
}
