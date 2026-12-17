use std::collections::{BTreeMap, BTreeSet};

use odp_core::{
    Collection, FilterDefinition, FilterOperator, FilterType, OfferingSearchRequest, Operation,
    ParseError, RefinementGroup, SearchCapabilities, SortDefinition, ValidationError,
    ValidationIssue, normalize_agent_response, parse_filter_definition_page,
    parse_sort_definition_page,
};
use url::Url;

use crate::{AgentError, CacheResource, Inspection, ServiceClient};

const MAXIMUM_CAPABILITY_PAGES: usize = 16;
const MAXIMUM_FILTERS: usize = 1_024;
const MAXIMUM_SORTS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CapabilityScope {
    Collection,
    Service,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CapabilityKind {
    Filters,
    Sorts,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapabilityIssue {
    pub kind: CapabilityKind,
    pub message: String,
    pub scope: CapabilityScope,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedSortDefinition {
    pub definition: SortDefinition,
    pub filters: Vec<FilterDefinition>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchCapabilityCatalog {
    pub filters: BTreeMap<String, FilterDefinition>,
    pub issues: Vec<CapabilityIssue>,
    pub sorts: BTreeMap<String, ResolvedSortDefinition>,
}

#[derive(Default)]
struct SourceState {
    unresolved: bool,
    quarantined: BTreeSet<String>,
}

impl SourceState {
    fn may_resolve(&self, id: &str, missing_collection: bool) -> bool {
        (self.unresolved || missing_collection) && !self.quarantined.contains(id)
    }
}

#[derive(Default)]
struct Resolution {
    catalog: SearchCapabilityCatalog,
    filters: SourceState,
    sorts: SourceState,
}

impl ServiceClient {
    pub async fn get_collection_search_capabilities(
        &self,
        id: &str,
    ) -> Result<SearchCapabilityCatalog, AgentError> {
        let read = self.for_read();
        let collection = read.get_collection(id).await?;
        read.resolve_search_capabilities(&read.inspect().await?, Some(&collection))
            .await
            .map(|result| result.catalog)
    }

    pub async fn get_offering_search_capabilities(
        &self,
        collection_id: Option<&str>,
    ) -> Result<SearchCapabilityCatalog, AgentError> {
        let read = self.for_read();
        let collection = match collection_id {
            Some(id) => Some(read.get_collection(id).await?),
            None => None,
        };
        read.resolve_search_capabilities(&read.inspect().await?, collection.as_ref())
            .await
            .map(|result| result.catalog)
    }

    async fn resolve_search_capabilities(
        &self,
        inspection: &Inspection,
        collection: Option<&Collection>,
    ) -> Result<Resolution, AgentError> {
        let mut resolution = Resolution::default();
        let result = &mut resolution.catalog;
        let supports_search = inspection
            .document
            .operations
            .iter()
            .any(|value| value.name == Operation::SearchOfferings);
        if !supports_search {
            if collection
                .and_then(|value| value.search_capabilities.as_ref())
                .is_some()
            {
                result.issues.push(CapabilityIssue {
                    kind: CapabilityKind::Filters,
                    message: "Collection search capabilities require search-offerings".to_owned(),
                    scope: CapabilityScope::Collection,
                });
            }
            return Ok(resolution);
        }
        let mut sorts = BTreeMap::new();
        let mut sort_scopes = BTreeMap::new();
        let sources = [
            (
                inspection.document.search_capabilities.as_ref(),
                CapabilityScope::Service,
            ),
            (
                collection.and_then(|value| value.search_capabilities.as_ref()),
                CapabilityScope::Collection,
            ),
        ];
        for (capabilities, scope) in sources {
            let Some(capabilities) = capabilities else {
                continue;
            };
            self.add_filters(result, &mut resolution.filters, scope, capabilities)
                .await;
            self.add_sorts(
                result,
                &mut resolution.sorts,
                &mut sorts,
                &mut sort_scopes,
                scope,
                capabilities,
            )
            .await;
        }
        for (id, definition) in sorts {
            let filters = definition
                .keys
                .iter()
                .filter_map(|key| result.filters.get(&key.filter_id).cloned())
                .collect::<Vec<_>>();
            if filters.len() != definition.keys.len() {
                resolution.sorts.quarantined.insert(id.clone());
                result.issues.push(CapabilityIssue {
                    kind: CapabilityKind::Sorts,
                    message: format!("Sort {id} references an unavailable filter"),
                    scope: sort_scopes[&id],
                });
                continue;
            }
            result.sorts.insert(
                id,
                ResolvedSortDefinition {
                    definition,
                    filters,
                },
            );
        }
        Ok(resolution)
    }

    async fn add_filters(
        &self,
        result: &mut SearchCapabilityCatalog,
        state: &mut SourceState,
        scope: CapabilityScope,
        capabilities: &SearchCapabilities,
    ) {
        let Some(source) = &capabilities.filters else {
            return;
        };
        let values = if let Some(link) = &source.linked {
            match self.load_filter_pages(&link.href).await {
                Ok(values) => values,
                Err(error) => {
                    state.unresolved = true;
                    result.issues.push(CapabilityIssue {
                        kind: CapabilityKind::Filters,
                        message: error.to_string(),
                        scope,
                    });
                    return;
                }
            }
        } else {
            source.inline.clone()
        };
        let duplicates = duplicate_ids(
            values.iter().map(|value| value.id.as_str()),
            &result.filters,
        );
        state.quarantined.extend(duplicates.iter().cloned());
        for duplicate in &duplicates {
            result.filters.remove(duplicate);
        }
        let accepted = values
            .iter()
            .filter(|value| !duplicates.contains(&value.id))
            .count();
        if result.filters.len() + accepted > MAXIMUM_FILTERS {
            result.issues.push(CapabilityIssue {
                kind: CapabilityKind::Filters,
                message: "Effective filters exceed 1024 entries".to_owned(),
                scope,
            });
            return;
        }
        for value in values {
            if !duplicates.contains(&value.id) {
                result.filters.insert(value.id.clone(), value);
            }
        }
        report_duplicates(
            &duplicates,
            CapabilityKind::Filters,
            scope,
            &mut result.issues,
        );
    }

    async fn add_sorts(
        &self,
        result: &mut SearchCapabilityCatalog,
        state: &mut SourceState,
        target: &mut BTreeMap<String, SortDefinition>,
        scopes: &mut BTreeMap<String, CapabilityScope>,
        scope: CapabilityScope,
        capabilities: &SearchCapabilities,
    ) {
        let Some(source) = &capabilities.sorts else {
            return;
        };
        let values = if let Some(link) = &source.linked {
            match self.load_sort_pages(&link.href).await {
                Ok(values) => values,
                Err(error) => {
                    state.unresolved = true;
                    result.issues.push(CapabilityIssue {
                        kind: CapabilityKind::Sorts,
                        message: error.to_string(),
                        scope,
                    });
                    return;
                }
            }
        } else {
            source.inline.clone()
        };
        let duplicates = duplicate_ids(values.iter().map(|value| value.id.as_str()), target);
        state.quarantined.extend(duplicates.iter().cloned());
        for duplicate in &duplicates {
            target.remove(duplicate);
            scopes.remove(duplicate);
        }
        let accepted = values
            .iter()
            .filter(|value| !duplicates.contains(&value.id))
            .count();
        if target.len() + accepted > MAXIMUM_SORTS {
            result.issues.push(CapabilityIssue {
                kind: CapabilityKind::Sorts,
                message: "Effective sorts exceed 128 entries".to_owned(),
                scope,
            });
            return;
        }
        for value in values {
            if !duplicates.contains(&value.id) {
                scopes.insert(value.id.clone(), scope);
                target.insert(value.id.clone(), value);
            }
        }
        report_duplicates(
            &duplicates,
            CapabilityKind::Sorts,
            scope,
            &mut result.issues,
        );
    }

    async fn load_filter_pages(
        &self,
        reference: &str,
    ) -> Result<Vec<FilterDefinition>, AgentError> {
        let mut values = Vec::new();
        let mut next = reference.to_owned();
        let mut visited = BTreeSet::new();
        for _ in 0..MAXIMUM_CAPABILITY_PAGES {
            if next.is_empty() {
                return Ok(values);
            }
            let target = resolve_reference(&next, self.service_origin())?;
            if !visited.insert(target.to_string()) {
                return Err(AgentError::InvalidResponse(
                    "ODP capability pagination loop detected".to_owned(),
                ));
            }
            let data = self
                .linked_odp(
                    target,
                    CacheResource::FilterDefinitions,
                    validate_filter_page,
                )
                .await?;
            let page =
                parse_filter_definition_page(&normalize_agent_response(&data, "filter-page")?)?;
            values.extend(page.items);
            next = page.next;
        }
        if next.is_empty() {
            Ok(values)
        } else {
            Err(AgentError::InvalidResponse(
                "ODP capability source exceeded 16 pages".to_owned(),
            ))
        }
    }

    async fn load_sort_pages(&self, reference: &str) -> Result<Vec<SortDefinition>, AgentError> {
        let mut values = Vec::new();
        let mut next = reference.to_owned();
        let mut visited = BTreeSet::new();
        for _ in 0..MAXIMUM_CAPABILITY_PAGES {
            if next.is_empty() {
                return Ok(values);
            }
            let target = resolve_reference(&next, self.service_origin())?;
            if !visited.insert(target.to_string()) {
                return Err(AgentError::InvalidResponse(
                    "ODP capability pagination loop detected".to_owned(),
                ));
            }
            let data = self
                .linked_odp(target, CacheResource::SortDefinitions, validate_sort_page)
                .await?;
            let page = parse_sort_definition_page(&normalize_agent_response(&data, "sort-page")?)?;
            values.extend(page.items);
            next = page.next;
        }
        if next.is_empty() {
            Ok(values)
        } else {
            Err(AgentError::InvalidResponse(
                "ODP capability source exceeded 16 pages".to_owned(),
            ))
        }
    }
}

fn duplicate_ids<'a, T>(
    values: impl Iterator<Item = &'a str>,
    existing: &BTreeMap<String, T>,
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for value in values {
        if !seen.insert(value) || existing.contains_key(value) {
            duplicates.insert(value.to_owned());
        }
    }
    duplicates
}

fn report_duplicates(
    duplicates: &BTreeSet<String>,
    kind: CapabilityKind,
    scope: CapabilityScope,
    issues: &mut Vec<CapabilityIssue>,
) {
    if !duplicates.is_empty() {
        issues.push(CapabilityIssue {
            kind,
            message: format!(
                "Duplicate {}: {}",
                match kind {
                    CapabilityKind::Filters => "filters",
                    CapabilityKind::Sorts => "sorts",
                },
                duplicates.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
            scope,
        });
    }
}

fn resolve_reference(reference: &str, origin: &str) -> Result<Url, AgentError> {
    let base = Url::parse(origin).map_err(|error| AgentError::InvalidRequest(error.to_string()))?;
    let target = base
        .join(reference)
        .map_err(|error| AgentError::InvalidResponse(error.to_string()))?;
    if !matches!(target.scheme(), "http" | "https") || target.host_str().is_none() {
        return Err(AgentError::InvalidResponse(
            "ODP capability reference must use HTTP or HTTPS".to_owned(),
        ));
    }
    Ok(target)
}

fn validate_filter_page(data: &[u8]) -> Result<(), AgentError> {
    parse_filter_definition_page(&normalize_agent_response(data, "filter-page")?)?;
    Ok(())
}

fn validate_sort_page(data: &[u8]) -> Result<(), AgentError> {
    parse_sort_definition_page(&normalize_agent_response(data, "sort-page")?)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRefinement {
    pub definition: FilterDefinition,
    pub group: RefinementGroup,
}

#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefinementIssueKind {
    InvalidValue,
    DuplicateValue,
    UnresolvedFilter,
    UnrequestedGroup,
    DuplicateGroup,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RefinementIssue {
    pub filter_id: String,
    pub kind: RefinementIssueKind,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RefinementDetails {
    pub resolved: Vec<ResolvedRefinement>,
    pub issues: Vec<RefinementIssue>,
}

impl SearchCapabilityCatalog {
    pub(crate) fn normalize_refinements(
        &self,
        requested: &[String],
        groups: &mut Vec<RefinementGroup>,
    ) -> RefinementDetails {
        use RefinementIssueKind as Kind;
        let mut details = RefinementDetails::default();
        let mut seen = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        for group in groups.iter() {
            if !seen.insert(&group.filter_id) {
                duplicates.insert(group.filter_id.clone());
            }
        }
        let mut reported = BTreeSet::new();
        groups.retain(|group| {
            let id = &group.filter_id;
            let kind = if !requested.contains(id) {
                Kind::UnrequestedGroup
            } else if duplicates.contains(id) {
                Kind::DuplicateGroup
            } else if let Some(definition) = self.filters.get(id).filter(|d| d.refinable) {
                let ty = definition.filter_type;
                if !group.values.iter().all(|b| accepts(ty, &b.value)) {
                    Kind::InvalidValue
                } else if !distinct_buckets(ty, group) {
                    Kind::DuplicateValue
                } else {
                    details.resolved.push(ResolvedRefinement {
                        definition: definition.clone(),
                        group: group.clone(),
                    });
                    return true;
                }
            } else {
                Kind::UnresolvedFilter
            };
            if reported.insert(id.clone()) {
                details.issues.push(RefinementIssue {
                    filter_id: id.clone(),
                    kind,
                });
            }
            false
        });
        details
    }
}

fn distinct_buckets(ty: FilterType, group: &RefinementGroup) -> bool {
    if matches!(ty, FilterType::Decimal | FilterType::DateTime) {
        let values: Vec<_> = group.values.iter().map(|b| b.value.clone()).collect();
        return distinct_values(ty, &values);
    }
    group.values.iter().enumerate().all(|(i, bucket)| {
        group.values[..i].iter().all(|prior| {
            if ty == FilterType::Number && (bucket.value.is_f64() || prior.value.is_f64()) {
                bucket.value.as_f64() != prior.value.as_f64()
            } else {
                bucket.value != prior.value
            }
        })
    })
}

fn selection_error<const N: usize>(
    path: String,
    keyword: &str,
    params: [(&str, serde_json::Value); N],
) -> AgentError {
    AgentError::Parse(ParseError::Validation(ValidationError {
        document_type: "Offering search request".into(),
        issues: vec![ValidationIssue {
            path,
            keyword: keyword.into(),
            message: "Unsupported Offering search constraint".into(),
            params: params
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        }],
    }))
}

impl ServiceClient {
    pub(crate) async fn validate_selection(
        &self,
        inspection: &Inspection,
        request: &OfferingSearchRequest,
    ) -> Result<SearchCapabilityCatalog, AgentError> {
        if request.filters.is_empty() && request.refinements.is_empty() && request.sort.is_empty() {
            return Ok(SearchCapabilityCatalog::default());
        }
        let scoped = !request.collection_id.is_empty();
        let collection = if scoped
            && inspection
                .document
                .operations
                .iter()
                .any(|op| op.name == Operation::GetCollection)
        {
            Some(self.get_collection(&request.collection_id).await?)
        } else {
            None
        };
        let Resolution {
            catalog,
            filters,
            sorts,
        } = self
            .resolve_search_capabilities(inspection, collection.as_ref())
            .await?;
        let missing_collection = scoped && collection.is_none();
        use serde_json::json;
        for (index, filter) in request.filters.iter().enumerate() {
            let definition = catalog.filters.get(&filter.id);
            if let Some(definition) = definition {
                if !definition.operators.contains(&filter.operator) {
                    return Err(selection_error(
                        format!("/filters/{index}/operator"),
                        "operator",
                        [
                            ("id", json!(filter.id)),
                            ("operator", json!(filter.operator)),
                            ("allowed", json!(definition.operators)),
                        ],
                    ));
                }
            } else if !filters.may_resolve(&filter.id, missing_collection) {
                return Err(selection_error(
                    format!("/filters/{index}/id"),
                    "filter",
                    [("id", json!(filter.id))],
                ));
            }
            let scalar = |v: &serde_json::Value| {
                !v.is_array() && definition.is_none_or(|d| accepts(d.filter_type, v))
            };
            let valid = match filter.operator {
                FilterOperator::Exists => filter.value.is_boolean(),
                FilterOperator::In => filter.value.as_array().is_some_and(|values| {
                    values.iter().all(scalar)
                        && definition.is_none_or(|d| distinct_values(d.filter_type, values))
                }),
                _ => scalar(&filter.value),
            };
            if !valid {
                let expected = if filter.operator == FilterOperator::Exists {
                    json!("boolean")
                } else {
                    definition.map_or_else(|| json!("scalar"), |d| json!(d.filter_type))
                };
                return Err(selection_error(
                    format!("/filters/{index}/value"),
                    "value",
                    [
                        ("id", json!(filter.id)),
                        ("operator", json!(filter.operator)),
                        ("expected", expected),
                    ],
                ));
            }
        }
        if !request.sort.is_empty()
            && !catalog.sorts.contains_key(&request.sort)
            && !sorts.may_resolve(&request.sort, missing_collection)
        {
            return Err(selection_error(
                "/sort".into(),
                "sort",
                [("id", json!(request.sort))],
            ));
        }
        let unsupported: Vec<_> = request
            .refinements
            .iter()
            .filter(|id| {
                !catalog.filters.get(*id).map_or_else(
                    || filters.may_resolve(id, missing_collection),
                    |f| f.refinable,
                )
            })
            .collect();
        if !unsupported.is_empty() {
            return Err(selection_error(
                "/refinements".into(),
                "refinement",
                [("ids", json!(unsupported))],
            ));
        }
        Ok(catalog)
    }
}

// JSON Schema checks uniqueItems before catalog resolution. Decimal strings
// and timestamps also have type-specific equality (ODP Filter Value Model).
// RFC 3339 offsets use whole minutes. Keep the seconds field separate because
// Jiff clamps leap seconds and its fractional precision stops at nanoseconds.
fn timestamp_key(value: &str) -> Option<(i64, &str)> {
    use jiff::{civil::DateTime, fmt::temporal::Pieces};

    let (minute, rest) = value.split_at_checked(17)?;
    let (seconds, offset) = rest.split_at(rest.find(['Z', 'z', '+', '-'])?);
    let seconds = if seconds.contains('.') {
        seconds.trim_end_matches('0').trim_end_matches('.')
    } else {
        seconds
    };
    let input = format!("{minute}00{offset}");
    let parts = Pieces::parse(&input).ok()?;
    // Civil arithmetic covers the full four-digit year range, including late 9999.
    let local = DateTime::from_parts(parts.date(), parts.time()?);
    let utc = local.duration_since(DateTime::ZERO).as_secs()
        - i64::from(parts.to_numeric_offset()?.seconds());
    Some((utc, seconds))
}

fn distinct_values(kind: FilterType, values: &[serde_json::Value]) -> bool {
    match kind {
        FilterType::Decimal => {
            let mut seen = BTreeSet::new();
            values.iter().all(|v| {
                v.as_str().is_some_and(|s| {
                    let key = if s.contains('.') {
                        s.trim_end_matches('0').trim_end_matches('.')
                    } else {
                        s
                    };
                    seen.insert(if key == "-0" { "0" } else { key })
                })
            })
        }
        FilterType::DateTime => {
            let mut seen = BTreeSet::new();
            values.iter().all(|v| {
                v.as_str()
                    .and_then(timestamp_key)
                    .is_some_and(|key| seen.insert(key))
            })
        }
        _ => true,
    }
}

fn accepts(kind: FilterType, value: &serde_json::Value) -> bool {
    use std::sync::LazyLock;
    fn format_validator(format: &str) -> jsonschema::Validator {
        jsonschema::options()
            .should_validate_formats(true)
            .build(&serde_json::json!({"type":"string","format":format}))
            .expect("static filter format schema")
    }
    static DATE: LazyLock<jsonschema::Validator> = LazyLock::new(|| format_validator("date"));
    static DATE_TIME: LazyLock<jsonschema::Validator> =
        LazyLock::new(|| format_validator("date-time"));
    match kind {
        FilterType::Boolean => value.is_boolean(),
        FilterType::Integer => value.is_i64() || value.is_u64(),
        FilterType::Number => value.is_number(),
        FilterType::String => value.is_string(),
        FilterType::Date => DATE.is_valid(value),
        FilterType::DateTime => DATE_TIME.is_valid(value),
        FilterType::Decimal => value.as_str().is_some_and(|s| {
            let s = s.strip_prefix('-').unwrap_or(s);
            let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
            let (whole, fraction) = s.split_once('.').map_or((s, true), |(a, b)| (a, digits(b)));
            fraction && digits(whole) && (whole == "0" || !whole.starts_with('0'))
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use async_trait::async_trait;
    use odp_directory::{HttpRequest, HttpResponse, Transport, TransportError};

    use super::*;

    struct DocumentTransport;

    #[async_trait]
    impl Transport for DocumentTransport {
        async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Ok(HttpResponse {
                body: br#"{"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Plants","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"},{"authentication":"not-required","name":"search-offerings"}],"search_capabilities":{"filters":{"inline":[{"description":"Exact price","id":"price","operators":["eq"],"title":"Price","type":"number"}]},"sorts":{"inline":[{"description":"Lowest price first","id":"price-lowest","keys":[{"direction":"ascending","filter_id":"price","missing":"last"}],"title":"Lowest price"}]}}}"#.to_vec(),
                headers: BTreeMap::from([(
                    "content-type".to_owned(),
                    "application/odp+json".to_owned(),
                )]),
                status: 200,
            })
        }
    }

    #[tokio::test]
    async fn resolves_inline_sorts_to_their_filters() {
        let client =
            ServiceClient::with_transport("https://plants.example", Arc::new(DocumentTransport))
                .unwrap();
        let catalog = client.get_offering_search_capabilities(None).await.unwrap();
        assert!(catalog.issues.is_empty());
        assert_eq!(catalog.filters["price"].title, "Price");
        assert_eq!(catalog.sorts["price-lowest"].filters[0].id, "price");
    }

    /// A validated document never carries one, so the helper's own guard is checked here.
    #[test]
    fn refuses_a_capability_reference_that_is_not_an_http_url() {
        for reference in ["mailto:filters@plants.example", "file:///filters.json"] {
            let error = resolve_reference(reference, "https://plants.example").unwrap_err();
            assert!(error.to_string().contains("HTTP"), "{reference}: {error}");
        }
    }

    #[test]
    fn refuses_a_capability_reference_it_has_no_base_for() {
        let error = resolve_reference("/filters", "not a base").unwrap_err();
        assert!(matches!(error, AgentError::InvalidRequest(_)), "{error}");
    }
}
