//! Session index reads and federation aggregation for pages and facets.
use super::{ApiError, Server, federation};
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::future::join_all;
use hrc_common::{federation::FederationPeer, js::locale_cmp};
use hrc_store::timestamp;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, time::Duration};

const PEER_TIMEOUT: Duration = Duration::from_millis(1_500);
const FILTER_FIELDS: [&str; 6] = [
    "q",
    "agentId",
    "projectId",
    "laneRef",
    "effectiveStatus",
    "executionMode",
];
const FACET_MAPS: [&str; 3] = ["byEffectiveStatus", "byExecutionMode", "byAgentId"];

struct Query {
    filters: HashMap<String, String>,
    selected: Vec<String>,
    limit: usize,
    fingerprint: String,
    components: Value,
}

struct Page {
    items: Vec<Value>,
    more: bool,
    highwater: Value,
}

fn fingerprint(filters: &HashMap<String, String>, selected: &[String]) -> String {
    // Declaration order is part of Bun's cursor fingerprint.
    let mut canonical = Map::new();
    for field in FILTER_FIELDS {
        canonical.insert(field.into(), json!(filters.get(field)));
    }
    canonical.insert("nodes".into(), json!(selected));
    URL_SAFE_NO_PAD.encode(Sha256::digest(Value::Object(canonical).to_string()))
}

fn encode_cursor(fingerprint: &str, components: &Value) -> String {
    URL_SAFE_NO_PAD.encode(json!({"v":5,"f":fingerprint,"n":components}).to_string())
}

fn bad(message: &str, field: &str) -> ApiError {
    ApiError::bad(message, Some(json!({"field":field})))
}
fn optional<'a>(query: &'a HashMap<String, String>, field: &str) -> Option<&'a str> {
    query.get(field).map(|v| v.trim()).filter(|v| !v.is_empty())
}

pub async fn handle(
    server: &Server,
    path: &str,
    query: &HashMap<String, String>,
    local_only: bool,
) -> Result<Response, ApiError> {
    let local = server.federation.node_id();
    let mut known = vec![local.to_owned()];
    if !local_only {
        known.extend(
            server
                .federation
                .config
                .peers
                .iter()
                .map(|peer| peer.node_id.clone()),
        );
        known.sort();
    }
    let page = path == "/v1/sessions/page";
    let parsed = parse(query, local, &known, page)?;
    let output = if page {
        pages(server, path, &parsed, local).await?
    } else {
        facets(server, path, &parsed, local, &known).await?
    };
    Ok(Json(output).into_response())
}

