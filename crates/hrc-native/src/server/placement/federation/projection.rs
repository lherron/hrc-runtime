//! `GET /v1/federation/runtimes` (server-status-methods.ts
//! handleFederationRuntimeProjection, peer-observer.ts probePeerHealth): this
//! node's runtimes plus every peer's, each peer probed through its health
//! route with the same filter. A peer that cannot answer reports why and
//! serves its last good projection for that filter.
use super::{Node, log, request_headers, transport_text};
use crate::server::{ApiError, Server, runtimes};
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use hrc_common::federation::FederationPeer;
use hrc_store::timestamp;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

const PEER_OBSERVE_TIMEOUT: Duration = Duration::from_millis(1_500);
const PEER_RETRY: Duration = Duration::from_secs(30);
const SLOW_READ: Duration = Duration::from_secs(1);

struct PeerFailure {
    status: Value,
    retry_at: Instant,
    checking: bool,
}

/// The session index and member reads share which peers are down, without
/// retaining peer data. A known-down peer is answered at once and rechecked by
/// one background probe per retry interval.
#[derive(Default)]
pub(in crate::server) struct PeerReachability(Arc<Mutex<HashMap<String, PeerFailure>>>);

impl PeerReachability {
    pub(in crate::server) fn mark_unreachable(&self, peer: &FederationPeer, status: Value) {
        self.0.lock().unwrap().insert(
            peer.node_id.clone(),
            PeerFailure {
                status,
                retry_at: Instant::now() + PEER_RETRY,
                checking: false,
            },
        );
    }

    pub(in crate::server) fn mark_reachable(&self, peer: &FederationPeer) {
        self.0.lock().unwrap().remove(&peer.node_id);
    }

    pub(in crate::server) fn failure(
        &self,
        peer: &FederationPeer,
        client: &reqwest::Client,
    ) -> Option<Value> {
        let (status, recheck) = {
            let mut failures = self.0.lock().unwrap();
            let failure = failures.get_mut(&peer.node_id)?;
            let recheck = !failure.checking && Instant::now() >= failure.retry_at;
            failure.checking |= recheck;
            (failure.status.clone(), recheck)
        };
        if recheck {
            let failures = self.0.clone();
            let peer = peer.clone();
            let client = client.clone();
            tokio::spawn(async move {
                let (health, _) = probe(&client, &peer, &[], false).await;
                let mut failures = failures.lock().unwrap();
                let Some(failure) = failures.get_mut(&peer.node_id) else {
                    return;
                };
                if !failure.checking {
                    return;
                }
                if health["state"] == "healthy" {
                    failures.remove(&peer.node_id);
                    return;
                }
                if health["state"] == "unreachable" {
                    failure.status["checkedAt"] = health["checkedAt"].clone();
                    failure.status["detail"] = health["detail"].clone();
                }
                failure.retry_at = Instant::now() + PEER_RETRY;
                failure.checking = false;
            });
        }
        Some(status)
    }

    /// Resolves only when the peer is down: its request has gone unanswered for
    /// `SLOW_READ` and its health route does not answer either. A peer that is
    /// merely slow keeps its caller's own deadline.
    pub(in crate::server) async fn confirmed_down(
        &self,
        peer: &FederationPeer,
        client: &reqwest::Client,
    ) -> Value {
        tokio::time::sleep(SLOW_READ).await;
        let (health, _) = probe(client, peer, &[], false).await;
        if health["state"] != "unreachable" {
            return std::future::pending().await;
        }
        let status = json!({
            "state":"unreachable","checkedAt":health["checkedAt"],"detail":health["detail"]
        });
        self.mark_unreachable(peer, status.clone());
        status
    }
}

/// peer-runtime-projection-cache.ts: last good answer per peer and filter.
static CACHE: LazyLock<Mutex<HashMap<String, (String, Value)>>> = LazyLock::new(Default::default);

fn cache_key(peer: &str, query: &[(String, String)]) -> String {
    let mut pairs: Vec<&(String, String)> = query.iter().collect();
    pairs.sort();
    format!("{peer}\0{pairs:?}")
}

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.trim().is_empty())
}

/// Inventory rows intentionally omit runtime state. Read only the broker
/// hosting subtree and the context reading, in one lookup per returned live
/// runtime, rather than hydrating large runtime state blobs or scanning
/// terminal history. A peer's kernel shows the reading as the seat's gauge.
pub(super) fn attach_members(server: &Server, rows: &mut [Value]) -> Result<(), ApiError> {
    let db = server.read()?;
    attach_members_from(&db, server, rows)
}

