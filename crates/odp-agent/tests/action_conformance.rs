//! Resolving an Action: the target an Agent would call, and the documents describing it.

mod support;

use odp_agent::AgentError;
use support::{ODP_JSON, SCHEMA_JSON, SERVICE_DOCUMENT, Stub, client, response};

const OPENAPI_JSON: &str = "application/vnd.oai.openapi+json";

/// A Service Document naming a Service-wide OpenAPI document.
const DOCUMENT_WITH_OPENAPI: &[u8] = br#"{"description":"Plants","http":{"endpoint_base":"/odp","openapi":{"url":"https://plants.example/openapi.json"}},"language":"en","localizations":["en"],"name":"Plants","odp_version":"1.0","operations":[{"authentication":"not-required","name":"get-offering"},{"authentication":"not-required","name":"list-offerings"}]}"#;

const OPENAPI_OFFERING: &[u8] = br#"{"actions":[{"authentication":"not-required","id":"buy","openapi":{"operation_id":"purchasePlant"},"rel":"purchase"}],"id":"plant-1","name":"Plant","odp_version":"1.0"}"#;

/// A Service serving the Service Document, one Offering, and one supporting document.
fn serving(
    document: &'static [u8],
    offering: &'static [u8],
    supporting: Vec<u8>,
    media: &'static str,
) -> std::sync::Arc<Stub> {
    Stub::new(move |request| {
        Ok(if request.url.ends_with("/.well-known/odp") {
            response(200, document, ODP_JSON)
        } else if request.url.contains("/odp/") {
            response(200, offering, ODP_JSON)
        } else {
            response(200, &supporting, media)
        })
    })
}

// -- OpenAPI Actions ----------------------------------------------------------------------

/// OFR-66: the named operation is read out of the OpenAPI document, and nothing is invoked.
#[tokio::test]
async fn resolves_an_openapi_operation_by_its_identifier() {
    let openapi = br#"{"openapi":"3.1.0","info":{"title":"Plants","version":"1"},"paths":{"/buy":{"post":{"operationId":"purchasePlant","summary":"Buy"},"get":{"operationId":"listPlants"}}}}"#;
    let stub = serving(
        DOCUMENT_WITH_OPENAPI,
        OPENAPI_OFFERING,
        openapi.to_vec(),
        OPENAPI_JSON,
    );

    let resolved = client(&stub)
        .resolve_action("plant-1", "buy")
        .await
        .unwrap();
    assert_eq!(
        resolved
            .operation
            .as_ref()
            .and_then(|value| value.get("summary"))
            .and_then(|value| value.as_str()),
        Some("Buy")
    );
    assert!(resolved.openapi_document.is_some());
    assert!(resolved.request_schema.is_none());
}

/// ODP names OpenAPI 3.1, so a 3.0 document describes a contract this Agent cannot read.
#[tokio::test]
async fn refuses_an_openapi_document_of_another_version() {
    let openapi = br#"{"openapi":"3.0.3","info":{"title":"Plants","version":"1"},"paths":{"/buy":{"post":{"operationId":"purchasePlant"}}}}"#;
    let stub = serving(
        DOCUMENT_WITH_OPENAPI,
        OPENAPI_OFFERING,
        openapi.to_vec(),
        OPENAPI_JSON,
    );

    let error = client(&stub)
        .resolve_action("plant-1", "buy")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("OpenAPI 3.1"), "{error}");
}

#[tokio::test]
async fn refuses_an_openapi_document_with_no_paths() {
    let openapi = br#"{"openapi":"3.1.0","info":{"title":"Plants","version":"1"}}"#;
    let stub = serving(
        DOCUMENT_WITH_OPENAPI,
        OPENAPI_OFFERING,
        openapi.to_vec(),
        OPENAPI_JSON,
    );

    let error = client(&stub)
        .resolve_action("plant-1", "buy")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("paths"), "{error}");
}

/// An `operationId` is unique across an OpenAPI document, so zero or two matches is unusable.
#[tokio::test]
async fn refuses_an_operation_identifier_that_does_not_resolve_exactly_once() {
    for paths in [
        r#"{"/other":{"post":{"operationId":"somethingElse"}}}"#,
        r#"{"/buy":{"post":{"operationId":"purchasePlant"}},"/buy-again":{"put":{"operationId":"purchasePlant"}}}"#,
    ] {
        let openapi = format!(
            r#"{{"openapi":"3.1.0","info":{{"title":"P","version":"1"}},"paths":{paths}}}"#
        );
        let stub = serving(
            DOCUMENT_WITH_OPENAPI,
            OPENAPI_OFFERING,
            openapi.into_bytes(),
            OPENAPI_JSON,
        );

        let error = client(&stub)
            .resolve_action("plant-1", "buy")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("exactly once"),
            "{paths}: {error}"
        );
    }
}

