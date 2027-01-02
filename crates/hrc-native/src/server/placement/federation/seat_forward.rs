//! T-17111: seat starts and restarts from any node run on the seat's home.
//!
//! - `seat.summon` (all three forms) goes whole to the home's
//!   `POST /v1/federation/seat-summon`, which runs the same kernel summon
//!   there. The home is the bound home, or for an unbound scope the declared
//!   home (the `:primary` rule, a pin or a placement home).
//! - The seat-restart module doors (`/v1/seats/restart`, its reconcile,
//!   `/v1/seats/force-new-session`, the recap and replace revivals) authorize the module at
//!   the origin, exactly as a local call does, and then go to the home's
//!   `POST /v1/federation/seat-door` as an origin-authorized request naming the
//!   origin node, the door, the module principal and `onBehalfOf`. The home
//!   accepts it only from the authenticated peer it names and runs every
//!   session-level check as for a local call.
//!
//! Routing uses `session_home::home` (5 s registry cache). A forward is never
//! queued or retried; an unreachable home is refused naming it. A received
//! request never forwards again.
use super::{
    gate, request_headers,
    seat_ops::{Op, SEAT_DOOR, SEAT_SUMMON, SESSION_REPLACE},
    sender::{self, Answer, Failure, Unknown},
    session_home, transport_text,
};
use crate::server::{ApiError, Shared, revival::replace::MODE as REPLACE, stderr_json};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};

/// Settling a receipt may first end a lease whose broker has exited.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

pub const SUMMON_PATH: &str = "/v1/federation/seat-summon";
pub const DOOR_PATH: &str = "/v1/federation/seat-door";
pub const DOORS: [&str; 3] = ["seat-restart", "force-new-session", "revival"];

fn unreachable(scope: &str, home: &str, local: &str, cause: Option<String>) -> ApiError {
    let mut detail = json!({"scopeRef":scope,"homeNodeId":home,"retryable":true});
    if let Some(cause) = cause {
        detail["cause"] = cause.into();
    }
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "runtime_unavailable",
        format!(
            "{scope} lives on {home}, which is unreachable from {local}; nothing was started here"
        ),
        Some(detail),
    )
}

pub(super) fn home_unknown(scope: &str) -> ApiError {
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "session_home_unknown",
        "the registry could not say where this scope is homed",
        Some(json!({"scopeRef":scope,"retryable":true})),
    )
}

pub(super) fn elsewhere(scope: &str, home: &str) -> ApiError {
    ApiError::domain(
        StatusCode::CONFLICT,
        "stale_context",
        format!(
            "{scope} is homed on {home}, not on this node; a forwarded request never forwards again"
        ),
        Some(json!({"scopeRef":scope,"homeNodeId":home})),
    )
}

/// The node a summon of `scope` runs on, when it is not this one (T-17118):
/// the bound home, or for an unbound scope the gate's own designation (pin,
/// placement home, :primary, the `provision.node` directive, the profile
/// default, a mail birth's designation), so the summon resolves and claims
/// where the claim will be allowed. A directive never moves a bound seat.
pub async fn summon_home(
    server: &Shared,
    scope: &str,
    provision: Option<&Value>,
) -> Result<Option<String>, ApiError> {
    let node = &server.federation;
    if !node.configured() {
        return Ok(None);
    }
    let local = node.node_id();
    let home = session_home::home(server, scope).await;
    let bound = match home["state"].as_str() {
        Some("local") => Some(local.to_owned()),
        Some("foreign") => home["nodeId"].as_str().map(str::to_owned),
        _ => None,
    };
    let target = match (home["state"].as_str(), bound) {
        (_, Some(bound)) => {
            let directed = provision.and_then(|p| p["node"].as_str());
            if let Some(directed) = directed.filter(|d| *d != bound) {
                return Err(ApiError::domain(
                    StatusCode::CONFLICT,
                    "placement_directive_conflict",
                    format!(
                        "{scope} lives on {bound}, but the request directs node=\"{directed}\". A directive never moves a seat that already has a home. Summon it without node, or on {bound}."
                    ),
                    Some(json!({"scopeRef":scope,"homeNodeId":bound,"directed":directed})),
                ));
            }
            Some(bound)
        }
        // The :primary rule needs no policy, which another node may not read.
        (Some("unbound"), None) => gate::summon_designation(server, scope, provision)
            .await
            .or_else(|| gate::is_primary(scope).then(|| gate::PRIMARY_HOME.into())),
        // The :primary rule needs no registry: it names max3 everywhere.
        _ if gate::is_primary(scope) => Some(gate::PRIMARY_HOME.into()),
        // Unknown otherwise keeps today's local path; the gate decides there.
        _ => None,
    };
    Ok(target.filter(|home| home != local))
}

