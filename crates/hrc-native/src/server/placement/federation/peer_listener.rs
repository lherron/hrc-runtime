//! Federation v1's dedicated peer listener (peer-protocol.ts
//! createPeerProtocolRequestHandler, server-federation-startup.ts options).
//! Bearer-authenticated against each peer's accepted tokens. The home answers
//! forwarded reads localOnly, so a forwarded read never takes a second hop.
//! Verbs native does not serve yet answer Bun's own "not here" refusals.
use super::{
    history,
    locate::{locate_for_peer, observed_for_peer},
};
use crate::server::{Shared, accounting, dispatch_local, runtimes, self_restart, stderr_json};
use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use hrc_store::timestamp;
use serde_json::{Map, Value, json};

/// Labels for metrics and the capability test only. The `match` in
/// `route_request` decides what a peer is served. What a peer may do to a seat
/// is the `seat_ops` table, and a test there holds the two together.
pub const ROUTE_KEYS: [&str; 49] = [
    "GET /v1/federation/health",
    "GET /v1/seats/get",
    "POST /v1/seats/read",
    "GET /v1/seats/page",
    "GET /v1/submissions/receipt",
    "GET /v1/seats/summon/receipt",
    "POST /v1/runtimes/read",
    "GET /v1/sessions/work",
    "PUT /v1/sessions/work",
    "GET /v1/sessions/metadata",
    "PATCH /v1/sessions/metadata",
    "GET /v1/sessions/annotations",
    "PUT /v1/sessions/annotations",
    "POST /v1/sessions/annotations/delete",
    "POST /v1/sessions/annotations/act",
    "GET /v1/sessions",
    "GET /v1/sessions/get",
    "GET /v1/sessions/generations",
    "GET /v1/sessions/page",
    "POST /v1/sessions/member-continuities/read",
    "POST /v1/sessions/annotation-presence/read",
    "GET /v1/sessions/facets",
    "POST /v1/sessions/resolve",
    "GET /v1/events/tail",
    "GET /v1/events/page",
    "GET /v1/events/bounded-stream",
    "GET /v1/runs",
    "GET /v1/transcript-turns",
    "POST /v1/federation/locate",
    "POST /v1/federation/observed-runtimes",
    "POST /v1/federation/exact-start",
    "POST /v1/federation/establish",
    "POST /v1/federation/server-lifecycle",
    "POST /v1/federation/interrupt",
    "POST /v1/federation/steer",
    "POST /v1/federation/seat-image",
    "POST /v1/federation/seat-summon",
    "POST /v1/federation/seat-door",
    "POST /v1/federation/seat-op",
    "GET /v1/seat-handoffs",
    "GET /v1/node/load",
    "GET /v1/seat-handoffs/get",
    "GET /v1/runtimes",
    "GET /v1/sessions/revival",
    "GET /v1/sessions/by-host/:hostSessionId",
    "POST /v1/federation/history/replicate",
    "POST /v1/federation/history/query",
    "POST /v1/federation/history/checkpoint",
    "GET /v1/federation/stream",
];

struct Invalid;

