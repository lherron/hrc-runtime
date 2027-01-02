//! Scope-home routing for session, event and run reads
//! (federation/scope-read-routing.ts, T-10418). Home authority decides before
//! any local continuity read; a foreign scope is forwarded to its home's peer
//! listener, which answers localOnly so a forwarded read never takes a second hop.
use super::{Authority, LedgerRow, ledger_row, log, request_headers, resolve_home, transport_text};
use crate::server::{ApiError, Server, generations};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use hrc_common::federation::FederationPeer;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};

const HOME_NODE_HEADER: &str = "x-hrc-home-node";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Three missed keepalives (HRC_EVENTS_KEEPALIVE_MS = 5s).
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BYTES: usize = 16 * 1024 * 1024;
const NEXT_CURSOR_HEADER: &str = "x-hrc-next-cursor";
/// Reads that older homes do not serve to peers.
const NEWER_READS: [&str; 5] = [
    "/v1/runtimes",
    "/v1/seat-handoffs",
    "/v1/seat-handoffs/get",
    generations::ROUTE,
    crate::server::receipt::SUBMISSION_ROUTE,
];

/// What a scoped read forwards when its scope is homed elsewhere.
pub struct Scoped {
    scope: String,
    method: Method,
    body: Option<String>,
    principal: bool,
    stream: bool,
    /// handleResolveSession's decorate: a found answer names its home.
    resolve: bool,
}

/// The routed reads and the scope each one names (server-exact-routes.ts,
/// index.ts /v1/runs, session-metadata-handlers.ts, server-session-methods.ts).
/// `None` serves locally; malformed bodies fall through to the local handler,
/// which refuses them exactly as Bun does before it routes.
pub fn scope_of(
    method: &Method,
    path: &str,
    query: &HashMap<String, String>,
    body: &[u8],
) -> Option<Scoped> {
    let scoped = |scope: &str, method: Method| Scoped {
        scope: scope.to_owned(),
        method,
        body: None,
        principal: false,
        stream: false,
        resolve: false,
    };
    match (method.clone(), path) {
        (
            Method::GET,
            "/v1/sessions"
            | "/v1/runs"
            | "/v1/events/tail"
            | "/v1/events/bounded-stream"
            | "/v1/runtimes"
            | "/v1/seat-handoffs"
            | "/v1/seat-handoffs/get"
            | crate::server::receipt::SUBMISSION_ROUTE,
        ) => {
            let scope = query
                .get("scopeRef")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())?;
            Some(Scoped {
                stream: path == "/v1/events/bounded-stream",
                ..scoped(scope, Method::GET)
            })
        }
        (Method::GET, generations::ROUTE) if generations::valid(query) => {
            Some(scoped(query.get("scopeRef")?, Method::GET))
        }
        (Method::GET, "/v1/sessions/get" | "/v1/sessions/metadata" | "/v1/sessions/work") => {
            Some(scoped(query.get("scopeRef")?, Method::GET))
        }
        (Method::PUT, "/v1/sessions/work") | (Method::PATCH, "/v1/sessions/metadata") => {
            let value: Value = serde_json::from_slice(body).ok()?;
            Some(Scoped {
                body: Some(String::from_utf8_lossy(body).into_owned()),
                principal: true,
                ..scoped(
                    value.as_object()?.get("scopeRef")?.as_str()?,
                    method.clone(),
                )
            })
        }
        (Method::GET, "/v1/sessions/annotations") => {
            Some(scoped(query.get("scopeRef")?, Method::GET))
        }
        // The three annotation writes forward their body verbatim with the
        // principal, as the metadata PATCH does (seat-annotations r1.1 §4).
        (
            Method::PUT | Method::POST,
            "/v1/sessions/annotations"
            | "/v1/sessions/annotations/delete"
            | "/v1/sessions/annotations/act",
        ) if crate::server::sessions::is_annotation_route(method.as_str(), path) => {
            let value: Value = serde_json::from_slice(body).ok()?;
            Some(Scoped {
                body: Some(String::from_utf8_lossy(body).into_owned()),
                principal: true,
                ..scoped(
                    value.as_object()?.get("scopeRef")?.as_str()?,
                    method.clone(),
                )
            })
        }
        (Method::POST, "/v1/sessions/resolve") => {
            let value: Value = serde_json::from_slice(body).ok()?;
            let raw = value.as_object()?.get("sessionRef")?.as_str()?;
            let create = value.get("create");
            if create.is_some_and(|c| !c.is_boolean())
                || value.get("runtimeIntent").is_some_and(|r| !r.is_object())
                || value
                    .get("summonIntent")
                    .is_some_and(|s| s != "explicit_local" && s != "implicit")
                || create == Some(&Value::Bool(true))
            {
                return None;
            }
            let session_ref = raw.trim();
            let (scope, lane) = session_ref.split_once('/')?;
            let lane = lane.strip_prefix("lane:")?;
            if lane.contains('/') || scope.trim().is_empty() || lane.trim().is_empty() {
                return None;
            }
            let mut forwarded = json!({"sessionRef":session_ref});
            if create == Some(&Value::Bool(false)) {
                forwarded["create"] = false.into();
            }
            Some(Scoped {
                body: Some(forwarded.to_string()),
                resolve: true,
                ..scoped(scope.trim(), Method::POST)
            })
        }
        _ => None,
    }
}

