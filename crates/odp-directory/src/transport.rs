use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use thiserror::Error;

/// How long a single exchange may take before it is abandoned.
///
/// Nothing in ODP obliges a peer to answer, so without a deadline a half-open connection holds a
/// task for as long as the peer cares to keep it.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_TRANSPORT_BYTES: usize = 2 * 1024 * 1024;
const MAXIMUM_TRANSPORT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpRequest {
    pub body: Vec<u8>,
    pub headers: BTreeMap<String, String>,
    pub method: String,
    pub url: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    pub body: Vec<u8>,
    pub headers: BTreeMap<String, String>,
    pub status: u16,
}

#[derive(Debug, Error)]
#[error("HTTP transport failed: {message}")]
pub struct TransportError {
    pub message: String,
}

#[derive(Debug, Error)]
pub enum ExchangeError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("HTTP {status} response body could not be read")]
    BodyRead {
        status: u16,
        headers: BTreeMap<String, String>,
        source: TransportError,
    },
    #[error("HTTP {status} response exceeds the transport limit of {limit} bytes")]
    TooLarge {
        status: u16,
        headers: BTreeMap<String, String>,
        limit: usize,
        declared: bool,
    },
}

impl ExchangeError {
    fn legacy(self) -> TransportError {
        match self {
            Self::Transport(error) | Self::BodyRead { source: error, .. } => error,
            Self::TooLarge { declared, .. } => TransportError {
                message: if declared {
                    "ODP response declares more than the transport will read"
                } else {
                    "ODP response exceeds what the transport will read"
                }
                .to_owned(),
            },
        }
    }
}

#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError>;

    async fn send_limited(
        &self,
        request: HttpRequest,
        maximum_bytes: usize,
    ) -> Result<HttpResponse, TransportError> {
        let response = self.send(request).await?;
        let limit = response_limit(response.status, maximum_bytes);
        if response.body.len() > limit {
            return Err(TransportError {
                message: format!("Response exceeds its byte limit of {limit} bytes"),
            });
        }
        Ok(response)
    }

    /// Directory reads use the adapter's ordinary send path unless it supports classified reads.
    async fn send_directory(&self, request: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        Ok(self.send(request).await?)
    }

    /// Preserves typed failures when supported by the adapter. Legacy errors remain opaque.
    async fn send_limited_classified(
        &self,
        request: HttpRequest,
        maximum_bytes: usize,
    ) -> Result<HttpResponse, ExchangeError> {
        Ok(self.send_limited(request, maximum_bytes).await?)
    }

    /// Pinned counterpart of [Transport::send_limited_classified].
    async fn send_to_classified(
        &self,
        request: HttpRequest,
        addresses: &[SocketAddr],
        maximum_bytes: usize,
    ) -> Result<HttpResponse, ExchangeError> {
        Ok(self.send_to(request, addresses, maximum_bytes).await?)
    }

    /// Connects only to the supplied addresses, without a proxy or a second DNS lookup.
    /// Implementations must also verify the connected peer before consuming its response.
    async fn send_to(
        &self,
        _request: HttpRequest,
        _addresses: &[SocketAddr],
        _maximum_bytes: usize,
    ) -> Result<HttpResponse, TransportError> {
        Err(TransportError {
            message: "Transport does not support pinned destinations".to_owned(),
        })
    }
}

#[derive(Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    timeout: Duration,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, TransportError> {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// A transport that abandons an exchange taking longer than `timeout`.
    pub fn with_timeout(timeout: Duration) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|error| TransportError {
                message: error.to_string(),
            })?;
        Ok(Self { client, timeout })
    }
}