fn parse(
    query: &HashMap<String, String>,
    local: &str,
    known: &[String],
    page: bool,
) -> Result<Query, ApiError> {
    let mut filters = HashMap::new();
    for field in FILTER_FIELDS {
        if let Some(value) = optional(query, field) {
            filters.insert(field.into(), value.into());
        }
    }
    for (field, allowed) in [
        (
            "effectiveStatus",
            vec!["active", "detached", "inactive", "stale"],
        ),
        (
            "executionMode",
            vec!["headless", "interactive", "nonInteractive"],
        ),
    ] {
        if let Some(value) = optional(query, field)
            && !allowed.contains(&value)
        {
            return Err(ApiError::bad(
                format!("{field} is invalid"),
                Some(json!({"field":field,"value":value,"allowed":allowed})),
            ));
        }
    }
    let selected = match optional(query, "nodes") {
        None | Some("all") => known.to_vec(),
        Some("local") => vec![local.to_owned()],
        Some(raw) => {
            let mut nodes = raw
                .split(',')
                .map(|v| v.trim().to_owned())
                .collect::<Vec<_>>();
            let mut seen = std::collections::HashSet::new();
            nodes.retain(|node| seen.insert(node.clone()));
            if nodes.iter().any(String::is_empty) {
                return Err(bad(
                    "nodes must be all, local, or a comma-separated exact nodeId list",
                    "nodes",
                ));
            }
            let unknown = nodes
                .iter()
                .filter(|n| !known.contains(n))
                .collect::<Vec<_>>();
            if !unknown.is_empty() {
                return Err(ApiError::bad(
                    "nodes contains an unknown nodeId",
                    Some(json!({"field":"nodes","unknown":unknown,"known":known})),
                ));
            }
            nodes.sort();
            nodes
        }
    };
    let fingerprint = fingerprint(&filters, &selected);
    let cursor = optional(query, "cursor");
    if !page {
        if cursor.is_some() {
            return Err(bad(
                "cursor is not accepted by the facets endpoint",
                "cursor",
            ));
        }
        if query.contains_key("limit") {
            return Err(bad("limit is not accepted by the facets endpoint", "limit"));
        }
    }
    let limit = if page {
        match query.get("limit") {
            None => 50,
            Some(raw) => raw
                .parse::<usize>()
                .ok()
                .filter(|n| {
                    (1..=200).contains(n)
                        && !raw.is_empty()
                        && raw.bytes().all(|c| c.is_ascii_digit())
                })
                .ok_or_else(|| bad("limit must be an integer between 1 and 200", "limit"))?,
        }
    } else {
        0
    };
    let mut components = json!({});
    if let Some(raw) = cursor {
        let malformed = || bad("cursor is malformed", "cursor");
        let decoded = URL_SAFE_NO_PAD.decode(raw).map_err(|_| malformed())?;
        if URL_SAFE_NO_PAD.encode(&decoded) != raw {
            return Err(malformed());
        }
        let value: Value = serde_json::from_slice(&decoded).map_err(|_| malformed())?;
        let object = value.as_object().ok_or_else(malformed)?;
        if value["v"].as_f64() != Some(5.0)
            || !value["f"].is_string()
            || !value["n"].is_object()
            || object
                .keys()
                .any(|k| !["v", "f", "n"].contains(&k.as_str()))
        {
            return Err(malformed());
        }
        if value["f"] != fingerprint {
            return Err(bad("cursor does not match the active filters", "cursor"));
        }
        components = value["n"].clone();
        for (node, component) in components.as_object().unwrap() {
            if !selected.contains(node)
                || !component.as_object().is_some_and(|o| {
                    o.len() == 2
                        && o.get("t")
                            .and_then(Value::as_str)
                            .is_some_and(|v| !v.is_empty())
                        && o.get("h")
                            .and_then(Value::as_str)
                            .is_some_and(|v| !v.is_empty())
                })
            {
                return Err(bad("cursor contains invalid node components", "cursor"));
            }
        }
    }
    Ok(Query {
        filters,
        selected,
        limit,
        fingerprint,
        components,
    })
}

fn healthy() -> Value {
    json!({"state":"healthy","checkedAt":timestamp()})
}

async fn fetch_peer(
    server: &Server,
    peer: &FederationPeer,
    path: &str,
    params: &[(String, String)],
) -> Result<Value, Value> {
    let reachability = &server.federation.index_reachability;
    let client = server.federation.http_client();
    if let Some(status) = reachability.failure(peer, client) {
        return Err(status);
    }
    let checked_at = timestamp();
    let failure = |state: &str, detail: String| {
        json!({
            "state":state,"checkedAt":checked_at,"detail":detail
        })
    };
    let url = reqwest::Url::parse(&peer.endpoint)
        .and_then(|url| url.join(path))
        .map_err(|error| failure("unreachable", error.to_string()))?;
    let call = async {
        let response = client
            .get(url)
            .header("authorization", format!("Bearer {}", peer.token))
            .headers(federation::request_headers())
            .query(params)
            .send()
            .await?;
        Ok::<_, reqwest::Error>((response.status(), response.bytes().await?))
    };
    let unreachable = |detail| {
        let status = failure("unreachable", detail);
        reachability.mark_unreachable(peer, status.clone());
        status
    };
    let (status, body) = tokio::time::timeout(PEER_TIMEOUT, call)
        .await
        .map_err(|_| unreachable("The operation timed out.".into()))?
        .map_err(|error| unreachable(federation::transport_text(&error)))?;
    let body = serde_json::from_slice(&body).map_err(|_| {
        failure(
            "invalid-response",
            format!("peer returned non-JSON HTTP {}", status.as_u16()),
        )
    })?;
    if !status.is_success() {
        return Err(failure(
            "refused",
            format!("peer refused request (HTTP {})", status.as_u16()),
        ));
    }
    Ok(body)
}

