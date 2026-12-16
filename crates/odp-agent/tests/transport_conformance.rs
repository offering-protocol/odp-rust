//! What the Agent puts on the wire, and what it refuses to read back.

mod support;

use std::sync::Arc;

use odp_agent::{AgentError, ServiceClient};
use odp_core::Representation;
use support::{
    COLLECTION, COLLECTION_PAGE, ODP_JSON, OFFERING, OFFERING_PAGE, ORIGIN, PROBLEM_JSON,
    SERVICE_DOCUMENT, Stub, bare, client, response, scripted, with_headers,
};

/// MED-02: an Agent says what it will take, and MED-05 what it is sending.
#[tokio::test]
async fn states_the_media_type_it_accepts() {
    let stub = Stub::serving(OFFERING_PAGE);
    client(&stub)
        .list_offerings(Representation::Terse, 10)
        .await
        .unwrap();

    let request = stub.last();
    assert_eq!(
        request.headers.get("accept").map(String::as_str),
        Some(ODP_JSON)
    );
    assert_eq!(request.method, "GET");
    assert!(!request.headers.contains_key("content-type"));
}

#[tokio::test]
async fn declares_the_media_type_of_a_search_body() {
    let stub = Stub::serving(OFFERING_PAGE);
    client(&stub)
        .search_offerings(&search("plants"), Representation::Terse)
        .await
        .unwrap();

    let request = stub.last();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.headers.get("content-type").map(String::as_str),
        Some(ODP_JSON)
    );
    assert!(!request.body.is_empty());
}

#[tokio::test]
async fn sends_the_language_the_caller_asked_for() {
    let stub = Stub::serving(OFFERING_PAGE);
    client(&stub)
        .with_accept_language("fr-CA")
        .list_offerings(Representation::Terse, 0)
        .await
        .unwrap();

    assert_eq!(
        stub.last()
            .headers
            .get("accept-language")
            .map(String::as_str),
        Some("fr-CA")
    );
}

/// MED-08: a successful response with a missing or different media type is not an ODP response.
#[tokio::test]
async fn refuses_a_successful_response_of_another_media_type() {
    for content_type in ["application/json", "text/html", "", "application/odp+jsonx"] {
        let stub = Stub::new(move |_| Ok(response(200, SERVICE_DOCUMENT, content_type)));
        let error = client(&stub).inspect().await.unwrap_err();
        assert!(
            matches!(&error, AgentError::InvalidResponse(message) if message.contains(ODP_JSON)),
            "{content_type}: {error}"
        );
    }
}

/// MED-10: a parameter is syntactically valid and carries no meaning of its own.
#[tokio::test]
async fn ignores_media_type_parameters() {
    let stub = Stub::new(|_| {
        Ok(response(
            200,
            SERVICE_DOCUMENT,
            "APPLICATION/ODP+JSON; charset=utf-8",
        ))
    });
    assert_eq!(
        client(&stub).inspect().await.unwrap().document.name,
        "Plants"
    );
}

/// SVC-73: the representation the caller asked for is the one the request states.
#[tokio::test]
async fn states_the_representation_and_limit_it_was_asked_for() {
    let stub = Stub::serving(OFFERING_PAGE);
    client(&stub)
        .list_offerings(Representation::Full, 25)
        .await
        .unwrap();
    assert!(stub.last().url.contains("representation=full"));
    assert!(stub.last().url.contains("limit=25"));

    let stub = Stub::serving(OFFERING_PAGE);
    client(&stub)
        .list_offerings(Representation::Terse, 0)
        .await
        .unwrap();
    assert!(stub.last().url.contains("representation=terse"));
    assert!(
        !stub.last().url.contains("limit="),
        "an absent limit is not sent"
    );
}

