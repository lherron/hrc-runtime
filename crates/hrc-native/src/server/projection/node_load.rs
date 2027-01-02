//! `GET /v1/node/load[?node=<id>]`: how busy a machine is, read on demand.
//! Nothing is recorded, and a machine known to be off is answered at once.
use super::{ApiError, Server, federation};
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use hrc_common::federation::FederationPeer;
use hrc_store::timestamp;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) const ROUTE: &str = "/v1/node/load";
const PEER_TIMEOUT: Duration = Duration::from_secs(3);

/// This machine's reading. When the system would not give one, `load` is null
/// and `diskFreeBytes`, for the volume that holds HRC's state, is absent.
pub(super) async fn local(server: &Server) -> Result<Response, ApiError> {
    let state = server.state.clone();
    let (load, disk) = tokio::task::spawn_blocking(move || {
        (hrc_platform::load(), hrc_platform::disk_free_bytes(&state))
    })
    .await
    .map_err(anyhow::Error::from)?;
    let load =
        load.map(|load| json!({"measure":load.measure,"value":load.value,"cores":load.cores}));
    let mut reading = json!({
        "nodeId":server.federation.node_id(),"reachable":true,"checkedAt":timestamp(),"load":load
    });
    if let Some(free) = disk {
        reading["diskFreeBytes"] = free.into();
    }
    Ok(Json(reading).into_response())
}

async fn fetch(client: &reqwest::Client, peer: &FederationPeer) -> Result<Value, String> {
    let url = reqwest::Url::parse(&peer.endpoint)
        .and_then(|url| url.join(ROUTE))
        .map_err(|error| error.to_string())?;
    let response = client
        .get(url)
        .bearer_auth(&peer.token)
        .headers(federation::request_headers())
        .timeout(PEER_TIMEOUT)
        .send()
        .await
        .map_err(|error| federation::transport_text(&error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("peer returned HTTP {status}"));
    }
    response.json().await.map_err(|error| error.to_string())
}

pub(super) async fn handle(server: &Server, node: Option<&str>) -> Result<Response, ApiError> {
    let Some(node) = node.filter(|node| *node != server.federation.node_id()) else {
        return local(server).await;
    };
    let peer = server.federation.peer(node).ok_or_else(|| {
        ApiError::bad(
            "node must name a configured node ID",
            Some(json!({"field":"node"})),
        )
    })?;
    let reachability = &server.federation.peer_reachability;
    let client = server.federation.http_client();
    let down = |status: Value| json!({"nodeId":node,"reachable":false,"checkedAt":status["checkedAt"],"load":null,"detail":status["detail"]});
    if let Some(status) = reachability.failure(peer, client) {
        return Ok(Json(down(status)).into_response());
    }
    let answer = tokio::select! {
        reading = fetch(client, peer) => match reading {
            Ok(reading) => reading,
            // Up, but it could not say: an older release, or a slow answer.
            Err(detail) => json!({"nodeId":node,"reachable":true,"checkedAt":timestamp(),"load":null,"detail":detail}),
        },
        status = reachability.confirmed_down(peer, client) => down(status),
    };
    Ok(Json(answer).into_response())
}
