//! Seat operations that run on the seat's home, from any node (T-17513).
//!
//! A request whose seat lives on another node goes whole to the home's
//! `POST /v1/federation/seat-op`, which runs the same function a local call
//! runs there. This node says who is calling, because only the daemon that
//! issued a lifecycle credential can verify it; the home applies the rule for
//! that caller. A received request never forwards again.
use super::{
    log,
    seat_forward::{elsewhere, home_unknown, not_origin, scope_ref},
    seat_ops::{self, Effect, Op, SeatOp},
    sender::{self, Answer, Failure},
    session_home,
};
use crate::server::{
    ApiError, Shared, context, control, input, io, lifecycle, runtime_views, submissions,
    turns::{self, admission::not_written, parse},
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

pub const PATH: &str = "/v1/federation/seat-op";
const FIELDS: [&str; 5] = ["originNode", "op", "scopeRef", "caller", "request"];

/// Where a request that another node sent came from, and who made it there.
#[derive(Clone, Debug)]
pub struct Forwarded {
    origin_node: String,
    caller: Value,
}

impl Forwarded {
    /// Add it to a ledger event. A local request adds nothing.
    pub fn record(forwarded: Option<&Self>, payload: &mut Value) {
        if let Some(from) = forwarded {
            payload["originNode"] = from.origin_node.as_str().into();
            payload["caller"] = from.caller.clone();
        }
    }
}

fn invalid(message: impl Into<String>, detail: Value) -> ApiError {
    ApiError::domain(
        StatusCode::BAD_REQUEST,
        "invalid_input",
        message,
        Some(detail),
    )
}

/// The scope that a request names. `None` when it names none, or names it in
/// a way that the local handler refuses.
fn named_scope(op: SeatOp, request: &Value) -> Result<Option<&str>, ApiError> {
    let reference = match op {
        SeatOp::Terminate | SeatOp::ClearContext | SeatOp::DropContinuation | SeatOp::Capture => {
            return request.get("scopeRef").map(scope_ref).transpose();
        }
        SeatOp::CaptureBySelector | SeatOp::LiteralInput => &request["selector"]["sessionRef"],
        SeatOp::Steer => &request["target"],
    };
    Ok(reference
        .as_str()
        .and_then(|raw| runtime_views::parse_target_ref(raw).ok())
        .map(|(scope, _)| scope))
}

/// What an operation does to a seat, in a refusal.
fn action(op: SeatOp) -> &'static str {
    match op {
        SeatOp::Terminate => "end",
        SeatOp::ClearContext => "clear the context of",
        SeatOp::DropContinuation => "drop the continuation of",
        SeatOp::Capture | SeatOp::CaptureBySelector => "read the screen of",
        SeatOp::LiteralInput => "type into",
        SeatOp::Steer => "steer",
    }
}

/// A refusal of a literal input or forwarded steer says that nothing was sent.
fn refused(op: SeatOp, error: ApiError) -> ApiError {
    if matches!(op, SeatOp::LiteralInput | SeatOp::Steer) {
        not_written(error)
    } else {
        error
    }
}

/// Run a local request on its seat's home. `None` when it runs here: its
/// route is not one of these operations, it names no scope, or its seat is
/// local or has no home.
pub async fn route(
    server: &Shared,
    headers: &HeaderMap,
    (method, path): (&str, &str),
    query: &HashMap<String, String>,
    body: &[u8],
) -> Option<Response> {
    let (op, kind) = seat_ops::seat_op_of(method, path)?;
    if !server.federation.configured() {
        return None;
    }
    let request = if method == "GET" {
        json!(query)
    } else {
        serde_json::from_slice(body).ok()?
    };
    // A fenced steer is an operation of its own (`steer::route`).
    if !request.is_object() || (kind == SeatOp::Steer && request.get("fences").is_some()) {
        return None;
    }
    on_home(server, headers, op, kind, request)
        .await
        .map_err(|error| refused(kind, error))
        .unwrap_or_else(|error| Some(error.into_response_for(headers)))
}