/// ROLE-04: an Agent asks only for what the Service Document advertises.
#[tokio::test]
async fn refuses_an_operation_the_service_does_not_advertise() {
    let document = br#"{"description":"Plants","http":{"endpoint_base":"/odp"},"language":"en","localizations":["en"],"name":"Plants","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"}]}"#;
    let stub = Stub::new(move |request| {
        Ok(if request.url.ends_with("/.well-known/odp") {
            response(200, document, ODP_JSON)
        } else {
            response(200, COLLECTION_PAGE, ODP_JSON)
        })
    });

    let error = client(&stub)
        .list_collections(Representation::Terse, 0)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentError::UnsupportedOperation(_)),
        "{error}"
    );
    assert_eq!(stub.catalog_requests().len(), 0, "nothing was requested");
}

// -- redirects ---------------------------------------------------------------------------

/// RFC 9110 15.4: a 303, and a 301 or 302 answering a POST, continue as a GET with no body.
#[tokio::test]
async fn continues_a_redirected_search_as_a_get() {
    for status in [301, 302, 303] {
        let stub = scripted(vec![
            response(200, SERVICE_DOCUMENT, ODP_JSON),
            bare(status, &[("location", "/odp/offerings/search/v2")]),
            response(200, OFFERING_PAGE, ODP_JSON),
        ]);
        client(&stub)
            .search_offerings(&search("plants"), Representation::Terse)
            .await
            .unwrap();

        let last = stub.last();
        assert_eq!(last.method, "GET", "{status}");
        assert!(last.body.is_empty(), "{status}");
    }
}

/// A 307 or 308 keeps the method and the body it was answering.
#[tokio::test]
async fn keeps_the_method_across_a_preserving_redirect() {
    for status in [307, 308] {
        let stub = scripted(vec![
            response(200, SERVICE_DOCUMENT, ODP_JSON),
            bare(status, &[("location", "/odp/offerings/search/v2")]),
            response(200, OFFERING_PAGE, ODP_JSON),
        ]);
        client(&stub)
            .search_offerings(&search("plants"), Representation::Terse)
            .await
            .unwrap();

        let last = stub.last();
        assert_eq!(last.method, "POST", "{status}");
        assert!(!last.body.is_empty(), "{status}");
    }
}

/// ERR-24: a redirect keeps the scheme, host and port of the request it answers.
#[tokio::test]
async fn refuses_a_redirect_that_leaves_the_service_origin() {
    for location in [
        "https://elsewhere.example/odp/offerings",
        "https://plants.example:8443/odp/offerings",
        "http://plants.example/odp/offerings",
    ] {
        let stub = scripted(vec![
            response(200, SERVICE_DOCUMENT, ODP_JSON),
            bare(302, &[("location", location)]),
            response(200, OFFERING_PAGE, ODP_JSON),
        ]);
        let error = client(&stub)
            .list_offerings(Representation::Terse, 0)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, AgentError::InvalidResponse(message) if message.contains("origin")),
            "{location}: {error}"
        );
    }
}

/// ERR-25: the sixth redirect is refused.
#[tokio::test]
async fn refuses_a_sixth_redirect() {
    let stub = scripted(vec![
        response(200, SERVICE_DOCUMENT, ODP_JSON),
        bare(302, &[("location", "/odp/offerings?page=next")]),
    ]);
    let error = client(&stub)
        .list_offerings(Representation::Terse, 0)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AgentError::InvalidResponse(message) if message.contains("redirect")),
        "{error}"
    );
}

#[tokio::test]
async fn refuses_a_redirect_that_names_nowhere() {
    let stub = scripted(vec![
        response(200, SERVICE_DOCUMENT, ODP_JSON),
        bare(302, &[]),
    ]);
    let error = client(&stub)
        .list_offerings(Representation::Terse, 0)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AgentError::InvalidResponse(message) if message.contains("Location")),
        "{error}"
    );
}

// -- limits ------------------------------------------------------------------------------