pub(super) fn attach_members_from(
    db: &hrc_store::Store,
    server: &Server,
    rows: &mut [Value],
) -> Result<(), ApiError> {
    let mut stmt = db.sqlite.prepare(
        "SELECT CASE WHEN json_valid(runtime_state_json) THEN json_extract(runtime_state_json,'$.broker','$.contextReading') END FROM runtimes WHERE runtime_id=?"
    ).map_err(anyhow::Error::from)?;
    for row in rows {
        if row["status"].as_str().is_none_or(|s| {
            hrc_store::status::UNAVAILABLE.contains(&s)
                || matches!(
                    s,
                    "failed" | "disposed" | "exited" | "stopped" | "archived" | "terminal"
                )
        }) {
            continue;
        }
        let state: Option<String> = stmt
            .query_row([row["runtimeId"].as_str()], |r| r.get(0))
            .map_err(anyhow::Error::from)?;
        // Both values come from one parse of the state: `[broker, contextReading]`.
        let mut state = state
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!([null, null]));
        if state[1].is_object() {
            row["contextReading"] = state[1].take();
        }
        if row["transport"] == "sdk" {
            continue;
        }
        let mut hosting = row.clone();
        hosting["runtimeStateJson"] = json!({"broker":state[0].take()});
        if let Some(attach) =
            crate::server::surfaces::stream_attach(&hosting, server.federation.node_id())
        {
            row["attach"] = attach;
        }
    }
    Ok(())
}

/// parseRuntimes: every row names a runtime, scope, lane and status.
fn runtimes_of(body: &Value) -> Option<Value> {
    let rows = body.get("runtimes")?.as_array()?;
    rows.iter()
        .all(|r| {
            ["runtimeId", "scopeRef", "laneRef", "status"]
                .iter()
                .all(|k| nonempty(&r[*k]).is_some())
        })
        .then(|| Value::Array(rows.clone()))
}

/// probePeerHealth: (health observation, runtimes when `include_runtimes`).
async fn probe(
    client: &reqwest::Client,
    peer: &FederationPeer,
    query: &[(String, String)],
    include_runtimes: bool,
) -> (Value, Option<Value>) {
    let checked = timestamp();
    let started = Instant::now();
    let ms = |s: Instant| s.elapsed().as_millis() as u64;
    let health = |state: &str, detail: String| json!({"nodeId":peer.node_id,"state":state,"checkedAt":checked,"latencyMs":ms(started),"detail":detail});
    let Ok(mut url) =
        reqwest::Url::parse(&peer.endpoint).and_then(|u| u.join("/v1/federation/health"))
    else {
        return (health("unreachable", "Invalid URL".into()), None);
    };
    if include_runtimes {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("includeRuntimes", "true");
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
        // This projection lists terminal history by default; peer health
        // defaults to the recent inventory (T-12413), so ask for it.
        if !query.iter().any(|(k, _)| k == "all") {
            pairs.append_pair("all", "true");
        }
    }
    let call = async {
        let response = client
            .get(url)
            .header("authorization", format!("Bearer {}", peer.token))
            .headers(request_headers())
            .send()
            .await?;
        let status = response.status();
        Ok::<_, reqwest::Error>((status, response.json::<Value>().await?))
    };
    let (status, body) = match tokio::time::timeout(PEER_OBSERVE_TIMEOUT, call).await {
        Err(_) => return (health("unreachable", "probe timed out".into()), None),
        Ok(Err(error)) => return (health("unreachable", transport_text(&error)), None),
        Ok(Ok(answer)) => answer,
    };
    if !status.is_success() {
        let detail = match nonempty(&body["error"]["code"]) {
            Some(code) => format!("{code} (HTTP {})", status.as_u16()),
            None => format!("peer refused health probe (HTTP {})", status.as_u16()),
        };
        return (health("refused", detail), None);
    }
    let node_id = nonempty(&body["nodeId"]);
    let capabilities = &body["capabilities"];
    let runtimes = runtimes_of(&body);
    if node_id != Some(peer.node_id.as_str())
        || !capabilities["locate"].is_boolean()
        || !capabilities["health"].is_boolean()
        || nonempty(&body["startedAt"]).is_none()
        || (include_runtimes && runtimes.is_none())
    {
        let detail = if node_id != Some(peer.node_id.as_str()) {
            format!("peer identified itself as {}", node_id.unwrap_or("unknown"))
        } else {
            "malformed peer health response".into()
        };
        return (health("invalid-response", detail), None);
    }
    let answered = nonempty(&body["observedAt"])
        .map(str::to_owned)
        .unwrap_or_else(timestamp);
    (
        json!({"nodeId":peer.node_id,"state":"healthy","checkedAt":checked,"answeredAt":answered,"latencyMs":ms(started)}),
        runtimes,
    )
}