async fn on_home(
    server: &Shared,
    headers: &HeaderMap,
    op: &Op,
    kind: SeatOp,
    request: Value,
) -> Result<Option<Response>, ApiError> {
    let Some(scope) = named_scope(kind, &request)?.map(str::to_owned) else {
        return Ok(None);
    };
    let Some(home) = foreign_home(server, &scope).await? else {
        return Ok(None);
    };
    let what = format!("{} {scope}", action(kind));
    let caller = match lifecycle::verified_caller(server, headers, &what)? {
        Some(scope) => json!({"kind":"seat","scopeRef":scope}),
        None => json!({"kind":"local"}),
    };
    log(
        "info",
        "seat.op.forwarded",
        json!({"op":op.name,"scopeRef":scope,"homeNodeId":home,"caller":caller,
               "idempotencyKey":request["idempotencyKey"]}),
    );
    let keyed_steer = kind == SeatOp::Steer
        && request["idempotencyKey"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
    let envelope = json!({
        "originNode": server.federation.node_id(),
        "op": op.name,
        "scopeRef": scope,
        "caller": caller,
        "request": request,
    });
    match sender::send(server, op, &home, envelope.to_string(), sender::coded).await {
        Ok(answer) => Ok(Some(Answer::relay(answer))),
        Err(Failure::Unknown(unknown)) => {
            // Its own response: an unknown outcome is never a refusal.
            let error = outcome_unknown(
                server,
                op,
                kind,
                keyed_steer,
                &scope,
                &home,
                unknown.cause(),
            );
            Ok(Some(error.into_response_for(headers)))
        }
        Err(failure) => Err(not_sent(server, op, &scope, &home, failure)),
    }
}

/// The home when it is another node.
async fn foreign_home(server: &Shared, scope: &str) -> Result<Option<String>, ApiError> {
    let home = session_home::home(server, scope).await;
    match (home["state"].as_str(), home["nodeId"].as_str()) {
        (Some("local" | "unbound"), _) => Ok(None),
        (Some("foreign"), Some(node)) => Ok(Some(node.to_owned())),
        _ => Err(home_unknown(scope)),
    }
}

fn not_sent(server: &Shared, op: &Op, scope: &str, home: &str, failure: Failure) -> ApiError {
    let local = server.federation.node_id();
    let cause = match failure {
        Failure::Upgrade { .. } => {
            let mut error = sender::at(home, sender::upgrade_required(home, op));
            error.detail.get_or_insert_with(|| json!({}))["scopeRef"] = scope.into();
            return error;
        }
        Failure::NoPeer => format!("{home} is not a configured peer of {local}"),
        Failure::Unhealthy {
            status: Some(status),
            ..
        } => format!("its health check was refused (HTTP {status})"),
        Failure::Unhealthy { cause, .. } => cause.unwrap_or_default(),
        Failure::NotConnected(cause) => cause,
        Failure::Unknown(unknown) => unknown.cause(),
    };
    let mut error = sender::unavailable(
        home,
        format!("{scope} lives on {home}, which is unreachable from {local}; nothing was sent"),
        Some(cause),
    );
    error.detail.get_or_insert_with(|| json!({}))["scopeRef"] = scope.into();
    error
}

fn outcome_unknown(
    server: &Shared,
    op: &Op,
    kind: SeatOp,
    keyed_steer: bool,
    scope: &str,
    home: &str,
    cause: String,
) -> ApiError {
    log(
        "warn",
        "seat.op.outcome_unknown",
        json!({"op":op.name,"scopeRef":scope,"homeNodeId":home,"cause":cause}),
    );
    if op.effect == Effect::Read {
        return sender::unavailable(
            home,
            format!(
                "{scope} lives on {home}, which did not answer {}",
                server.federation.node_id()
            ),
            Some(cause),
        );
    }
    let (message, retryable) = if kind == SeatOp::Steer && keyed_steer {
        (
            format!(
                "{home} may have received this text and its answer was lost; repeat it with the same idempotencyKey to learn the outcome"
            ),
            true,
        )
    } else {
        (
            format!(
                "{home} may have done this and its answer was lost; read the seat before you repeat it"
            ),
            false,
        )
    };
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        if kind == SeatOp::Steer {
            "steer_outcome_unknown"
        } else {
            "home_outcome_unknown"
        },
        message,
        Some(json!({"scopeRef":scope,"homeNodeId":home,"retryable":retryable,"cause":cause})),
    )
}