/// ERR-21: a Service Document is read to 65,536 bytes and a page to 524,288.
#[tokio::test]
async fn refuses_a_body_past_its_limit() {
    let padded = format!(
        r#"{{"description":"{}","http":{{"endpoint_base":"/odp"}},"language":"en","localizations":["en"],"name":"Plants","odp_version":"1.0","operations":[{{"authentication":"not-required","name":"get-offering"}},{{"authentication":"not-required","name":"list-offerings"}}]}}"#,
        "d".repeat(70_000)
    );
    let stub = Stub::new(move |_| Ok(response(200, padded.as_bytes(), ODP_JSON)));
    let error = client(&stub).inspect().await.unwrap_err();
    assert!(
        matches!(&error, AgentError::Transport(error) if error.message.contains("byte limit")),
        "{error}"
    );
}

/// ERR-20: a declared length past the limit is refused before the body is read at all.
#[tokio::test]
async fn refuses_a_declared_length_past_its_limit() {
    let stub = Stub::new(|_| {
        Ok(with_headers(
            200,
            SERVICE_DOCUMENT,
            ODP_JSON,
            &[("content-length", "99999999")],
        ))
    });
    let error = client(&stub).inspect().await.unwrap_err();
    assert!(
        matches!(&error, AgentError::ResponseTooLarge { limit: 65_536 }),
        "{error}"
    );
}

#[tokio::test]
async fn accepts_a_declared_length_within_its_limit() {
    let stub = Stub::new(|_| {
        Ok(with_headers(
            200,
            SERVICE_DOCUMENT,
            ODP_JSON,
            &[("content-length", &SERVICE_DOCUMENT.len().to_string())],
        ))
    });
    assert_eq!(
        client(&stub).inspect().await.unwrap().document.name,
        "Plants"
    );
}

/// ERR-21 gives a Problem Details response its own, much smaller limit.
#[tokio::test]
async fn refuses_a_problem_body_past_its_limit() {
    let body = format!(
        r#"{{"code":"X","detail":"{}","status":500,"title":"T","type":"https://offeringprotocol.org/problems/x"}}"#,
        "d".repeat(20_000)
    );
    let stub = Stub::new(move |_| Ok(response(500, body.as_bytes(), PROBLEM_JSON)));
    let error = client(&stub).inspect().await.unwrap_err();
    assert!(
        matches!(&error, AgentError::Transport(error) if !error.message.contains("dddd")),
        "{error}"
    );
}

// -- failures ----------------------------------------------------------------------------

/// A failure quotes a structured field of an RFC 9457 document, and nothing else.
#[tokio::test]
async fn quotes_only_the_problem_details_of_a_failure() {
    let stub = Stub::new(|_| {
        Ok(response(
            404,
            br#"{"code":"NOT_FOUND","detail":"Offering plant-9 does not exist","status":404,"title":"Not found","type":"https://offeringprotocol.org/problems/not-found"}"#,
            PROBLEM_JSON,
        ))
    });
    let error = client(&stub).inspect().await.unwrap_err();
    assert!(
        matches!(&error, AgentError::Request { message, status }
            if message == "Offering plant-9 does not exist" && *status == 404),
        "{error}"
    );
}

#[tokio::test]
async fn falls_back_to_the_problem_title() {
    let stub = Stub::new(|_| {
        Ok(response(
            500,
            br#"{"code":"INTERNAL_ERROR","status":500,"title":"Internal error","type":"https://offeringprotocol.org/problems/internal-error"}"#,
            PROBLEM_JSON,
        ))
    });
    let error = client(&stub).inspect().await.unwrap_err();
    assert!(
        matches!(&error, AgentError::Request { message, .. } if message == "Internal error"),
        "{error}"
    );
}

/// A body of any other media type says nothing this Agent should carry into its own errors.
#[tokio::test]
async fn repeats_nothing_of_a_body_that_is_not_problem_details() {
    for (body, content_type) in [
        (
            &b"<html><body>upstream failed\nGET /admin HTTP/1.1 token=secret</body></html>"[..],
            "text/html",
        ),
        (&b"not json at all"[..], PROBLEM_JSON),
        (&b"{}"[..], PROBLEM_JSON),
        (&b""[..], ""),
    ] {
        let stub = Stub::new(move |_| Ok(response(503, body, content_type)));
        let error = client(&stub)
            .with_read_retry_policy(odp_agent::ReadRetryPolicy::disabled())
            .inspect()
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("503"), "{message}");
        assert!(!message.contains("secret"), "{message}");
        assert!(!message.contains("admin"), "{message}");
        assert!(!message.contains("<html>"), "{message}");
    }
}

