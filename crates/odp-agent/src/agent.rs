use std::sync::Arc;

use futures::{StreamExt, stream};
use odp_core::{Offering, OfferingSearchRequest, Representation};
use odp_directory::{
    DirectoryClient, DirectoryError, DirectoryService, Environment, IterationOptions, SearchRequest,
};

use crate::{AgentError, OfferingSearchResult, RefinementDetails, ServiceClient, TraversalOptions};

pub trait ServiceClientFactory: Send + Sync {
    fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError>;
}

struct DefaultServiceClientFactory;

impl ServiceClientFactory for DefaultServiceClientFactory {
    fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
        ServiceClient::new(&service.service_origin)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FederatedSearchRequest {
    pub concurrency: usize,
    pub max_offerings_per_service: usize,
    pub max_services: usize,
    pub offerings: OfferingSearchRequest,
    pub services: SearchRequest,
}

#[derive(Debug)]
pub struct DiscoveryEvent {
    pub issue: Option<AgentError>,
    pub offering: Option<Offering>,
    pub service: DirectoryService,
}

#[derive(Debug)]
pub struct ServiceSearchResult {
    pub service: DirectoryService,
    pub offerings: OfferingSearchResult,
    /// A failed continuation leaves all previously validated pages in `offerings`.
    pub issue: Option<AgentError>,
}

#[derive(Debug)]
pub struct ServiceSearchDetails {
    pub result: ServiceSearchResult,
    pub refinements: RefinementDetails,
}

impl From<DirectoryError> for AgentError {
    fn from(error: DirectoryError) -> Self {
        match error {
            DirectoryError::ResponseTooLarge { limit } => Self::ResponseTooLarge { limit },
            DirectoryError::Request {
                status, message, ..
            } => Self::Request { status, message },
            other => Self::Directory(other.to_string()),
        }
    }
}

pub struct Agent {
    directory: DirectoryClient,
    factory: Arc<dyn ServiceClientFactory>,
}

impl Agent {
    pub fn with_read_retry_policy(mut self, policy: crate::ReadRetryPolicy) -> Self {
        self.directory = self.directory.with_read_retry_policy(policy);
        self
    }

    pub fn new(environment: Environment) -> Result<Self, AgentError> {
        let directory = DirectoryClient::new(environment)?;
        Ok(Self {
            directory,
            factory: Arc::new(DefaultServiceClientFactory),
        })
    }

    pub fn with_clients(
        directory: DirectoryClient,
        factory: Arc<dyn ServiceClientFactory>,
    ) -> Self {
        Self { directory, factory }
    }

    pub const fn environment(&self) -> Environment {
        self.directory.environment()
    }

    pub async fn search_offerings_across_services(
        &self,
        request: &FederatedSearchRequest,
    ) -> Result<Vec<DiscoveryEvent>, AgentError> {
        let mut events = Vec::new();
        for result in self.search_offerings_by_service(request).await? {
            for offering in result.offerings.items {
                events.push(DiscoveryEvent {
                    issue: None,
                    offering: Some(offering),
                    service: result.service.clone(),
                });
            }
            if let Some(issue) = result.issue {
                events.push(DiscoveryEvent {
                    issue: Some(issue),
                    offering: None,
                    service: result.service,
                });
            }
        }
        Ok(events)
    }

    pub async fn search_offerings_by_service(
        &self,
        request: &FederatedSearchRequest,
    ) -> Result<Vec<ServiceSearchResult>, AgentError> {
        Ok(self
            .search_offerings_by_service_with_details(request)
            .await?
            .into_iter()
            .map(|details| details.result)
            .collect())
    }