pub async fn runtimes(
    server: &Server,
    q: &HashMap<String, String>,
    raw: Option<&str>,
) -> Result<Response, ApiError> {
    let node = &server.federation;
    let checked = timestamp();
    let started = Instant::now();
    let (local, _) = runtimes::query(server, q, false, runtimes::Terminal::Include)?;
    // A peer on an older build ignores omitState; drop the field here so the
    // flag holds for every node's rows (T-12417).
    let omit_state = runtimes::omit_state(q)?;
    let lean = |mut rows: Value| {
        if omit_state && let Some(rows) = rows.as_array_mut() {
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.remove("runtimeStateJson");
            }
        }
        rows
    };
    let answered = timestamp();
    let mut nodes = vec![
        json!({"nodeId":node.node_id(),"state":"answered","checkedAt":checked,"answeredAt":answered,"latencyMs":started.elapsed().as_millis() as u64,"runtimes":local}),
    ];
    let query: Vec<(String, String)> = form_urlencoded::parse(raw.unwrap_or("").as_bytes())
        .into_owned()
        .collect();
    let probes = futures_join(node, &query).await;
    for (peer, (health, runtimes)) in node.config.peers.iter().zip(probes) {
        log(
            if health["state"] == "healthy" {
                "info"
            } else {
                "warn"
            },
            "federation.peer.probe",
            json!({"localNodeId":node.node_id(),"peerNodeId":peer.node_id,"state":health["state"],"latencyMs":health["latencyMs"],"answeredAt":health["answeredAt"],"detail":health["detail"],"includeRuntimes":true}),
        );
        let key = cache_key(&peer.node_id, &query);
        if health["state"] == "healthy"
            && let Some(runtimes) = runtimes.map(lean)
        {
            let answered = health["answeredAt"].as_str().unwrap_or_default().to_owned();
            CACHE
                .lock()
                .unwrap()
                .insert(key, (answered.clone(), runtimes.clone()));
            nodes.push(json!({"nodeId":peer.node_id,"state":"answered","checkedAt":health["checkedAt"],"answeredAt":answered,"latencyMs":health["latencyMs"],"runtimes":runtimes}));
            continue;
        }
        let cached = CACHE.lock().unwrap().get(&key).cloned();
        let state = if health["state"] == "healthy" {
            json!("invalid-response")
        } else {
            health["state"].clone()
        };
        let mut entry =
            json!({"nodeId":peer.node_id,"state":state,"checkedAt":health["checkedAt"]});
        if let Some((answered, _)) = &cached {
            entry["answeredAt"] = answered.clone().into();
        }
        entry["latencyMs"] = health["latencyMs"].clone();
        entry["runtimes"] = cached.map(|(_, r)| r).unwrap_or_else(|| json!([]));
        entry["detail"] = health
            .get("detail")
            .cloned()
            .unwrap_or_else(|| "peer omitted the requested runtime projection".into());
        nodes.push(entry);
    }
    Ok(
        Json(json!({"localNodeId":node.node_id(),"generatedAt":timestamp(),"nodes":nodes}))
            .into_response(),
    )
}

/// Every peer probed concurrently, answers in peer-table order.
async fn futures_join(node: &Node, query: &[(String, String)]) -> Vec<(Value, Option<Value>)> {
    futures_util::future::join_all(
        node.config
            .peers
            .iter()
            .map(|peer| probe(node.http_client(), peer, query, true)),
    )
    .await
}

/// `GET /v1/status?includePeerHealth=true` (server-status-methods.ts
/// collectFederationPeerHealth): one health observation per configured peer,
/// probed concurrently in peer-table order. The Rust port had dropped it, so
/// doctor and server status showed no peer rows (T-11372).
pub async fn peer_health(node: &Node) -> Vec<Value> {
    let probes = futures_util::future::join_all(
        node.config
            .peers
            .iter()
            .map(|peer| probe(node.http_client(), peer, &[], false)),
    )
    .await;
    node.config
        .peers
        .iter()
        .zip(probes)
        .map(|(peer, (health, _))| {
            log(
                if health["state"] == "healthy" { "info" } else { "warn" },
                "federation.peer.probe",
                json!({"localNodeId":node.node_id(),"peerNodeId":peer.node_id,"state":health["state"],"latencyMs":health["latencyMs"],"answeredAt":health["answeredAt"],"detail":health["detail"],"includeRuntimes":false}),
            );
            health
        })
        .collect()
}