/// The node a seat door's request runs on, routed by its `scopeRef`.
/// Absent, or naming a local or unbound scope: `None`, as today. A `:primary`
/// scope routes to max3 by rule when this node has no binding for it yet.
pub async fn door_home(server: &Shared, body: &Value) -> Result<Option<String>, ApiError> {
    let Some(scope) = body.get("scopeRef") else {
        return Ok(None);
    };
    let scope = scope_ref(scope)?;
    if !server.federation.configured() {
        return Ok(None);
    }
    let local = server.federation.node_id();
    let home = session_home::home(server, scope).await;
    match (home["state"].as_str(), home["nodeId"].as_str()) {
        (Some("local"), _) => Ok(None),
        (Some("foreign"), Some(node)) => Ok((node != local).then(|| node.to_owned())),
        // A :primary seat lives on max3 even before this node sees its binding.
        _ if gate::is_primary(scope) => {
            Ok((gate::PRIMARY_HOME != local).then(|| gate::PRIMARY_HOME.to_owned()))
        }
        (Some("unbound"), _) => Ok(None),
        _ => Err(home_unknown(scope)),
    }
}

pub(super) fn scope_ref(value: &Value) -> Result<&str, ApiError> {
    value
        .as_str()
        .filter(|s| hrc_common::scope::validate_scope(s).is_ok())
        .ok_or_else(|| {
            ApiError::domain(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "scopeRef must be a valid agent scope",
                Some(json!({"field":"scopeRef"})),
            )
        })
}

/// The home refuses a host session that does not belong to the given scope,
/// so a wrong scope cannot act on another seat. No `scopeRef`, no check.
pub fn check_host_scope(server: &Shared, body: &Value, host: &str) -> Result<(), ApiError> {
    let Some(scope) = body.get("scopeRef") else {
        return Ok(());
    };
    let scope = scope_ref(scope)?;
    let session = server.read()?.session(host)?;
    match session {
        Some(s) if s["scopeRef"].as_str() != Some(scope) => Err(ApiError::domain(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("host session {host} does not belong to {scope}"),
            Some(json!({"hostSessionId":host,"scopeRef":scope,"sessionScopeRef":s["scopeRef"]})),
        )),
        _ => Ok(()),
    }
}

/// Say on this node's error that nothing was started, and for which seat.
fn not_run(server: &Shared, op: &Op, scope: &str, home: &str, failure: Failure) -> ApiError {
    let local = server.federation.node_id();
    match failure {
        Failure::NoPeer => unreachable(
            scope,
            home,
            local,
            Some(format!("{home} is not a configured peer of {local}")),
        ),
        Failure::Unhealthy { cause, .. } => unreachable(scope, home, local, cause),
        Failure::Upgrade { checked } => {
            let mut error = sender::upgrade_required(home, op);
            if checked {
                error.detail.get_or_insert_with(|| json!({}))["scopeRef"] = scope.into();
            }
            error
        }
        Failure::NotConnected(cause) => unreachable(scope, home, local, Some(cause)),
        Failure::Unknown(Unknown::Unreadable(cause)) => unreachable(
            scope,
            home,
            local,
            Some(format!("unreadable answer: {cause}")),
        ),
        Failure::Unknown(unknown) => unreachable(scope, home, local, Some(unknown.cause())),
    }
}

/// A summon failure as the kernel reports it: code, message, details.
pub struct SummonFailure {
    pub code: String,
    pub message: String,
    pub details: Value,
}

impl From<ApiError> for SummonFailure {
    fn from(e: ApiError) -> Self {
        let mut details = json!({"hrc_code":e.code,"message":e.message});
        if let Some(detail) = e.detail {
            details["detail"] = detail;
        }
        Self {
            code: e.code.into(),
            message: e.message,
            details,
        }
    }
}