fn unreachable(scope: &str, home: &str, detail: impl Into<String>) -> ApiError {
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "session_home_unreachable",
        format!("session home {home} is unreachable"),
        Some(json!({"scopeRef":scope,"homeNodeId":home,"detail":detail.into(),"retryable":true})),
    )
}

/// Resolve scope-read authority before selecting a transport.
/// A named home is foreign. An unknown or retiring home keeps its refusal.
pub(in crate::server) async fn foreign_read_home(
    server: &Server,
    raw: &str,
) -> Result<Option<String>, ApiError> {
    let scope = raw.trim();
    let local = if hrc_common::scope::validate_scope(scope).is_ok() {
        ledger_row(&server.read()?.sqlite, scope)
    } else {
        None
    };
    foreign_read_home_from(server, scope, local).await
}

pub(in crate::server) async fn foreign_read_home_from(
    server: &Server,
    scope: &str,
    local: Option<LedgerRow>,
) -> Result<Option<String>, ApiError> {
    // Only agent scopes are ever placed; anything else reads locally.
    if scope.is_empty() || hrc_common::scope::validate_scope(scope).is_err() {
        return Ok(None);
    }
    let node = &server.federation;
    let resolution = resolve_home(node, local, scope, node.configured(), true, |error| {
        log(
            "warn",
            "federation.scope_read.home_consult_failed",
            json!({"scopeRef":scope,"error":error.message()}),
        )
    })
    .await;
    match resolution.authority {
        Authority::Unknown { detail, .. } => Err(ApiError::domain(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_home_unknown",
            "the registry could not say where this scope is homed",
            Some(json!({"scopeRef":scope,"detail":detail,"retryable":true})),
        )),
        Authority::Unbound => match resolution.local.filter(|row| row.state == "retired") {
            Some(row) => Err(ApiError::domain(
                StatusCode::SERVICE_UNAVAILABLE,
                "session_home_pending",
                "this node retired the scope and no current home is bound yet",
                Some(json!({"scopeRef":scope,"retiredAt":row.retired_at,"retryable":true})),
            )),
            None => Ok(None),
        },
        Authority::Bound { local: true, .. } => Ok(None),
        Authority::Bound { binding, .. } => Ok(Some(binding.home)),
    }
}

/// Older peers only support the exact annotation read. Reuse its relay and
/// classify each result separately.
pub(in crate::server) async fn exact_annotation_presence(
    server: &Server,
    peer: &FederationPeer,
    scope: &str,
    lane: &str,
    ns: &str,
) -> Result<bool, &'static str> {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("scopeRef", scope)
        .append_pair("laneRef", lane)
        .append_pair("ns", ns)
        .finish();
    let uri = format!("/v1/sessions/annotations?{query}")
        .parse::<Uri>()
        .map_err(|_| "session_home_malformed")?;
    let scoped = Scoped {
        scope: scope.to_owned(),
        method: Method::GET,
        body: None,
        principal: false,
        stream: false,
        resolve: false,
    };
    let response = forward_json(
        server,
        &scoped,
        scope,
        &peer.node_id,
        peer,
        &uri,
        &HeaderMap::new(),
    )
    .await
    .map_err(|error| error.code)?;
    if !response.status().is_success() {
        return Err("session_home_unreachable");
    }
    let body = axum::body::to_bytes(response.into_body(), MAX_BYTES)
        .await
        .map_err(|_| "session_home_malformed")?;
    let value: Value = serde_json::from_slice(&body).map_err(|_| "session_home_malformed")?;
    value["annotations"]
        .as_array()
        .map(|rows| !rows.is_empty())
        .ok_or("session_home_malformed")
}

