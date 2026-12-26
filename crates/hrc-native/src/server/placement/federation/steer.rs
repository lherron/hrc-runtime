//! A fenced, keyed steer runs on its seat's home node (T-16601). The origin
//! makes at most one POST and returns the home's own answer; the home owns
//! admission, delivery and replay. `not_written` is said only while the home
//! cannot have received the text.
use super::{
    foreign_read_home, log,
    seat_ops::FENCED_STEER,
    sender::{self, Failure},
};
use crate::server::{
    ApiError, Shared, runtime_views,
    turns::{
        self,
        admission::{not_written, unavailable},
        parse,
    },
};
use axum::{http::StatusCode, response::Response};
use serde_json::{Value, json};

pub const PATH: &str = "/v1/federation/steer";
pub const FIELDS: [&str; 7] = [
    "target",
    "body",
    "origin",
    "fences",
    "idempotencyKey",
    "wait",
    "waitFor",
];
/// What an active seat's row says when this node is its home.
pub fn capabilities() -> Value {
    json!({"fencedSteer":true})
}

/// The node that answers for the steer's seat, when it is another one.
async fn foreign_home(
    server: &Shared,
    req: &parse::Submission,
) -> Result<Option<String>, ApiError> {
    let (scope, _) = runtime_views::parse_target_ref(&req.target)?;
    foreign_read_home(server, scope).await
}

/// `None` is served here: the steer is unfenced, or its seat is this node's.
pub async fn route(server: &Shared, req: &parse::Submission) -> Result<Option<Response>, ApiError> {
    if req.fences.is_none() {
        return Ok(None);
    }
    match foreign_home(server, req).await.map_err(not_written)? {
        None => Ok(None),
        Some(home) => on_home(server, &home, req).await.map(Some),
    }
}

/// The steer as a peer sends it. This never forwards again.
pub async fn receive(server: &Shared, body: Value) -> Result<Response, ApiError> {
    let req = parse::submission(&body, "steer").map_err(not_written)?;
    if req.fences.is_none() {
        return Err(not_written(parse::bad("fences is required", "fences")));
    }
    if let Some(home) = foreign_home(server, &req).await.map_err(not_written)? {
        return Err(not_written(ApiError::domain(
            StatusCode::CONFLICT,
            "stale_context",
            "the seat is homed on another node",
            Some(json!({"target":req.target,"homeNodeId":home})),
        )));
    }
    turns::submission_here(server, "steer", req, body).await
}

fn wire(req: &parse::Submission) -> Value {
    let mut body = json!({
        "target": req.target,
        "body": req.body,
        "origin": req.origin,
        "fences": req.fences,
        "idempotencyKey": req.idempotency_key,
        "wait": req.wait,
    });
    if req.wait_for_admission {
        body["waitFor"] = "admitted".into();
    }
    body
}

/// Name the home on an error this node raises about it.
fn at(home: &str, mut error: ApiError) -> ApiError {
    let detail = error.detail.get_or_insert_with(|| json!({}));
    if detail["reason"] == "peer_upgrade_required" {
        error.code = "peer_upgrade_required";
    }
    detail["homeNodeId"] = home.into();
    error
}

async fn on_home(
    server: &Shared,
    home: &str,
    req: &parse::Submission,
) -> Result<Response, ApiError> {
    let refused = |error| not_written(at(home, error));
    if req.response_format.is_some() {
        return Err(refused(parse::bad(
            "responseFormat is not supported for a seat on another node",
            "responseFormat",
        )));
    }
    let answered = |status: StatusCode, body: &Value| {
        if status.is_success() {
            body["admission"].is_string() || body["runId"].is_string()
        } else {
            body["error"]["code"].is_string()
        }
    };
    sender::send(server, &FENCED_STEER, home, wire(req).to_string(), answered)
        .await
        .map(sender::Answer::relay)
        .map_err(|failure| match failure {
            Failure::NoPeer => refused(unavailable(
                "the seat's home is not a configured peer",
                json!({"retryable":true}),
            )),
            Failure::Unhealthy { cause, status } => {
                refused(sender::unhealthy(home, &FENCED_STEER, cause, status))
            }
            Failure::NotConnected(cause) => refused(unavailable(
                "the seat's home is unreachable",
                json!({"retryable":true,"cause":cause}),
            )),
            Failure::Upgrade { .. } => refused(sender::upgrade_required(home, &FENCED_STEER)),
            Failure::Unknown(unknown) => {
                let cause = unknown.cause();
                log(
                    "warn",
                    "federation.steer.outcome_unknown",
                    json!({"target":req.target,"homeNodeId":home,"idempotencyKey":req.idempotency_key,"cause":cause}),
                );
                ApiError::domain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "steer_outcome_unknown",
                    "the seat's home may have received this text; repeat it with the same idempotencyKey to learn the outcome",
                    Some(json!({"homeNodeId":home,"retryable":true,"cause":cause})),
                )
            }
        })
}
