//! The one sender of seat operations (T-17513). It sends an operation of the
//! `seat_ops` table to a seat's home once, and says what is known about it
//! afterwards. It never retries and never queues.
use super::{
    request_headers,
    seat_ops::{Needs, Op, Reads},
    transport_text,
};
use crate::server::{ApiError, Shared};
use axum::{
    body::Bytes,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use hrc_common::federation::FederationPeer;
use serde_json::{Value, json};
use std::time::Duration;

/// The bound on the health check that comes before a send.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// The home's own answer.
#[derive(Debug)]
pub enum Answer {
    Json(StatusCode, Value),
    AsIs(StatusCode, Bytes),
}

impl Answer {
    /// Status and JSON body, for a caller that reads the answer itself.
    pub fn into_json(self) -> (StatusCode, Value) {
        match self {
            Self::Json(status, body) => (status, body),
            Self::AsIs(status, bytes) => {
                (status, serde_json::from_slice(&bytes).unwrap_or_default())
            }
        }
    }
    /// The home's status and body, unchanged.
    pub fn relay(self) -> Response {
        let (mut out, kind) = match self {
            Self::Json(status, body) => (
                (status, body.to_string()).into_response(),
                "application/json",
            ),
            Self::AsIs(status, bytes) => (
                (status, bytes).into_response(),
                "application/json; charset=utf-8",
            ),
        };
        out.headers_mut()
            .insert("content-type", HeaderValue::from_static(kind));
        out
    }
}

/// Why there is no answer from the home.
#[derive(Debug)]
pub enum Failure {
    /// The home is not a configured peer. Nothing was sent.
    NoPeer,
    /// The home's health check failed: what broke, or the status it refused
    /// with. The operation was not sent.
    Unhealthy {
        cause: Option<String>,
        status: Option<u16>,
    },
    /// The connection for the operation was never made. Nothing was sent.
    NotConnected(String),
    /// The home does not serve this operation. `checked` when its health
    /// answer said so, before anything was sent.
    Upgrade { checked: bool },
    /// The home may have run it: the exchange broke after the connection.
    Unknown(Unknown),
}

#[derive(Debug)]
pub enum Unknown {
    /// No answer came.
    NoAnswer(String),
    /// An answer came and could not be read.
    Unreadable(String),
    /// It was read, and is no answer to this operation.
    Malformed(StatusCode),
}

impl Unknown {
    pub fn cause(self) -> String {
        match self {
            Self::NoAnswer(cause) | Self::Unreadable(cause) => cause,
            Self::Malformed(status) => format!("malformed answer (HTTP {status})"),
        }
    }
}

/// A `runtime_unavailable` that names the home.
pub fn unavailable(home: &str, message: impl Into<String>, cause: Option<String>) -> ApiError {
    let mut detail = json!({"homeNodeId":home,"retryable":true});
    if let Some(cause) = cause {
        detail["cause"] = cause.into();
    }
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "runtime_unavailable",
        message,
        Some(detail),
    )
}

pub fn upgrade_required(home: &str, op: &Op) -> ApiError {
    ApiError::domain(
        StatusCode::CONFLICT,
        "stale_context",
        format!("remote {} requires a peer upgrade", op.label),
        Some(json!({"homeNodeId":home,"reason":"peer_upgrade_required","retryable":false})),
    )
}

/// Name the home on an error this node raises about it.
pub fn at(home: &str, mut error: ApiError) -> ApiError {
    let detail = error.detail.get_or_insert_with(|| json!({}));
    if detail["reason"] == "peer_upgrade_required" {
        error.code = "peer_upgrade_required";
    }
    detail["homeNodeId"] = home.into();
    error
}

/// The health check's own error, for an operation that adds nothing to it.
pub fn unhealthy(home: &str, op: &Op, cause: Option<String>, status: Option<u16>) -> ApiError {
    let Some(status) = status else {
        return unavailable(home, format!("remote {} is unavailable", op.label), cause);
    };
    let mut error = unavailable(
        home,
        format!("remote {} peer health was refused", op.label),
        None,
    );
    error.detail.get_or_insert_with(|| json!({}))["status"] = status.into();
    error
}

