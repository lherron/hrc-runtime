//! Reqwest's unix_socket connector is Unix-only. Retain its request encoding
//! and streaming response decoder, and send HTTP/1 directly over AF_UNIX.
use hyper_util::rt::TokioIo;
use reqwest::{Client, RequestBuilder, Response, header::HeaderMap};
use std::{io, path::PathBuf, time::Duration};

#[derive(Clone)]
pub struct LocalClient {
    path: PathBuf,
    headers: HeaderMap,
    timeout: Option<Duration>,
    client: Client,
}

impl LocalClient {
    pub fn new(path: PathBuf, headers: HeaderMap, timeout: Option<Duration>) -> Self {
        Self {
            path,
            headers,
            timeout,
            client: Client::new(),
        }
    }

    pub fn request(&self, method: reqwest::Method, url: String) -> RequestBuilder {
        self.client
            .request(method, url)
            .headers(self.headers.clone())
    }

    pub async fn send(&self, builder: RequestBuilder) -> io::Result<Response> {
        let mut req = builder.build().map_err(io::Error::other)?;
        let stream = hrc_platform_tokio::LocalStream::connect(&self.path).await?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(io::Error::other)?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut request = hyper::Request::builder()
            .method(req.method())
            .uri(&req.url()[url::Position::BeforePath..])
            .body(req.body_mut().take().unwrap_or_default())
            .map_err(io::Error::other)?;
        *request.headers_mut() = req.headers().clone();
        request.headers_mut().entry("user-agent").or_insert(
            reqwest::header::HeaderValue::from_static(concat!(
                "rusthrc/",
                env!("CARGO_PKG_VERSION")
            )),
        );
        request.headers_mut().insert(
            "host",
            req.url()
                .host_str()
                .unwrap_or("localhost")
                .parse()
                .map_err(io::Error::other)?,
        );
        let response = sender
            .send_request(request)
            .await
            .map_err(io::Error::other)?;
        Ok(Response::from(response.map(reqwest::Body::wrap)))
    }

    pub fn blocking(
        &self,
        builder: RequestBuilder,
        timeout: Option<Duration>,
    ) -> io::Result<reqwest::blocking::Response> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            tokio::time::timeout(
                timeout.or(self.timeout).unwrap_or(Duration::from_secs(30)),
                async {
                    let response = self.send(builder).await?;
                    let mut result = hyper::Response::builder().status(response.status());
                    *result.headers_mut().unwrap() = response.headers().clone();
                    let bytes = response.bytes().await.map_err(io::Error::other)?;
                    result
                        .body(bytes)
                        .map(reqwest::blocking::Response::from)
                        .map_err(io::Error::other)
                },
            )
            .await?
        })
    }
}
pub trait TransportError {
    fn is_connect(&self) -> bool;
    fn is_timeout(&self) -> bool;
}
impl TransportError for io::Error {
    fn is_connect(&self) -> bool {
        matches!(
            self.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        )
    }
    fn is_timeout(&self) -> bool {
        self.kind() == io::ErrorKind::TimedOut
    }
}