fn reply(value: Value, status: StatusCode) -> Response {
    let mut response = (status, value.to_string()).into_response();
    response.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

/// peer-protocol.ts `refusal`: `{ok:false, error:{code, ...detail}}`.
fn refusal(status: StatusCode, code: &str, detail: Value) -> Response {
    let mut error = json!({"code":code});
    if let Some(extra) = detail.as_object() {
        error.as_object_mut().unwrap().extend(extra.clone());
    }
    reply(json!({"ok":false,"error":error}), status)
}

pub async fn start(server: Shared, bind: &str) -> Result<()> {
    let url = reqwest::Url::parse(bind).context("peer listener bind")?;
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    let port = url.port().context("peer listener bind port")?;
    let listener = tokio::net::TcpListener::bind((host, port))
        .await
        .with_context(|| format!("binding peer protocol listener {bind}"))?;
    stderr_json(
        "info",
        "server",
        "server.start.peer_protocol_listener",
        json!({"endpoint":bind}),
    );
    serve(server, listener);
    Ok(())
}

pub(super) fn serve(server: Shared, listener: tokio::net::TcpListener) {
    let app = Router::new().fallback(handle).with_state(server.clone());
    super::serve_listener(&server, "peer", listener, app);
}

/// peer-protocol.ts `authenticate`: every accepted token of every peer.
fn authenticate(server: &Shared, request: &Request) -> Option<String> {
    let header = request.headers().get("authorization")?.to_str().ok()?;
    let (scheme, candidate) = header.split_once(char::is_whitespace)?;
    let candidate = candidate.trim_start();
    if !scheme.eq_ignore_ascii_case("bearer") || candidate.is_empty() {
        return None;
    }
    let mut found = None;
    for peer in &server.federation.config.peers {
        for token in &peer.accepted_tokens {
            let (a, b) = (token.as_bytes(), candidate.as_bytes());
            if a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0 {
                found = Some(peer.node_id.clone());
            }
        }
    }
    found
}

async fn handle(State(server): State<Shared>, request: Request) -> Response {
    let peer = authenticate(&server, &request);
    let key = format!("{} {}", request.method(), request.uri().path());
    let route = if ROUTE_KEYS.contains(&key.as_str()) {
        request.uri().path().to_owned()
    } else if request.method() == Method::GET && by_host_id(request.uri().path()).is_some() {
        "/v1/sessions/by-host/:hostSessionId".to_owned()
    } else {
        "unmatched".to_owned()
    };
    let entry = accounting::Entry::listener(&request, "peer", route, peer.clone());
    let response = match peer {
        None => refusal(StatusCode::UNAUTHORIZED, "unauthorized", json!({})),
        Some(ref peer) => match super::with_caller(
            &request.headers().clone(),
            route_request(&server, peer, request),
        )
        .await
        {
            Ok(response) => response,
            Err(Invalid) => refusal(StatusCode::BAD_REQUEST, "invalid_request", json!({})),
        },
    };
    entry.observe(server.accounting.clone(), response)
}

/// `/v1/sessions/by-host/{id}` with exactly one non-empty id segment.
fn by_host_id(path: &str) -> Option<&str> {
    path.strip_prefix("/v1/sessions/by-host/")
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

fn record(body: &[u8]) -> Result<Map<String, Value>, Invalid> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(Invalid),
    }
}

fn required(body: &Map<String, Value>, field: &str) -> Result<String, Invalid> {
    body.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or(Invalid)
}

/// Dispatch to this daemon's own handler without scope routing.
async fn local(
    server: &Shared,
    method: Method,
    uri: Uri,
    headers: &axum::http::HeaderMap,
    body: Body,
) -> Response {
    let mut request = Request::new(body);
    *request.method_mut() = method;
    *request.uri_mut() = uri;
    for name in ["content-type", "x-hrc-principal-ref", "x-hrc-request-id"] {
        if let Some(value) = headers.get(name) {
            request.headers_mut().insert(name, value.clone());
        }
    }
    dispatch_local(server, request).await
}

/// Session index reads answer for this node alone: `nodes=local`.
fn local_nodes(uri: &Uri) -> Uri {
    let mut pairs: Vec<(String, String)> =
        form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .into_owned()
            .filter(|(k, _)| k != "nodes")
            .collect();
    pairs.push(("nodes".into(), "local".into()));
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    format!("{}?{query}", uri.path())
        .parse()
        .unwrap_or_else(|_| uri.clone())
}

#[cfg(test)]
pub(crate) async fn route_for_test(server: &Shared, peer: &str, request: Request) -> Response {
    route_request(server, peer, request)
        .await
        .unwrap_or_else(|_| refusal(StatusCode::BAD_REQUEST, "invalid_request", json!({})))
}

