use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, SystemTime},
};

use odp_core::{
    Collection, CollectionSearchRequest, Offering, OfferingPage, OfferingSearchRequest, Operation,
    Page, ParseError, RefinementGroup, Representation, ServiceDocument, build_operation_url,
    derive_service_origin, normalize_agent_response, parse_agent_collection, parse_agent_offering,
    parse_agent_offering_search_response, parse_agent_service_document, parse_page,
    parse_problem_response, resolve_continuation,
};
use odp_directory::{ExchangeError, HttpRequest, ReqwestTransport, Transport, TransportError};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::{
    Cache, CacheFallbacks, CacheKey, CachePartition, CacheRecord, CacheRequest, CacheResource,
    CacheScope, RefinementDetails, SecureTransport, default_cache,
};

const MEDIA_TYPE: &str = "application/odp+json";
const PROBLEM_MEDIA_TYPE: &str = "application/problem+json";
const MAX_DOCUMENT_BYTES: usize = 65_536;
const MAX_RESOURCE_BYTES: usize = 524_288;
/// ERR-21: a Problem Details response is read far more tightly than a successful one.
const MAX_PROBLEM_BYTES: usize = 16_384;
const MAX_REDIRECTS: usize = 5;
const MAX_TRAVERSAL_ITEMS: usize = 10_000;
const MAX_TRAVERSAL_PAGES: usize = 16;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OfferingSearchResult {
    pub items: Vec<Offering>,
    pub refinements: Vec<RefinementGroup>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OfferingSearchDetails {
    pub page: OfferingPage<Offering>,
    pub refinements: RefinementDetails,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraversalOptions {
    pub max_items: usize,
    pub max_pages: usize,
}

impl Default for TraversalOptions {
    fn default() -> Self {
        Self {
            max_items: MAX_TRAVERSAL_ITEMS,
            max_pages: MAX_TRAVERSAL_PAGES,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Inspection {
    pub document: ServiceDocument,
    pub final_url: String,
    pub freshness: Freshness,
    pub requested_url: String,
    pub service_origin: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freshness {
    Fetched,
    Fresh,
    Revalidated,
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("ODP response exceeds its byte limit of {limit} bytes")]
    ResponseTooLarge { limit: usize },
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error("invalid Agent request: {0}")]
    InvalidRequest(String),
    #[error("invalid ODP response: {0}")]
    InvalidResponse(String),
    #[error("ODP cache failed: {0}")]
    Cache(String),
    #[error("ODP Directory failed: {0}")]
    Directory(String),
    #[error("ODP Service does not advertise {0:?}")]
    UnsupportedOperation(Operation),
    #[error("ODP request failed with HTTP {status}: {message}")]
    Request { message: String, status: u16 },
}

impl From<ExchangeError> for AgentError {
    fn from(error: ExchangeError) -> Self {
        match error {
            ExchangeError::BodyRead { status, .. } | ExchangeError::TooLarge { status, .. }
                if status >= 400 =>
            {
                Self::Request {
                    status,
                    message: format!("ODP request returned HTTP {status}"),
                }
            }
            ExchangeError::TooLarge { limit, .. } => Self::ResponseTooLarge { limit },
            ExchangeError::Transport(error) | ExchangeError::BodyRead { source: error, .. } => {
                Self::Transport(error)
            }
        }
    }
}

#[derive(Clone)]
pub struct ServiceClient {
    reads: odp_directory::ReadBudget,
    accept_language: Option<String>,
    cache: Arc<dyn Cache>,
    cache_fallbacks: CacheFallbacks,
    cache_scope: CacheScope,
    service_origin: String,
    supporting_transport: Arc<dyn Transport>,
    transport: Arc<dyn Transport>,
}

impl ServiceClient {
    pub fn with_read_retry_policy(mut self, policy: odp_directory::ReadRetryPolicy) -> Self {
        self.reads = odp_directory::ReadBudget::new(policy);
        self
    }
    pub(crate) fn in_operation(mut self, parent: &odp_directory::ReadBudget) -> Self {
        self.reads = parent.branch(&self.reads);
        self
    }
    pub(crate) fn for_read(&self) -> Self {
        Self {
            reads: self.reads.scoped(),
            ..self.clone()
        }
    }

    /// A client that reaches public destinations only (SEC-08).
    pub fn new(service_url: &str) -> Result<Self, AgentError> {
        Self::with_transport(
            service_url,
            Arc::new(SecureTransport::new(Arc::new(ReqwestTransport::new()?))),
        )
    }

    /// A client that also accepts a Service on loopback, for local development.
    ///
    /// The relaxation reaches loopback and nothing else: a name resolving anywhere else in a
    /// private network is still refused.
    pub fn for_local_development(service_url: &str) -> Result<Self, AgentError> {
        let transport: Arc<dyn Transport> = Arc::new(SecureTransport::for_local_development(
            Arc::new(ReqwestTransport::new()?),
        ));
        let mut client = Self::with_transport(service_url, transport.clone())?;
        client.supporting_transport = transport;
        Ok(client)
    }

    /// A client over a caller-supplied transport. The caller owns its destination policy: a
    /// transport that reaches the network should be wrapped in [`SecureTransport`].
    pub fn with_transport(
        service_url: &str,
        transport: Arc<dyn Transport>,
    ) -> Result<Self, AgentError> {
        let mut partition = [0_u8; 32];
        getrandom::fill(&mut partition)
            .map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        let supporting_transport: Arc<dyn Transport> =
            Arc::new(SecureTransport::new(Arc::new(ReqwestTransport::new()?)));
        Ok(Self {
            reads: Default::default(),
            accept_language: None,
            cache: default_cache(),
            cache_fallbacks: CacheFallbacks::default(),
            cache_scope: CacheScope::Isolated(CachePartition::from_label(&partition)),
            service_origin: derive_service_origin(service_url)
                .map_err(|error| AgentError::InvalidRequest(error.to_string()))?,
            supporting_transport,
            transport,
        })
    }

    pub fn with_accept_language(mut self, language: impl Into<String>) -> Self {
        self.accept_language = Some(language.into());
        self
    }

    /// Share entries with other anonymous clients. Both transports must be credential-free.
    pub fn with_anonymous_cache_scope(mut self) -> Self {
        self.cache_scope = CacheScope::Anonymous;
        self
    }

    pub fn with_cache(mut self, cache: Arc<dyn Cache>) -> Self {
        self.cache = cache;
        self
    }

    pub fn with_cache_fallbacks(mut self, fallbacks: CacheFallbacks) -> Self {
        self.cache_fallbacks = fallbacks;
        self
    }

    /// Share entries only with clients using the same access context.
    /// The label must be non-secret; do not pass credentials or authorization headers.
    pub fn with_cache_partition(mut self, partition: impl Into<String>) -> Self {
        self.cache_scope =
            CacheScope::Isolated(CachePartition::from_label(partition.into().as_bytes()));
        self
    }

    pub fn with_supporting_transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.supporting_transport = transport;
        self
    }

    pub async fn inspect(&self) -> Result<Inspection, AgentError> {
        let requested_url = format!("{}/.well-known/odp", self.service_origin);
        let target = Url::parse(&requested_url)
            .map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        let response = self
            .request_cached(
                "GET",
                target,
                Vec::new(),
                MAX_DOCUMENT_BYTES,
                CachePolicy::new(
                    CacheResource::ServiceDocument,
                    self.cache_fallbacks.service_document,
                ),
                validate_service_document_bytes,
            )
            .await?;
        let document = parse_agent_service_document(&response.body)?;
        Ok(Inspection {
            document,
            final_url: response.final_url,
            freshness: response.freshness,
            requested_url,
            service_origin: self.service_origin.clone(),
        })
    }

    pub async fn list_collections(
        &self,
        representation: Representation,
        limit: usize,
    ) -> Result<Page<Collection>, AgentError> {
        let page = self
            .get_collection_page(Operation::ListCollections, representation, limit)
            .await?;
        validate_collections(page)
    }

    pub async fn get_collection(&self, id: &str) -> Result<Collection, AgentError> {
        let data = self
            .get_resource(Operation::GetCollection, id, Representation::Full)
            .await?;
        Ok(parse_agent_collection(&data)?)
    }

    pub async fn search_collections(
        &self,
        request: &CollectionSearchRequest,
        representation: Representation,
    ) -> Result<Page<Collection>, AgentError> {
        let read = self.for_read();
        let inspection = read.require_operation(Operation::SearchCollections).await?;
        let data = read
            .post_search(
                &inspection,
                Operation::SearchCollections,
                serde_json::to_vec(request)
                    .map_err(|error| AgentError::InvalidRequest(error.to_string()))?,
                representation,
            )
            .await?;
        validate_collections(parse_agent_collection_page(&data)?)
    }

    pub async fn list_offerings(
        &self,
        representation: Representation,
        limit: usize,
    ) -> Result<OfferingPage<Offering>, AgentError> {
        self.get_offering_page(Operation::ListOfferings, None, representation, limit)
            .await
    }

    pub async fn list_collection_offerings(
        &self,
        collection_id: &str,
        representation: Representation,
        limit: usize,
    ) -> Result<OfferingPage<Offering>, AgentError> {
        self.get_offering_page(
            Operation::ListCollectionOfferings,
            Some(collection_id),
            representation,
            limit,
        )
        .await
    }

    pub async fn get_offering(&self, id: &str) -> Result<Offering, AgentError> {
        let data = self
            .get_resource(Operation::GetOffering, id, Representation::Full)
            .await?;
        Ok(parse_agent_offering(&data)?)
    }

    pub async fn search_offerings(
        &self,
        request: &OfferingSearchRequest,
        representation: Representation,
    ) -> Result<OfferingPage<Offering>, AgentError> {
        Ok(self
            .search_offerings_details(request, representation)
            .await?
            .page)
    }

    pub async fn search_offerings_details(
        &self,
        request: &OfferingSearchRequest,
        representation: Representation,
    ) -> Result<OfferingSearchDetails, AgentError> {
        if request.query.is_empty() && request.filters.is_empty() {
            if request.include_descendants
                || !request.sort.is_empty()
                || !request.refinements.is_empty()
            {
                return Err(AgentError::InvalidRequest(
                    "Search modifiers require a query or filters".into(),
                ));
            }
            let page = if request.collection_id.is_empty() {
                self.list_offerings(representation, request.limit).await
            } else {
                self.list_collection_offerings(
                    &request.collection_id,
                    representation,
                    request.limit,
                )
                .await
            }?;
            return Ok(OfferingSearchDetails {
                page,
                refinements: RefinementDetails::default(),
            });
        }
        let mut normalized;
        let request = if request.odp_version.is_empty() {
            normalized = request.clone();
            normalized.odp_version = odp_core::VERSION.into();
            &normalized
        } else {
            request
        };
        let body =
            serde_json::to_vec(request).map_err(|e| AgentError::InvalidRequest(e.to_string()))?;
        let parsed = odp_core::parse_offering_search_request(&body)
            .map_err(|e| AgentError::InvalidRequest(e.to_string()))?;
        let read = self.for_read();
        let inspection = read.require_operation(Operation::SearchOfferings).await?;
        let catalog = read.validate_selection(&inspection, &parsed).await?;
        let data = read
            .post_search(
                &inspection,
                Operation::SearchOfferings,
                body,
                representation,
            )
            .await?;
        let mut page = parse_agent_offering_search_response(&data)?;
        let refinements = catalog.normalize_refinements(&parsed.refinements, &mut page.refinements);
        Ok(OfferingSearchDetails { page, refinements })
    }

    pub async fn continue_collections(&self, next: &str) -> Result<Page<Collection>, AgentError> {
        self.continue_collections_with(next, Duration::ZERO).await
    }

    async fn continue_collections_with(
        &self,
        next: &str,
        fallback: Duration,
    ) -> Result<Page<Collection>, AgentError> {
        let target = resolve_continuation(next, &self.service_origin)
            .map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        let response = self
            .request_cached(
                "GET",
                target,
                Vec::new(),
                MAX_RESOURCE_BYTES,
                CachePolicy::new(CacheResource::CollectionContinuation, fallback),
                validate_collection_page_bytes,
            )
            .await?;
        validate_collections(parse_agent_collection_page(&response.body)?)
    }

    pub async fn continue_offerings(
        &self,
        next: &str,
    ) -> Result<OfferingPage<Offering>, AgentError> {
        self.continue_offerings_with(next, Duration::ZERO).await
    }

    async fn continue_offerings_with(
        &self,
        next: &str,
        fallback: Duration,
    ) -> Result<OfferingPage<Offering>, AgentError> {
        let target = resolve_continuation(next, &self.service_origin)
            .map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        let response = self
            .request_cached(
                "GET",
                target,
                Vec::new(),
                MAX_RESOURCE_BYTES,
                CachePolicy::new(CacheResource::OfferingContinuation, fallback),
                validate_offering_page_bytes,
            )
            .await?;
        Ok(parse_agent_offering_search_response(&response.body)?)
    }

    pub async fn list_all_collections(
        &self,
        representation: Representation,
        limit: usize,
        options: TraversalOptions,
    ) -> Result<Vec<Collection>, AgentError> {
        let read = self.for_read();
        let mut page = read.list_collections(representation, limit).await?;
        read.collect_collections(&mut page, options, read.cache_fallbacks.collection)
            .await
    }

    pub async fn list_all_offerings(
        &self,
        representation: Representation,
        limit: usize,
        options: TraversalOptions,
    ) -> Result<Vec<Offering>, AgentError> {
        let mut result = OfferingSearchResult::default();
        self.collect_offerings(None, representation, limit, options, &mut result, None)
            .await?;
        Ok(result.items)
    }

    pub async fn search_all_offerings(
        &self,
        request: &OfferingSearchRequest,
        representation: Representation,
        options: TraversalOptions,
    ) -> Result<Vec<Offering>, AgentError> {
        Ok(self
            .search_all_offerings_with_refinements(request, representation, options)
            .await?
            .items)
    }

    pub async fn search_all_offerings_with_refinements(
        &self,
        request: &OfferingSearchRequest,
        representation: Representation,
        options: TraversalOptions,
    ) -> Result<OfferingSearchResult, AgentError> {
        let mut result = OfferingSearchResult::default();
        self.collect_offerings(Some(request), representation, 0, options, &mut result, None)
            .await?;
        Ok(result)
    }

    async fn collect_collections(
        &self,
        page: &mut Page<Collection>,
        options: TraversalOptions,
        fallback: Duration,
    ) -> Result<Vec<Collection>, AgentError> {
        let (maximum_items, maximum_pages) = traversal_bounds(options)?;
        let mut result = Vec::new();
        for page_number in 0..maximum_pages {
            result.extend(page.items.drain(..).take(maximum_items - result.len()));
            if result.len() == maximum_items || page.next.is_empty() {
                return Ok(result);
            }
            if page_number + 1 < maximum_pages {
                *page = self.continue_collections_with(&page.next, fallback).await?;
            }
        }
        Ok(result)
    }

    pub(crate) async fn collect_offerings(
        &self,
        search: Option<&OfferingSearchRequest>,
        representation: Representation,
        limit: usize,
        options: TraversalOptions,
        result: &mut OfferingSearchResult,
        federated: Option<&mut RefinementDetails>,
    ) -> Result<(), AgentError> {
        let read = self.for_read();
        let is_federated = federated.is_some();
        let (mut page, fallback) = if let Some(request) = search {
            let OfferingSearchDetails {
                mut page,
                refinements,
            } = read
                .search_offerings_details(request, representation)
                .await?;
            if let Some(details) = federated {
                *details = refinements;
            }
            result.refinements = std::mem::take(&mut page.refinements);
            (
                page,
                if request.query.is_empty() && request.filters.is_empty() {
                    read.cache_fallbacks.offering
                } else {
                    read.cache_fallbacks.search
                },
            )
        } else {
            (
                read.list_offerings(representation, limit).await?,
                read.cache_fallbacks.offering,
            )
        };
        let (maximum_items, maximum_pages) = traversal_bounds(options)?;
        for page_number in 0..maximum_pages {
            result.items.extend(
                page.items
                    .drain(..)
                    .take(maximum_items - result.items.len()),
            );
            if result.items.len() == maximum_items || page.next.is_empty() {
                return Ok(());
            }
            if page_number + 1 < maximum_pages {
                page = read.continue_offerings_with(&page.next, fallback).await?;
                if is_federated && !page.refinements.is_empty() {
                    return Err(AgentError::InvalidResponse(
                        "Offering continuation must omit refinements".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    async fn get_collection_page(
        &self,
        operation: Operation,
        representation: Representation,
        limit: usize,
    ) -> Result<Page<Collection>, AgentError> {
        let data = self
            .get_page_bytes(operation, None, representation, limit)
            .await?;
        Ok(parse_page(&normalize_agent_response(
            &data,
            "collection-page",
        )?)?)
    }

    async fn get_offering_page(
        &self,
        operation: Operation,
        id: Option<&str>,
        representation: Representation,
        limit: usize,
    ) -> Result<OfferingPage<Offering>, AgentError> {
        let data = self
            .get_page_bytes(operation, id, representation, limit)
            .await?;
        Ok(parse_agent_offering_search_response(&data)?)
    }

    async fn get_page_bytes(
        &self,
        operation: Operation,
        id: Option<&str>,
        representation: Representation,
        limit: usize,
    ) -> Result<Vec<u8>, AgentError> {
        let read = self.for_read();
        let inspection = read.require_operation(operation).await?;
        let mut target = build_operation_url(
            &inspection.document.http.endpoint_base,
            operation,
            &read.service_origin,
            id,
        )
        .map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        target
            .query_pairs_mut()
            .append_pair("representation", representation_name(representation));
        if limit != 0 {
            target
                .query_pairs_mut()
                .append_pair("limit", &limit.to_string());
        }
        let (resource, fallback) = match operation {
            Operation::GetCollection => {
                (CacheResource::Collection, read.cache_fallbacks.collection)
            }
            Operation::ListCollections => (
                CacheResource::CollectionList,
                read.cache_fallbacks.collection,
            ),
            Operation::GetOffering => (CacheResource::Offering, read.cache_fallbacks.offering),
            Operation::ListOfferings | Operation::ListCollectionOfferings => {
                (CacheResource::OfferingList, read.cache_fallbacks.offering)
            }
            _ => {
                return Err(AgentError::InvalidRequest(
                    "ODP operation does not read a catalog resource or list".to_owned(),
                ));
            }
        };
        let validator = response_validator(operation);
        Ok(read
            .request_cached(
                "GET",
                target,
                Vec::new(),
                MAX_RESOURCE_BYTES,
                CachePolicy::new(resource, fallback),
                validator,
            )
            .await?
            .body)
    }

    async fn get_resource(
        &self,
        operation: Operation,
        id: &str,
        representation: Representation,
    ) -> Result<Vec<u8>, AgentError> {
        self.get_page_bytes(operation, Some(id), representation, 0)
            .await
    }

    async fn post_search(
        &self,
        inspection: &Inspection,
        operation: Operation,
        body: Vec<u8>,
        representation: Representation,
    ) -> Result<Vec<u8>, AgentError> {
        let mut target = build_operation_url(
            &inspection.document.http.endpoint_base,
            operation,
            &self.service_origin,
            None,
        )
        .map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        target
            .query_pairs_mut()
            .append_pair("representation", representation_name(representation));
        let resource = match operation {
            Operation::SearchCollections => CacheResource::CollectionSearch,
            Operation::SearchOfferings => CacheResource::OfferingSearch,
            _ => {
                return Err(AgentError::InvalidRequest(
                    "ODP operation is not a search".to_owned(),
                ));
            }
        };
        let validator = response_validator(operation);
        Ok(self
            .request_cached(
                "POST",
                target,
                body,
                MAX_RESOURCE_BYTES,
                CachePolicy::new(resource, self.cache_fallbacks.search),
                validator,
            )
            .await?
            .body)
    }

    async fn require_operation(&self, operation: Operation) -> Result<Inspection, AgentError> {
        let inspection = self.inspect().await?;
        if inspection
            .document
            .operations
            .iter()
            .any(|descriptor| descriptor.name == operation)
        {
            Ok(inspection)
        } else {
            Err(AgentError::UnsupportedOperation(operation))
        }
    }

    async fn request_cached(
        &self,
        method: &str,
        target: Url,
        body: Vec<u8>,
        maximum_bytes: usize,
        policy: CachePolicy,
        validate: fn(&[u8]) -> Result<(), AgentError>,
    ) -> Result<Response, AgentError> {
        let cache_request = self.cache_request(
            policy,
            method,
            target.as_str(),
            &body,
            self.accept_language.as_deref().unwrap_or_default(),
        );
        let fallback = policy.fallback;
        let request_origin = derive_service_origin(target.as_str())
            .map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        let cached = self
            .cache
            .get(&cache_request)
            .await
            .map_err(AgentError::Cache)?;
        let now = SystemTime::now();
        if let Some(record) = &cached {
            if now < record.expires_at {
                return Ok(Response {
                    body: record.body.clone(),
                    final_url: record.final_url.clone(),
                    freshness: Freshness::Fresh,
                });
            }
        }
        let mut chain = RedirectChain::new(cache_request, cached, now);
        let raw = self
            .request_raw(
                method,
                target,
                body,
                &mut chain,
                &request_origin,
                maximum_bytes,
            )
            .await?;
        if raw.status == 304 {
            let Some(record) = chain.revalidated_record() else {
                return Err(AgentError::InvalidResponse(
                    "ODP response returned 304 without a cached representation".to_owned(),
                ));
            };
            let record = self
                .revalidate(
                    &cache_request,
                    record,
                    &raw.headers,
                    fallback,
                    now,
                    chain.expiry,
                )
                .await?;
            return Ok(Response {
                body: record.body,
                final_url: record.final_url,
                freshness: Freshness::Revalidated,
            });
        }
        let response = consume(raw, maximum_bytes)?;
        validate(&response.body)?;
        if !chain.storable || !cacheable(method, &response.headers, fallback, cache_request.scope) {
            self.cache
                .delete(&cache_request)
                .await
                .map_err(AgentError::Cache)?;
        } else {
            self.cache
                .set(
                    &cache_request,
                    CacheRecord {
                        body: response.body.clone(),
                        etag: chain.validator(&response.headers, "etag"),
                        expires_at: chain.bounded(expiration(
                            &response.headers,
                            fallback,
                            now,
                            cache_request.scope,
                        )),
                        final_url: response.final_url.clone(),
                        last_modified: chain.validator(&response.headers, "last-modified"),
                        status: response.status,
                        stored_at: now,
                    },
                )
                .await
                .map_err(AgentError::Cache)?;
        }
        Ok(Response {
            body: response.body,
            final_url: response.final_url,
            freshness: Freshness::Fetched,
        })
    }

    async fn request_raw(
        &self,
        mut method: &str,
        mut target: Url,
        mut body: Vec<u8>,
        chain: &mut RedirectChain,
        redirect_origin: &str,
        maximum_bytes: usize,
    ) -> Result<RawResponse, AgentError> {
        let budget = self.reads.scoped();
        let mut redirect = 0_usize;
        loop {
            let mut headers = BTreeMap::from([("accept".to_owned(), MEDIA_TYPE.to_owned())]);
            if let Some(language) = &self.accept_language {
                headers.insert("accept-language".to_owned(), language.clone());
            }
            if !body.is_empty() {
                headers.insert("content-type".to_owned(), MEDIA_TYPE.to_owned());
            }
            chain.prepare(method, &target, &mut headers);
            let request = HttpRequest {
                body: body.clone(),
                headers,
                method: method.to_owned(),
                url: target.to_string(),
            };
            let response = budget
                .send(|| {
                    self.transport
                        .send_limited_classified(request.clone(), maximum_bytes)
                })
                .await?;
            if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                if redirect == MAX_REDIRECTS {
                    return Err(AgentError::InvalidResponse(
                        "ODP response exceeded five redirects".to_owned(),
                    ));
                }
                let location = response.headers.get("location").ok_or_else(|| {
                    AgentError::InvalidResponse("ODP redirect omitted Location".to_owned())
                })?;
                let next = target
                    .join(location)
                    .map_err(|error| AgentError::InvalidResponse(error.to_string()))?;
                if derive_service_origin(next.as_str()).ok().as_deref() != Some(redirect_origin) {
                    return Err(AgentError::InvalidResponse(
                        "ODP redirect changed Service origin".to_owned(),
                    ));
                }
                if response.status == 303
                    || (matches!(response.status, 301 | 302) && method == "POST")
                {
                    method = "GET";
                    body.clear();
                }
                chain.follow(self.cache.as_ref(), &response.headers).await?;
                target = next;
                redirect += 1;
                continue;
            }
            return Ok(RawResponse {
                body: response.body,
                final_url: target.to_string(),
                headers: response.headers,
                status: response.status,
            });
        }
    }

    fn cache_request(
        &self,
        policy: CachePolicy,
        method: &str,
        target: &str,
        body: &[u8],
        variant: &str,
    ) -> CacheRequest {
        let mut digest = Sha256::new();
        digest.update(b"odp-cache-key-v2\0");
        match self.cache_scope {
            CacheScope::Anonymous => digest.update([0]),
            CacheScope::Isolated(partition) => {
                digest.update([1]);
                digest.update(partition.as_bytes());
            }
        }
        for part in [
            policy.resource.key_tag(),
            method.as_bytes(),
            target.as_bytes(),
            variant.as_bytes(),
            body,
        ] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part);
        }
        digest.update(policy.fallback.as_nanos().to_be_bytes());
        CacheRequest {
            key: CacheKey::from_digest(digest),
            resource: policy.resource,
            scope: self.cache_scope,
        }
    }

    pub(crate) fn service_origin(&self) -> &str {
        &self.service_origin
    }

    pub(crate) async fn linked_odp(
        &self,
        target: Url,
        resource: CacheResource,
        validate: fn(&[u8]) -> Result<(), AgentError>,
    ) -> Result<Vec<u8>, AgentError> {
        Ok(self
            .request_cached(
                "GET",
                target,
                Vec::new(),
                MAX_RESOURCE_BYTES,
                CachePolicy::new(resource, self.cache_fallbacks.capabilities),
                validate,
            )
            .await?
            .body)
    }

    pub(crate) const fn cache_fallbacks(&self) -> CacheFallbacks {
        self.cache_fallbacks
    }

    pub(crate) async fn supporting_json(
        &self,
        target: &str,
        resource_class: CacheResource,
        accept: &str,
        media_types: &[&str],
        maximum_bytes: usize,
        fallback: Duration,
    ) -> Result<serde_json::Value, AgentError> {
        Ok(self
            .supporting_resource(
                target,
                resource_class,
                accept,
                media_types,
                maximum_bytes,
                fallback,
            )
            .await?
            .value)
    }

    pub(crate) async fn supporting_resource(
        &self,
        target: &str,
        resource_class: CacheResource,
        accept: &str,
        media_types: &[&str],
        maximum_bytes: usize,
        fallback: Duration,
    ) -> Result<SupportingDocument, AgentError> {
        let budget = self.reads.scoped();
        let mut current =
            Url::parse(target).map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
        if current.scheme() != "https"
            || current.host_str().is_none()
            || !current.username().is_empty()
            || current.password().is_some()
        {
            return Err(AgentError::InvalidRequest(
                "ODP supporting document URL must use HTTPS".to_owned(),
            ));
        }
        let cache_request = self.cache_request(
            CachePolicy::new(resource_class, fallback),
            "GET",
            target,
            &[],
            accept,
        );
        let cached = self
            .cache
            .get(&cache_request)
            .await
            .map_err(AgentError::Cache)?;
        let now = SystemTime::now();
        if let Some(record) = &cached {
            if now < record.expires_at {
                return supporting_document(&record.body, &record.final_url, resource_class);
            }
        }
        let mut redirects = 0_usize;
        let mut chain = RedirectChain::new(cache_request, cached, now);
        loop {
            let mut headers = BTreeMap::from([("accept".to_owned(), accept.to_owned())]);
            chain.prepare("GET", &current, &mut headers);
            let request = HttpRequest {
                body: Vec::new(),
                headers,
                method: "GET".to_owned(),
                url: current.to_string(),
            };
            let response = budget
                .send(|| {
                    self.supporting_transport
                        .send_limited_classified(request.clone(), maximum_bytes)
                })
                .await?;
            if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                if redirects == MAX_REDIRECTS {
                    return Err(AgentError::InvalidResponse(
                        "ODP supporting document exceeded five redirects".to_owned(),
                    ));
                }
                let location = response.headers.get("location").ok_or_else(|| {
                    AgentError::InvalidResponse(
                        "ODP supporting document redirect omitted Location".to_owned(),
                    )
                })?;
                let next = current
                    .join(location)
                    .map_err(|error| AgentError::InvalidResponse(error.to_string()))?;
                if next.origin() != current.origin()
                    || !next.username().is_empty()
                    || next.password().is_some()
                {
                    return Err(AgentError::InvalidResponse(
                        "ODP supporting document redirect changed origin or included credentials"
                            .to_owned(),
                    ));
                }
                chain.follow(self.cache.as_ref(), &response.headers).await?;
                current = next;
                redirects += 1;
                continue;
            }
            if response.status == 304 {
                let Some(record) = chain.revalidated_record() else {
                    return Err(AgentError::InvalidResponse(
                        "ODP supporting document returned 304 without a cached representation"
                            .to_owned(),
                    ));
                };
                let record = self
                    .revalidate(
                        &cache_request,
                        record,
                        &response.headers,
                        fallback,
                        now,
                        chain.expiry,
                    )
                    .await?;
                return supporting_document(&record.body, &record.final_url, resource_class);
            }
            if !(200..300).contains(&response.status) {
                return Err(AgentError::Request {
                    message: format!("ODP supporting document returned HTTP {}", response.status),
                    status: response.status,
                });
            }
            let declared = response
                .headers
                .get("content-length")
                .and_then(|value| value.trim().parse::<usize>().ok());
            if declared.is_some_and(|value| value > maximum_bytes)
                || response.body.len() > maximum_bytes
            {
                return Err(AgentError::ResponseTooLarge {
                    limit: maximum_bytes,
                });
            }
            let content_type = response
                .headers
                .get("content-type")
                .map(|value| value.split(';').next().unwrap_or_default().trim())
                .unwrap_or_default();
            if !media_types
                .iter()
                .any(|value| content_type.eq_ignore_ascii_case(value))
            {
                return Err(AgentError::InvalidResponse(
                    "ODP supporting document has an unsupported media type".to_owned(),
                ));
            }
            let document = supporting_document(&response.body, current.as_str(), resource_class)?;
            if !chain.storable
                || !cacheable("GET", &response.headers, fallback, cache_request.scope)
            {
                self.cache
                    .delete(&cache_request)
                    .await
                    .map_err(AgentError::Cache)?;
            } else {
                let expiry = expiration(&response.headers, fallback, now, cache_request.scope);
                self.cache
                    .set(
                        &cache_request,
                        CacheRecord {
                            body: response.body,
                            etag: chain.validator(&response.headers, "etag"),
                            expires_at: chain.bounded(expiry),
                            final_url: current.to_string(),
                            last_modified: chain.validator(&response.headers, "last-modified"),
                            status: response.status,
                            stored_at: now,
                        },
                    )
                    .await
                    .map_err(AgentError::Cache)?;
            }
            return Ok(document);
        }
    }
    async fn revalidate(
        &self,
        request: &CacheRequest,
        mut record: CacheRecord,
        headers: &BTreeMap<String, String>,
        fallback: Duration,
        now: SystemTime,
        redirect_expiry: Option<SystemTime>,
    ) -> Result<CacheRecord, AgentError> {
        if headers
            .get("etag")
            .is_some_and(|etag| record.etag.as_ref() != Some(etag))
        {
            self.cache
                .delete(request)
                .await
                .map_err(AgentError::Cache)?;
            return Err(AgentError::InvalidResponse(
                "ODP 304 confirmed an ETag the cache does not hold".to_owned(),
            ));
        }
        if !supported_vary(headers) || storage_forbidden(headers, request.scope) {
            self.cache
                .delete(request)
                .await
                .map_err(AgentError::Cache)?;
            return Ok(record);
        }
        record.expires_at = revalidated_expiration(headers, &record, fallback, now, request.scope);
        if let Some(expiry) = redirect_expiry {
            record.expires_at = record.expires_at.min(expiry);
        }
        record.stored_at = now;
        self.cache
            .set(request, record.clone())
            .await
            .map_err(AgentError::Cache)?;
        Ok(record)
    }
}

struct RedirectChain {
    request: CacheRequest,
    cached: Option<CacheRecord>,
    now: SystemTime,
    expiry: Option<SystemTime>,
    storable: bool,
    get: bool,
    conditional: bool,
}

impl RedirectChain {
    fn new(request: CacheRequest, cached: Option<CacheRecord>, now: SystemTime) -> Self {
        Self {
            request,
            cached,
            now,
            expiry: None,
            storable: true,
            get: false,
            conditional: false,
        }
    }

    fn prepare(&mut self, method: &str, target: &Url, headers: &mut BTreeMap<String, String>) {
        self.get = method == "GET";
        self.conditional = false;
        if let Some(record) = self
            .cached
            .as_ref()
            .filter(|r| self.get && r.final_url == target.as_str())
        {
            if let Some(etag) = &record.etag {
                headers.insert("if-none-match".to_owned(), etag.clone());
                self.conditional = true;
            }
            if let Some(date) = &record.last_modified {
                headers.insert("if-modified-since".to_owned(), date.clone());
                self.conditional = true;
            }
        }
    }

    // A redirected search can reach the same URL by either GET or POST.
    fn validator(&self, headers: &BTreeMap<String, String>, name: &str) -> Option<String> {
        if self.get {
            headers.get(name).cloned()
        } else {
            None
        }
    }

    fn revalidated_record(&mut self) -> Option<CacheRecord> {
        self.cached.take().filter(|_| self.conditional)
    }

    fn bounded(&self, expiry: SystemTime) -> SystemTime {
        self.expiry.map_or(expiry, |hop| hop.min(expiry))
    }

    async fn follow(
        &mut self,
        cache: &dyn Cache,
        headers: &BTreeMap<String, String>,
    ) -> Result<(), AgentError> {
        let scope = self.request.scope;
        if storage_forbidden(headers, scope) || !supported_vary(headers) {
            self.storable = false;
            if self.cached.take().is_some() {
                cache
                    .delete(&self.request)
                    .await
                    .map_err(AgentError::Cache)?;
            }
        }
        self.expiry = Some(self.bounded(expiration(headers, Duration::ZERO, self.now, scope)));
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct CachePolicy {
    resource: CacheResource,
    fallback: Duration,
}

impl CachePolicy {
    const fn new(resource: CacheResource, fallback: Duration) -> Self {
        Self { resource, fallback }
    }
}

pub(crate) struct SupportingDocument {
    pub value: serde_json::Value,
    pub final_url: String,
    pub bytes: usize,
}

fn supporting_document(
    body: &[u8],
    final_url: &str,
    resource_class: CacheResource,
) -> Result<SupportingDocument, AgentError> {
    let value = decode_json_object(body)?;
    let maximum_depth = if resource_class == CacheResource::OpenApiDocument {
        32
    } else {
        16
    };
    odp_core::validate_json_depth(&value, maximum_depth)?;
    Ok(SupportingDocument {
        value,
        final_url: final_url.to_owned(),
        bytes: body.len(),
    })
}

fn parse_agent_collection_page(data: &[u8]) -> Result<Page<Collection>, ParseError> {
    parse_page(&normalize_agent_response(data, "collection-page")?)
}

fn validate_collections(page: Page<Collection>) -> Result<Page<Collection>, AgentError> {
    for collection in &page.items {
        let mut inherited = collection.clone();
        if inherited.odp_version.is_empty() {
            inherited.odp_version.clone_from(&page.odp_version);
        }
        let data = serde_json::to_vec(&inherited)
            .map_err(|error| AgentError::InvalidResponse(error.to_string()))?;
        parse_agent_collection(&data)?;
    }
    Ok(page)
}

fn validate_offerings(page: OfferingPage<Offering>) -> Result<OfferingPage<Offering>, AgentError> {
    for offering in &page.items {
        let mut inherited = offering.clone();
        if inherited.odp_version.is_empty() {
            inherited.odp_version.clone_from(&page.odp_version);
        }
        let data = serde_json::to_vec(&inherited)
            .map_err(|error| AgentError::InvalidResponse(error.to_string()))?;
        parse_agent_offering(&data)?;
    }
    Ok(page)
}

fn validate_service_document_bytes(data: &[u8]) -> Result<(), AgentError> {
    parse_agent_service_document(data)?;
    Ok(())
}

fn validate_collection_bytes(data: &[u8]) -> Result<(), AgentError> {
    parse_agent_collection(data)?;
    Ok(())
}

fn validate_offering_bytes(data: &[u8]) -> Result<(), AgentError> {
    parse_agent_offering(data)?;
    Ok(())
}

fn validate_collection_page_bytes(data: &[u8]) -> Result<(), AgentError> {
    let page = parse_agent_collection_page(data)?;
    validate_collections(page)?;
    Ok(())
}

fn validate_offering_page_bytes(data: &[u8]) -> Result<(), AgentError> {
    validate_offerings(parse_agent_offering_search_response(data)?)?;
    Ok(())
}

fn response_validator(operation: Operation) -> fn(&[u8]) -> Result<(), AgentError> {
    match operation {
        Operation::GetCollection => validate_collection_bytes,
        Operation::GetOffering => validate_offering_bytes,
        Operation::ListCollections | Operation::SearchCollections => validate_collection_page_bytes,
        Operation::ListCollectionOfferings
        | Operation::ListOfferings
        | Operation::SearchOfferings => validate_offering_page_bytes,
    }
}

fn traversal_bounds(options: TraversalOptions) -> Result<(usize, usize), AgentError> {
    let maximum_items = if options.max_items == 0 {
        MAX_TRAVERSAL_ITEMS
    } else {
        options.max_items
    };
    let maximum_pages = if options.max_pages == 0 {
        MAX_TRAVERSAL_PAGES
    } else {
        options.max_pages
    };
    if maximum_items > MAX_TRAVERSAL_ITEMS || maximum_pages > MAX_TRAVERSAL_PAGES {
        return Err(AgentError::InvalidRequest(
            "traversal exceeds 10000 items or 16 pages".to_owned(),
        ));
    }
    Ok((maximum_items, maximum_pages))
}

struct Response {
    body: Vec<u8>,
    final_url: String,
    freshness: Freshness,
}

struct RawResponse {
    body: Vec<u8>,
    final_url: String,
    headers: BTreeMap<String, String>,
    status: u16,
}

fn consume(response: RawResponse, maximum_bytes: usize) -> Result<RawResponse, AgentError> {
    if !(200..300).contains(&response.status) {
        return Err(AgentError::Request {
            message: failure_message(&response),
            status: response.status,
        });
    }
    if exceeds_limit(&response, maximum_bytes) {
        return Err(AgentError::ResponseTooLarge {
            limit: maximum_bytes,
        });
    }
    if !media_type_essence(&response.headers).eq_ignore_ascii_case(MEDIA_TYPE) {
        return Err(AgentError::InvalidResponse(format!(
            "ODP response must use {MEDIA_TYPE}"
        )));
    }
    Ok(response)
}

fn exceeds_limit(response: &RawResponse, limit: usize) -> bool {
    response.body.len() > limit
        || response
            .headers
            .get("content-length")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .is_some_and(|value| value > limit)
}

/// Describes a failed request without repeating whatever the response happened to contain.
///
/// Only a structured field of an RFC 9457 document is quoted, and only after the control characters
/// that would let it forge a log line are removed. A body of any other media type says nothing
/// about the request that this Agent should carry into its own errors.
fn failure_message(response: &RawResponse) -> String {
    const ABSENT: &str = "the Service supplied no Problem Details";
    if exceeds_limit(response, MAX_PROBLEM_BYTES)
        || !media_type_essence(&response.headers).eq_ignore_ascii_case(PROBLEM_MEDIA_TYPE)
    {
        return ABSENT.to_owned();
    }
    let Ok(problem) = normalize_agent_response(&response.body, "problem")
        .and_then(|document| parse_problem_response(&document, response.status))
    else {
        return ABSENT.to_owned();
    };
    let detail = printable(if problem.detail.is_empty() {
        &problem.title
    } else {
        &problem.detail
    });
    if detail.is_empty() {
        ABSENT.to_owned()
    } else {
        detail
    }
}

fn media_type_essence(headers: &BTreeMap<String, String>) -> &str {
    headers
        .get("content-type")
        .map(|value| value.split(';').next().unwrap_or_default().trim())
        .unwrap_or_default()
}

/// Flattens a quoted string so it cannot forge a log line: a control character becomes a space and
/// runs of whitespace collapse. Its length needs no bound here, because a document whose `detail`
/// runs past the ERR-04 limit is not a Problem Details document and is never quoted at all.
fn printable(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn expiration(
    headers: &BTreeMap<String, String>,
    fallback: Duration,
    now: SystemTime,
    scope: CacheScope,
) -> SystemTime {
    let directives = cache_directives(headers);
    if directives.contains_key("no-cache") {
        return now;
    }
    let shared_age = scope == CacheScope::Anonymous && directives.contains_key("s-maxage");
    let maximum_age = directives
        .get(if shared_age { "s-maxage" } else { "max-age" })
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs);
    if let Some(mut duration) = maximum_age {
        if let Some(age) = headers
            .get("age")
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            duration = duration.saturating_sub(Duration::from_secs(age));
        }
        return now.checked_add(duration).unwrap_or(now);
    }
    if shared_age {
        return now;
    }
    if let Some(expires) = headers
        .get("expires")
        .and_then(|value| httpdate::parse_http_date(value).ok())
    {
        return expires;
    }
    now.checked_add(fallback).unwrap_or(now)
}

fn revalidated_expiration(
    headers: &BTreeMap<String, String>,
    record: &CacheRecord,
    fallback: Duration,
    now: SystemTime,
    scope: CacheScope,
) -> SystemTime {
    if has_freshness(headers, scope) {
        expiration(headers, fallback, now, scope)
    } else {
        let lifetime = record
            .expires_at
            .duration_since(record.stored_at)
            .unwrap_or(Duration::ZERO);
        now.checked_add(lifetime).unwrap_or(now)
    }
}

fn storage_forbidden(headers: &BTreeMap<String, String>, scope: CacheScope) -> bool {
    let directives = cache_directives(headers);
    directives.contains_key("no-store")
        || (scope == CacheScope::Anonymous && directives.contains_key("private"))
}

fn cacheable(
    method: &str,
    headers: &BTreeMap<String, String>,
    fallback: Duration,
    scope: CacheScope,
) -> bool {
    if !matches!(method, "GET" | "POST")
        || !supported_vary(headers)
        || storage_forbidden(headers, scope)
    {
        return false;
    }
    let directives = cache_directives(headers);
    let no_cache = directives.contains_key("no-cache");
    (method == "GET" && (!fallback.is_zero() || no_cache))
        || explicit_freshness(headers, &directives, scope)
}

fn supported_vary(headers: &BTreeMap<String, String>) -> bool {
    headers.get("vary").is_none_or(|value| {
        value.split(',').all(|name| {
            matches!(
                name.trim().to_ascii_lowercase().as_str(),
                "" | "accept" | "accept-language" | "content-type"
            )
        })
    })
}

fn explicit_freshness(
    headers: &BTreeMap<String, String>,
    directives: &BTreeMap<String, String>,
    scope: CacheScope,
) -> bool {
    directives.contains_key("max-age")
        || (scope == CacheScope::Anonymous && directives.contains_key("s-maxage"))
        || headers.contains_key("expires")
}

fn has_freshness(headers: &BTreeMap<String, String>, scope: CacheScope) -> bool {
    let directives = cache_directives(headers);
    directives.contains_key("no-cache")
        || directives.contains_key("no-store")
        || explicit_freshness(headers, &directives, scope)
}

fn cache_directives(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .get("cache-control")
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            let (name, setting) = value.split_once('=').unwrap_or((value, ""));
            (
                name.to_ascii_lowercase(),
                setting.trim_matches('"').to_owned(),
            )
        })
        .collect()
}

fn decode_json_object(data: &[u8]) -> Result<serde_json::Value, AgentError> {
    let value = serde_json::from_slice::<serde_json::Value>(data)
        .map_err(|error| AgentError::InvalidResponse(error.to_string()))?;
    if !value.is_object() {
        return Err(AgentError::InvalidResponse(
            "ODP supporting document must be a JSON object".to_owned(),
        ));
    }
    Ok(value)
}

const fn representation_name(value: Representation) -> &'static str {
    match value {
        Representation::Terse => "terse",
        Representation::Full => "full",
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use async_trait::async_trait;
    use odp_directory::HttpResponse;

    use super::*;

    struct MockTransport {
        responses: Mutex<VecDeque<HttpResponse>>,
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Ok(self.responses.lock().unwrap().pop_front().unwrap())
        }
    }

    fn response(body: &'static [u8]) -> HttpResponse {
        HttpResponse {
            body: body.to_vec(),
            headers: BTreeMap::from([("content-type".to_owned(), MEDIA_TYPE.to_owned())]),
            status: 200,
        }
    }

    struct ConditionalTransport {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Transport for ConditionalTransport {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                return Ok(HttpResponse {
                    body: br#"{"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Indica Flowers","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"}]}"#.to_vec(),
                    headers: BTreeMap::from([
                        ("cache-control".to_owned(), "max-age=0".to_owned()),
                        ("content-type".to_owned(), MEDIA_TYPE.to_owned()),
                        ("etag".to_owned(), "document-1".to_owned()),
                    ]),
                    status: 200,
                });
            }
            assert_eq!(
                request.headers.get("if-none-match").map(String::as_str),
                Some("document-1")
            );
            Ok(HttpResponse {
                body: Vec::new(),
                headers: BTreeMap::from([("cache-control".to_owned(), "max-age=60".to_owned())]),
                status: 304,
            })
        }
    }

    struct InvalidTransport {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Transport for InvalidTransport {
        async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(response(br#"{}"#))
        }
    }

    #[tokio::test]
    async fn inspects_support_before_getting_an_offering() {
        let document = br#"{"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Indica Flowers","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"}]}"#;
        let offering = br#"{"id":"plant-1","name":"Plant","odp_version":"1.0"}"#;
        let client = ServiceClient::with_transport(
            "https://demo.inflowpay.ai",
            Arc::new(MockTransport {
                responses: Mutex::new(VecDeque::from([response(document), response(offering)])),
            }),
        )
        .unwrap();
        assert_eq!(client.get_offering("plant-1").await.unwrap().name, "Plant");
    }

    #[tokio::test]
    async fn inspection_preserves_tap_trust_advertisement() {
        let document = br#"{"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Indica Flowers","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"}],"protocols":{"payments":[{"authentication":"not-required","name":"future-payment"},{"authentication":"not-required","name":"mpp"}],"trust":[{"name":"future-trust"},{"name":"tap"}]}}"#;
        let client = ServiceClient::with_transport(
            "https://demo.inflowpay.ai",
            Arc::new(MockTransport {
                responses: Mutex::new(VecDeque::from([response(document)])),
            }),
        )
        .unwrap();

        let inspection = client.inspect().await.unwrap();
        let protocols = inspection.document.protocols.unwrap();
        assert_eq!(protocols.payments.len(), 1);
        assert_eq!(
            protocols.trust,
            [odp_core::TrustProtocol {
                name: odp_core::Protocol::Tap
            }]
        );
    }

    #[tokio::test]
    async fn caches_the_service_document_with_its_resource_fallback() {
        let document = br#"{"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Indica Flowers","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"}]}"#;
        let client = ServiceClient::with_transport(
            "https://demo.inflowpay.ai",
            Arc::new(MockTransport {
                responses: Mutex::new(VecDeque::from([response(document)])),
            }),
        )
        .unwrap();
        assert_eq!(
            client.inspect().await.unwrap().freshness,
            Freshness::Fetched
        );
        assert_eq!(client.inspect().await.unwrap().freshness, Freshness::Fresh);
    }

    #[tokio::test]
    async fn revalidates_a_stale_cached_document() {
        let transport = Arc::new(ConditionalTransport {
            calls: AtomicUsize::new(0),
        });
        let client =
            ServiceClient::with_transport("https://demo.inflowpay.ai", transport.clone()).unwrap();
        assert_eq!(
            client.inspect().await.unwrap().freshness,
            Freshness::Fetched
        );
        assert_eq!(
            client.inspect().await.unwrap().freshness,
            Freshness::Revalidated
        );
        assert_eq!(client.inspect().await.unwrap().freshness, Freshness::Fresh);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn does_not_cache_an_invalid_document() {
        let transport = Arc::new(InvalidTransport {
            calls: AtomicUsize::new(0),
        });
        let client =
            ServiceClient::with_transport("https://demo.inflowpay.ai", transport.clone()).unwrap();
        assert!(client.inspect().await.is_err());
        assert!(client.inspect().await.is_err());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn post_search_requires_explicit_freshness_before_caching() {
        let headers = BTreeMap::new();
        assert!(!cacheable(
            "POST",
            &headers,
            Duration::from_secs(300),
            CacheScope::Anonymous
        ));
        let headers = BTreeMap::from([("cache-control".to_owned(), "max-age=30".to_owned())]);
        assert!(cacheable(
            "POST",
            &headers,
            Duration::from_secs(300),
            CacheScope::Anonymous
        ));
    }

    #[test]
    fn validates_embedded_representations_with_the_page_version() {
        assert!(
            validate_collection_page_bytes(
                br#"{"items":[{"id":"plants","name":"Plants"}],"odp_version":"1.0"}"#
            )
            .is_ok()
        );
        assert!(
            validate_offering_page_bytes(
                br#"{"items":[{"id":"plant","name":"Plant"}],"odp_version":"1.0"}"#
            )
            .is_ok()
        );
        assert!(
            validate_offering_page_bytes(
                br#"{"items":[{"id":"bad/id","name":"Plant"}],"odp_version":"1.0"}"#
            )
            .is_err()
        );
    }

    /// A supporting document is a JSON object; an array or a scalar is not one.
    #[test]
    fn refuses_a_supporting_document_that_is_not_an_object() {
        for body in [b"[1,2]".as_slice(), b"\"text\"", b"7"] {
            let error = decode_json_object(body).unwrap_err();
            assert!(error.to_string().contains("JSON object"), "{error}");
        }
        assert!(decode_json_object(b"{}").is_ok());
    }

    /// ERR-14: a Problem Details body with nothing readable in it is not quoted back.
    #[test]
    fn quotes_nothing_from_a_problem_with_no_readable_text() {
        let absent = "the Service supplied no Problem Details";
        assert_eq!(
            failure_message(&problem_response(
                br#"{"odp_version":"1.0","status":500,"title":"\u0001\u0002"}"#,
                PROBLEM_MEDIA_TYPE,
            )),
            absent,
            "a title of control characters reads as nothing"
        );
        assert_eq!(
            failure_message(&problem_response(
                "{\"detail\":\"\\u{a0}\",\"odp_version\":\"1.0\",\"status\":500,\"title\":\"Oh\"}"
                    .as_bytes(),
                PROBLEM_MEDIA_TYPE,
            )),
            absent,
            "a detail of nothing but spacing reads as nothing"
        );
        assert_eq!(
            failure_message(&problem_response(b"not json", PROBLEM_MEDIA_TYPE)),
            absent
        );
        assert_eq!(
            failure_message(&problem_response(b"{}", "text/plain")),
            absent
        );
    }

    fn problem_response(body: &[u8], media_type: &str) -> RawResponse {
        RawResponse {
            body: body.to_vec(),
            final_url: "https://plants.example/odp/offerings".to_owned(),
            headers: BTreeMap::from([("content-type".to_owned(), media_type.to_owned())]),
            status: 500,
        }
    }

    /// SEC-05: a supporting document is fetched over HTTPS, and the check precedes the request.
    #[tokio::test]
    async fn refuses_a_supporting_target_that_is_not_https() {
        let transport = Arc::new(MockTransport {
            responses: Mutex::new(VecDeque::new()),
        });
        let client = ServiceClient::with_transport("https://plants.example", transport.clone())
            .unwrap()
            .with_supporting_transport(transport.clone());

        for target in [
            "http://localhost:8080/schema.json",
            "http://plants.example/s.json",
        ] {
            let error = client
                .supporting_json(
                    target,
                    CacheResource::AttributeSchema,
                    "application/schema+json",
                    &["application/schema+json"],
                    1024,
                    Duration::from_secs(60),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("HTTPS"), "{target}: {error}");
        }
    }
}
