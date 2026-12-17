//! FLT-52/53/54/64: the bounds an Agent puts on a Service's declared search capabilities.

mod support;

use std::sync::Arc;

use support::{ODP_JSON, OFFERING_PAGE, Stub, client, response};

const OPERATIONS: &str = r#""operations":[{"authentication":"not-required","name":"get-collection"},{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"},{"authentication":"not-required","name":"search-offerings"}]"#;

/// A Service Document carrying the given `search_capabilities` object.
fn document(capabilities: &str) -> String {
    format!(
        r#"{{"description":"Plants","http":{{"endpoint_base":"/odp"}},"language":"en","localizations":["en"],"name":"Plants","odp_version":"1.0",{OPERATIONS},"search_capabilities":{capabilities}}}"#
    )
}

/// A Service answering the Service Document, then `pages` by URL substring, then an Offering page.
fn serving(document: String, pages: Vec<(&'static str, String)>) -> Arc<Stub> {
    Stub::new(move |request| {
        if request.url.ends_with("/.well-known/odp") {
            return Ok(response(200, document.as_bytes(), ODP_JSON));
        }
        for (marker, body) in &pages {
            if request.url.contains(marker) {
                return Ok(response(200, body.as_bytes(), ODP_JSON));
            }
        }
        Ok(response(200, OFFERING_PAGE, ODP_JSON))
    })
}

fn filter(id: &str) -> String {
    format!(
        r#"{{"description":"d","id":"{id}","operators":["eq"],"title":"{id}","type":"string"}}"#
    )
}

fn sort(id: &str, filter_id: &str) -> String {
    format!(
        r#"{{"description":"d","id":"{id}","keys":[{{"direction":"ascending","filter_id":"{filter_id}","missing":"last"}}],"title":"{id}"}}"#
    )
}

fn joined(values: impl Iterator<Item = String>) -> String {
    values.collect::<Vec<_>>().join(",")
}

// -- linked sources -----------------------------------------------------------------------

/// FLT-53: a linked filter source that points back at itself never terminates, so it is refused.
#[tokio::test]
async fn refuses_a_linked_filter_source_that_loops() {
    let page = format!(
        r#"{{"items":[{}],"next":"/odp/filters","odp_version":"1.0"}}"#,
        filter("colour")
    );
    let stub = serving(
        document(r#"{"filters":{"linked":{"href":"/odp/filters"}}}"#),
        vec![("/odp/filters", page)],
    );

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert!(catalog.filters.is_empty());
    assert_eq!(catalog.issues.len(), 1);
    assert!(
        catalog.issues[0].message.contains("loop"),
        "{:?}",
        catalog.issues
    );
}

/// FLT-52: a linked source is read for at most 16 pages; a seventeenth is not followed.
#[tokio::test]
async fn stops_a_linked_filter_source_at_sixteen_pages() {
    let stub = Stub::new(move |request| {
        if request.url.ends_with("/.well-known/odp") {
            return Ok(response(
                200,
                document(r#"{"filters":{"linked":{"href":"/odp/filters?page=0"}}}"#).as_bytes(),
                ODP_JSON,
            ));
        }
        let page: usize = request
            .url
            .split("page=")
            .nth(1)
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        let body = format!(
            r#"{{"items":[{}],"next":"/odp/filters?page={}","odp_version":"1.0"}}"#,
            filter(&format!("filter-{page}")),
            page + 1
        );
        Ok(response(200, body.as_bytes(), ODP_JSON))
    });

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert!(catalog.filters.is_empty(), "the source was never complete");
    assert_eq!(catalog.issues.len(), 1);
    assert!(
        catalog.issues[0].message.contains("16 pages"),
        "{:?}",
        catalog.issues
    );
    assert_eq!(
        stub.catalog_requests().len(),
        16,
        "a seventeenth page was not fetched"
    );
}

#[tokio::test]
async fn stops_a_linked_sort_source_at_sixteen_pages() {
    let stub = Stub::new(move |request| {
        if request.url.ends_with("/.well-known/odp") {
            return Ok(response(
                200,
                document(r#"{"sorts":{"linked":{"href":"/odp/sorts?page=0"}}}"#).as_bytes(),
                ODP_JSON,
            ));
        }
        let page: usize = request
            .url
            .split("page=")
            .nth(1)
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        let body = format!(
            r#"{{"items":[{}],"next":"/odp/sorts?page={}","odp_version":"1.0"}}"#,
            sort(&format!("sort-{page}"), "colour"),
            page + 1
        );
        Ok(response(200, body.as_bytes(), ODP_JSON))
    });

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert!(catalog.sorts.is_empty());
    assert!(
        catalog
            .issues
            .iter()
            .any(|issue| issue.message.contains("16 pages")),
        "{:?}",
        catalog.issues
    );
}

/// A linked sort source that ends is read to its end and no further.
#[tokio::test]
async fn follows_a_linked_sort_source_to_its_last_page() {
    let first = format!(
        r#"{{"items":[{}],"next":"/odp/sorts?cursor=c2","odp_version":"1.0"}}"#,
        sort("cheapest", "colour")
    );
    let last = format!(
        r#"{{"items":[{}],"odp_version":"1.0"}}"#,
        sort("newest", "colour")
    );
    let capabilities = format!(
        r#"{{"filters":{{"inline":[{}]}},"sorts":{{"linked":{{"href":"/odp/sorts"}}}}}}"#,
        filter("colour")
    );
    let stub = serving(
        document(&capabilities),
        vec![("cursor=c2", last), ("/odp/sorts", first)],
    );

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert_eq!(catalog.sorts.len(), 2, "{:?}", catalog.issues);
    assert!(catalog.issues.is_empty(), "{:?}", catalog.issues);
    assert_eq!(stub.catalog_requests().len(), 2);
}

/// A linked source the Service cannot serve is an issue about that source, not a failed catalog.
#[tokio::test]
async fn reports_a_linked_filter_source_the_service_cannot_serve() {
    let stub = Stub::new(move |request| {
        Ok(if request.url.ends_with("/.well-known/odp") {
            response(
                200,
                document(r#"{"filters":{"linked":{"href":"/odp/filters"}}}"#).as_bytes(),
                ODP_JSON,
            )
        } else {
            response(
                503,
                br#"{"status":503,"title":"Unavailable"}"#,
                "application/problem+json",
            )
        })
    });

    let catalog = client(&stub)
        .with_read_retry_policy(odp_directory::ReadRetryPolicy::disabled())
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert!(catalog.filters.is_empty());
    assert_eq!(catalog.issues.len(), 1);
}

// -- effective bounds ---------------------------------------------------------------------

/// FLT-54: more than 1024 effective filters is more than an Agent will hold.
#[tokio::test]
async fn refuses_more_filters_than_the_effective_limit_allows() {
    let stub = paged_source(
        r#"{"filters":{"linked":{"href":"/odp/filters?page=0"}}}"#,
        11,
        &|page| joined((0..100).map(move |index| filter(&format!("filter-{page}-{index}")))),
    );

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert!(catalog.filters.is_empty());
    assert!(
        catalog
            .issues
            .iter()
            .any(|issue| issue.message.contains("1024")),
        "{:?}",
        catalog.issues
    );
}

/// FLT-54: and more than 128 effective sorts likewise.
#[tokio::test]
async fn refuses_more_sorts_than_the_effective_limit_allows() {
    let stub = paged_source(
        r#"{"sorts":{"linked":{"href":"/odp/sorts?page=0"}}}"#,
        2,
        &|page| joined((0..100).map(move |index| sort(&format!("sort-{page}-{index}"), "colour"))),
    );

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert!(catalog.sorts.is_empty());
    assert!(
        catalog
            .issues
            .iter()
            .any(|issue| issue.message.contains("128")),
        "{:?}",
        catalog.issues
    );
}

/// A Service serving `pages` pages of a linked capability source, the last of them final.
fn paged_source(
    capabilities: &str,
    pages: usize,
    items: &'static (dyn Fn(usize) -> String + Send + Sync),
) -> Arc<Stub> {
    let document = document(capabilities);
    Stub::new(move |request| {
        if request.url.ends_with("/.well-known/odp") {
            return Ok(response(200, document.as_bytes(), ODP_JSON));
        }
        let page: usize = request
            .url
            .split("page=")
            .nth(1)
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        let next = if page + 1 < pages {
            let path = request.url.split('?').next().unwrap_or_default().to_owned();
            format!(r#""next":"{path}?page={}","#, page + 1)
        } else {
            String::new()
        };
        let body = format!(r#"{{"items":[{}],{next}"odp_version":"1.0"}}"#, items(page));
        Ok(response(200, body.as_bytes(), ODP_JSON))
    })
}

/// FLT-64: a sort identifier two effective sources both claim is available from neither.
#[tokio::test]
async fn drops_a_sort_two_sources_both_claim() {
    let capabilities = format!(
        r#"{{"filters":{{"inline":[{}]}},"sorts":{{"inline":[{}]}}}}"#,
        filter("colour"),
        sort("cheapest", "colour")
    );
    let collection = format!(
        r#"{{"id":"plants","name":"Plants","odp_version":"1.0","search_capabilities":{{"sorts":{{"inline":[{},{}]}}}}}}"#,
        sort("cheapest", "colour"),
        sort("newest", "colour")
    );
    let stub = serving(
        document(&capabilities),
        vec![("/odp/collections/plants", collection)],
    );

    let catalog = client(&stub)
        .get_offering_search_capabilities(Some("plants"))
        .await
        .unwrap();
    assert!(!catalog.sorts.contains_key("cheapest"), "claimed twice");
    assert!(catalog.sorts.contains_key("newest"));
    assert!(
        catalog
            .issues
            .iter()
            .any(|issue| issue.message.contains("Duplicate sorts: cheapest")),
        "{:?}",
        catalog.issues
    );
}

/// A linked source that ends exactly at the sixteenth page is complete, not over its bound.
#[tokio::test]
async fn reads_a_linked_filter_source_of_exactly_sixteen_pages() {
    let stub = paged_source(
        r#"{"filters":{"linked":{"href":"/odp/filters?page=0"}}}"#,
        16,
        &|page| filter(&format!("filter-{page}")),
    );

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert_eq!(catalog.filters.len(), 16);
    assert!(catalog.issues.is_empty(), "{:?}", catalog.issues);
}

/// The same bound applies to a linked sort source.
#[tokio::test]
async fn reads_a_linked_sort_source_of_exactly_sixteen_pages() {
    let stub = paged_source(
        r#"{"filters":{"inline":[{"description":"d","id":"colour","operators":["eq"],"title":"Colour","type":"string"}]},"sorts":{"linked":{"href":"/odp/sorts?page=0"}}}"#,
        16,
        &|page| sort(&format!("sort-{page}"), "colour"),
    );

    let catalog = client(&stub)
        .get_offering_search_capabilities(None)
        .await
        .unwrap();
    assert_eq!(catalog.sorts.len(), 16);
    assert!(catalog.issues.is_empty(), "{:?}", catalog.issues);
}

mod selection {
    use super::*;
    use odp_agent::AgentError;
    use odp_core::{OfferingSearchRequest, Representation};
    use serde_json::{Value, json};

    fn selection(mut fields: Value) -> OfferingSearchRequest {
        fields["odp_version"] = json!("1.0");
        fields["query"] = json!("plants");
        serde_json::from_value(fields).unwrap()
    }

    async fn check(stub: &Arc<Stub>, fields: Value, allowed: bool) {
        let request = selection(fields);
        let result = client(stub)
            .search_offerings(&request, Representation::Terse)
            .await;
        if allowed {
            result.unwrap();
        } else {
            assert!(
                matches!(&result, Err(AgentError::Parse(odp_core::ParseError::Validation(error))) if error.document_type == "Offering search request"),
                "{result:?}"
            );
        }
        let searches: Vec<_> = stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .collect();
        assert_eq!(searches.len(), usize::from(allowed));
        if let Some(search) = searches.first() {
            assert!(search.url.contains("/offerings/search"));
            assert_eq!(
                serde_json::from_slice::<OfferingSearchRequest>(&search.body).unwrap(),
                request
            );
        }
    }
    fn catalog() -> Value {
        json!({"filters":{"inline":[
            {"id":"kind","type":"string","operators":["eq","in","exists"],"title":"Kind","description":"Kind","refinable":true},
            {"id":"colour","type":"string","operators":["eq"],"title":"Colour","description":"Colour"}
        ]},"sorts":{"inline":[serde_json::from_str::<Value>(&sort("by-kind","kind")).unwrap()]}})
    }

    #[tokio::test]
    async fn reports_selector_guidance_without_dispatch() {
        for (fields, path, keyword, params) in [
            (
                json!({"filters":[{"id":"kind","operator":"eq","value":"red"},{"id":"missing","operator":"eq","value":"red"}]}),
                "/filters/1/id",
                "filter",
                json!({"id":"missing"}),
            ),
            (
                json!({"filters":[{"id":"colour","operator":"in","value":["red"]}]}),
                "/filters/0/operator",
                "operator",
                json!({"id":"colour","operator":"in","allowed":["eq"]}),
            ),
            (
                json!({"filters":[{"id":"kind","operator":"eq","value":12}]}),
                "/filters/0/value",
                "value",
                json!({"id":"kind","operator":"eq","expected":"string"}),
            ),
            (
                json!({"sort":"missing"}),
                "/sort",
                "sort",
                json!({"id":"missing"}),
            ),
            (
                json!({"refinements":["kind","colour","missing"]}),
                "/refinements",
                "refinement",
                json!({"ids":["colour","missing"]}),
            ),
        ] {
            let stub = serving(document(&catalog().to_string()), vec![]);
            let error = client(&stub)
                .search_offerings(&selection(fields), Representation::Terse)
                .await
                .unwrap_err();
            let AgentError::Parse(odp_core::ParseError::Validation(error)) = error else {
                panic!("{error:?}")
            };
            assert_eq!(error.document_type, "Offering search request");
            assert_eq!(error.issues.len(), 1);
            let issue = &error.issues[0];
            assert_eq!(issue.path, path);
            assert_eq!(issue.keyword, keyword);
            assert_eq!(json!(issue.params), params);
            assert_eq!(stub.count(), 1);
            assert_eq!(stub.requests()[0].method, "GET");
        }
    }

    #[tokio::test]
    async fn validates_before_dispatch_and_preserves_valid_scope() {
        for (fields, allowed) in [
            (
                json!({"filters":[{"id":"kind","operator":"eq","value":"red"}],"sort":"by-kind","refinements":["kind"]}),
                true,
            ),
            (
                json!({"filters":[{"id":"kind","operator":"in","value":["red","blue"]}]}),
                true,
            ),
            (
                json!({"filters":[{"id":"kind","operator":"exists","value":false}]}),
                true,
            ),
            (
                json!({"filters":[{"id":"kind","operator":"eq","value":12}]}),
                false,
            ),
            (
                json!({"filters":[{"id":"kind","operator":"in","value":["red",12]}]}),
                false,
            ),
            (
                json!({"filters":[{"id":"kind","operator":"in","value":"red"}]}),
                false,
            ),
            (
                json!({"filters":[{"id":"kind","operator":"exists","value":"true"}]}),
                false,
            ),
            (
                json!({"filters":[{"id":"colour","operator":"in","value":["red"]}]}),
                false,
            ),
            (
                json!({"filters":[{"id":"missing","operator":"eq","value":"red"}]}),
                false,
            ),
            (json!({"sort":"absent"}), false),
            (json!({"refinements":["absent"]}), false),
            (json!({"refinements":["colour"]}), false),
        ] {
            let stub = serving(document(&catalog().to_string()), vec![]);
            check(&stub, fields, allowed).await;
            assert_eq!(stub.count(), 1 + usize::from(allowed));
        }
        let collection = json!({"id":"plants","name":"Plants","odp_version":"1.0","search_capabilities":{"filters":{"inline":[serde_json::from_str::<Value>(&filter("local")).unwrap()]}}});
        let stub = serving(
            document(&catalog().to_string()),
            vec![("/collections/plants", collection.to_string())],
        );
        check(&stub,json!({"collection_id":"plants","include_descendants":true,"filters":[{"id":"local","operator":"eq","value":"plant"}],"sort":"by-kind"}),true).await;
        assert_eq!(stub.catalog_requests().len(), 2);
    }

    #[tokio::test]
    async fn unavailable_collection_allows_unknowns_but_preserves_known_constraints() {
        let doc = document(&catalog().to_string()).replace(
            r#"{"authentication":"not-required","name":"get-collection"},"#,
            "",
        );
        for (fields, allowed) in [
            (
                json!({"collection_id":"plants","filters":[{"id":"missing","operator":"eq","value":"plant"}],"sort":"local","refinements":["missing"]}),
                true,
            ),
            (
                json!({"collection_id":"plants","filters":[{"id":"kind","operator":"eq","value":12}]}),
                false,
            ),
            (
                json!({"collection_id":"plants","refinements":["colour"]}),
                false,
            ),
        ] {
            let stub = serving(doc.clone(), vec![]);
            check(&stub, fields, allowed).await;
            assert_eq!(stub.count(), 1 + usize::from(allowed));
        }
    }

    async fn check_set(kind: &str, values: Value, allowed: bool) {
        let capabilities = json!({"filters":{"inline":[{"id":"kind","title":"Kind","description":"Kind","type":kind,"operators":["in"]}]}});
        let stub = serving(document(&capabilities.to_string()), vec![]);
        check(
            &stub,
            json!({"filters":[{"id":"kind","operator":"in","value":values}]}),
            allowed,
        )
        .await;
        assert_eq!(stub.count(), 1 + usize::from(allowed));
    }

    #[tokio::test]
    async fn decimal_sets_use_numeric_equality() {
        check_set("decimal", json!(["1.0", "1.00"]), false).await;
        check_set("decimal", json!(["-0.00", "0"]), false).await;
        check_set("decimal", json!(["10", "1"]), true).await;
        check_set(
            "decimal",
            json!(["1.00000000000000001", "1.00000000000000002"]),
            true,
        )
        .await;
        check_set("string", json!(["1.0", "1.00"]), true).await;
    }

    #[tokio::test]
    async fn timestamp_sets_compare_instants() {
        check_set(
            "date-time",
            json!(["2024-03-01T00:30:00Z", "2024-02-29T19:30:00-05:00"]),
            false,
        )
        .await;
        check_set(
            "date-time",
            json!(["2024-03-01T00:30:00.1Z", "2024-03-01T01:30:00.100+01:00"]),
            false,
        )
        .await;
        check_set(
            "date-time",
            json!([
                "2024-03-01T00:30:00.0000000001Z",
                "2024-03-01T00:30:00.0000000002Z"
            ]),
            true,
        )
        .await;
        check_set(
            "date-time",
            json!([
                "2024-03-01T00:30:00.123456789012Z",
                "2024-02-29T19:30:00.1234567890120-05:00"
            ]),
            false,
        )
        .await;
        check_set(
            "date-time",
            json!(["9999-12-31T23:59:00Z", "9999-12-31T23:59:10.000Z"]),
            true,
        )
        .await;
        check_set(
            "date-time",
            json!(["2016-12-31T23:59:59Z", "2016-12-31T23:59:60Z"]),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn partial_catalogs_only_defer_unknowns_of_the_affected_kind() {
        for (kind, fields, allowed) in [
            ("sorts", json!({"sort":"absent"}), true),
            (
                "sorts",
                json!({"filters":[{"id":"kind","operator":"eq","value":12}]}),
                false,
            ),
            ("sorts", json!({"refinements":["missing"]}), false),
            ("filters", json!({"refinements":["missing"]}), true),
            ("filters", json!({"sort":"by-kind"}), false),
            ("filters", json!({"sort":"missing"}), false),
            (
                "filters",
                json!({"collection_id":"plants","sort":"by-kind"}),
                false,
            ),
            (
                "filters",
                json!({"collection_id":"plants","sort":"local"}),
                true,
            ),
            (
                "filters",
                json!({"filters":[{"id":"kind","operator":"eq","value":"red"}]}),
                true,
            ),
        ] {
            let mut capabilities = catalog();
            capabilities[kind] = json!({"linked":{"href":"/odp/source"}});
            let doc = document(&capabilities.to_string()).replace(
                r#"{"authentication":"not-required","name":"get-collection"},"#,
                "",
            );
            let stub = Stub::new(move |r| {
                Ok(if r.url.ends_with("/odp/source") {
                    support::with_headers(503, b"", support::PROBLEM_JSON, &[("retry-after", "60")])
                } else if r.url.ends_with("/.well-known/odp") {
                    response(200, doc.as_bytes(), ODP_JSON)
                } else {
                    response(200, OFFERING_PAGE, ODP_JSON)
                })
            });
            check(&stub, fields, allowed).await;
            assert_eq!(
                stub.requests()
                    .iter()
                    .filter(|r| r.url.ends_with("/odp/source"))
                    .count(),
                1
            );
            assert_eq!(stub.count(), 2 + usize::from(allowed));
        }
    }
}

#[tokio::test]
async fn validates_advertised_scalar_types_before_search() {
    for (kind, valid, invalid) in [
        ("integer", "12", "12.5"),
        ("number", "12.5", r#""12.5""#),
        ("decimal", r#""-12.50""#, r#""01.2""#),
        ("boolean", "false", r#""false""#),
        ("date", r#""2024-02-29""#, r#""2023-02-29""#),
        (
            "date-time",
            r#""2024-02-29T12:00:00Z""#,
            r#""2024-02-29T12:00:00""#,
        ),
    ] {
        let definition = filter("kind").replace(r#""string""#, &format!(r#""{kind}""#));
        let doc = document(&format!(r#"{{"filters":{{"inline":[{definition}]}}}}"#));
        let stub = serving(doc, vec![]);
        let service = client(&stub);
        for (value, allowed) in [(invalid, false), (valid, true)] {
            let body = format!(
                r#"{{"odp_version":"1.0","filters":[{{"id":"kind","operator":"eq","value":{value}}}]}}"#
            );
            let request = serde_json::from_str(&body).unwrap();
            let result = service
                .search_offerings(&request, odp_core::Representation::Terse)
                .await;
            assert_eq!(result.is_ok(), allowed, "{kind} {value} {result:?}");
            assert_eq!(stub.catalog_requests().len(), usize::from(allowed));
        }
    }
}