/// A request from another node that this node, the home, has accepted.
struct Admitted {
    kind: SeatOp,
    request: Value,
    forwarded: Forwarded,
}

/// Home: `POST /v1/federation/seat-op`.
pub async fn receive(server: &Shared, peer: &str, body: Map<String, Value>) -> Response {
    let body = Value::Object(body);
    let found = body["op"].as_str().and_then(|name| {
        seat_ops::seat_ops()
            .into_iter()
            .find_map(|op| match op.needs {
                seat_ops::Needs::SeatOp(kind) if op.name == name => Some((op, kind)),
                _ => None,
            })
    });
    let Some((op, kind)) = found else {
        return invalid(
            "op is not a seat operation this node runs",
            json!({"field":"op","op":body["op"]}),
        )
        .into_response();
    };
    let data = |extra: Value| {
        let mut data = json!({"op":op.name,"scopeRef":body["scopeRef"],"originNode":peer,"caller":body["caller"]});
        for (key, value) in extra.as_object().into_iter().flatten() {
            data[key] = value.clone();
        }
        data
    };
    let admitted = match admit(server, peer, kind, &body).await {
        Ok(admitted) => admitted,
        Err(error) => {
            log(
                "warn",
                "seat.op.refused",
                data(json!({"code":error.code,"message":error.message})),
            );
            return refused(kind, error).into_response();
        }
    };
    let request = &admitted.request;
    log(
        "info",
        "seat.op.received",
        data(
            json!({"runtimeId":request["runtimeId"],"hostSessionId":request["hostSessionId"],
                    "idempotencyKey":request["idempotencyKey"]}),
        ),
    );
    // On its own task: an origin that hangs up does not stop it halfway.
    let task = {
        let server = server.clone();
        tokio::spawn(async move { run(&server, admitted).await })
    };
    let answer = task
        .await
        .map_err(|error| ApiError::from(anyhow::Error::from(error)))
        .flatten();
    if op.effect == Effect::Write {
        server.ledger_committed();
    }
    answer.unwrap_or_else(IntoResponse::into_response)
}

/// Every check that comes before the operation. Nothing has changed on an error.
async fn admit(
    server: &Shared,
    peer: &str,
    kind: SeatOp,
    body: &Value,
) -> Result<Admitted, ApiError> {
    if let Some(key) = body
        .as_object()
        .and_then(|m| m.keys().find(|k| !FIELDS.contains(&k.as_str())))
    {
        return Err(invalid(
            format!("unknown field \"{key}\" in a forwarded seat operation"),
            json!({"field":key}),
        ));
    }
    if body["originNode"].as_str() != Some(peer) {
        return Err(not_origin(peer, body));
    }
    let scope = scope_ref(&body["scopeRef"])?;
    let request = &body["request"];
    if !request.is_object() {
        return Err(invalid(
            "request must be an object",
            json!({"field":"request"}),
        ));
    }
    if named_scope(kind, request)? != Some(scope) {
        return Err(invalid(
            format!("the request does not name {scope}"),
            json!({"field":"request","scopeRef":scope}),
        ));
    }
    if let Some(home) = foreign_home(server, scope).await? {
        return Err(elsewhere(scope, &home));
    }
    let caller = &body["caller"];
    let seat = match caller["kind"].as_str() {
        Some("local") => None,
        Some("seat") => Some(scope_ref(&caller["scopeRef"])?),
        _ => {
            return Err(invalid(
                "caller.kind must be \"seat\" or \"local\"",
                json!({"field":"caller"}),
            ));
        }
    };
    if let Some(seat) = seat
        && matches!(
            kind,
            SeatOp::Terminate | SeatOp::ClearContext | SeatOp::DropContinuation
        )
    {
        lifecycle::authorize_other_node(seat, scope, action(kind))?;
    }
    check_limits(kind, request)?;
    check_target(server, kind, scope, request)?;
    Ok(Admitted {
        kind,
        request: request.clone(),
        forwarded: Forwarded {
            origin_node: peer.to_owned(),
            caller: caller.clone(),
        },
    })
}