/// A quoted field cannot forge a log line, however the Service wrote it.
#[tokio::test]
async fn flattens_the_text_it_quotes() {
    let stub = Stub::new(|_| {
        Ok(response(
            400,
            br#"{"code":"INVALID_REQUEST","detail":"forged\n\tINFO   ok","status":400,"title":"T","type":"https://offeringprotocol.org/problems/invalid-request"}"#,
            PROBLEM_JSON,
        ))
    });
    let error = client(&stub).inspect().await.unwrap_err();
    assert!(
        matches!(&error, AgentError::Request { message, .. } if message == "forged INFO ok"),
        "{error}"
    );
}

/// ERR-04 bounds what a Service may write, so a longer detail is not a Problem Details document
/// and nothing of it is quoted.
#[tokio::test]
async fn quotes_a_detail_up_to_its_limit_and_nothing_longer() {
    let at_limit = format!(
        r#"{{"code":"X","detail":"{}","status":400,"title":"T","type":"https://offeringprotocol.org/problems/x"}}"#,
        "d".repeat(2_048)
    );
    let stub = Stub::new(move |_| Ok(response(400, at_limit.as_bytes(), PROBLEM_JSON)));
    let error = client(&stub).inspect().await.unwrap_err();
    let AgentError::Request { message, .. } = error else {
        panic!("expected a request failure");
    };
    assert_eq!(message.chars().count(), 2_048);

    let past_limit = format!(
        r#"{{"code":"X","detail":"{}","status":400,"title":"T","type":"https://offeringprotocol.org/problems/x"}}"#,
        "d".repeat(2_049)
    );
    let stub = Stub::new(move |_| Ok(response(400, past_limit.as_bytes(), PROBLEM_JSON)));
    let error = client(&stub).inspect().await.unwrap_err();
    assert!(
        matches!(&error, AgentError::Request { message, .. } if !message.contains("dddd")),
        "{error}"
    );
}

#[tokio::test]
async fn reports_a_transport_failure_as_such() {
    let stub = Stub::new(|_| {
        Err(odp_directory::TransportError {
            message: "no route to host".to_owned(),
        })
    });
    assert!(matches!(
        client(&stub).inspect().await.unwrap_err(),
        AgentError::Transport(_)
    ));
}

// -- construction ------------------------------------------------------------------------

#[tokio::test]
async fn refuses_a_service_url_it_cannot_use() {
    for url in [
        "http://plants.example",
        "not a url",
        "https://user@plants.example",
        "ftp://plants.example",
    ] {
        assert!(ServiceClient::new(url).is_err(), "{url}");
    }
}

#[tokio::test]
async fn derives_the_service_origin_from_the_document_url() {
    let stub = Stub::serving(OFFERING);
    let client =
        ServiceClient::with_transport("https://PLANTS.example:443/.well-known/odp", stub.clone())
            .unwrap();
    let inspection = client.inspect().await.unwrap();

    assert_eq!(inspection.service_origin, ORIGIN);
    assert_eq!(
        inspection.requested_url,
        format!("{ORIGIN}/.well-known/odp")
    );
}

