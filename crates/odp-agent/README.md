# odp-agent

Agent-side discovery and catalog navigation for the Offering Discovery Protocol.

This crate composes Directory discovery with validated Service inspection, Collection and Offering
navigation, resource-class caching, bounded concurrency, and non-invoking Action resolution. Its
asynchronous client provides a Rustls-backed HTTP transport and permits callers to inject a
compatible transport.

## Inspect and navigate one Service

```rust,no_run
use odp_agent::{ServiceClient, TraversalOptions};
use odp_core::Representation;

# #[tokio::main(flavor = "current_thread")]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let client = ServiceClient::new("https://demo.inflowpay.ai")?;
let inspection = client.inspect().await?;
println!("{}", inspection.document.name);
if let Some(protocols) = &inspection.document.protocols {
    println!("Trust protocols: {:?}", protocols.trust);
}

let offerings = client
    .list_all_offerings(
        Representation::Terse,
        50,
        TraversalOptions {
            max_items: 100,
            max_pages: 4,
        },
    )
    .await?;

let details = client.get_offering_details(&offerings[0].id).await?;
for action in &details.actions {
    println!("{}: {:?}", action.id, action.rel);
}
# Ok(())
# }
```

The client checks that a Service advertises an operation before calling it. Every returned resource
is validated. `ServiceClient` uses an in-memory cache by default; callers can inject a shared `Cache`,
set an authentication-aware cache partition, or override the Service Document, Collection, and
Offering fallback lifetimes.

Cache reuse requires every redirect and the final response to permit storage and remain fresh.
Stale requests restart at the original URL. Only a GET to the stored destination can carry
its validators. A stale POST starts without validators. Persistent caches using an earlier key
format will see a cold start.

Custom cache adapters implement async `get`, `set`, and `delete` methods. Each receives a
`CacheRequest` with an opaque lookup key, resource class, and access scope. Use the SDK-generated
key to look up records; the SDK still decides freshness and issues conditional requests.

Each client has an isolated cache partition, including when sharing a `Cache`. Use
`with_cache_partition` with a non-secret label only to share responses between clients with the
same access context. Use `with_anonymous_cache_scope` only when neither transport attaches credentials.
Manual `continue_offerings` and `continue_collections` calls use HTTP freshness headers without a
fallback lifetime: an opaque continuation URL does not identify whether it originated in a search.
The automatic traversal methods retain the originating operation's fallback policy.

`ServiceClient::new` permits public destinations only. Use `ServiceClient::for_local_development`
for localhost examples. The default transport pins validated addresses for each request, disables
proxies, and checks the connected peer. An injected transport owns its network policy; wrapping it
in `SecureTransport` requires implementing `Transport::send_to` with equivalent address pinning and
peer verification. Its default implementation refuses the request rather than silently bypassing
those checks. Implement `send_limited` to enforce response limits while streaming; its default
implementation can only check the completed response.

`get_offering_details` bundles an Offering with its validated Attribute Schema, validates the
Offering attributes, and normalizes usable Action targets. `resolve_action` resolves an Action's
request schema or unique OpenAPI 3.1 operation without invoking the target. Supporting documents
are fetched anonymously over HTTPS with independent byte limits and cache entries. Attribute Schema
resolution accepts JSON Schema Draft 2020-12 and is limited to 256 KiB per document, 16 documents,
eight reference levels, and one MiB for the complete graph. OpenAPI documents are limited to one
MiB. These are fixed SDK safety ceilings. Cross-document schema composition uses `$ref`;
`$dynamicRef` accepts only a fragment reference such as `#node`.
Returned schemas include their referenced resources in `$defs` with absolute identifiers, so a
caller can use them without additional network access.

## Search across Services

