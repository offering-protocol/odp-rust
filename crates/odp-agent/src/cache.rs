use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use sha2::{Digest, Sha256};

/// SDK-generated lookup identity. Its derivation is not a public storage format.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CacheKey([u8; 32]);

impl CacheKey {
    pub(crate) fn from_digest(digest: Sha256) -> Self {
        Self(digest.finalize().into())
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Opaque partition derived from a non-secret label for an access context.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CachePartition([u8; 32]);

impl CachePartition {
    pub(crate) fn from_label(label: &[u8]) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"odp-cache-partition\0");
        digest.update(label);
        Self(digest.finalize().into())
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// The kind of representation the SDK is retrieving, independent of its URL and verb.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum CacheResource {
    ActionRequestSchema,
    AttributeSchema,
    Collection,
    CollectionContinuation,
    CollectionList,
    CollectionSearch,
    FilterDefinitions,
    Offering,
    OfferingContinuation,
    OfferingList,
    OfferingSearch,
    OpenApiDocument,
    ServiceDocument,
    SortDefinitions,
}

impl CacheResource {
    pub(crate) const fn key_tag(self) -> &'static [u8] {
        match self {
            Self::ActionRequestSchema => b"action-request-schema",
            Self::AttributeSchema => b"attribute-schema",
            Self::Collection => b"collection",
            Self::CollectionContinuation => b"collection-continuation",
            Self::CollectionList => b"collection-list",
            Self::CollectionSearch => b"collection-search",
            Self::FilterDefinitions => b"filter-definitions",
            Self::Offering => b"offering",
            Self::OfferingContinuation => b"offering-continuation",
            Self::OfferingList => b"offering-list",
            Self::OfferingSearch => b"offering-search",
            Self::OpenApiDocument => b"openapi-document",
            Self::ServiceDocument => b"service-document",
            Self::SortDefinitions => b"sort-definitions",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CacheScope {
    Anonymous,
    Isolated(CachePartition),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheRequest {
    pub key: CacheKey,
    pub resource: CacheResource,
    pub scope: CacheScope,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheRecord {
    pub body: Vec<u8>,
    pub etag: Option<String>,
    pub expires_at: SystemTime,
    pub final_url: String,
    pub last_modified: Option<String>,
    pub status: u16,
    pub stored_at: SystemTime,
}

/// An adapter that skips a resource class returns a miss and accepts writes as no-ops.
/// The Agent, not the adapter, evaluates HTTP freshness and revalidates stale entries.
#[async_trait]
pub trait Cache: Send + Sync {
    async fn delete(&self, request: &CacheRequest) -> Result<(), String>;
    async fn get(&self, request: &CacheRequest) -> Result<Option<CacheRecord>, String>;
    async fn set(&self, request: &CacheRequest, record: CacheRecord) -> Result<(), String>;
}

const DEFAULT_CAPACITY: usize = 256;

/// An in-memory cache bounded by entry count, so a long-lived Agent cannot grow without limit.
/// When it is full the least recently stored record makes room for the new one.
pub struct MemoryCache {
    capacity: usize,
    records: RwLock<BTreeMap<CacheKey, CacheRecord>>,
}

impl Default for MemoryCache {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }
}

impl MemoryCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A cache holding at most `capacity` records. A capacity of zero keeps nothing.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            records: RwLock::new(BTreeMap::new()),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records
            .read()
            .map(|records| records.len())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl Cache for MemoryCache {
    async fn delete(&self, request: &CacheRequest) -> Result<(), String> {
        self.records
            .write()
            .map_err(|_| "memory cache lock is poisoned".to_owned())?
            .remove(&request.key);
        Ok(())
    }

    async fn get(&self, request: &CacheRequest) -> Result<Option<CacheRecord>, String> {
        Ok(self
            .records
            .read()
            .map_err(|_| "memory cache lock is poisoned".to_owned())?
            .get(&request.key)
            .cloned())
    }

    async fn set(&self, request: &CacheRequest, record: CacheRecord) -> Result<(), String> {
        let key = request.key;
        let mut records = self
            .records
            .write()
            .map_err(|_| "memory cache lock is poisoned".to_owned())?;
        if self.capacity == 0 {
            return Ok(());
        }
        if !records.contains_key(&key) && records.len() >= self.capacity {
            // Capacity is at least one here, so evicting just enough always leaves room.
            let mut by_age = records
                .iter()
                .map(|(key, value)| (value.stored_at, *key))
                .collect::<Vec<_>>();
            by_age.sort();
            for (_, name) in by_age.into_iter().take(records.len() + 1 - self.capacity) {
                records.remove(&name);
            }
        }
        records.insert(key, record);
        Ok(())
    }
}

/// CCH-02: the freshness an Agent assumes when a response supplies none.
///
/// CCH-03 makes each resource class independently configurable, so every class the draft names has
/// its own field rather than borrowing a neighbour's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheFallbacks {
    /// Filter and Sort Definitions.
    pub capabilities: Duration,
    pub collection: Duration,
    pub offering: Duration,
    /// Attribute Schema documents.
    pub schema: Duration,
    /// Search responses, which describe one request and are not reused for the next.
    pub search: Duration,
    pub service_document: Duration,
}

impl Default for CacheFallbacks {
    fn default() -> Self {
        Self {
            capabilities: Duration::from_secs(60 * 60),
            collection: Duration::from_secs(60 * 60),
            offering: Duration::from_secs(5 * 60),
            schema: Duration::from_secs(24 * 60 * 60),
            search: Duration::ZERO,
            service_document: Duration::from_secs(4 * 60 * 60),
        }
    }
}

pub(crate) fn default_cache() -> Arc<dyn Cache> {
    Arc::new(MemoryCache::new())
}