#[tokio::test]
async fn reaches_every_advertised_operation() {
    let stub = Stub::new(|request| {
        Ok(if request.url.ends_with("/.well-known/odp") {
            response(200, SERVICE_DOCUMENT, ODP_JSON)
        } else if request.url.contains("/collections/plants/offerings") {
            response(200, OFFERING_PAGE, ODP_JSON)
        } else if request.url.contains("/collections/plants") {
            response(200, COLLECTION, ODP_JSON)
        } else if request.url.contains("/collections") {
            response(200, COLLECTION_PAGE, ODP_JSON)
        } else if request.url.contains("/offerings/plant-1") {
            response(200, OFFERING, ODP_JSON)
        } else {
            response(200, OFFERING_PAGE, ODP_JSON)
        })
    });
    let client = Arc::new(client(&stub));

    assert_eq!(client.get_offering("plant-1").await.unwrap().id, "plant-1");
    assert_eq!(client.get_collection("plants").await.unwrap().id, "plants");
    assert_eq!(
        client
            .list_offerings(Representation::Terse, 0)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        client
            .list_collections(Representation::Terse, 0)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        client
            .list_collection_offerings("plants", Representation::Terse, 0)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        client
            .search_collections(
                &odp_core::CollectionSearchRequest {
                    query: "plants".to_owned(),
                    ..odp_core::CollectionSearchRequest::default()
                },
                Representation::Terse
            )
            .await
            .unwrap()
            .items
            .len(),
        1
    );
}

/// IDN-08: an identifier the protocol could not carry is refused before a request is sent.
#[tokio::test]
async fn refuses_an_identifier_that_is_not_local() {
    let stub = Stub::serving(OFFERING);
    for id in ["", ".", "..", "a b", "a/b", "a?b", &"a".repeat(129)] {
        let error = client(&stub).get_offering(id).await.unwrap_err();
        assert!(
            matches!(error, AgentError::InvalidRequest(_)),
            "{id}: {error}"
        );
    }
    assert_eq!(stub.catalog_requests().len(), 0);
}

pub fn search(query: &str) -> odp_core::OfferingSearchRequest {
    odp_core::OfferingSearchRequest {
        odp_version: "1.0".to_owned(),
        query: query.to_owned(),
        ..odp_core::OfferingSearchRequest::default()
    }
}

#[path = "support/wire.rs"]
mod wire;

fn incomplete_response(status: u16, streamed: bool, interrupted: bool) -> Arc<wire::Wire> {
    if interrupted {
        return wire::Wire::new(move |_| {
            let framing = if streamed {
                "Transfer-Encoding: chunked\r\n\r\n20\r\n"
            } else {
                "Content-Length: 32\r\n\r\n"
            };
            format!(
                "HTTP/1.1 {status} Reply\r\nRetry-After: 60\r\nConnection: close\r\n{framing}sensitive"
            )
        });
    }
    wire::Wire::new(move |_| {
        wire::response(
            status,
            "Retry-After: 60\r\n",
            &"sensitive".repeat(1821),
            streamed,
        )
    })
}

#[tokio::test]
async fn directory_search_preserves_incomplete_error_status() {
    use odp_directory::{DirectoryClient, DirectoryError, Environment, ResourceSearchRequest};
    for status in [401, 429, 402] {
        for (streamed, interrupted) in [(false, false), (true, false), (false, true), (true, true)]
        {
            let server = incomplete_response(status, streamed, interrupted);
            let directory = DirectoryClient::with_transport(Environment::Sandbox, server.clone());
            let error = directory
                .search(&ResourceSearchRequest::default())
                .await
                .unwrap_err();
            let DirectoryError::Request {
                status: actual,
                message,
                headers,
            } = error
            else {
                panic!("unexpected Directory failure: {error}");
            };
            assert_eq!(actual, status);
            assert!(!message.contains("sensitive"));
            assert_eq!(headers["retry-after"], "60");
            assert_eq!(server.requests().len(), 1);
        }
    }
}

