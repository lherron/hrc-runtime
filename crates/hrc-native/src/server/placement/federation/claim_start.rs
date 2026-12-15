//! peer-claim-start-client.ts sendPeerClaimStart: one synchronous,
//! capability-gated claim-and-start on the scope's home peer. The origin sends
//! only the canonical request; the home re-derives placement and owns the claim.
use super::request_headers;
use crate::server::{ApiError, Shared};
use axum::{
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use hrc_common::federation::FederationPeer;
use serde_json::{Value, json};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

fn unavailable(home: &str, label: &str, cause: String) -> ApiError {
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "runtime_unavailable",
        format!("remote {label} is unavailable"),
        Some(json!({"homeNodeId":home,"retryable":true,"cause":cause})),
    )
}

pub(super) fn upgrade_required(home: &str, label: &str) -> ApiError {
    ApiError::domain(
        StatusCode::CONFLICT,
        "stale_context",
        format!("remote {label} requires a peer upgrade"),
        Some(json!({"homeNodeId":home,"reason":"peer_upgrade_required","retryable":false})),
    )
}

/// `exact` selects /v1/federation/exact-start (capability exactStart),
/// otherwise /v1/federation/roster-start (rosterStart). A typed peer refusal is
/// relayed as the peer answered it.
pub async fn send(
    server: &Shared,
    home: &str,
    exact: bool,
    request: &Value,
) -> Result<Response, ApiError> {
    let (path, capability, label) = if exact {
        (
            "/v1/federation/exact-start",
            "exactStart",
            "exact-scope provisioning",
        )
    } else {
        (
            "/v1/federation/roster-start",
            "rosterStart",
            "suffix-roster provisioning",
        )
    };
    let Some(peer) = server.federation.peer(home).cloned() else {
        return Err(ApiError::domain(
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime_unavailable",
            format!(
                "{} home is not a configured peer",
                if exact {
                    "exact-scope"
                } else {
                    "suffix-roster"
                }
            ),
            Some(json!({"homeNodeId":home,"retryable":true})),
        ));
    };
    let capabilities = require_capability(server, &peer, label, capability).await?;
    if request["conflictPolicy"] == "confirm" && capabilities["rosterConfirmation"] != true {
        return Err(upgrade_required(home, label));
    }
    let response = server
        .federation
        .http_client()
        .post(url(&peer, label, path)?)
        .bearer_auth(&peer.token)
        .headers(request_headers())
        .header("content-type", "application/json")
        .body(request.to_string())
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| unavailable(home, label, super::transport_text(&e)))?;
    if response.status() == StatusCode::NOT_FOUND {
        return Err(upgrade_required(home, label));
    }
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .map_err(|e| unavailable(home, label, e.to_string()))?;
    if !status.is_success() && !body["error"]["code"].is_string() {
        return Err(unavailable(
            home,
            label,
            format!("peer {label} refused with malformed response (HTTP {status})"),
        ));
    }
    Ok(relay(status, &body))
}

pub(super) fn url(
    peer: &FederationPeer,
    label: &str,
    path: &str,
) -> Result<reqwest::Url, ApiError> {
    reqwest::Url::parse(&peer.endpoint)
        .and_then(|u| u.join(path))
        .map_err(|e| unavailable(&peer.node_id, label, e.to_string()))
}

/// The home's own status and body, unchanged.
pub(super) fn relay(status: StatusCode, body: &Value) -> Response {
    let mut out = (status, body.to_string()).into_response();
    out.headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    out
}

/// The peer answers its health check and advertises `capability`. Returns
/// everything it advertises. Nothing has been asked of the peer on an error.
pub(super) async fn require_capability(
    server: &Shared,
    peer: &FederationPeer,
    label: &str,
    capability: &str,
) -> Result<Value, ApiError> {
    let home = peer.node_id.as_str();
    let health = server
        .federation
        .http_client()
        .get(url(peer, label, "/v1/federation/health")?)
        .bearer_auth(&peer.token)
        .headers(request_headers())
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| unavailable(home, label, super::transport_text(&e)))?;
    if health.status() == StatusCode::NOT_FOUND {
        return Err(upgrade_required(home, label));
    }
    let ok = health.status().is_success();
    let status = health.status().as_u16();
    let mut body: Value = health
        .json()
        .await
        .map_err(|e| unavailable(home, label, e.to_string()))?;
    if !ok {
        return Err(ApiError::domain(
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime_unavailable",
            format!("remote {label} peer health was refused"),
            Some(json!({"homeNodeId":home,"retryable":true,"status":status})),
        ));
    }
    if body["capabilities"][capability] != true {
        return Err(upgrade_required(home, label));
    }
    Ok(body["capabilities"].take())
}