/// Send `op` with `body` to `home`. `answered` says whether a readable answer
/// is an answer to this operation.
pub async fn send(
    server: &Shared,
    op: &Op,
    home: &str,
    body: String,
    answered: impl Fn(StatusCode, &Value) -> bool,
) -> Result<Answer, Failure> {
    let peer = server.federation.peer(home).ok_or(Failure::NoPeer)?;
    check(server, peer, op).await?;
    let response = server
        .federation
        .http_client()
        .post(url(peer, op.path)?)
        .bearer_auth(&peer.token)
        .headers(request_headers())
        .header("content-type", "application/json")
        .body(body)
        .timeout(op.timeout)
        .send()
        .await
        .map_err(|error| {
            let text = transport_text(&error);
            // No connection was made, so no byte of the request left this node.
            if error.is_connect() {
                Failure::NotConnected(text)
            } else {
                Failure::Unknown(Unknown::NoAnswer(text))
            }
        })?;
    let status = response.status();
    match op.reads {
        Reads::AsIs => {
            return response
                .bytes()
                .await
                .map(|bytes| Answer::AsIs(status, bytes))
                .map_err(|e| Failure::Unknown(Unknown::Unreadable(transport_text(&e))));
        }
        Reads::JsonNo404 if status == StatusCode::NOT_FOUND => {
            return Err(Failure::Upgrade { checked: false });
        }
        _ => {}
    }
    let value: Value = response
        .json()
        .await
        .map_err(|e| Failure::Unknown(Unknown::Unreadable(e.to_string())))?;
    // A peer without the route read none of the request.
    if status == StatusCode::NOT_FOUND && value["error"]["code"] == "not_found" {
        return Err(Failure::Upgrade { checked: false });
    }
    if !answered(status, &value) {
        return Err(Failure::Unknown(Unknown::Malformed(status)));
    }
    Ok(Answer::Json(status, value))
}

/// A success of any shape, or a refusal with a code.
pub fn coded(status: StatusCode, body: &Value) -> bool {
    status.is_success() || body["error"]["code"].is_string()
}

fn url(peer: &FederationPeer, path: &str) -> Result<reqwest::Url, Failure> {
    reqwest::Url::parse(&peer.endpoint)
        .and_then(|u| u.join(path))
        .map_err(|e| Failure::Unhealthy {
            cause: Some(e.to_string()),
            status: None,
        })
}

/// The home answers its health check and says that it serves `op`. The
/// operation itself has not been sent on an error.
async fn check(server: &Shared, peer: &FederationPeer, op: &Op) -> Result<(), Failure> {
    if matches!(op.needs, Needs::Nothing) {
        return Ok(());
    }
    let failed = |cause: String| Failure::Unhealthy {
        cause: Some(cause),
        status: None,
    };
    let health = server
        .federation
        .http_client()
        .get(url(peer, "/v1/federation/health")?)
        .bearer_auth(&peer.token)
        .headers(request_headers())
        .timeout(CHECK_TIMEOUT)
        .send()
        .await
        .map_err(|e| failed(transport_text(&e)))?;
    let status = health.status();
    if status == StatusCode::NOT_FOUND {
        return Err(Failure::Upgrade { checked: true });
    }
    let body: Value = health.json().await.map_err(|e| failed(e.to_string()))?;
    if !status.is_success() {
        return Err(Failure::Unhealthy {
            cause: None,
            status: Some(status.as_u16()),
        });
    }
    let offered = &body["capabilities"];
    let served = match op.needs {
        Needs::Nothing => true,
        Needs::Capabilities(names) => names.iter().all(|name| offered[*name] == true),
        Needs::SeatOp(_) => offered["seatOps"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == op.name)),
    };
    if served {
        Ok(())
    } else {
        Err(Failure::Upgrade { checked: true })
    }
}