#[tokio::test]
async fn catalog_and_inspection_preserve_incomplete_error_status() {
    for status in [429, 401, 402] {
        for (streamed, interrupted) in [(false, false), (true, false), (false, true), (true, true)]
        {
            let server = incomplete_response(status, streamed, interrupted);
            let service = ServiceClient::with_transport(ORIGIN, server.clone()).unwrap();
            let error = service
                .continue_offerings("/odp/offerings?cursor=c2")
                .await
                .unwrap_err();
            let AgentError::Request {
                status: actual,
                message,
            } = error
            else {
                panic!("unexpected catalog failure: {error}");
            };
            assert_eq!(actual, status);
            assert!(!message.contains("sensitive"));
            assert_eq!(server.requests().len(), 1);

            let server = incomplete_response(status, streamed, interrupted);
            let service = ServiceClient::with_transport(ORIGIN, server.clone()).unwrap();
            assert!(matches!(service.inspect().await,
                Err(AgentError::Request { status: code, .. }) if code == status));
            assert_eq!(server.requests().len(), 1);
        }
    }
}

fn odp_wire(status: u16, headers: &str, body: &[u8]) -> String {
    wire::response(status, headers, std::str::from_utf8(body).unwrap(), false).replacen(
        "application/json",
        ODP_JSON,
        1,
    )
}

#[tokio::test]
async fn classifies_oversized_successes_through_discovery_and_catalog_reads() {
    use odp_agent::{Agent, FederatedSearchRequest, ServiceClientFactory};
    use odp_directory::{
        DirectoryClient, DirectoryError, DirectoryService, Environment, SearchRequest,
    };

    struct Factory(Arc<wire::Wire>);
    impl ServiceClientFactory for Factory {
        fn create(&self, service: &DirectoryService) -> Result<ServiceClient, AgentError> {
            ServiceClient::with_transport(&service.service_origin, self.0.clone())
        }
    }

    for streamed in [false, true] {
        let large =
            wire::Wire::new(move |_| wire::response(200, "", &" ".repeat(524_289), streamed));
        let directory = DirectoryClient::with_transport(Environment::Sandbox, large.clone());
        assert!(matches!(
            directory.search_services(&SearchRequest::default()).await,
            Err(DirectoryError::ResponseTooLarge { limit: 524_288 })
        ));
        let service = ServiceClient::with_transport(ORIGIN, large.clone()).unwrap();
        assert!(matches!(
            service.inspect().await,
            Err(AgentError::ResponseTooLarge { limit: 65_536 })
        ));
        assert!(matches!(
            service.continue_offerings("/page").await,
            Err(AgentError::ResponseTooLarge { limit: 524_288 })
        ));
        let agent = Agent::with_clients(directory, Arc::new(Factory(large.clone())));
        assert!(matches!(
            agent
                .search_offerings_by_service(&FederatedSearchRequest::default())
                .await,
            Err(AgentError::ResponseTooLarge { limit: 524_288 })
        ));
        assert!(matches!(
            agent
                .search_offerings_across_services(&FederatedSearchRequest::default())
                .await,
            Err(AgentError::ResponseTooLarge { limit: 524_288 })
        ));
        assert_eq!(large.requests().len(), 5);

        let directory = DirectoryClient::with_transport(
            Environment::Sandbox,
            wire::Wire::new(|_| {
                wire::response(
                    200,
                    "",
                    r#"{"items":[{"description":"One","indexed_at":"2026-08-25T00:00:00Z","language":"en","localizations":["en"],"name":"One","operations":[],"service_origin":"https://one.example"}]}"#,
                    false,
                )
            }),
        );
        let agent = Agent::with_clients(directory, Arc::new(Factory(large.clone())));
        let results = agent
            .search_offerings_by_service(&FederatedSearchRequest::default())
            .await
            .unwrap();
        assert!(matches!(
            results[0].issue,
            Some(AgentError::ResponseTooLarge { limit: 65_536 })
        ));
        assert_eq!(large.requests().len(), 6);
    }
}