/// An Action naming its own OpenAPI document uses that one, not the Service-wide document.
#[tokio::test]
async fn prefers_the_document_the_action_names() {
    let offering = br#"{"actions":[{"authentication":"not-required","id":"buy","openapi":{"operation_id":"purchasePlant","url":"https://plants.example/buy-api.json"},"rel":"purchase"}],"id":"plant-1","name":"Plant","odp_version":"1.0"}"#;
    let openapi = br#"{"openapi":"3.1.0","info":{"title":"Plants","version":"1"},"paths":{"/buy":{"post":{"operationId":"purchasePlant"}}}}"#;
    let stub = serving(
        DOCUMENT_WITH_OPENAPI,
        offering,
        openapi.to_vec(),
        OPENAPI_JSON,
    );

    client(&stub)
        .resolve_action("plant-1", "buy")
        .await
        .unwrap();
    assert!(
        stub.requests()
            .iter()
            .any(|request| request.url == "https://plants.example/buy-api.json"),
        "{:?}",
        stub.requests()
    );
}

// -- HTTP Actions -------------------------------------------------------------------------

/// An HTTP Action naming a request schema has it fetched, so a caller can build the body.
#[tokio::test]
async fn resolves_the_request_schema_of_an_http_action() {
    let offering = br#"{"actions":[{"authentication":"not-required","http":{"href":"/buy","method":"POST","request":{"content_type":"application/json","schema":{"url":"https://plants.example/buy.json"}}},"id":"buy","rel":"purchase"}],"id":"plant-1","name":"Plant","odp_version":"1.0"}"#;
    let schema = br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object"}"#;
    let stub = serving(SERVICE_DOCUMENT, offering, schema.to_vec(), SCHEMA_JSON);

    let resolved = client(&stub)
        .resolve_action("plant-1", "buy")
        .await
        .unwrap();
    assert!(resolved.request_schema.is_some());
    assert!(resolved.openapi_document.is_none());
    assert!(resolved.operation.is_none());
}