/// Origin: read and check the summon's images on this node, as bytes for
/// the home to write (T-17118). A peer never names a path on the home.
async fn image_bytes(args: &mut Value) -> Result<Vec<Value>, SummonFailure> {
    let Some(paths) = args.as_object_mut().and_then(|a| a.remove("images")) else {
        return Ok(vec![]);
    };
    tokio::task::spawn_blocking(move || {
        let refuse = |path: &str, why: String| SummonFailure {
            code: "invalid_input".into(),
            message: format!("image {path}: {why}"),
            details: json!({"image":path}),
        };
        let mut images = vec![];
        for path in paths
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let bytes = std::fs::read(path).map_err(|e| refuse(path, e.to_string()))?;
            if bytes.len() > super::seat_image::MAX_BYTES {
                return Err(refuse(path, "larger than 20 MiB".into()));
            }
            if super::seat_image::detect_image(&bytes).is_none() {
                return Err(refuse(path, "not a png, jpeg, gif or webp image".into()));
            }
            images.push(json!({"data":STANDARD.encode(bytes)}));
        }
        Ok(images)
    })
    .await
    .map_err(|e| SummonFailure {
        code: "internal_error".into(),
        message: format!("image read failed: {e}"),
        details: json!({}),
    })?
}

/// Origin: send the summon's arguments to the home's kernel summon, its
/// images as bytes and its caller beside them.
pub async fn forward_summon(
    server: &Shared,
    scope: &str,
    home: &str,
    args: &Value,
    caller: Option<&str>,
) -> Result<Value, SummonFailure> {
    let mut args = args.clone();
    let images = image_bytes(&mut args).await?;
    stderr_json(
        "info",
        "federation",
        "seat.summon.forwarded",
        json!({"scopeRef":scope,"homeNodeId":home,"requestId":args["request_id"],
               "fresh":args["fresh"],"continuation":args["continuation"],"images":images.len()}),
    );
    let mut envelope = json!({"originNode":server.federation.node_id(),"args":args});
    if !images.is_empty() {
        envelope["images"] = json!(images);
    }
    if let Some(caller) = caller {
        envelope["caller"] = json!(caller);
    }
    let sent = sender::send(server, &SEAT_SUMMON, home, envelope.to_string(), |_, _| {
        true
    })
    .await;
    // The seat may have a home now. The "unbound" read before this summon must
    // not answer for its first restart or archive.
    server.federation.invalidate_session_home();
    let (status, answer) = sent
        .map_err(|failure| not_run(server, &SEAT_SUMMON, scope, home, failure))?
        .into_json();
    if status.is_success() && answer["result"].is_object() {
        return Ok(answer["result"].clone());
    }
    if status.is_success() && answer["failure"]["code"].is_string() {
        let failure = &answer["failure"];
        return Err(SummonFailure {
            code: failure["code"].as_str().unwrap_or_default().into(),
            message: failure["message"].as_str().unwrap_or_default().into(),
            details: failure["details"].clone(),
        });
    }
    let code = answer["error"]["code"]
        .as_str()
        .unwrap_or("runtime_unavailable");
    Err(SummonFailure {
        code: code.into(),
        message: answer["error"]["message"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{home} refused the forwarded summon (HTTP {status})")),
        details: json!({"homeNodeId":home,"scopeRef":scope,"status":status.as_u16(),"error":answer["error"]}),
    })
}

fn parsed(args: Value) -> Result<hrc_domain::summon::Summon, SummonFailure> {
    hrc_domain::summon::Summon::parse(args).map_err(|f| SummonFailure {
        code: f.code,
        message: f.message,
        details: f.details,
    })
}

/// Home: write a forwarded summon's image bytes here; their paths, in order.
async fn write_images(server: &Shared, images: &Value) -> Result<Vec<String>, SummonFailure> {
    let images: Vec<String> = images
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| i["data"].as_str().unwrap_or_default().to_owned())
        .collect();
    let root = server.runtime.clone();
    tokio::task::spawn_blocking(move || {
        images
            .iter()
            .map(|data| {
                let (bytes, kind) = super::seat_image::decode_image(data)?;
                super::seat_image::write_image_by_content(&root, &bytes, kind)
                    .map_err(ApiError::from)
            })
            .collect::<Result<Vec<_>, ApiError>>()
    })
    .await
    .map_err(|e| SummonFailure {
        code: "internal_error".into(),
        message: format!("image write failed: {e}"),
        details: json!({}),
    })?
    .map_err(SummonFailure::from)
}