#[tokio::test]
async fn inspection_and_catalog_revisit_restricted_redirects() {
    for inspection in [true, false] {
        for policy in [
            "no-store",
            "private",
            "no-cache",
            "max-age=0",
            "max-age=600",
            "",
        ] {
            let server = wire::Wire::new(move |i| match i % 3 {
                0 => wire::response(
                    302,
                    "Location: /via\r\nCache-Control: max-age=600\r\n",
                    "",
                    false,
                ),
                1 => {
                    let target = if i == 1 { "a" } else { "b" };
                    let control = if policy.is_empty() {
                        String::new()
                    } else {
                        format!("Cache-Control: {policy}\r\n")
                    };
                    wire::response(302, &format!("Location: /{target}\r\n{control}"), "", false)
                }
                _ => odp_wire(
                    200,
                    "Cache-Control: max-age=600\r\nETag: v1\r\n",
                    if inspection {
                        SERVICE_DOCUMENT
                    } else {
                        OFFERING_PAGE
                    },
                ),
            });
            let cache = Arc::new(odp_agent::MemoryCache::new());
            let client = ServiceClient::with_transport(ORIGIN, server.clone())
                .unwrap()
                .with_anonymous_cache_scope()
                .with_cache(cache.clone());
            for _ in 0..2 {
                if inspection {
                    client.inspect().await.unwrap();
                } else {
                    client.continue_offerings("/page").await.unwrap();
                }
                assert_eq!(cache.is_empty(), matches!(policy, "no-store" | "private"));
            }
            let requests = server.requests();
            if policy == "max-age=600" {
                assert_eq!(requests.len(), 3);
            } else {
                assert_eq!(requests.len(), 6);
                assert!(requests[5].starts_with("get /b "));
                assert!(requests.iter().all(|r| !r.contains("if-none-match")));
            }
        }
    }
}

#[tokio::test]
async fn redirected_search_revalidates_only_a_matching_get_and_bounds_304_freshness() {
    for status in [301, 302, 303, 307, 308] {
        let server = wire::Wire::new(move |i| match i {
            0 => odp_wire(200, "Cache-Control: max-age=600\r\n", SERVICE_DOCUMENT),
            1 | 3 | 5 => wire::response(
                status,
                if i == 5 {
                    "Location: /b\r\nCache-Control: max-age=0\r\n"
                } else {
                    "Location: /a\r\nCache-Control: max-age=0\r\n"
                },
                "",
                false,
            ),
            4 if status < 307 => {
                wire::response(304, "Cache-Control: max-age=600\r\nETag: v1\r\n", "", false)
            }
            _ => odp_wire(
                200,
                "Cache-Control: max-age=0\r\nETag: v1\r\n",
                OFFERING_PAGE,
            ),
        });
        let client = ServiceClient::with_transport(ORIGIN, server.clone()).unwrap();
        for _ in 0..3 {
            client
                .search_offerings(&search("plants"), Representation::Terse)
                .await
                .unwrap();
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 7);
        for (i, request) in requests.iter().enumerate().skip(1) {
            let post = i % 2 == 1 || status >= 307;
            assert_eq!(request.starts_with("post "), post);
            assert_eq!(request.contains("if-none-match: v1"), i == 4 && !post);
        }
    }
}

#[tokio::test]
async fn legacy_reads_distinguish_empty_and_incomplete_error_bodies() {
    use odp_directory::{HttpRequest, ReqwestTransport, Transport};
    let request = HttpRequest {
        method: "POST".into(),
        url: ORIGIN.into(),
        headers: Default::default(),
        body: vec![],
    };
    let transport = ReqwestTransport::new().unwrap();
    for size in [0, 16_384, 16_385] {
        let stub = scripted(vec![response(429, &vec![b'x'; size], PROBLEM_JSON)]);
        let result = stub.send_limited(request.clone(), 65536).await;
        assert_eq!(stub.count(), 1);
        if size > 16_384 {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap().body.len(), size);
        }
    }
    for streamed in [false, true] {
        for case in ["empty", "oversized", "interrupted"] {
            let server = if case == "empty" {
                wire::Wire::new(move |_| wire::response(429, "", "", streamed))
            } else {
                incomplete_response(429, streamed, case == "interrupted")
            };
            let results = [
                server.send(request.clone()).await,
                transport
                    .send_limited(server.route(request.clone()), 65536)
                    .await,
                server.send_limited(request.clone(), 65536).await,
            ];
            for result in results {
                if case == "empty" {
                    let response = result.unwrap();
                    assert_eq!(response.status, 429);
                    assert!(response.body.is_empty());
                } else {
                    assert!(result.is_err());
                }
            }
            assert_eq!(server.requests().len(), 3);
        }
    }
}

