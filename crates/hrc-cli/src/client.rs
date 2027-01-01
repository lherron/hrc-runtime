#[cfg(windows)]
use crate::local_http::LocalClient as Client;
use crate::{Error, Result};
#[cfg(unix)]
use reqwest::blocking::Client;
use serde_json::Value;
use std::path::PathBuf;

pub(crate) struct Daemon {
    client: Client,
}
impl Daemon {
    pub fn diagnostic() -> Result<Self> {
        Self::with_timeout(Some(std::time::Duration::from_secs(5)))
    }
    pub fn connect() -> Result<Self> {
        Self::with_timeout(None)
    }
    fn with_timeout(timeout: Option<std::time::Duration>) -> Result<Self> {
        let socket = runtime_root().join("hrc.sock");
        if !socket.exists() {
            return Err(Error::failure(format!(
                "HRC daemon socket not found at {}. Is the HRC server running?",
                socket.display()
            )));
        }
        #[cfg(windows)]
        let client = Client::new(socket, caller_headers(None), timeout);
        #[cfg(unix)]
        let client = {
            let mut builder = Client::builder()
                .default_headers(caller_headers(None))
                .unix_socket(socket)
                .user_agent(concat!("rusthrc/", env!("CARGO_PKG_VERSION")));
            if let Some(timeout) = timeout {
                builder = builder.timeout(timeout);
            }
            builder.build().map_err(|e| Error::failure(e.to_string()))?
        };
        Ok(Self { client })
    }
    pub fn get(&self, path: &str, query: &[(String, String)]) -> Result<Value> {
        self.request("GET", path, query, None).map(|r| r.0)
    }
    pub fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request("POST", path, &[], Some(body)).map(|r| r.0)
    }
    pub fn runtimes(&self, mut query: Vec<(String, String)>) -> Result<Vec<Value>> {
        query.push(("limit".into(), "500".into()));
        let mut runtimes = Vec::new();
        loop {
            let (page, cursor) = self.request("GET", "/v1/runtimes", &query, None)?;
            runtimes.extend(
                page.as_array()
                    .cloned()
                    .ok_or_else(|| Error::failure("invalid runtime list response"))?,
            );
            let Some(cursor) = cursor
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
            else {
                break;
            };
            query.retain(|(key, _)| key != "cursor");
            query.push(("cursor".into(), cursor));
        }
        Ok(runtimes)
    }
    pub fn post_bounded(
        &self,
        path: &str,
        body: Value,
        timeout: std::time::Duration,
    ) -> Result<Value> {
        self.request_with_timeout("POST", path, &[], Some(body), Some(timeout), &[])
            .map(|r| r.0)
    }
    pub fn request(
        &self,
        method: &str,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<(Value, Option<String>)> {
        self.request_with_timeout(method, path, query, body, None, &[])
    }
    /// A request naming extra headers, such as `x-hrc-principal-ref`.
    pub fn request_headers(
        &self,
        method: &str,
        path: &str,
        body: Value,
        headers: &[(String, String)],
    ) -> Result<Value> {
        self.request_with_timeout(method, path, &[], Some(body), None, headers)
            .map(|r| r.0)
    }
    pub fn post_headers(
        &self,
        path: &str,
        body: Value,
        headers: &[(String, String)],
        timeout: Option<std::time::Duration>,
    ) -> Result<Value> {
        self.request_with_timeout("POST", path, &[], Some(body), timeout, headers)
            .map(|r| r.0)
    }
    fn request_with_timeout(
        &self,
        method: &str,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        timeout: Option<std::time::Duration>,
        headers: &[(String, String)],
    ) -> Result<(Value, Option<String>)> {
        let declaration = match path {
            "/v1/placements/resolve" => Some(("placements.resolve", "placement resolution")),
            "/v1/declarations/resolve" => Some(("declarations.resolve", "declaration resolution")),
            "/v1/previews/run" => Some(("previews.run", "run previews")),
            _ => None,
        };
        let span = crate::metrics::Span::begin(path, method);
        let mut request = self
            .client
            .request(method.parse().unwrap(), format!("http://localhost{path}"))
            .query(query);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        if let Some(span) = span.as_ref() {
            request = request.header("x-hrc-request-id", &span.id);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        #[cfg(windows)]
        use crate::local_http::TransportError;
        #[cfg(windows)]
        let result = self.client.blocking(request, timeout);
        #[cfg(unix)]
        let result = request.send();
        let response = result.map_err(|e| {
            if let Some(span) = span.as_ref() {
                span.finish(0, 0);
            }
            let mut error = Error::failure(if e.is_connect() {
                "Was there a typo in the url or port?".into()
            } else {
                e.to_string()
            });
            if e.is_connect() {
                error.source_code = Some(crate::SourceCode::FailedToOpenSocket);
            }
            if declaration.is_some() && !e.is_timeout() {
                let socket = runtime_root().join("hrc.sock");
                let cause = error.message;
                error = Error::failure(format!("HRC daemon unreachable at {}", socket.display()));
                error.domain = Some(serde_json::json!({"code":"runtime_unavailable","message":error.message,"detail":{"code":"hrc_daemon_unreachable","socketPath":socket,"cause":cause},"usage":false}));
            }
            error
        })?;
        let status = response.status();
        if let Some(span) = span.as_ref() {
            span.finish(
                status.as_u16(),
                response.content_length().unwrap_or(0) as usize,
            );
        }
        let cursor = response
            .headers()
            .get("x-hrc-next-cursor")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let expected = response.content_length();
        let text = response
            .text()
            .map_err(|e| Error::failure(body_failure(&e, expected)))?;
        if let Some(span) = span.as_ref() {
            span.finish(status.as_u16(), text.len());
        }
        if status.as_u16() == 404
            && let Some((capability, label)) = declaration
        {
            let mut error = Error::failure(format!("HRC daemon does not serve {label}"));
            error.domain = Some(
                serde_json::json!({"code":"unsupported_capability","message":error.message,"detail":{"capability":capability,"route":path},"usage":false}),
            );
            return Err(error);
        }
        let value = decode_json(status.as_u16(), &text)?;
        Ok((value, cursor))
    }
}
/// reqwest prints every broken body as "error decoding response body"; the
/// cause is only in its sources (T-12229).
fn body_failure(error: &dyn std::error::Error, expected: Option<u64>) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    if let Some(bytes) = expected {
        message.push_str(&format!(" (the response declared {bytes} bytes)"));
    }
    message
}
pub(crate) fn decode_json(status: u16, text: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(text).map_err(|_| {
        // Bun slices response excerpts in UTF-16 code units. A boundary
        // through a surrogate pair is replaced when printed as UTF-8.
        let units = text.encode_utf16().collect::<Vec<_>>();
        let excerpt = if units.len() > 200 {
            format!("{}…", String::from_utf16_lossy(&units[..200]))
        } else {
            text.to_owned()
        };
        let suffix = if excerpt.is_empty() {
            String::new()
        } else {
            format!(": {excerpt}")
        };
        let mut error =
            Error::failure(format!("HRC request failed with status {}{suffix}", status));
        if units.len() > 200 && String::from_utf16(&units[..200]).is_err() {
            let message = format!("HRC request failed with status {}: ", status);
            let message = message
                .encode_utf16()
                .chain(units[..200].iter().copied())
                .chain("…".encode_utf16());
            error.json_message = Some(crate::js::json_utf16(message));
        }
        error
    })?;
    if !(200..300).contains(&status) {
        if value["error"].is_object() {
            let mut domain = value["error"].clone();
            let usage = matches!(
                domain["code"].as_str(),
                Some("malformed_request" | "invalid_selector" | "invalid_fence")
            );
            if domain["detail"].is_null() {
                domain["detail"] = serde_json::json!({});
            }
            if domain["code"] == "internal_error" {
                let bounded = |key: &str| {
                    domain["detail"][key]
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(|v| {
                            let mut text = v.chars().take(200).collect::<String>();
                            if v.chars().count() > 200 {
                                text.push('…');
                            }
                            text
                        })
                };
                let cause = bounded("cause")
                    .map(|v| format!(": {v}"))
                    .unwrap_or_default();
                let request = bounded("requestId")
                    .map(|v| format!(" (requestId={v})"))
                    .unwrap_or_default();
                domain["message"] = format!(
                    "{} [internal_error]{cause}{request}",
                    domain["message"].as_str().unwrap_or_default()
                )
                .into();
            }
            domain["usage"] = usage.into();
            return Err(Error {
                source_code: None,
                json_message: None,
                reported: false,
                message: domain["message"].as_str().unwrap_or_default().to_owned(),
                code: if usage { 2 } else { 1 },
                domain: Some(domain),
            });
        }
        return Err(Error::failure(format!(
            "HRC request failed with status {}",
            status
        )));
    }
    Ok(value)
}
pub(crate) fn runtime_root() -> PathBuf {
    hrc_common::runtime_root()
}

/// JavaScript encodeURIComponent semantics for IDs embedded in route paths.
pub(crate) fn path_segment(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    out
}

/// Resolve once for each client, shared by blocking, stream and ingest clients.
pub(crate) fn caller_headers(component: Option<&str>) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderValue};
    let caller = hrc_common::caller::resolve(component);
    let mut headers = HeaderMap::new();
    // A malformed environment hint must not break otherwise valid requests.
    let value = HeaderValue::from_str(&caller).unwrap_or(HeaderValue::from_static("invalid"));
    headers.insert("x-praesidium-caller", value);
    headers
}