fn peer_params(query: &Query) -> Vec<(String, String)> {
    let mut params: Vec<_> = query
        .filters
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    params.push(("nodes".into(), "local".into()));
    params
}

async fn local_page(server: &Server, query: &Query, local: &str) -> Result<Page, ApiError> {
    let (highwater, mut items, more) = {
        let db = server.read()?;
        // Capture before the snapshot so readers can watch from high-water + 1.
        let highwater: i64 = db
            .sqlite
            .query_row("SELECT COALESCE(MAX(hrc_seq),0) FROM hrc_events", [], |r| {
                r.get(0)
            })
            .map_err(anyhow::Error::from)?;
        let component = &query.components[local];
        let cursor = component["t"].as_str().zip(component["h"].as_str());
        let (rows, more) = db.session_index_page(&query.filters, cursor, query.limit)?;
        (highwater, rows, more)
    };
    for row in &mut items {
        row["nodeId"] = local.into();
        *row = hrc_store::ordered(row.take(), ITEM_ORDER);
    }
    federation::session_home::annotate(server, &mut items).await;
    for row in &mut items {
        if row["effectiveStatus"] == "active" && row["home"]["state"] == "local" {
            row["capabilities"] = federation::steer::capabilities();
        }
    }
    Ok(Page {
        items,
        more,
        highwater: highwater.into(),
    })
}

async fn peer_page(
    server: &Server,
    path: &str,
    query: &Query,
    peer: &FederationPeer,
) -> Result<Page, Value> {
    let node = &peer.node_id;
    let mut params = peer_params(query);
    params.push(("limit".into(), query.limit.to_string()));
    // The receiver validates the filter hash against its single-node selection.
    if let Some(component) = query.components.get(node) {
        let hash = fingerprint(&query.filters, std::slice::from_ref(node));
        params.push((
            "cursor".into(),
            encode_cursor(&hash, &json!({node:component})),
        ));
    }
    let checked_at = timestamp();
    let mut body = fetch_peer(server, peer, path, &params).await?;
    let highwater = body["eventHighWater"][node].clone();
    let items = body.get_mut("items").map(Value::take);
    if let Some(Value::Array(items)) = items
        && body["complete"].is_boolean()
        && highwater.is_number()
        && items.iter().all(|item| {
            item["nodeId"] == node.as_str()
                && item["lastActivityAt"].is_string()
                && item["hostSessionId"].is_string()
        })
    {
        server.federation.index_reachability.mark_reachable(peer);
        return Ok(Page {
            items,
            more: body.get("nextCursor").is_some(),
            highwater,
        });
    }
    Err(json!({
        "state":"invalid-response","checkedAt":checked_at,"detail":"peer returned a malformed session page"
    }))
}