/// `routeScopeRead`: `Ok(None)` local, `Ok(Some(peer))` forward, or a 503.
async fn route(server: &Server, raw: &str) -> Result<Option<(String, FederationPeer)>, ApiError> {
    let Some(home) = foreign_read_home(server, raw).await? else {
        return Ok(None);
    };
    let peer = server.federation.peer(&home).ok_or_else(|| {
        unreachable(
            raw.trim(),
            &home,
            "home peer is not declared in federation.json",
        )
    })?;
    Ok(Some((home, peer.clone())))
}

/// Route one request. `None` means serve it locally.
pub async fn route_request(
    server: &Server,
    scoped: Scoped,
    uri: &Uri,
    headers: &HeaderMap,
) -> Option<Response> {
    let (home, peer) = match route(server, &scoped.scope).await {
        Ok(None) => return None,
        Ok(Some(target)) => target,
        Err(error) => return Some(named(uri, error).into_response()),
    };
    let scope = scoped.scope.trim().to_owned();
    let result = if scoped.stream {
        forward_stream(server, &scoped, &scope, &home, &peer, uri).await
    } else {
        forward_json(server, &scoped, &scope, &home, &peer, uri, headers).await
    };
    Some(result.unwrap_or_else(|error| named(uri, error).into_response()))
}

/// The generations read has one code for every home that gives no answer.
fn named(uri: &Uri, mut error: ApiError) -> ApiError {
    if uri.path() == generations::ROUTE && error.status.is_server_error() {
        error.status = StatusCode::SERVICE_UNAVAILABLE;
        error.code = "seat_home_unreachable";
    }
    error
}

/// `openPeer`: connect and receive headers within the bound.
async fn open(
    server: &Server,
    scoped: &Scoped,
    scope: &str,
    home: &str,
    peer: &FederationPeer,
    uri: &Uri,
    principal: Option<&HeaderValue>,
) -> Result<reqwest::Response, ApiError> {
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    let url = reqwest::Url::parse(&peer.endpoint)
        .and_then(|u| u.join(path))
        .map_err(|e| unreachable(scope, home, e.to_string()))?;
    let mut request = server
        .federation
        .http_client()
        .request(scoped.method.clone(), url)
        .header("authorization", format!("Bearer {}", peer.token))
        .headers(request_headers());
    if let Some(body) = &scoped.body {
        request = request
            .header("content-type", "application/json")
            .body(body.clone());
    }
    if let Some(principal) = principal.filter(|p| !p.is_empty()) {
        request = request.header("x-hrc-principal-ref", principal.clone());
    }
    match tokio::time::timeout(CONNECT_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(unreachable(scope, home, transport_text(&error))),
        Err(_) => Err(unreachable(scope, home, "The operation was aborted.")),
    }
}

/// `readCappedText`: refuse past the page ceiling instead of buffering it.
async fn capped(
    mut response: reqwest::Response,
    scope: &str,
    home: &str,
) -> Result<Vec<u8>, ApiError> {
    let mut out = Vec::new();
    loop {
        match response.chunk().await {
            Ok(None) => return Ok(out),
            Ok(Some(chunk)) => {
                out.extend_from_slice(&chunk);
                if out.len() > MAX_BYTES {
                    return Err(ApiError::domain(
                        StatusCode::BAD_GATEWAY,
                        "session_home_malformed",
                        format!("session home {home} returned a page over the relay ceiling"),
                        Some(
                            json!({"scopeRef":scope,"homeNodeId":home,"maxBytes":MAX_BYTES,"retryable":true}),
                        ),
                    ));
                }
            }
            Err(error) => return Err(unreachable(scope, home, transport_text(&error))),
        }
    }
}

