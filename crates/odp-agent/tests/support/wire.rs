use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
};

use async_trait::async_trait;
use odp_agent::SecureTransport;
use odp_directory::{
    ExchangeError, HttpRequest, HttpResponse, ReqwestTransport, Transport, TransportError,
};

pub struct Wire {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    transport: SecureTransport,
}

impl Wire {
    pub fn new(reply: impl Fn(usize) -> String + Send + 'static) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        thread::spawn(move || {
            for connection in listener.incoming() {
                let mut stream = connection.unwrap();
                let mut request = String::new();
                let mut reader = BufReader::new(&stream);
                loop {
                    if reader.read_line(&mut request).unwrap() == 0 {
                        return;
                    }
                    if request.ends_with("\r\n\r\n") {
                        break;
                    }
                }
                if let Some(length) = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                }) {
                    reader.read_exact(&mut vec![0; length]).unwrap();
                }
                let index = {
                    let mut log = log.lock().unwrap();
                    log.push(request.to_lowercase());
                    log.len() - 1
                };
                let _ = stream.write_all(reply(index).as_bytes());
            }
        });
        Arc::new(Self {
            address,
            requests,
            transport: SecureTransport::for_local_development(Arc::new(
                ReqwestTransport::new().unwrap(),
            )),
        })
    }

    pub(super) fn route(&self, mut request: HttpRequest) -> HttpRequest {
        let url = url::Url::parse(&request.url).unwrap();
        request.url = format!("http://{}{}", self.address, url.path());
        request
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        let _ = TcpStream::connect(self.address);
    }
}

// Route the fixture's HTTPS references to a loopback HTTP origin for byte-level responses.
#[async_trait]
impl Transport for Wire {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        ReqwestTransport::new()?.send(self.route(request)).await
    }

    async fn send_limited(
        &self,
        request: HttpRequest,
        limit: usize,
    ) -> Result<HttpResponse, TransportError> {
        self.transport
            .send_limited(self.route(request), limit)
            .await
    }

    async fn send_directory(&self, request: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        ReqwestTransport::new()?
            .send_directory(self.route(request))
            .await
    }

    async fn send_limited_classified(
        &self,
        request: HttpRequest,
        limit: usize,
    ) -> Result<HttpResponse, ExchangeError> {
        self.transport
            .send_limited_classified(self.route(request), limit)
            .await
    }
}

pub fn response(status: u16, headers: &str, body: &str, streamed: bool) -> String {
    let prefix = format!(
        "HTTP/1.1 {status} Reply\r\nConnection: close\r\nContent-Type: application/json\r\n{headers}"
    );
    if streamed {
        format!(
            "{prefix}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        )
    } else {
        format!("{prefix}Content-Length: {}\r\n\r\n{body}", body.len())
    }
}