async fn pages(server: &Server, path: &str, query: &Query, local: &str) -> Result<Value, ApiError> {
    let results = join_all(query.selected.iter().map(|node| async move {
        let result = if node == local {
            Ok(local_page(server, query, local).await?)
        } else {
            let peer = server
                .federation
                .peer(node)
                .expect("selected configured peer");
            peer_page(server, path, query, peer).await
        };
        Ok::<_, ApiError>((node, result.map(|value| (value, healthy()))))
    }))
    .await;

    let mut candidates = Vec::new();
    let mut peer_status = Map::new();
    let mut highwater = Map::new();
    let mut complete = true;
    let mut more = false;
    for result in results {
        let (node, page) = result?;
        let status = match page {
            Ok((page, status)) => {
                candidates.extend(page.items);
                highwater.insert(node.clone(), page.highwater);
                more |= page.more;
                status
            }
            Err(status) => {
                complete = false;
                status
            }
        };
        peer_status.insert(node.clone(), status);
    }
    candidates.sort_by(|a, b| {
        fn text<'a>(row: &'a Value, field: &str) -> &'a str {
            row[field].as_str().expect("validated page row")
        }
        locale_cmp(text(b, "lastActivityAt"), text(a, "lastActivityAt"))
            .then_with(|| locale_cmp(text(a, "nodeId"), text(b, "nodeId")))
            .then_with(|| locale_cmp(text(b, "hostSessionId"), text(a, "hostSessionId")))
    });
    more |= candidates.len() > query.limit;
    candidates.truncate(query.limit);

    let mut output = Map::new();
    let next = (!complete || more).then(|| {
        let mut components = query.components.clone();
        for row in &candidates {
            components[row["nodeId"].as_str().unwrap()] =
                json!({"t":row["lastActivityAt"],"h":row["hostSessionId"]});
        }
        encode_cursor(&query.fingerprint, &components)
    });
    output.insert("items".into(), candidates.into());
    if let Some(cursor) = next {
        output.insert("nextCursor".into(), cursor.into());
    }
    output.insert("eventHighWater".into(), highwater.into());
    output.insert("complete".into(), complete.into());
    output.insert("peerStatus".into(), peer_status.into());
    Ok(output.into())
}

async fn peer_facets(
    server: &Server,
    path: &str,
    query: &Query,
    peer: &FederationPeer,
) -> Result<Value, Value> {
    let checked_at = timestamp();
    let mut body = fetch_peer(server, peer, path, &peer_params(query)).await?;
    if body["total"].is_u64()
        && body["byNodeId"].is_object()
        && FACET_MAPS.iter().all(|field| {
            body[field]
                .as_object()
                .is_some_and(|counts| counts.values().all(Value::is_u64))
        })
    {
        server.federation.index_reachability.mark_reachable(peer);
        body["nodeFacetCount"] = body["byNodeId"][&peer.node_id]
            .as_u64()
            .map_or_else(|| body["total"].clone(), Value::from);
        return Ok(body);
    }
    Err(json!({
        "state":"invalid-response","checkedAt":checked_at,"detail":"peer returned malformed session facets"
    }))
}

async fn facets(
    server: &Server,
    path: &str,
    query: &Query,
    local: &str,
    known: &[String],
) -> Result<Value, ApiError> {
    // byNodeId excludes the node filter. The other dimensions sum only the
    // selected nodes; on the peer listener, known contains just this node.
    let results = join_all(known.iter().map(|node| async move {
        let result = if node == local {
            Ok(server.read()?.session_index_facets(&query.filters)?)
        } else {
            let peer = server.federation.peer(node).expect("known configured peer");
            peer_facets(server, path, query, peer).await
        };
        Ok::<_, ApiError>((node, result.map(|value| (value, healthy()))))
    }))
    .await;

    let mut output = json!({
        "total":0,"byEffectiveStatus":{},"byExecutionMode":{},"byAgentId":{},
        "byNodeId":{},"complete":true,"peerStatus":{}
    });
    for result in results {
        let (node, facets) = result?;
        let (facets, status) = match facets {
            Ok(answer) => answer,
            Err(status) => {
                output["complete"] = false.into();
                output["peerStatus"][node] = status;
                continue;
            }
        };
        output["peerStatus"][node] = status;
        output["byNodeId"][node] = facets["nodeFacetCount"].clone();
        if query.selected.contains(node) {
            output["total"] = output["total"]
                .as_u64()
                .unwrap()
                .saturating_add(facets["total"].as_u64().unwrap())
                .into();
            for field in FACET_MAPS {
                for (key, count) in facets[field].as_object().unwrap() {
                    let existing = output[field][key].as_u64().unwrap_or_default();
                    output[field][key] = existing.saturating_add(count.as_u64().unwrap()).into();
                }
            }
        }
    }
    Ok(output)
}