/// Naming an Action the Offering does not describe is the caller's mistake, not the Service's.
#[tokio::test]
async fn refuses_to_resolve_an_action_the_offering_does_not_describe() {
    let stub = Stub::serving(br#"{"id":"plant-1","name":"Plant","odp_version":"1.0"}"#);

    let error = client(&stub)
        .resolve_action("plant-1", "buy")
        .await
        .unwrap_err();
    assert!(matches!(error, AgentError::InvalidRequest(_)), "{error}");
}

#[path = "support/wire.rs"]
mod wire;

use odp_agent::ServiceClient;
use wire::Wire;

const SPEC: &str = r#"{"openapi":"3.1.0","info":{"title":"Plants","version":"1"},"paths":{"/buy":{"post":{"operationId":"purchasePlant"}}}}"#;

fn wire_client(wire: &std::sync::Arc<Wire>) -> ServiceClient {
    client(&serving(
        DOCUMENT_WITH_OPENAPI,
        OPENAPI_OFFERING,
        vec![],
        OPENAPI_JSON,
    ))
    .with_anonymous_cache_scope()
    .with_supporting_transport(wire.clone())
}

#[tokio::test]
async fn classifies_bounded_action_documents_without_invocation() {
    const LIMIT: usize = 1_048_576;
    for streamed in [false, true] {
        for size in [LIMIT, LIMIT + 1, 9_389_147] {
            let server = Wire::new(move |_| {
                wire::response(
                    200,
                    "Cache-Control: max-age=600\r\n",
                    &format!("{SPEC}{}", " ".repeat(size - SPEC.len())),
                    streamed,
                )
            });
            let client = wire_client(&server);
            for _ in 0..2 {
                let result = client.resolve_action("plant-1", "buy").await;
                if size == LIMIT {
                    assert!(result.unwrap().operation.is_some());
                } else {
                    assert!(matches!(
                        result,
                        Err(AgentError::ResponseTooLarge { limit: LIMIT })
                    ));
                }
            }
            let requests = server.requests();
            assert_eq!(requests.len(), if size == LIMIT { 1 } else { 2 });
            assert!(requests.iter().all(|r| r.starts_with("get /openapi.json ")));
        }
        for status in [401, 402, 429] {
            for size in [16_384, 16_385] {
                let server =
                    Wire::new(move |_| wire::response(status, "", &"x".repeat(size), streamed));
                let error = wire_client(&server)
                    .resolve_action("plant-1", "buy")
                    .await
                    .unwrap_err();
                assert!(
                    matches!(error, AgentError::Request { status: code, ref message } if code == status && !message.contains("xxx"))
                );
                assert_eq!(server.requests().len(), 1);
            }
        }
    }
    let server = Wire::new(|_| String::new());
    assert!(matches!(
        wire_client(&server).resolve_action("plant-1", "buy").await,
        Err(AgentError::Transport(_))
    ));
    assert_eq!(server.requests().len(), 1);
    let server = Wire::new(|_| wire::response(200, "", "{", false));
    assert!(matches!(
        wire_client(&server).resolve_action("plant-1", "buy").await,
        Err(AgentError::InvalidResponse(_) | AgentError::Parse(_))
    ));
}

#[tokio::test]
async fn repeated_cache_fields_restrict_storage_and_revalidation() {
    for restriction in ["no-store", "private"] {
        for (first, second) in [(restriction, "max-age=600"), ("max-age=600", restriction)] {
            for status in [200, 304] {
                let server = Wire::new(move |i| {
                    if status == 304 && i == 0 {
                        return wire::response(
                            200,
                            "Cache-Control: max-age=0\r\nETag: v1\r\n",
                            SPEC,
                            false,
                        );
                    }
                    if i == usize::from(status == 304) {
                        return wire::response(
                            status,
                            &format!(
                                "Cache-Control: {first}\r\nCache-Control: {second}\r\nETag: v1\r\n"
                            ),
                            if status == 304 { "" } else { SPEC },
                            false,
                        );
                    }
                    wire::response(200, "Cache-Control: max-age=600\r\n", SPEC, false)
                });
                let client = wire_client(&server);
                let count = 2 + usize::from(status == 304);
                for _ in 0..=count {
                    client.resolve_action("plant-1", "buy").await.unwrap();
                }
                let requests = server.requests();
                assert_eq!(requests.len(), count);
                if status == 304 {
                    assert!(requests[1].contains("if-none-match: v1"));
                }
                assert!(!requests[count - 1].contains("if-none-match"));
            }
        }
    }
}

#[tokio::test]
async fn redirected_openapi_preserves_server_declarations() {
    let server = Wire::new(|i| {
        if i == 0 {
            wire::response(302, "Location: /spec/openapi.json\r\n", "", false)
        } else {
            let spec = SPEC.replace(
                r#""paths""#,
                r#""servers":[{"url":"./orders"},{"url":"https://plants.example/shop"}],"paths""#,
            );
            wire::response(200, "", &spec, false)
        }
    });
    let result = wire_client(&server)
        .resolve_action("plant-1", "buy")
        .await
        .unwrap();
    let document = result.openapi_document.unwrap();
    assert_eq!(document["servers"][0]["url"], "./orders");
    assert_eq!(document["servers"][1]["url"], "https://plants.example/shop");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].starts_with("get /spec/openapi.json "));
}

#[tokio::test]
async fn revalidation_cannot_extend_a_redirect() {
    let server = Wire::new(|i| match i {
        0 | 2 | 4 => wire::response(
            302,
            "Location: /a\r\nCache-Control: max-age=0\r\n",
            "",
            false,
        ),
        1 => wire::response(
            200,
            "ETag: v1\r\nCache-Control: max-age=600\r\n",
            SPEC,
            false,
        ),
        _ => wire::response(304, "Cache-Control: max-age=600\r\n", "", false),
    });
    let client = wire_client(&server);
    for _ in 0..3 {
        client.resolve_action("plant-1", "buy").await.unwrap();
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    for (i, request) in requests.iter().enumerate() {
        assert_eq!(request.contains("if-none-match: v1"), matches!(i, 3 | 5));
    }
}

#[tokio::test]
async fn standalone_reads_preserve_error_status_and_body_boundaries() {
    use odp_directory::{ExchangeError, HttpRequest, Transport};
    for streamed in [false, true] {
        for status in [401, 402, 429] {
            for size in [16_384, 16_385] {
                let server =
                    Wire::new(move |_| wire::response(status, "", &"x".repeat(size), streamed));
                let result = server
                    .send_limited_classified(
                        HttpRequest {
                            body: vec![],
                            headers: Default::default(),
                            method: "GET".into(),
                            url: "https://plants.example/openapi.json".into(),
                        },
                        4 * 1024 * 1024,
                    )
                    .await;
                if size == 16_384 {
                    let response = result.unwrap();
                    assert_eq!(response.status, status);
                    assert_eq!(response.body.len(), size);
                } else {
                    assert!(
                        matches!(result, Err(ExchangeError::TooLarge { status: code, limit: 16_384, declared, .. }) if code == status && declared != streamed)
                    );
                }
                assert_eq!(server.requests().len(), 1);
            }
        }
    }
}