    pub async fn search_offerings_by_service_with_details(
        &self,
        request: &FederatedSearchRequest,
    ) -> Result<Vec<ServiceSearchDetails>, AgentError> {
        let maximum_services = bounded(request.max_services, 10, 100, "max_services")?;
        let maximum_offerings = bounded(
            request.max_offerings_per_service,
            10,
            100,
            "max_offerings_per_service",
        )?;
        let concurrency = bounded(request.concurrency, 4, 16, "concurrency")?;
        let (directory, budget) = self.directory.for_read();
        let budget = &budget;
        let services = directory
            .collect_services(
                &request.services,
                IterationOptions {
                    max_items: maximum_services,
                    max_pages: 0,
                },
            )
            .await?;
        let offerings = request.offerings.clone();
        let factory = &self.factory;
        let mut results = stream::iter(services.into_iter().enumerate().map(|(index, service)| {
            let offerings = offerings.clone();
            async move {
                let mut collected = OfferingSearchResult::default();
                let mut refinements = RefinementDetails::default();
                let issue = match factory.create(&service) {
                    Ok(client) => client
                        .in_operation(budget)
                        .collect_offerings(
                            has_search(&offerings).then_some(&offerings),
                            Representation::Terse,
                            offerings.limit,
                            TraversalOptions {
                                max_items: maximum_offerings,
                                max_pages: 0,
                            },
                            &mut collected,
                            Some(&mut refinements),
                        )
                        .await
                        .err(),
                    Err(error) => Some(error),
                };
                (
                    index,
                    ServiceSearchDetails {
                        refinements,
                        result: ServiceSearchResult {
                            service,
                            offerings: collected,
                            issue,
                        },
                    },
                )
            }
        }))
        .buffer_unordered(concurrency)
        .collect::<Vec<_>>()
        .await;
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(results.into_iter().map(|(_, result)| result).collect())
    }
}

fn has_search(request: &OfferingSearchRequest) -> bool {
    !request.query.is_empty()
        || !request.filters.is_empty()
        || request.include_descendants
        || !request.sort.is_empty()
        || !request.refinements.is_empty()
        || !request.collection_id.is_empty()
}

fn bounded(value: usize, fallback: usize, maximum: usize, name: &str) -> Result<usize, AgentError> {
    let value = if value == 0 { fallback } else { value };
    if value > maximum {
        return Err(AgentError::InvalidRequest(format!(
            "{name} must be from 1 through {maximum}"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use async_trait::async_trait;
    use odp_directory::{HttpRequest, HttpResponse, Transport, TransportError};

    use super::*;

    struct DirectoryTransport;

    #[async_trait]
    impl Transport for DirectoryTransport {
        async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Ok(json_response(br#"{"items":[{"description":"One","indexed_at":"2026-08-25T00:00:00Z","language":"en","localizations":["en"],"name":"One","operations":[],"service_origin":"https://one.example"},{"description":"Two","indexed_at":"2026-08-25T00:00:00Z","language":"en","localizations":["en"],"name":"Two","operations":[],"service_origin":"https://two.example"}]}"#))
        }
    }

    struct ServiceTransport;

    #[async_trait]
    impl Transport for ServiceTransport {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            if request.url.ends_with("/.well-known/odp") {
                let mut doc = serde_json::json!({"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Plants","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"},{"authentication":"not-required","name":"search-offerings"}]});
                let kind = if request.url.starts_with("https://one.example") {
                    "boolean"
                } else {
                    "string"
                };
                doc["search_capabilities"] = serde_json::json!({"filters":{"inline":[{"id":"available","title":"Available","description":"Availability","type":kind,"operators":["eq"],"refinable":true}]}});
                return Ok(odp_response(&serde_json::to_vec(&doc).unwrap()));
            }
            if request.url.ends_with("?cursor=a%2Fb") {
                return Ok(odp_response(br#"{"items":[{"id":"extra","name":"Extra"},{"id":"third","name":"Third"}],"odp_version":"1.0"}"#));
            }
            if request.method == "POST"
                && serde_json::from_slice::<OfferingSearchRequest>(&request.body)
                    .unwrap()
                    .refinements
                    == ["available"]
            {
                let (value, count) = if request.url.starts_with("https://one.example") {
                    (serde_json::json!(true), 40)
                } else {
                    (serde_json::json!("true"), 70)
                };
                let page = serde_json::json!({
                    "odp_version":"1.0", "items":[{"id":"plant","name":"Plant"}],
                    "next":"/odp/offerings/search?cursor=a%2Fb",
                    "refinements":[{"filter_id":"available","values":[{"value":value,"count":count}]}]
                });
                return Ok(odp_response(&serde_json::to_vec(&page).unwrap()));
            }
            let id = if request.url.starts_with("https://one.example") {
                "one"
            } else {
                "two"
            };
            Ok(odp_response(
                format!(
                    r#"{{"items":[{{"id":"{id}","name":"Plant {id}","odp_version":"1.0"}}],"odp_version":"1.0"}}"#
                )
                .as_bytes(),
            ))
        }
    }

    struct Factory;

    impl ServiceClientFactory for Factory {
        fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
            ServiceClient::with_transport(&service.service_origin, Arc::new(ServiceTransport))
        }
    }

    fn json_response(body: &[u8]) -> HttpResponse {
        HttpResponse {
            body: body.to_vec(),
            headers: BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            status: 200,
        }
    }

    fn odp_response(body: &[u8]) -> HttpResponse {
        HttpResponse {
            body: body.to_vec(),
            headers: BTreeMap::from([(
                "content-type".to_owned(),
                "application/odp+json".to_owned(),
            )]),
            status: 200,
        }
    }

    #[tokio::test]
    async fn retains_each_services_initial_groups_across_bounded_traversal() {
        let directory =
            DirectoryClient::with_transport(Environment::Production, Arc::new(DirectoryTransport));
        let agent = Agent::with_clients(directory, Arc::new(Factory));
        let request = FederatedSearchRequest {
            max_offerings_per_service: 2,
            offerings: OfferingSearchRequest {
                query: "plant".into(),
                refinements: vec!["available".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let results = agent.search_offerings_by_service(&request).await.unwrap();
        assert_eq!(results.len(), 2);
        for (service, (name, value, count)) in results.into_iter().zip([
            ("One", serde_json::json!(true), 40),
            ("Two", serde_json::json!("true"), 70),
        ]) {
            assert_eq!(service.service.name, name);
            assert!(service.issue.is_none());
            let result = service.offerings;
            assert_eq!(result.items.len(), 2);
            assert_eq!(result.items[1].id, "extra");
            assert_eq!(result.refinements.len(), 1);
            let group = &result.refinements[0];
            assert_eq!(group.filter_id, "available");
            assert_eq!(group.values.len(), 1);
            assert_eq!(group.values[0].value, value);
            assert_eq!(group.values[0].count, count);
        }
        assert_eq!(
            agent
                .search_offerings_across_services(&request)
                .await
                .unwrap()
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn preserves_directory_order_across_concurrent_service_searches() {
        let directory =
            DirectoryClient::with_transport(Environment::Production, Arc::new(DirectoryTransport));
        let agent = Agent::with_clients(directory, Arc::new(Factory));
        let events = agent
            .search_offerings_across_services(&FederatedSearchRequest {
                concurrency: 2,
                ..FederatedSearchRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].service.name, "One");
        assert_eq!(events[1].service.name, "Two");
    }

    /// A search request drives the search operation; a bare request just lists.
    #[tokio::test]
    async fn searches_a_service_only_when_the_request_asks_a_question() {
        let recorder = Arc::new(RecordingFactory::default());
        let directory =
            DirectoryClient::with_transport(Environment::Production, Arc::new(DirectoryTransport));
        let agent = Agent::with_clients(directory, recorder.clone());

        agent
            .search_offerings_across_services(&FederatedSearchRequest {
                offerings: OfferingSearchRequest {
                    query: "rubber".to_owned(),
                    ..OfferingSearchRequest::default()
                },
                ..FederatedSearchRequest::default()
            })
            .await
            .unwrap();

        let urls = recorder.urls();
        assert!(
            urls.iter().any(|url| url.contains("/offerings/search")),
            "{urls:?}"
        );
    }

    /// FED-04: one Service that cannot answer is reported, and the others still report offerings.
    #[tokio::test]
    async fn reports_a_failing_service_without_losing_the_others() {
        struct HalfBroken;

        impl ServiceClientFactory for HalfBroken {
            fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
                if service.service_origin.starts_with("https://one.example") {
                    return Err(AgentError::InvalidRequest("no client for One".to_owned()));
                }
                ServiceClient::with_transport(&service.service_origin, Arc::new(ServiceTransport))
            }
        }

        let directory =
            DirectoryClient::with_transport(Environment::Production, Arc::new(DirectoryTransport));
        let agent = Agent::with_clients(directory, Arc::new(HalfBroken));
        let results = agent
            .search_offerings_by_service(&FederatedSearchRequest::default())
            .await
            .unwrap();
        assert!(results[0].issue.is_some());
        assert!(results[1].offerings.refinements.is_empty());
        let events = agent
            .search_offerings_across_services(&FederatedSearchRequest::default())
            .await
            .unwrap();

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].service.name, "One");
        assert!(events[0].offering.is_none());
        assert!(events[0].issue.is_some());
        assert!(events[1].offering.is_some());
        assert!(events[1].issue.is_none());
    }

    /// Each bound has a ceiling, so a request asking for more is refused before anything is sent.
    #[tokio::test]
    async fn refuses_a_request_that_asks_for_more_than_the_bounds_allow() {
        let directory =
            DirectoryClient::with_transport(Environment::Production, Arc::new(DirectoryTransport));
        let agent = Agent::with_clients(directory, Arc::new(Factory));

        for (request, name) in [
            (
                FederatedSearchRequest {
                    max_services: 101,
                    ..FederatedSearchRequest::default()
                },
                "max_services",
            ),
            (
                FederatedSearchRequest {
                    max_offerings_per_service: 101,
                    ..FederatedSearchRequest::default()
                },
                "max_offerings_per_service",
            ),
            (
                FederatedSearchRequest {
                    concurrency: 17,
                    ..FederatedSearchRequest::default()
                },
                "concurrency",
            ),
        ] {
            let error = agent
                .search_offerings_across_services(&request)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(name), "{name}: {error}");
        }
    }

    #[test]
    fn builds_an_agent_for_an_environment_it_keeps() {
        let agent = Agent::new(Environment::Sandbox).unwrap();
        assert_eq!(agent.environment(), Environment::Sandbox);
    }

    /// The default factory reaches the Service Origin the Directory listed.
    #[test]
    fn builds_a_default_client_for_a_listed_service() {
        let service: DirectoryService = serde_json::from_str(
            r#"{"description":"One","indexed_at":"2026-08-25T00:00:00Z","language":"en","localizations":["en"],"name":"One","operations":[],"service_origin":"https://plants.example"}"#,
        )
        .unwrap();
        let client = DefaultServiceClientFactory.create(&service).unwrap();
        assert_eq!(client.service_origin(), "https://plants.example");
    }

    #[derive(Clone)]
    struct FailingPages {
        scenario: &'static str,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ServiceClientFactory for FailingPages {
        fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
            ServiceClient::with_transport(&service.service_origin, Arc::new(self.clone()))
        }
    }

    #[async_trait]
    impl Transport for FailingPages {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            if request.url.starts_with("https://two.example")
                && !request.url.ends_with("/.well-known/odp")
            {
                return Ok(odp_response(
                    br#"{"odp_version":"1.0","items":[{"id":"two","name":"Other"}]}"#,
                ));
            }
            if request.url.ends_with("/.well-known/odp") {
                return ServiceTransport.send(request).await;
            }
            self.calls.lock().unwrap().push(request.method.clone());
            if self.scenario == "first" || request.url.ends_with("/next") {
                match self.scenario {
                    "invalid" => {
                        return Ok(odp_response(
                            br#"{"odp_version":"1.0","items":[{"id":"bad","name":"Bad"},{}]}"#,
                        ));
                    }
                    "groups" => return Ok(odp_response(br#"{"odp_version":"1.0","items":[{"id":"bad","name":"Bad"}],"refinements":[{"filter_id":"available","values":[{"value":true,"count":2}]}]}"#)),
                    "cancel" => return std::future::pending().await,
                    _ => {
                        return Ok(HttpResponse {
                            status: 429,
                            headers: BTreeMap::from([("retry-after".into(), "60".into())]),
                            body: Vec::new(),
                        });
                    }
                }
            }
            let items: Vec<_> = (0..10)
                .map(|i| serde_json::json!({"id":format!("item{i}"),"name":"Plant"}))
                .collect();
            let mut page = serde_json::json!({"odp_version":"1.0","items":items,"next":"/next"});
            if request.method == "POST" {
                page["refinements"] = serde_json::json!([{"filter_id":"available","values":[{"value":true,"count":40}]}]);
            }
            Ok(odp_response(&serde_json::to_vec(&page).unwrap()))
        }
    }

    #[tokio::test]
    async fn preserves_only_validated_pages_before_a_service_issue() {
        for search in [false, true] {
            for scenario in ["429", "invalid", "groups", "first", "cap", "cancel"] {
                let factory = Arc::new(FailingPages {
                    scenario,
                    calls: Arc::default(),
                });
                let directory = DirectoryClient::with_transport(
                    Environment::Sandbox,
                    Arc::new(DirectoryTransport),
                );
                let agent = Agent::with_clients(directory, factory.clone());
                let mut request = FederatedSearchRequest {
                    max_offerings_per_service: if scenario == "cap" { 10 } else { 11 },
                    ..Default::default()
                };
                if search {
                    request.offerings.query = "plant".into();
                    request.offerings.refinements.push("available".into());
                }
                let mut calls = vec![if search { "POST" } else { "GET" }];
                if !matches!(scenario, "first" | "cap") {
                    calls.push("GET");
                }
                if scenario == "cancel" {
                    assert!(
                        futures::FutureExt::now_or_never(
                            agent.search_offerings_by_service(&request)
                        )
                        .is_none()
                    );
                    assert_eq!(*factory.calls.lock().unwrap(), calls);
                    assert_eq!(Arc::strong_count(&factory.calls), 1);
                    continue;
                }
                let results = agent.search_offerings_by_service(&request).await.unwrap();
                assert_eq!(*factory.calls.lock().unwrap(), calls);
                factory.calls.lock().unwrap().clear();
                let events = agent
                    .search_offerings_across_services(&request)
                    .await
                    .unwrap();
                assert_eq!(*factory.calls.lock().unwrap(), calls);
                let count = if scenario == "first" { 0 } else { 10 };
                assert_eq!(results.len(), 2);
                assert_eq!(results[0].offerings.items.len(), count);
                for (i, item) in results[0].offerings.items.iter().enumerate() {
                    assert_eq!(item.id, format!("item{i}"));
                    assert_eq!(events[i].offering.as_ref().unwrap(), item);
                }
                if search && count > 0 {
                    assert_eq!(results[0].offerings.refinements[0].values[0].count, 40);
                } else {
                    assert!(results[0].offerings.refinements.is_empty());
                }
                assert_eq!(events.len(), count + 1 + usize::from(scenario != "cap"));
                if scenario == "cap" {
                    assert!(results[0].issue.is_none());
                } else {
                    assert_eq!(events[count].service.name, "One");
                    assert!(events[count].offering.is_none());
                    for issue in [&results[0].issue, &events[count].issue] {
                        if matches!(scenario, "invalid" | "groups") {
                            assert!(issue.is_some());
                        } else {
                            assert!(matches!(
                                issue,
                                Some(AgentError::Request { status: 429, .. })
                            ));
                        }
                    }
                }
                assert!(results[1].issue.is_none());
                assert_eq!(results[1].offerings.items[0].id, "two");
                assert_eq!(events.last().unwrap().offering.as_ref().unwrap().id, "two");
            }
        }
    }

    /// A factory that records the URLs its clients are asked for.
    #[derive(Default)]
    struct RecordingFactory {
        urls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl RecordingFactory {
        fn urls(&self) -> Vec<String> {
            self.urls.lock().unwrap().clone()
        }
    }

    impl ServiceClientFactory for RecordingFactory {
        fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
            ServiceClient::with_transport(
                &service.service_origin,
                Arc::new(RecordingTransport {
                    urls: self.urls.clone(),
                }),
            )
        }
    }

    struct RecordingTransport {
        urls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Transport for RecordingTransport {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            self.urls.lock().unwrap().push(request.url.clone());
            ServiceTransport.send(request).await
        }
    }
    #[derive(Clone, Default)]
    struct MixedRefinements(Arc<std::sync::Mutex<Vec<String>>>);

    impl ServiceClientFactory for MixedRefinements {
        fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
            ServiceClient::with_transport(&service.service_origin, Arc::new(self.clone()))
        }
    }

    #[async_trait]
    impl Transport for MixedRefinements {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            use serde_json::json;
            self.0.lock().unwrap().push(request.method.clone());
            if request.url.ends_with("/.well-known/odp") {
                let mut response = ServiceTransport.send(request).await?;
                let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
                let defs = body["search_capabilities"]["filters"]["inline"]
                    .as_array_mut()
                    .unwrap();
                for (id, ty) in [
                    ("label", "string"),
                    ("price", "decimal"),
                    ("omitted", "string"),
                    ("repeated", "string"),
                ] {
                    defs.push(json!({"id":id,"type":ty,"operators":["eq"],"title":id,"description":id,"refinable":true}));
                }
                response.body = serde_json::to_vec(&body).unwrap();
                return Ok(response);
            }
            if request.url.ends_with("/next") {
                return Ok(HttpResponse {
                    status: 429,
                    headers: BTreeMap::from([("retry-after".into(), "60".into())]),
                    body: vec![],
                });
            }
            assert_eq!(request.method, "POST");
            let page = json!({"odp_version":"1.0","items":[{"id":"a","name":"A"}],"next":"/next",
            "refinements":[
                {"filter_id":"available","values":[{"value":"true","count":1}]},
                {"filter_id":"label","values":[{"value":"true","count":43,"count_relation":"lower_bound"}]},
                {"filter_id":"local","values":[{"value":true,"count":3}]},
                {"filter_id":"price","values":[{"value":"1.0","count":4},{"value":"1.00","count":5}]},
                {"filter_id":"other","values":[{"value":"a","count":1}]},
                {"filter_id":"repeated","values":[{"value":"a","count":1}]},
                {"filter_id":"repeated","values":[{"value":"b","count":2}]}
            ]});
            Ok(odp_response(&serde_json::to_vec(&page).unwrap()))
        }
    }

    #[tokio::test]
    async fn isolates_refinements_and_keeps_independent_continuation_errors() {
        use crate::RefinementIssueKind as Kind;
        let transport = Arc::new(MixedRefinements::default());
        let client =
            ServiceClient::with_transport("https://one.example", transport.clone()).unwrap();
        let request = FederatedSearchRequest {
            max_services: 1,
            offerings: OfferingSearchRequest {
                collection_id: "plants".into(),
                query: "plant".into(),
                refinements: [
                    "available",
                    "label",
                    "local",
                    "price",
                    "omitted",
                    "repeated",
                ]
                .map(String::from)
                .to_vec(),
                ..Default::default()
            },
            ..Default::default()
        };
        let first = client
            .search_offerings_details(&request.offerings, Representation::Terse)
            .await
            .unwrap();
        assert_eq!(first.page.items.len(), 1);
        assert_eq!(first.page.refinements.len(), 1);
        let resolved = &first.refinements.resolved;
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].definition.filter_type,
            odp_core::FilterType::String
        );
        assert_eq!(resolved[0].group, first.page.refinements[0]);
        assert_eq!(resolved[0].group.filter_id, "label");
        let bucket = &resolved[0].group.values[0];
        assert_eq!(bucket.value, "true");
        assert_eq!(bucket.count, 43);
        assert_eq!(bucket.count_relation, "lower_bound");
        let issues: Vec<_> = first
            .refinements
            .issues
            .iter()
            .map(|i| (i.filter_id.as_str(), i.kind))
            .collect();
        assert_eq!(
            issues,
            [
                ("available", Kind::InvalidValue),
                ("local", Kind::UnresolvedFilter),
                ("price", Kind::DuplicateValue),
                ("other", Kind::UnrequestedGroup),
                ("repeated", Kind::DuplicateGroup)
            ]
        );
        assert_eq!(*transport.0.lock().unwrap(), ["GET", "POST"]);
        let agent = Agent::with_clients(
            DirectoryClient::with_transport(Environment::Sandbox, Arc::new(DirectoryTransport)),
            transport.clone(),
        );
        transport.0.lock().unwrap().clear();
        let grouped = agent
            .search_offerings_by_service_with_details(&request)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(grouped.refinements, first.refinements);
        assert_eq!(grouped.result.offerings.items, first.page.items);
        assert_eq!(grouped.result.offerings.refinements, first.page.refinements);
        assert!(matches!(
            grouped.result.issue,
            Some(AgentError::Request { status: 429, .. })
        ));
        assert_eq!(*transport.0.lock().unwrap(), ["GET", "POST", "GET"]);
        let plain = client
            .search_offerings(&request.offerings, Representation::Terse)
            .await
            .unwrap();
        assert_eq!(plain, first.page);
        let legacy = agent
            .search_offerings_by_service(&request)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(legacy.offerings, grouped.result.offerings);
    }

    fn assert_value_issue(error: &AgentError) {
        let AgentError::Parse(odp_core::ParseError::Validation(error)) = error else {
            panic!("{error:?}");
        };
        assert_eq!(error.document_type, "Offering search request");
        assert_eq!(error.issues.len(), 1);
        let issue = &error.issues[0];
        assert_eq!(issue.path, "/filters/0/value");
        assert_eq!(issue.keyword, "value");
        assert_eq!(
            serde_json::json!(issue.params),
            serde_json::json!({"id":"available","operator":"eq","expected":"boolean"})
        );
    }

    #[derive(Default, Clone)]
    struct ScheduledReads {
        third_started: Arc<tokio::sync::Notify>,
        urls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ServiceClientFactory for ScheduledReads {
        fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
            ServiceClient::with_transport(&service.service_origin, Arc::new(self.clone()))
        }
    }

    #[async_trait]
    impl Transport for ScheduledReads {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            if request.url.ends_with("/.well-known/odp") {
                return ServiceTransport.send(request).await;
            }
            if request.url.contains("/odp/offerings") {
                self.urls.lock().unwrap().push(request.url.clone());
                if request.url.starts_with("https://one.example/") {
                    self.third_started.notified().await;
                } else if request.url.starts_with("https://three.example/") {
                    self.third_started.notify_one();
                }
                return Ok(odp_response(br#"{"odp_version":"1.0","items":[{"id":"a","name":"A"},{"id":"b","name":"B"}],"next":"/more"}"#));
            }
            let directory = DirectoryTransport.send(request).await?;
            let mut body: serde_json::Value = serde_json::from_slice(&directory.body).unwrap();
            let mut third = body["items"][0].clone();
            third["name"] = serde_json::json!("Three");
            third["service_origin"] = serde_json::json!("https://three.example");
            body["items"].as_array_mut().unwrap().push(third);
            Ok(json_response(&serde_json::to_vec(&body).unwrap()))
        }
    }

    #[tokio::test]
    async fn refills_browse_slots_and_preserves_directory_order_and_page_limits() {
        for limit in [0, 7] {
            let reads = Arc::new(ScheduledReads::default());
            let agent = Agent::with_clients(
                DirectoryClient::with_transport(Environment::Sandbox, reads.clone()),
                reads.clone(),
            );
            let request = FederatedSearchRequest {
                concurrency: 2,
                max_offerings_per_service: 1,
                offerings: OfferingSearchRequest {
                    limit,
                    ..Default::default()
                },
                ..Default::default()
            };
            let groups = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                agent.search_offerings_by_service(&request),
            )
            .await
            .expect("third Service must start while first waits")
            .unwrap();
            let names: Vec<_> = groups.iter().map(|g| g.service.name.as_str()).collect();
            assert_eq!(names, ["One", "Two", "Three"]);
            for group in groups {
                assert!(group.issue.is_none());
                assert_eq!(group.offerings.items.len(), 1);
            }
            let urls = reads.urls.lock().unwrap();
            assert_eq!(urls.len(), 3);
            for url in urls.iter() {
                let parsed = url::Url::parse(url).unwrap();
                let limits: Vec<_> = parsed
                    .query_pairs()
                    .filter(|(k, _)| k == "limit")
                    .map(|(_, v)| v)
                    .collect();
                if limit == 0 {
                    assert!(limits.is_empty());
                } else {
                    assert_eq!(limits, ["7"]);
                }
            }
        }
    }

    #[tokio::test]
    async fn each_service_validates_its_own_filter_before_search() {
        let factory = Arc::new(RecordingFactory::default());
        let agent = Agent::with_clients(
            DirectoryClient::with_transport(Environment::Sandbox, Arc::new(DirectoryTransport)),
            factory.clone(),
        );
        let request=FederatedSearchRequest{offerings:serde_json::from_value(serde_json::json!({"odp_version":"1.0","filters":[{"id":"available","operator":"eq","value":"true"}]})).unwrap(),..Default::default()};
        let groups = agent.search_offerings_by_service(&request).await.unwrap();
        assert_eq!(groups.len(), 2);
        assert_value_issue(groups[0].issue.as_ref().unwrap());
        assert!(groups[0].offerings.items.is_empty());
        assert_eq!(groups[1].offerings.items[0].id, "two");
        let events = agent
            .search_offerings_across_services(&request)
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_value_issue(events[0].issue.as_ref().unwrap());
        assert_eq!(events[1].offering.as_ref().unwrap().id, "two");
        let searches: Vec<_> = factory
            .urls()
            .into_iter()
            .filter(|url| url.contains("/offerings/search"))
            .collect();
        assert_eq!(searches.len(), 2);
        assert!(
            searches
                .iter()
                .all(|url| url.starts_with("https://two.example/"))
        );
    }

    #[derive(Clone, Default)]
    struct Reads(Arc<std::sync::Mutex<Vec<HttpRequest>>>);
    impl ServiceClientFactory for Reads {
        fn create(&self, s: &DirectoryService) -> Result<ServiceClient, AgentError> {
            ServiceClient::with_transport(&s.service_origin, Arc::new(self.clone()))
        }
    }
    #[async_trait]
    impl Transport for Reads {
        async fn send(&self, r: HttpRequest) -> Result<HttpResponse, TransportError> {
            let attempt = {
                let mut log = self.0.lock().unwrap();
                log.push(r.clone());
                log.iter().filter(|v| **v == r).count()
            };
            let transient = || HttpResponse {
                status: 429,
                headers: [("retry-after".into(), "0".into())].into(),
                body: vec![],
            };
            if r.url.contains("/v1/services/search") {
                if attempt == 1 {
                    return Ok(transient());
                }
                return DirectoryTransport.send(r).await;
            }
            if r.url.ends_with("/.well-known/odp") {
                return Ok(odp_response(br#"{"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Plants","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"},{"authentication":"not-required","name":"list-collections"},{"authentication":"not-required","name":"list-collection-offerings"}]}"#));
            }
            assert_eq!(r.method, "GET");
            if r.url.ends_with("/next") {
                return Ok(transient());
            }
            assert!(r.url.contains("/odp/collections/plants/offerings?"));
            Ok(odp_response(
                br#"{"odp_version":"1.0","items":[{"id":"p","name":"Plant"}],"next":"/next"}"#,
            ))
        }
    }

    #[tokio::test]
    async fn collection_browse_shares_directory_and_concurrent_continuation_retries() {
        let reads = Arc::new(Reads::default());
        let agent = Agent::with_clients(
            DirectoryClient::with_transport(Environment::Sandbox, reads.clone()),
            reads.clone(),
        );
        let request = FederatedSearchRequest {
            offerings: OfferingSearchRequest {
                collection_id: "plants".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let grouped = agent.search_offerings_by_service(&request).await.unwrap();
        assert_eq!(grouped.len(), 2);
        for result in grouped {
            assert_eq!(result.offerings.items.len(), 1);
            assert!(matches!(
                result.issue,
                Some(AgentError::Request { status: 429, .. })
            ));
        }
        let flat = agent
            .search_offerings_across_services(&request)
            .await
            .unwrap();
        assert_eq!(flat.len(), 4);
        assert_eq!(flat.iter().filter(|v| v.issue.is_some()).count(), 2);
        let calls = reads.0.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|r| r.url.contains("/v1/services/search"))
                .count(),
            3
        );
        assert_eq!(
            calls
                .iter()
                .filter(|r| r.url.contains("/collections/plants/offerings"))
                .count(),
            4
        );
        assert_eq!(calls.iter().filter(|r| r.url.ends_with("/next")).count(), 9);
    }

    #[tokio::test]
    async fn direct_collection_browse_preserves_limit_without_search() {
        let reads = Arc::new(Reads::default());
        let client = ServiceClient::with_transport("https://one.example", reads.clone())
            .unwrap()
            .with_read_retry_policy(crate::ReadRetryPolicy::disabled());
        let mut request = OfferingSearchRequest {
            collection_id: "plants".into(),
            limit: 7,
            ..Default::default()
        };
        let page = client
            .search_offerings(&request, Representation::Terse)
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert!(matches!(
            client.continue_offerings(&page.next).await,
            Err(AgentError::Request { status: 429, .. })
        ));
        request.include_descendants = true;
        assert!(matches!(
            client
                .search_offerings(&request, Representation::Terse)
                .await,
            Err(AgentError::InvalidRequest(_))
        ));
        let calls = reads.0.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[1].url.contains("limit=7"));
    }
}
