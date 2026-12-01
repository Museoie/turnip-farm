//! The HTTP transport behind the R2 modules.
//!
//! `R2Client` / `R2BlobStore` never touch `reqwest` directly: they send
//! `HttpRequest`s through an `HttpTransport`. Production uses
//! `ReqwestTransport` (a `reqwest::Client`, rustls + system proxy);
//! unit tests substitute a stub transport
//! that records requests and returns canned responses — the Rust analogue
//! of the Bun tests' injected `fetch`.

use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;
use futures::Stream;

use crate::r2::R2Error;
use crate::server::{HTTP_CONNECT_TIMEOUT, HTTP_REQUEST_TIMEOUT};

/// A chunked response body: each item is one chunk, or a transport error.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, R2Error>> + Send>>;

#[derive(Debug)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: BodyStream,
}

impl HttpResponse {
    /// Build a response from whole bytes (test helper / small bodies).
    pub fn from_bytes(status: u16, headers: Vec<(String, String)>, bytes: Vec<u8>) -> Self {
        Self::from_chunks(status, headers, vec![bytes])
    }

    /// Build a response from chunks (test helper for chunked bodies).
    pub fn from_chunks(status: u16, headers: Vec<(String, String)>, chunks: Vec<Vec<u8>>) -> Self {
        use futures::stream;
        let body: BodyStream =
            Box::pin(stream::iter(chunks.into_iter().map(|c| Ok(Bytes::from(c)))));
        Self {
            status,
            headers,
            body,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Collect the whole body (used for error bodies, which are small).
    pub async fn bytes(self) -> Result<Vec<u8>, R2Error> {
        use futures::StreamExt;
        let mut out = Vec::new();
        let mut body = self.body;
        while let Some(chunk) = body.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }

    /// Collect the whole body as UTF-8, lossily.
    pub async fn text(self) -> Result<String, R2Error> {
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }
}

/// One HTTP round-trip. Object-safe so clients can hold
/// `Arc<dyn HttpTransport>`.
pub trait HttpTransport: Send + Sync {
    fn send(
        &self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, R2Error>> + Send + '_>>;
}

/// `HttpTransport` over a `reqwest::Client`.
///
/// The client is built with reqwest defaults (rustls + system proxy, so
/// `HTTPS_PROXY` — which the conformance harness uses to route R2 hosts
/// to the fakes — is honoured), plus the connect/request timeouts in
/// `server.rs`. Pass a custom client via `ReqwestTransport::new` when the
/// caller must configure TLS (e.g. the harness's throwaway CA).
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }

    /// A default client: the same timeouts as the server's outbound
    /// client (`HTTP_CONNECT_TIMEOUT` / `HTTP_REQUEST_TIMEOUT` in
    /// `server.rs`) — previously reqwest defaults, i.e. no timeout at
    /// all, so a hung R2 hung the caller forever.
    pub fn default_client() -> reqwest::Client {
        reqwest::Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .build()
            .expect("reqwest default client builds")
    }
}

impl HttpTransport for ReqwestTransport {
    fn send(
        &self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, R2Error>> + Send + '_>> {
        let client = self.client.clone();
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(req.method.as_bytes())
                .map_err(|e| R2Error::Transport(e.to_string()))?;
            let mut builder = client.request(method, req.url.as_str());
            for (name, value) in &req.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = req.body {
                builder = builder.body(body);
            }
            let res = builder
                .send()
                .await
                .map_err(|e| R2Error::Transport(e.to_string()))?;
            let status = res.status().as_u16();
            let headers = res
                .headers()
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();
            use futures::StreamExt;
            let body: BodyStream = Box::pin(
                res.bytes_stream()
                    .map(|r| r.map_err(|e| R2Error::Transport(e.to_string()))),
            );
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn response_helpers_round_trip() {
        let res = HttpResponse::from_chunks(
            200,
            vec![("Content-Length".to_string(), "7".to_string())],
            vec![b"abc".to_vec(), b"defg".to_vec()],
        );
        assert!(res.is_success());
        assert_eq!(res.header("content-length"), Some("7"));
        assert_eq!(res.text().await.unwrap(), "abcdefg");
    }
}