#[tokio::test]
async fn interrupted_success_is_a_transport_failure() {
    for streamed in [false, true] {
        let server = incomplete_response(200, streamed, true);
        let service = ServiceClient::with_transport(ORIGIN, server.clone()).unwrap();
        assert!(matches!(
            service.inspect().await,
            Err(AgentError::Transport(_))
        ));
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn secure_directory_reads_apply_the_directory_limit_before_consuming_the_body() {
    use odp_agent::SecureTransport;
    use odp_directory::{ExchangeError, HttpRequest, ReqwestTransport, Transport};
    let inner = Arc::new(ReqwestTransport::new().unwrap());
    let guarded = SecureTransport::new(inner.clone());
    let local = SecureTransport::for_local_development(inner);
    let request = HttpRequest {
        method: "GET".into(),
        url: ORIGIN.into(),
        headers: Default::default(),
        body: vec![],
    };
    for streamed in [false, true] {
        let server =
            wire::Wire::new(move |_| wire::response(200, "", &"x".repeat(524_289), streamed));
        let target = server.route(request.clone());
        assert!(matches!(
            guarded.send_directory(target.clone()).await,
            Err(ExchangeError::Transport(_))
        ));
        assert!(server.requests().is_empty());
        let result = local.send_directory(target).await;
        assert_eq!(server.requests().len(), 1);
        assert!(
            matches!(result, Err(ExchangeError::TooLarge { status: 200, limit: 524_288, declared, .. }) if declared != streamed)
        );
    }
}

#[tokio::test]
async fn secure_directory_reads_retain_interrupted_http_errors() {
    use odp_agent::SecureTransport;
    use odp_directory::{DirectoryError, HttpRequest, ReqwestTransport, Transport};
    let local = SecureTransport::for_local_development(Arc::new(ReqwestTransport::new().unwrap()));
    for streamed in [false, true] {
        let server = incomplete_response(429, streamed, true);
        let target = server.route(HttpRequest {
            method: "GET".into(),
            url: ORIGIN.into(),
            headers: Default::default(),
            body: vec![],
        });
        let error = local.send_directory(target).await.unwrap_err();
        assert_eq!(server.requests().len(), 1);
        assert!(
            matches!(DirectoryError::from(error), DirectoryError::Request {status:429, headers, ..} if headers["retry-after"]=="60")
        );
    }
}

#[tokio::test]
async fn retries_only_the_current_read_across_inspection_redirect_and_pagination() {
    let transient = with_headers(503, b"", PROBLEM_JSON, &[("retry-after", "0")]);
    let stub = scripted(vec![
        transient.clone(),
        response(200, SERVICE_DOCUMENT, ODP_JSON),
        transient.clone(),
        with_headers(307, b"", ODP_JSON, &[("location", "/redirected")]),
        transient.clone(),
        response(
            200,
            br#"{"odp_version":"1.0","items":[{"id":"p","name":"P"}],"next":"/more"}"#,
            ODP_JSON,
        ),
        transient,
        response(200, OFFERING_PAGE, ODP_JSON),
    ]);
    let result = client(&stub)
        .search_all_offerings(&search("plants"), Representation::Terse, Default::default())
        .await;
    assert!(matches!(
        result,
        Err(AgentError::Request { status: 503, .. })
    ));
    let calls = stub.requests();
    assert_eq!(calls.len(), 7);
    for i in [0, 2, 4] {
        assert_eq!(calls[i], calls[i + 1]);
    }
    assert_eq!(calls[2].method, "POST");
    assert!(calls[4].url.ends_with("/redirected"));
    assert_eq!(calls[6].method, "GET");
    assert!(calls[6].url.ends_with("/more"));
}