// Keep peer method/path validation and dispatch together as one protocol route table.
#[allow(clippy::too_many_lines)]
async fn route_request(server: &Shared, peer: &str, request: Request) -> Result<Response, Invalid> {
    let method = request.method().clone();
    let uri = request.uri().clone();
    // A carried seat stream keeps the request itself: its upgrade lives there.
    if method == Method::GET && uri.path() == crate::server::seat_stream_carry::PEER_ROUTE {
        let mut query = std::collections::HashMap::new();
        for (key, value) in form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
            query
                .entry(key.into_owned())
                .or_insert_with(|| value.into_owned());
        }
        return Ok(
            crate::server::seat_streams::open_for_peer(server, request, &query)
                .await
                .unwrap_or_else(IntoResponse::into_response),
        );
    }
    let headers = request.headers().clone();
    let path = uri.path().to_owned();
    let body = to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    let query_has_scope = || {
        form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .find(|(k, _)| k == "scopeRef")
            .is_some_and(|(_, v)| !v.trim().is_empty())
    };
    let read_only = || {
        refusal(
            StatusCode::FORBIDDEN,
            "peer_read_only",
            json!({"retryable":false}),
        )
    };
    let upgrade = || {
        refusal(
            StatusCode::NOT_FOUND,
            "peer_upgrade_required",
            json!({"retryable":false}),
        )
    };
    // Explicit node-local observation is a unix-socket door only.
    // Match the main dispatch's first-occurrence query semantics.
    if method == Method::GET
        && matches!(
            path.as_str(),
            "/v1/sessions" | "/v1/sessions/annotations" | "/v1/sessions/get"
        )
        && form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .find(|(key, _)| key == "localOnly")
            .is_some_and(|(_, value)| value == "true")
    {
        return Ok(refusal(
            StatusCode::FORBIDDEN,
            "local_only_forbidden",
            json!({"retryable":false}),
        ));
    }
    match (method.as_str(), path.as_str()) {
        ("GET", "/v1/federation/health") => {
            let seat_ops: Vec<_> = super::seat_ops::seat_ops()
                .iter()
                .map(|op| op.name)
                .collect();
            let mut health = json!({
                "ok": true,
                "nodeId": server.federation.node_id(),
                "startedAt": server.started_at,
                "observedAt": timestamp(),
                // Only what this daemon serves; the rest is absent, not false.
                "capabilities": {"locate":true,"health":true,"runtimeProjection":true,"federatedSessionRead":true,"exactStart":true,"fencedSteer":true,"seatImage":true,"seatForward":true,"sessionReplace":true,"seatRecord":true,"receiptLookup":true,"seatOps":seat_ops,"streams":["pty","screen"]},
            });
            let caps = health["capabilities"].as_object_mut().unwrap();
            // Bun's capability order: runtimeProjection, collectiveHistory, ...,
            // serverLifecycle, federatedSessionRead.
            if !server.front {
                caps.shift_insert(3, "serverLifecycle".into(), true.into());
            }
            if history::serves(server) {
                caps.shift_insert(3, "collectiveHistory".into(), true.into());
            }
            let query: std::collections::HashMap<String, String> =
                form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                    .into_owned()
                    .fold(Default::default(), |mut m, (k, v)| {
                        m.entry(k).or_insert(v);
                        m
                    });
            if query.get("includeRuntimes").map(String::as_str) == Some("true") {
                match runtimes::query(server, &query, false, runtimes::Terminal::Recent).and_then(
                    |(mut runtimes, _)| {
                        super::projection::attach_members(server, &mut runtimes)?;
                        self_restart::armed_restart(server, &mut runtimes);
                        Ok(runtimes)
                    },
                ) {
                    Ok(runtimes) => health["runtimes"] = runtimes.into(),
                    // Bun's health handler throws; the peer protocol answers a generic 500.
                    Err(_) => {
                        return Ok(refusal(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal_error",
                            json!({"retryable":true}),
                        ));
                    }
                }
            }
            Ok(reply(health, StatusCode::OK))
        }
        ("POST", "/v1/runtimes/read") => {
            Ok(
                runtimes::read(server, &body, runtimes::Terminal::Recent, |db, rows| {
                    super::projection::attach_members_from(db, server, rows)?;
                    self_restart::armed_restart(server, rows);
                    Ok(())
                })
                .unwrap_or_else(|error| {
                    if error.status.is_server_error() {
                        refusal(error.status, error.code, json!({"retryable":true}))
                    } else {
                        refusal(error.status, error.code, json!({"message":error.message}))
                    }
                }),
            )
        }
        ("GET", crate::server::seats::ROUTE_GET | crate::server::seats::ROUTE_PAGE)
        | ("POST", crate::server::seats::ROUTE_READ) => {
            Ok(local(server, method, uri, &headers, Body::from(body)).await)
        }
        ("GET", crate::server::receipt::SUBMISSION_ROUTE) => {
            if !query_has_scope() {
                return Err(Invalid);
            }
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        ("GET", crate::server::receipt::SUMMON_ROUTE) => {
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        ("GET" | "PUT", "/v1/sessions/work")
        | ("GET" | "PATCH", "/v1/sessions/metadata")
        | ("GET", "/v1/sessions" | "/v1/sessions/get" | crate::server::generations::ROUTE) => {
            Ok(local(server, method, uri, &headers, Body::from(body)).await)
        }
        (m, p) if crate::server::sessions::is_annotation_route(m, p) => {
            Ok(local(server, method, uri, &headers, Body::from(body)).await)
        }
        ("POST", crate::server::member_continuities::ROUTE) => Ok(
            crate::server::member_continuities::peer_handle(server, &body)
                .await
                .unwrap_or_else(IntoResponse::into_response),
        ),
        ("GET", crate::server::node_load::ROUTE) => Ok(crate::server::node_load::local(server)
            .await
            .unwrap_or_else(IntoResponse::into_response)),
        ("POST", crate::server::annotation_presence::ROUTE) => Ok(
            crate::server::annotation_presence::peer_handle(server, &body)
                .unwrap_or_else(IntoResponse::into_response),
        ),
        ("GET", "/v1/sessions/page" | "/v1/sessions/facets") => {
            Ok(local(server, method, local_nodes(&uri), &headers, Body::empty()).await)
        }
        ("GET", "/v1/events/page") => {
            // Use the local parser so invalid/missing limits retain its refusal.
            // Only peer pages have the tighter 200-row ceiling; cursor and
            // incarnation validation remain entirely with the local handler.
            let mut pairs: Vec<(String, String)> =
                form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                    .into_owned()
                    .collect();
            let query = pairs.iter().cloned().fold(
                std::collections::HashMap::new(),
                |mut query, (key, value)| {
                    query.entry(key).or_insert(value);
                    query
                },
            );
            if crate::server::events::integer(&query, "limit", 1).is_ok_and(|limit| limit > 200) {
                for (key, value) in &mut pairs {
                    if key == "limit" {
                        *value = "200".into();
                    }
                }
            }
            let query = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs)
                .finish();
            let uri = format!("/v1/events/page?{query}")
                .parse()
                .map_err(|_| Invalid)?;
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        (_, "/v1/sessions/resolve") => {
            if method != Method::POST {
                return Ok(read_only());
            }
            let body = record(&body)?;
            if body.get("create") == Some(&Value::Bool(true))
                || body.contains_key("summonIntent")
                || body.contains_key("runtimeIntent")
            {
                return Ok(read_only());
            }
            if body.keys().any(|k| k != "sessionRef" && k != "create")
                || body.get("create").is_some_and(|c| c != &Value::Bool(false))
            {
                return Err(Invalid);
            }
            let mut reduced = json!({"sessionRef":required(&body, "sessionRef")?});
            if body.get("create") == Some(&Value::Bool(false)) {
                reduced["create"] = false.into();
            }
            let mut json_headers = axum::http::HeaderMap::new();
            json_headers.insert("content-type", HeaderValue::from_static("application/json"));
            Ok(local(
                server,
                Method::POST,
                uri,
                &json_headers,
                Body::from(reduced.to_string()),
            )
            .await)
        }
        (_, "/v1/events/tail" | "/v1/events/bounded-stream" | "/v1/runs") => {
            if method != Method::GET {
                return Ok(read_only());
            }
            // An unscoped bounded follow is receiving-node observation, like
            // events/page: projectors wake on commits instead of polling
            // (T-12432). Tail and runs remain scope-home reads only.
            if !query_has_scope() && path != "/v1/events/bounded-stream" {
                return Err(Invalid);
            }
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        // One seat's turns kept past the event window (T-16753). The local
        // handler requires scopeRef; the load is POST and stays local.
        ("GET", "/v1/transcript-turns") => {
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        ("POST", "/v1/federation/locate") => {
            let body = record(&body)?;
            let scope = required(&body, "scopeRef")?;
            Ok(match locate_for_peer(server, &scope).await {
                Some(location) => reply(json!({"ok":true,"location":location}), StatusCode::OK),
                // Bun throws inside locate; the handler answers a generic 500.
                None => refusal(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    json!({"retryable":true}),
                ),
            })
        }
        ("POST", "/v1/federation/observed-runtimes") => {
            // T-13508: the registry asks which node runs a birth's sender.
            let body = record(&body)?;
            let scope = required(&body, "scopeRef")?;
            let answer = observed_for_peer(server, &scope).ok_or(Invalid)?;
            Ok(reply(answer, StatusCode::OK))
        }
        ("POST", "/v1/federation/establish") => {
            let body = record(&body)?;
            if body
                .keys()
                .any(|k| !["scopeRef", "intent", "correlationId"].contains(&k.as_str()))
                || body.get("intent") != Some(&json!("implicit"))
            {
                return Err(Invalid);
            }
            Ok(upgrade())
        }
        ("POST", "/v1/federation/server-lifecycle") => {
            let body = record(&body)?;
            if server.front {
                return Ok(upgrade());
            }
            let (status, value) = crate::server::lifecycle::route::peer(server, peer, &body).await;
            Ok(reply(value, status))
        }
        ("POST", "/v1/federation/interrupt") => {
            // T-12177: the home node of an explicit-node interrupt. Runs it
            // here and never forwards again: `node` is dropped before dispatch.
            let mut body = record(&body)?;
            required(&body, "runtimeId")?;
            body.remove("node");
            let bytes = serde_json::to_vec(&body).map_err(|_| Invalid)?;
            Ok(local(
                server,
                Method::POST,
                Uri::from_static("/v1/interrupt"),
                &headers,
                Body::from(bytes),
            )
            .await)
        }
        ("POST", super::steer::PATH) => {
            let body = record(&body)?;
            if body
                .keys()
                .any(|k| !super::steer::FIELDS.contains(&k.as_str()))
            {
                return Err(Invalid);
            }
            Ok(super::steer::receive(server, Value::Object(body))
                .await
                .unwrap_or_else(IntoResponse::into_response))
        }
        // T-17111: reads the seat-restart module makes on the seat's home.
        ("GET", crate::server::revival::ROUTE) => {
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        ("GET", p) if by_host_id(p).is_some() => {
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        ("POST", super::seat_forward::SUMMON_PATH) => {
            let body = record(&body)?;
            // T-17118: a summon's images travel as bytes, its caller beside them.
            if body
                .keys()
                .any(|k| !["originNode", "args", "images", "caller"].contains(&k.as_str()))
                || !body.get("args").is_some_and(Value::is_object)
            {
                return Err(Invalid);
            }
            Ok(super::seat_forward::receive_summon(server, peer, Value::Object(body)).await)
        }
        ("POST", super::seat_forward::DOOR_PATH) => {
            let body = record(&body)?;
            Ok(super::seat_forward::receive_door(server, peer, Value::Object(body)).await)
        }
        ("POST", super::seat_op::PATH) => {
            let body = record(&body)?;
            Ok(super::seat_op::receive(server, peer, body).await)
        }
        // One named seat's handoffs and runtimes (T-17513). Without a scope
        // each lists this whole node, which stays a local read.
        ("GET", "/v1/seat-handoffs" | "/v1/seat-handoffs/get" | "/v1/runtimes") => {
            if !query_has_scope() {
                return Err(Invalid);
            }
            Ok(local(server, method, uri, &headers, Body::empty()).await)
        }
        ("POST", super::seat_image::PATH) => Ok(super::seat_image::receive(server, body)
            .await
            .unwrap_or_else(IntoResponse::into_response)),
        ("POST", "/v1/federation/exact-start") => {
            let body = record(&body)?;
            let fields = [
                "sessionRef",
                "runtimeIntent",
                "conflictPolicy",
                "idempotencyKey",
                "restartStyle",
                "summonIntent",
                "coldBirth",
            ];
            if body.keys().any(|k| !fields.contains(&k.as_str())) {
                return Err(Invalid);
            }
            Ok(
                crate::server::start::exact_for_peer(server, Value::Object(body))
                    .await
                    .unwrap_or_else(IntoResponse::into_response),
            )
        }
        (
            "POST",
            "/v1/federation/history/replicate"
            | "/v1/federation/history/query"
            | "/v1/federation/history/checkpoint",
        ) => {
            let body = record(&body)?;
            let field = match path.rsplit('/').next() {
                Some("replicate") => "record",
                Some("query") => "filter",
                _ => "checkpoint",
            };
            if body.keys().any(|k| k != field) || !body.get(field).is_some_and(Value::is_object) {
                return Err(Invalid);
            }
            if !history::serves(server) {
                return Ok(refusal(
                    StatusCode::NOT_FOUND,
                    "collective_history_not_authoritative",
                    json!({"retryable":true}),
                ));
            }
            let body = Value::Object(body);
            let answered = match field {
                "record" => history::accept_replication(server, peer, &body)
                    .map(|ack| json!({"ok":true,"ack":ack})),
                "checkpoint" => history::accept_checkpoint(server, peer, &body)
                    .map(|ack| json!({"ok":true,"ack":ack})),
                _ => history::query_authority(server, &body["filter"]).map_err(|e| e.message),
            };
            // Bun answers any thrown error with the generic retryable 500.
            Ok(match answered {
                Ok(value) => reply(value, StatusCode::OK),
                Err(_) => refusal(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    json!({"retryable":true}),
                ),
            })
        }
        _ => Ok(refusal(StatusCode::NOT_FOUND, "not_found", json!({}))),
    }
}

#[cfg(test)]
mod tests {
    use super::ROUTE_KEYS;
    use crate::server::sessions::{ANNOTATION_ROUTES, is_annotation_route};
    use std::collections::HashSet;

    // Failures: page omits kind/work, derives stale defaults rather than reading
    // continuity, disagrees with get after a work/policy update, or the peer
    // route forwards instead of serving the same local page.
    #[tokio::test]
    async fn session_page_kind_work_equals_get_locally_and_for_peers() -> anyhow::Result<()> {
        use crate::server::{dispatch_inner, turns::admission::tests::server};
        use axum::{
            body::{Body, to_bytes},
            extract::Request,
            http::StatusCode,
        };
        use serde_json::{Value, json};

        let (_scratch, server) = server("off", false)?;
        let cases = [
            ("T-12262", "task", json!({"kind":"task","taskId":"T-12262"})),
            (
                "primary",
                "standing",
                json!({"kind":"workstream","workstreamId":"page-work"}),
            ),
            ("free", "adhoc", json!({"kind":"none"})),
        ];
        server.write(|db| -> anyhow::Result<()> {
            for (task, _, work) in &cases {
                let scope = format!("agent:cody:project:p:task:{task}");
                db.create_session(&scope, "main")?;
                assert!(db.set_seat_work(&scope, "main", work, 1)?.is_some());
            }
            db.refresh_seat_kinds("cody", &json!({"homes":{"primary":"local"}}))?;
            Ok(())
        })?;
        for peer in [false, true] {
            let request = Request::builder()
                .uri(if peer {
                    "/v1/sessions/page?nodes=other&limit=200"
                } else {
                    "/v1/sessions/page?nodes=local&limit=200"
                })
                .body(Body::empty())?;
            let response = if peer {
                super::route_request(&server, "other", request)
                    .await
                    .unwrap_or_else(|_| panic!("invalid peer request"))
            } else {
                dispatch_inner(&server, request, false).await
            };
            assert_eq!(response.status(), StatusCode::OK);
            let page: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
            let items = page["items"].as_array().unwrap();
            assert_eq!(items.len(), cases.len());
            for (task, kind, work) in &cases {
                let scope = format!("agent:cody:project:p:task:{task}");
                let row = items.iter().find(|r| r["scopeRef"] == scope).unwrap();
                let query = form_urlencoded::Serializer::new(String::new())
                    .append_pair("scopeRef", &scope)
                    .finish();
                let request = Request::builder()
                    .uri(format!("/v1/sessions/get?{query}"))
                    .body(Body::empty())?;
                let response = if peer {
                    super::route_request(&server, "other", request)
                        .await
                        .unwrap_or_else(|_| panic!("invalid peer request"))
                } else {
                    dispatch_inner(&server, request, false).await
                };
                assert_eq!(response.status(), StatusCode::OK);
                let get: Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
                assert_eq!(get["kind"], *kind);
                assert_eq!(&get["work"], work);
                for key in ["kind", "work"] {
                    assert_eq!(row.get(key), get.get(key), "peer={peer}, {task}, {key}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn allowlist_names_the_session_writes_once() {
        assert_eq!(ROUTE_KEYS.len(), 49);
        assert_eq!(
            ROUTE_KEYS.iter().collect::<HashSet<_>>().len(),
            ROUTE_KEYS.len()
        );
        assert!(!ROUTE_KEYS.contains(&"POST /v1/sessions/read"));
        for key in [
            "POST /v1/runtimes/read",
            "POST /v1/sessions/member-continuities/read",
            "POST /v1/sessions/annotation-presence/read",
            "GET /v1/sessions",
            "GET /v1/sessions/metadata",
            "PATCH /v1/sessions/metadata",
            "GET /v1/sessions/work",
            "PUT /v1/sessions/work",
        ] {
            assert!(ROUTE_KEYS.contains(&key), "{key}");
        }
        for (method, path) in ANNOTATION_ROUTES {
            assert!(
                ROUTE_KEYS.contains(&format!("{method} {path}").as_str()),
                "{method} {path}"
            );
        }
    }

    /// The peer dispatch arm admits exactly the four annotation keys.
    #[test]
    fn peer_dispatch_admits_only_annotation_keys() {
        for key in ROUTE_KEYS {
            let (method, path) = key.split_once(' ').unwrap();
            assert_eq!(
                is_annotation_route(method, path),
                path.starts_with("/v1/sessions/annotations"),
                "{key}"
            );
        }
        assert!(!is_annotation_route("DELETE", "/v1/sessions/annotations"));
        assert!(!is_annotation_route("POST", "/v1/sessions/annotations"));
        assert!(!is_annotation_route("GET", "/v1/sessions/annotations/act"));
    }
}

#[cfg(test)]
#[path = "annotations_local_tests.rs"]
mod annotations_local_tests;