Federated discovery uses `DirectoryClient::collect_services` and remains native ODP Service-only.
For mixed discovery, use `DirectoryClient::search`. When a Collection's
`service.source.source_type` is `"odp"`, inspect its owning Service, then call
`ServiceClient::get_collection` with its Collection ID. OpenAPI and unknown sources must not be
passed to ODP operations; their Collection IDs identify Directory groups. Collection results are not separate
Services. See the [Directory guide](../odp-directory/README.md#search-services-and-collections).

```rust,no_run
use odp_agent::{Agent, FederatedSearchRequest};
use odp_core::{OfferingSearchRequest, VERSION};
use odp_directory::{Environment, SearchRequest};

# #[tokio::main(flavor = "current_thread")]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let agent = Agent::new(Environment::Production)?;
let events = agent
    .search_offerings_across_services(&FederatedSearchRequest {
        concurrency: 4,
        max_offerings_per_service: 25,
        max_services: 10,
        offerings: OfferingSearchRequest {
            odp_version: VERSION.to_owned(),
            query: "indoor plant".to_owned(),
            ..OfferingSearchRequest::default()
        },
        services: SearchRequest {
            query: "plants".to_owned(),
            ..SearchRequest::default()
        },
    })
    .await?;

for event in events {
    match (event.offering, event.issue) {
        (Some(offering), _) => println!("{}: {}", event.service.name, offering.name),
        (_, Some(issue)) => eprintln!("{}: {issue}", event.service.name),
        _ => {}
    }
}
# Ok(())
# }
```

The Agent searches the canonical Directory, then queries the selected Services with bounded
concurrency. Each completion frees a slot for another Service. Results follow Directory order.
The optional `offerings.limit` controls the Service page size for browse and search. Zero omits
the wire limit. The independent `max_offerings_per_service` caps collected items.
Each `DiscoveryEvent` contains either an Offering
or a Service-specific issue, allowing one unavailable Service to be reported without failing every
successful Service. When the Offering request has no query, filters, refinements, sort, descendant
selection, or Collection identifier, the Agent lists Offerings instead of requiring Service-side
search support.

Use `ServiceClient::search_all_offerings_with_refinements` for a bounded search within one Service
or `Agent::search_offerings_by_service` for one result per Service in Directory order. Each successful
result contains the collected items and the initial page's refinement groups. Counts describe the
complete search even when the item limit stops traversal early. A Service that omits groups returns
an empty vector. Read `ServiceSearchResult.offerings` and check `issue: Option<AgentError>`
independently. A continuation failure preserves the validated items and first-page groups.
A first-page failure leaves both vectors empty. The flattened stream places a typed issue
immediately after the affected Service’s items. Use `search_all_offerings` or
`search_offerings_across_services` when only items or discovery events are needed.

Use `ServiceClient::search_offerings_details` for one page or
`Agent::search_offerings_by_service_with_details` for grouped results. Both expose
`refinements.resolved` with the effective definition and accepted group, and
`refinements.issues` with a filter identifier and rejection kind. Ordinary search methods
also omit rejected groups. An omitted requested group is allowed. `UnresolvedFilter`
means the client could not establish the definition. A grouped result can carry both
refinement issues and a continuation error in `result.issue`. Accepted counts describe
the initial search even when a continuation fails.

## Actions and protocol composition

`get_offering_details` returns normalized, usable Action targets and structured issues separately
from the Offering. `resolve_action` can resolve a request schema or a unique OpenAPI 3.1 operation,
but it never invokes the target. The application uses each Action's authentication requirement and
the Service Document's enrollment, payment, and trust advertisements to compose the necessary
protocol clients before making the resolved HTTP request.

Inspection, catalog reads, discovery and `resolve_action` report oversized successful responses
as `AgentError::ResponseTooLarge { limit }`. The OpenAPI document limit is 1 MiB. An oversized or interrupted
HTTP error body retains its status in `AgentError::Request`. Use `search_offerings_by_service`
for typed per-Service failures. Match `DiscoveryEvent.issue` on `AgentError` or use its
`Display` implementation for text. Events own the error and do not implement `Clone` or `PartialEq`.
Custom transports that return opaque errors must implement the classified transport methods
to supply size information.

Inspection filters unrecognized enrollment, payment, and trust descriptors for compatible Agent
processing. Recognized descriptors remain subject to current-version validation.

See the [runnable Agent example](../../examples/odp-agent-discovery) for Directory composition,
Collection navigation, full Offering details, and Action resolution.

See the [workspace guide](../../README.md) and the
[ODP specification](https://www.offeringprotocol.org/).

## Read retries

`Agent` and `ServiceClient` share a budget of three retries and 30 seconds of scheduled
waiting per top-level read, including Directory discovery, concurrent Services, redirects,
and continuations. Only the failed read is repeated. A 429 requires a valid `Retry-After`.
A 503 without that header uses exponential backoff with jitter. Invalid or excessive
delays return the HTTP failure immediately. Action invocation is outside this policy.

Use `.with_read_retry_policy(ReadRetryPolicy::disabled())` to disable retries.
`ReadRetryPolicy::default().with_max_wait(duration)` reduces the waiting budget.
`.with_deadline(instant)` sets an absolute `std::time::Instant` deadline for dispatches,
including the first attempt. A reused client retains that deadline. Dropping the future
cancels pending waits. Timers require a Tokio runtime with time enabled.

An Offering request with only a Collection ID and optional limit lists direct Collection
members. Sorting, refinements and descendant search require a query or filters.

Direct and federated Offering searches validate filters, sorts and refinements against
each Service's effective capabilities before sending a search. A known contradiction
returns `AgentError::Parse(ParseError::Validation(error))` with `error.document_type` equal to
`"Offering search request"`. Check this discriminator before handling response validation errors.
The issue's `path` identifies the request field. Its `keyword` and `params` describe the constraint.

| Keyword | Parameters |
| --- | --- |
| `filter` or `sort` | `id` |
| `operator` | `id`, `operator`, `allowed` (operator list) |
| `value` | `id`, `operator`, `expected` (value type) |
| `refinement` | `ids` (unsupported identifiers in request order) |

Unknown identifiers remain
eligible when the Collection scope cannot be read because the Service lacks
`get-collection`, or when the corresponding capability source is incomplete.
Quarantined identifiers remain unavailable. Values in an `in` filter must be distinct
under the advertised type. Decimal values compare numerically and timestamps compare
by instant across UTC offsets.