/// Home: `POST /v1/federation/seat-summon`. Runs the kernel summon here, as a
/// local summon does, and answers its result or failure unchanged.
pub async fn receive_summon(server: &Shared, peer: &str, body: Value) -> Response {
    let answer = async {
        if body["originNode"].as_str() != Some(peer) {
            return Err(SummonFailure::from(not_origin(peer, &body)));
        }
        let mut args = body["args"].clone();
        if args.get("images").is_some() {
            return Err(SummonFailure {
                code: "invalid_input".into(),
                message: "a forwarded summon carries image bytes, not paths".into(),
                details: json!({"field":"images"}),
            });
        }
        let summon = parsed(args.clone())?;
        let scope = summon.scope().to_owned();
        if let Some(other) = summon_home(server, &scope, summon.provision().as_ref()).await? {
            return Err(elsewhere(&scope, &other).into());
        }
        let images = write_images(server, &body["images"]).await?;
        stderr_json(
            "info",
            "federation",
            "seat.summon.received",
            json!({"scopeRef":scope,"originNode":peer,"requestId":args["request_id"],"images":images.len()}),
        );
        if !images.is_empty() {
            args["images"] = json!(images);
        }
        let caller = body["caller"].as_str().map(str::to_owned);
        crate::server::kernel::summon_here(server, parsed(args)?.with_caller(caller)).await
    }
    .await;
    Json(match answer {
        Ok(result) => json!({"ok":true,"result":result}),
        Err(f) => {
            json!({"ok":true,"failure":{"code":f.code,"message":f.message,"details":f.details}})
        }
    })
    .into_response()
}

pub(super) fn not_origin(peer: &str, body: &Value) -> ApiError {
    ApiError::domain(
        StatusCode::FORBIDDEN,
        "not_authorized",
        format!(
            "a forwarded seat request must name its authenticated origin; peer {peer} named {}",
            body["originNode"]
        ),
        Some(json!({"peer":peer,"originNode":body["originNode"]})),
    )
}

/// The origin-authorized request, and its log line.
fn door_envelope(server: &Shared, home: &str, door: &'static str, request: Value) -> Value {
    let scope = request["scopeRef"].clone();
    let envelope = json!({
        "originNode": server.federation.node_id(),
        "door": door,
        "principalRef": crate::server::seat_restart::MODULE_PRINCIPAL,
        "onBehalfOf": request.get("onBehalfOf").cloned().unwrap_or(Value::Null),
        "request": request,
    });
    stderr_json(
        "info",
        "federation",
        "seat.door.forwarded",
        json!({"door":door,"scopeRef":scope,"homeNodeId":home,"onBehalfOf":envelope["onBehalfOf"],
               "idempotencyKey":envelope["request"]["idempotencyKey"].clone()}),
    );
    envelope
}

/// What is known about a request to resume an earlier session on its home.
pub enum Forward {
    Answered(StatusCode, Value),
    /// It never left for that machine, so nothing was touched.
    NotSent(String),
    /// It was sent and no answer came back.
    Lost(String),
}

/// Origin: unlike [`not_run`], keep "never sent" and "answer lost" apart.
pub async fn forward_replace(server: &Shared, home: &str, request: Value) -> Forward {
    let envelope = door_envelope(server, home, "revival", request);
    let sent = sender::send(
        server,
        &SESSION_REPLACE,
        home,
        envelope.to_string(),
        |_, _| true,
    );
    match sent.await {
        Ok(answer) => {
            let (status, answer) = answer.into_json();
            Forward::Answered(status, answer)
        }
        Err(Failure::Unknown(unknown)) => Forward::Lost(unknown.cause()),
        Err(Failure::NoPeer) => Forward::NotSent(format!("{home} is not a configured peer")),
        Err(Failure::Upgrade { .. }) => Forward::NotSent(format!(
            "{home} runs an HRC that can't resume an earlier session yet"
        )),
        Err(Failure::NotConnected(cause)) => {
            Forward::NotSent(format!("{home} can't be reached: {cause}"))
        }
        Err(Failure::Unhealthy { cause, status }) => Forward::NotSent(format!(
            "{home} can't be reached: {}",
            cause.unwrap_or_else(|| format!("health check HTTP {}", status.unwrap_or_default()))
        )),
    }
}