fn home_json(status: StatusCode, home: &str, body: &Value) -> Response {
    let mut response = (status, body.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    if let Ok(value) = HeaderValue::from_str(home) {
        headers.insert(HOME_NODE_HEADER, value);
    }
    response
}

/// `forwardScopeJson`.
async fn forward_json(
    server: &Server,
    scoped: &Scoped,
    scope: &str,
    home: &str,
    peer: &FederationPeer,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let principal = scoped
        .principal
        .then(|| headers.get("x-hrc-principal-ref"))
        .flatten();
    let response = open(server, scoped, scope, home, peer, uri, principal).await?;
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::OK);
    let cursor = response.headers().get(NEXT_CURSOR_HEADER).cloned();
    let text = capped(response, scope, home).await?;
    let Ok(mut body) = serde_json::from_slice::<Value>(&text) else {
        return Err(ApiError::domain(
            StatusCode::BAD_GATEWAY,
            "session_home_malformed",
            format!("session home {home} returned a non-JSON body"),
            Some(json!({"scopeRef":scope,"homeNodeId":home,"status":status.as_u16()})),
        ));
    };
    if body.is_object() && body["ok"] == false {
        let error = body.get("error").cloned().unwrap_or(Value::Null);
        if status == StatusCode::NOT_FOUND
            && error["code"] == "not_found"
            && NEWER_READS.contains(&uri.path())
        {
            return Err(ApiError::domain(
                StatusCode::CONFLICT,
                "peer_upgrade_required",
                format!("session home {home} does not serve this read to other nodes yet"),
                Some(json!({"scopeRef":scope,"homeNodeId":home,"retryable":false})),
            ));
        }
        return Err(unreachable(
            scope,
            home,
            format!("peer refused with {}: {error}", status.as_u16()),
        ));
    }
    if scoped.resolve && status == StatusCode::OK && body["found"] == true {
        body["homeNodeId"] = home.into();
    }
    let mut response = home_json(status, home, &body);
    if let Some(cursor) = cursor {
        response.headers_mut().insert(NEXT_CURSOR_HEADER, cursor);
    }
    Ok(response)
}

/// `forwardBoundedStream`: record-level relay with an idle bound per peer
/// read and exactly one terminal record.
async fn forward_stream(
    server: &Server,
    scoped: &Scoped,
    scope: &str,
    home: &str,
    peer: &FederationPeer,
    uri: &Uri,
) -> Result<Response, ApiError> {
    let response = open(server, scoped, scope, home, peer, uri, None).await?;
    if response.status() != StatusCode::OK {
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::OK);
        let text = capped(response, scope, home).await?;
        return match serde_json::from_slice::<Value>(&text) {
            Ok(body) if !(body.is_object() && body["ok"] == false) => {
                Ok(home_json(status, home, &body))
            }
            _ => Err(unreachable(
                scope,
                home,
                format!("peer answered {} before the stream", status.as_u16()),
            )),
        };
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
    let (scope, home_id) = (scope.to_owned(), home.to_owned());
    tokio::spawn(async move {
        let mut response = response;
        let mut pending: Vec<u8> = Vec::new();
        let terminal = |reason: &str| {
            log(
                "warn",
                "federation.scope_read.relay_terminal",
                json!({"scopeRef":scope,"homeNodeId":home_id,"reason":reason}),
            );
            let record = json!({"type":"home_unreachable","homeNodeId":home_id,"retryable":true,"reason":reason});
            Bytes::from(format!("{record}\n"))
        };
        loop {
            if let Some(newline) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=newline).collect();
                let line = &line[..line.len() - 1];
                if line.is_empty() {
                    if tx.send(Bytes::from_static(b"\n")).await.is_err() {
                        return;
                    }
                    continue;
                }
                if line.len() + 1 > MAX_BYTES {
                    let _ = tx.send(terminal("oversize")).await;
                    return;
                }
                let record = serde_json::from_slice::<Value>(line).unwrap_or_default();
                let Some(kind) = record["type"].as_str() else {
                    let _ = tx.send(terminal("malformed")).await;
                    return;
                };
                // Event and gap records pass through byte-for-byte.
                let mut bytes = line.to_vec();
                bytes.push(b'\n');
                if tx.send(Bytes::from(bytes)).await.is_err() {
                    return;
                }
                if kind == "ledger_replaced"
                    || kind == "home_unreachable"
                    || (kind == "gap"
                        && record["reason"] == crate::server::input_presentation::GAP_REASON)
                {
                    return;
                }
                continue;
            }
            if pending.len() > MAX_BYTES {
                let _ = tx.send(terminal("oversize")).await;
                return;
            }
            let next = tokio::select! {
                next = tokio::time::timeout(IDLE_TIMEOUT, response.chunk()) => next,
                _ = tx.closed() => return,
            };
            match next {
                Err(_) => {
                    let _ = tx.send(terminal("idle_timeout")).await;
                    return;
                }
                Ok(Ok(Some(chunk))) => pending.extend_from_slice(&chunk),
                Ok(_) => {
                    let _ = tx.send(terminal("disconnected")).await;
                    return;
                }
            }
        }
    });
    let mut out = Response::new(Body::new(Relay(rx)));
    let headers = out.headers_mut();
    headers.insert(
        "content-type",
        HeaderValue::from_static("application/x-ndjson; charset=utf-8"),
    );
    headers.insert("x-hrc-streaming", HeaderValue::from_static("1"));
    if let Ok(value) = HeaderValue::from_str(home) {
        headers.insert(HOME_NODE_HEADER, value);
    }
    Ok(out)
}