/// What a request from another node may not ask.
fn check_limits(kind: SeatOp, request: &Value) -> Result<(), ApiError> {
    let unsupported = |field: &str, why: &str| {
        Err(invalid(
            format!("{field} is not supported for a seat on another node: {why}"),
            json!({"field":field}),
        ))
    };
    match kind {
        // It rotates the session and drops its continuation, so it is a clear
        // without the caller rule of a clear.
        SeatOp::Steer if request.get("freshContext").is_some_and(|v| v != false) => unsupported(
            "freshContext",
            "clear the seat's context, and then steer it",
        ),
        SeatOp::Steer if request.get("responseFormat").is_some() => {
            unsupported("responseFormat", "send it on the seat's own node")
        }
        SeatOp::Steer if request.get("fences").is_some() => {
            unsupported("fences", "a fenced steer has its own operation")
        }
        SeatOp::ClearContext if request.get("runtimeIntent").is_some() => unsupported(
            "runtimeIntent",
            "it holds the calling node's paths; relaunch without it uses the home's own",
        ),
        _ => Ok(()),
    }
}

/// The named runtime or host session is the named seat's. An id this node
/// does not know is left to the operation, which refuses it.
fn check_target(
    server: &Shared,
    kind: SeatOp,
    scope: &str,
    request: &Value,
) -> Result<(), ApiError> {
    // Trimmed, as every handler trims the id before it acts on it.
    let id = |field: &str| request[field].as_str().map(str::trim);
    let (field, id, owner) = match kind {
        SeatOp::Terminate | SeatOp::Capture => {
            let Some(id) = id("runtimeId") else {
                return Ok(());
            };
            ("runtimeId", id, server.read()?.runtime(id)?)
        }
        SeatOp::ClearContext | SeatOp::DropContinuation => {
            let Some(id) = id("hostSessionId") else {
                return Ok(());
            };
            ("hostSessionId", id, server.read()?.session(id)?)
        }
        // The scope in the request is the target.
        SeatOp::CaptureBySelector | SeatOp::LiteralInput | SeatOp::Steer => return Ok(()),
    };
    match owner {
        Some(owner) if owner["scopeRef"] != scope => Err(invalid(
            format!("{field} {id} does not belong to {scope}"),
            json!({"field":field,field:id,"scopeRef":scope}),
        )),
        _ => Ok(()),
    }
}

/// The function a local call runs.
async fn run(server: &Shared, admitted: Admitted) -> Result<Response, ApiError> {
    let Admitted {
        kind,
        request,
        forwarded,
    } = admitted;
    match kind {
        SeatOp::Terminate => control::terminate_for(server, request, Some(forwarded)).await,
        SeatOp::ClearContext => context::clear_context(server, request, Some(forwarded)).await,
        SeatOp::DropContinuation => {
            context::drop_continuation(server, request, Some(forwarded)).await
        }
        SeatOp::Capture => {
            let query = request
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect();
            io::capture(server, &query).await
        }
        SeatOp::CaptureBySelector => io::capture_by_selector(server, request).await,
        SeatOp::LiteralInput => input::literal_for_peer(server, request).await,
        SeatOp::Steer => {
            let answer = match parse::submission(&request, "steer") {
                Ok(parsed) => turns::submission_here(server, "steer", parsed, request).await,
                Err(error) => Err(not_written(error)),
            };
            answer.map_err(submissions::with_detail)
        }
    }
}