/// Origin: read such a request's receipt on the home.
pub async fn read_replace(
    server: &Shared,
    home: &str,
    query: &HashMap<String, String>,
) -> Result<(StatusCode, Value), String> {
    let peer = server
        .federation
        .peer(home)
        .ok_or_else(|| format!("{home} is not a configured peer"))?;
    let mut url = reqwest::Url::parse(&peer.endpoint)
        .and_then(|url| url.join(crate::server::revival::ROUTE))
        .map_err(|e| e.to_string())?;
    url.query_pairs_mut().extend_pairs(query);
    let response = server
        .federation
        .http_client()
        .get(url)
        .bearer_auth(&peer.token)
        .headers(request_headers())
        .timeout(READ_TIMEOUT)
        .send()
        .await
        .map_err(|e| transport_text(&e))?;
    let status = response.status();
    let body = response.json().await.map_err(|e| transport_text(&e))?;
    Ok((status, body))
}

/// Origin: the door has already authorized the module here. Send the request
/// to the seat's home as origin-authorized.
pub async fn forward_door(
    server: &Shared,
    home: &str,
    door: &'static str,
    request: Value,
) -> Result<Response, ApiError> {
    let scope = request["scopeRef"].as_str().unwrap_or_default().to_owned();
    let envelope = door_envelope(server, home, door, request);
    sender::send(
        server,
        &SEAT_DOOR,
        home,
        envelope.to_string(),
        sender::coded,
    )
    .await
    .map(Answer::relay)
    .map_err(|failure| not_run(server, &SEAT_DOOR, &scope, home, failure))
}

/// Home: `POST /v1/federation/seat-door`. Accepts an origin-authorized module
/// request only from the authenticated peer it names, then runs the door's
/// session-level work exactly as for a local call. A bare `onBehalfOf` or
/// identity header is never proof of the module.
pub async fn receive_door(server: &Shared, peer: &str, body: Value) -> Response {
    receive(server, peer, body)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

async fn receive(server: &Shared, peer: &str, body: Value) -> Result<Response, ApiError> {
    let refuse = |message: String| {
        stderr_json(
            "warn",
            "federation",
            "seat.door.refused",
            json!({"peer":peer,"door":body["door"],"message":message}),
        );
        ApiError::domain(
            StatusCode::FORBIDDEN,
            "not_authorized",
            message,
            Some(json!({"peer":peer})),
        )
    };
    let fields = [
        "originNode",
        "door",
        "principalRef",
        "onBehalfOf",
        "request",
    ];
    if let Some(map) = body.as_object()
        && let Some(key) = map.keys().find(|k| !fields.contains(&k.as_str()))
    {
        return Err(refuse(format!(
            "unknown field \"{key}\" in a forwarded seat request"
        )));
    }
    if body["originNode"].as_str() != Some(peer) {
        return Err(not_origin(peer, &body));
    }
    let door = body["door"].as_str().unwrap_or_default();
    if !DOORS.contains(&door) {
        return Err(refuse(format!("{door:?} is not a forwardable seat door")));
    }
    if body["principalRef"] != crate::server::seat_restart::MODULE_PRINCIPAL {
        return Err(refuse(format!(
            "a forwarded seat door serves only {} as authorized at its origin",
            crate::server::seat_restart::MODULE_PRINCIPAL
        )));
    }
    let request = body["request"].clone();
    if !request.is_object()
        || request.get("onBehalfOf").unwrap_or(&Value::Null) != &body["onBehalfOf"]
    {
        return Err(refuse(
            "the forwarded request's onBehalfOf does not match its grant".into(),
        ));
    }
    let scope = scope_ref(&request["scopeRef"])?.to_owned();
    if door == "revival" && request["mode"] != "recap" && request["mode"] != REPLACE {
        return Err(refuse(
            "only a recap or replace revival is forwarded".into(),
        ));
    }
    let home = session_home::home(server, &scope).await;
    match (home["state"].as_str(), home["nodeId"].as_str()) {
        (Some("local" | "unbound"), _) => {}
        (Some("foreign"), Some(other)) => return Err(elsewhere(&scope, other)),
        _ => return Err(home_unknown(&scope)),
    }
    stderr_json(
        "info",
        "federation",
        "seat.door.received",
        json!({"door":door,"scopeRef":scope,"originNode":peer,"onBehalfOf":body["onBehalfOf"],
               "idempotencyKey":request["idempotencyKey"].clone()}),
    );
    match door {
        "seat-restart" => crate::server::seat_restart::serve(server, request).await,
        "force-new-session" => crate::server::force_session::serve(server, request).await,
        _ => {
            crate::server::revival::post(server, crate::server::revival::Caller::Peer, request)
                .await
        }
    }
}