/// Relay records; dropping it (client gone) closes the channel and the reader.
struct Relay(tokio::sync::mpsc::Receiver<Bytes>);
impl http_body::Body for Relay {
    type Data = Bytes;
    type Error = std::convert::Infallible;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|next| next.map(|bytes| Ok(http_body::Frame::data(bytes))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::sessions::ANNOTATION_ROUTES;

    const SCOPE: &str = "agent:clod:project:hrc-runtime";

    fn route(method: &str, path: &str, query: &[(&str, &str)], body: &Value) -> Option<Scoped> {
        let query = query
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        };
        scope_of(&method.parse().unwrap(), path, &query, &bytes)
    }

    /// The metadata pair: a scoped GET and a principal-forwarding PATCH.
    #[test]
    fn metadata_pair_routes_by_scope() {
        let get = route(
            "GET",
            "/v1/sessions/metadata",
            &[("scopeRef", SCOPE)],
            &Value::Null,
        )
        .expect("metadata GET is scope-routed");
        assert_eq!(
            (get.scope.as_str(), get.method.clone(), get.principal),
            (SCOPE, Method::GET, false)
        );
        assert!(get.body.is_none());
        let body = json!({"scopeRef": SCOPE, "set": {"title": "x"}});
        let patch = route("PATCH", "/v1/sessions/metadata", &[], &body).expect("PATCH routed");
        assert_eq!(
            (patch.scope.as_str(), patch.method.clone(), patch.principal),
            (SCOPE, Method::PATCH, true)
        );
        assert_eq!(patch.body.as_deref(), Some(body.to_string().as_str()));
    }

    /// seat-annotations r1.1 §4: all four annotation routes are scope-routed;
    /// the three writes forward their body verbatim with the principal.
    #[test]
    fn annotation_routes_by_scope_with_principal_on_writes() {
        for (method, path) in ANNOTATION_ROUTES {
            let body = json!({"scopeRef": SCOPE, "subject": "seat", "ns": "c2", "kind": "card", "id": "a", "body": {}, "expect": {"updatedAt": null}});
            let scoped = if method == "GET" {
                route(method, path, &[("scopeRef", SCOPE)], &Value::Null)
            } else {
                route(method, path, &[], &body)
            }
            .unwrap_or_else(|| panic!("{method} {path} is not scope-routed"));
            assert_eq!(scoped.scope, SCOPE, "{method} {path}");
            assert_eq!(scoped.method.as_str(), method, "{method} {path}");
            assert_eq!(
                scoped.principal,
                method != "GET",
                "{method} {path} principal"
            );
            assert!(!scoped.stream && !scoped.resolve);
            if method == "GET" {
                assert!(scoped.body.is_none());
            } else {
                assert_eq!(
                    scoped.body.as_deref(),
                    Some(body.to_string().as_str()),
                    "{method} {path} body"
                );
            }
        }
    }

    /// Wrong methods and unscoped bodies serve locally, where the handler refuses.
    #[test]
    fn annotation_routing_declines_what_it_cannot_scope() {
        let body = json!({"scopeRef": SCOPE});
        assert!(route("GET", "/v1/sessions/annotations", &[], &Value::Null).is_none());
        assert!(route("PUT", "/v1/sessions/annotations", &[], &json!({"id": "a"})).is_none());
        assert!(route("PUT", "/v1/sessions/annotations", &[], &json!([])).is_none());
        assert!(route("POST", "/v1/sessions/annotations", &[], &body).is_none());
        assert!(route("PUT", "/v1/sessions/annotations/delete", &[], &body).is_none());
        assert!(route("DELETE", "/v1/sessions/annotations", &[], &body).is_none());
        assert!(route("PATCH", "/v1/sessions/annotations/act", &[], &body).is_none());
    }
}