/// session-index-repository mapRow, prefixed by localPage's nodeId.
const ITEM_ORDER: &[&str] = &[
    "nodeId",
    "hostSessionId",
    "title",
    "scopeRef",
    "laneRef",
    "generation",
    "identity",
    "taskId",
    "agentId",
    "projectId",
    "createdAt",
    "effectiveStatus",
    "executionMode",
    "lastActivityAt",
    "disposition",
    "dispositionAt",
];
#[cfg(test)]
mod tests {
    use crate::server::{dispatch_inner, turns::admission::tests::server};
    use axum::{body::Body, extract::Request, http::StatusCode};
    use serde_json::{Value, json};

    // Failures: a missing continuity aborts an entire page; stripping a stored
    // lane: prefix loses an existing identity; task IDs get silently rewritten;
    // a cursor skips/duplicates the affected row or never reaches exhaustion.
    #[tokio::test]
    async fn page_walk_preserves_exact_identities_and_tolerates_missing_ones() -> anyhow::Result<()>
    {
        let (_scratch, server) = server("off", false)?;
        let mut expected = Vec::new();
        server.write(|db| -> anyhow::Result<()> {
            for (task, lane, missing) in [
                ("T-8154", "main", false),
                ("historical", "lane:historical", false),
                ("summary", "main", true),
            ] {
                let scope = format!("agent:cody:project:p:task:{task}");
                let (session, _) = db.create_session(&scope, lane)?;
                assert!(db.stored_identity(&scope, lane)?.is_some());
                if missing {
                    db.sqlite.execute(
                        "DELETE FROM continuities WHERE scope_ref=? AND lane_ref=?",
                        [&scope, lane],
                    )?;
                    assert!(db.stored_identity(&scope, lane)?.is_none());
                }
                expected.push((session["hostSessionId"].clone(), task, lane, missing));
            }
            assert_eq!(
                db.sqlite
                    .query_row("SELECT COUNT(*) FROM session_index", [], |r| r
                        .get::<_, i64>(0))?,
                3
            );
            Ok(())
        })?;
        let mut cursor = None;
        let mut seen = Vec::new();
        for page in 0..3 {
            let mut path = "/v1/sessions/page?nodes=local&limit=1".to_owned();
            if let Some(cursor) = &cursor {
                path.push_str(&format!("&cursor={cursor}"));
            }
            let response = dispatch_inner(
                &server,
                Request::builder().uri(path).body(Body::empty())?,
                false,
            )
            .await;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let body: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(status, StatusCode::OK, "{body}");
            let items = body["items"].as_array().unwrap();
            assert_eq!(items.len(), 1);
            let item = &items[0];
            let (_, task, lane, missing) = expected
                .iter()
                .find(|(host, ..)| host == &item["hostSessionId"])
                .unwrap();
            assert!(!seen.contains(&item["hostSessionId"]));
            seen.push(item["hostSessionId"].clone());
            assert_eq!(item["laneRef"], hrc_store::canonical_lane(lane));
            assert!(item.get("identity").is_some());
            if *missing {
                assert_eq!(item["identity"], Value::Null);
                assert_eq!(item.get("kind"), Some(&Value::Null));
                assert_eq!(item.get("work"), Some(&Value::Null));
            } else {
                assert_eq!(
                    item["identity"],
                    json!({"kind":"project-task","agentId":"cody","projectId":"p","taskId":task})
                );
                assert_eq!(item["taskId"], *task);
            }
            cursor = body["nextCursor"].as_str().map(str::to_owned);
            assert_eq!(cursor.is_some(), page < 2);
        }
        assert_eq!(seen.len(), expected.len());
        Ok(())
    }
}