#[async_trait]
impl Transport for ReqwestTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        self.send_limited(request, DEFAULT_TRANSPORT_BYTES).await
    }

    async fn send_limited(
        &self,
        request: HttpRequest,
        maximum_bytes: usize,
    ) -> Result<HttpResponse, TransportError> {
        self.send_limited_classified(request, maximum_bytes)
            .await
            .map_err(ExchangeError::legacy)
    }

    async fn send_directory(&self, request: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.send_limited_classified(request, crate::MAXIMUM_DIRECTORY_RESPONSE_BYTES)
            .await
    }

    async fn send_limited_classified(
        &self,
        request: HttpRequest,
        maximum_bytes: usize,
    ) -> Result<HttpResponse, ExchangeError> {
        exchange(&self.client, request, maximum_bytes, None).await
    }

    async fn send_to(
        &self,
        request: HttpRequest,
        addresses: &[SocketAddr],
        maximum_bytes: usize,
    ) -> Result<HttpResponse, TransportError> {
        self.send_to_classified(request, addresses, maximum_bytes)
            .await
            .map_err(ExchangeError::legacy)
    }

    async fn send_to_classified(
        &self,
        request: HttpRequest,
        addresses: &[SocketAddr],
        maximum_bytes: usize,
    ) -> Result<HttpResponse, ExchangeError> {
        let url = reqwest::Url::parse(&request.url).map_err(|error| TransportError {
            message: error.to_string(),
        })?;
        let host = url.host_str().ok_or_else(|| TransportError {
            message: "Missing destination host".to_owned(),
        })?;
        if addresses.is_empty() {
            return Err(TransportError {
                message: "Missing pinned destination addresses".to_owned(),
            }
            .into());
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .retry(reqwest::retry::never())
            .timeout(self.timeout)
            .resolve_to_addrs(host, addresses)
            .build()
            .map_err(|error| TransportError {
                message: error.to_string(),
            })?;
        exchange(&client, request, maximum_bytes, Some(addresses)).await
    }
}

async fn exchange(
    client: &reqwest::Client,
    request: HttpRequest,
    maximum_bytes: usize,
    addresses: Option<&[SocketAddr]>,
) -> Result<HttpResponse, ExchangeError> {
    let method =
        reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|error| TransportError {
            message: error.to_string(),
        })?;
    let mut builder = client.request(method, request.url).body(request.body);
    for (name, value) in request.headers {
        builder = builder.header(&name, &value);
    }
    let response = builder.send().await.map_err(|error| TransportError {
        message: error.to_string(),
    })?;
    let status = response.status().as_u16();
    if addresses.is_some_and(|addresses| {
        response
            .remote_addr()
            .is_none_or(|peer| !addresses.contains(&peer))
    }) {
        return Err(TransportError {
            message: "Connected peer is not a pinned destination".to_owned(),
        }
        .into());
    }
    let maximum_bytes = response_limit(status, maximum_bytes.min(MAXIMUM_TRANSPORT_BYTES));
    let mut headers = BTreeMap::<String, String>::new();
    for (name, value) in response.headers() {
        let Ok(value) = value.to_str() else { continue };
        if name == reqwest::header::CACHE_CONTROL {
            if let Some(previous) = headers.get_mut(name.as_str()) {
                previous.push_str(", ");
                previous.push_str(value);
                continue;
            }
        }
        headers.insert(name.as_str().to_owned(), value.to_owned());
    }
    // ERR-20: a declared length past the limit is refused before the body is read at all.
    if response
        .content_length()
        .is_some_and(|value| value > maximum_bytes as u64)
    {
        return Err(ExchangeError::TooLarge {
            headers,
            status,
            limit: maximum_bytes,
            declared: true,
        });
    }
    let mut body = Vec::new();
    let mut response = response;
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                return Err(ExchangeError::BodyRead {
                    status,
                    headers,
                    source: TransportError {
                        message: error.to_string(),
                    },
                });
            }
        };
        if body.len() + chunk.len() > maximum_bytes {
            return Err(ExchangeError::TooLarge {
                headers,
                status,
                limit: maximum_bytes,
                declared: false,
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(HttpResponse {
        body,
        headers,
        status,
    })
}

fn response_limit(status: u16, maximum_bytes: usize) -> usize {
    if status >= 400 {
        maximum_bytes.min(16_384)
    } else {
        maximum_bytes
    }
}

pub(crate) fn default_transport() -> Result<Arc<dyn Transport>, TransportError> {
    Ok(Arc::new(ReqwestTransport::new()?))
}
