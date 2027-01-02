//! Read-only receipt lookup by idempotency key (T-18593 Part 3, T-18607):
//! - `GET /v1/submissions/receipt?scopeRef&laneRef&key[&hostSessionId]`
//! - `GET /v1/seats/summon/receipt?key[&scopeRef]`
//!
//! Answers what a repeat of the same request would get (by T-18575's rules),
//! without taking the key, waiting on any gate, reopening an archived seat, or
//! mutating the store. An attempt still in flight answers `lookup: "found"`
//! with `settled: false`. A receipt for a seat on another node is read from its
//! home; an unreachable home or store error returns an error, never `miss`.
use crate::server::{
    ApiError, Shared, attached,
    federation::{self, request_headers, seat_forward::SummonFailure, transport_text},
    kernel,
    projection::db,
    resume,
    start::{self, ClaimLookup},
    turns::{
        self,
        early_steer::{self, StoredResolution},
    },
};
use axum::{
    Json,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use hrc_common::federation::FederationPeer;
use hrc_domain::summon::{CLAIM_KEY_PREFIX, RESUME_KEY_PREFIX};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::task::JoinSet;

pub const SUBMISSION_ROUTE: &str = "/v1/submissions/receipt";
pub const SUMMON_ROUTE: &str = "/v1/seats/summon/receipt";

pub const RECEIPT_LOOKUP_VALUES: &[&str] = &["miss", "found"];
pub const SUMMON_RECEIPT_KINDS: &[&str] = &["summon", "resume", "both"];

const HOME_NODE_HEADER: &str = "x-hrc-home-node";
const PEER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PEER_BYTES: usize = 4 * 1024 * 1024;

fn api_error_json(error: &ApiError) -> (StatusCode, Value) {
    let mut body = json!({"error":{"code":error.code,"message":error.message}});
    if let Some(detail) = &error.detail {
        body["error"]["detail"] = detail.clone();
    }
    (error.status, body)
}

fn required_query<'a>(
    query: &'a HashMap<String, String>,
    field: &'static str,
) -> Result<&'a str, ApiError> {
    query
        .get(field)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad(format!("{field} is required"), Some(json!({"field":field}))))
}

fn optional_nonempty_query<'a>(
    query: &'a HashMap<String, String>,
    field: &'static str,
) -> Result<Option<&'a str>, ApiError> {
    match query.get(field) {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(ApiError::bad(
                    format!("{field} must not be empty"),
                    Some(json!({"field":field})),
                ))
            } else {
                Ok(Some(trimmed))
            }
        }
    }
}

fn has_starting_op_or_runtime(server: &Shared, host: &str) -> Result<bool, ApiError> {
    let db = server.read()?;
    let starting_op = db::exists(
        &db.sqlite,
        "SELECT 1 FROM runtime_operations WHERE host_session_id=? AND status IN ('prepared','starting')",
        [host],
    )?;
    if starting_op {
        return Ok(true);
    }
    Ok(db::exists(
        &db.sqlite,
        "SELECT 1 FROM runtimes WHERE host_session_id=? AND status='starting'",
        [host],
    )?)
}

fn run_is_unsettled(server: &Shared, run: &db::Run) -> Result<bool, ApiError> {
    if db::terminal_run_status(&run.status) {
        return Ok(false);
    }
    if run.broker_submission_id.is_none() {
        return Ok(true);
    }
    let db = server.read()?;
    if let Some(op_id) = &run.operation_id {
        let starting = db::exists(
            &db.sqlite,
            "SELECT 1 FROM runtime_operations WHERE operation_id=? AND status IN ('prepared','starting')",
            [op_id],
        )?;
        if starting {
            return Ok(true);
        }
    }
    if let Some(rt_id) = &run.runtime_id {
        let starting = db::exists(
            &db.sqlite,
            "SELECT 1 FROM runtimes WHERE runtime_id=? AND status='starting'",
            [rt_id],
        )?;
        if starting {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `GET /v1/submissions/receipt?scopeRef&laneRef&key[&hostSessionId]`
///
/// Routed to the seat's home via `federation::routing` when `scopeRef` is
/// foreign, so this handler always reads the local store only.
pub fn submission(server: &Shared, query: &HashMap<String, String>) -> Result<Response, ApiError> {
    let scope = required_query(query, "scopeRef")?;
    let raw_lane = query
        .get("laneRef")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let bare_lane = hrc_store::storage_lane(raw_lane);
    if bare_lane.is_empty() || bare_lane.contains('/') {
        return Err(ApiError::bad(
            "laneRef must be a valid lane name",
            Some(json!({"field":"laneRef"})),
        ));
    }
    let key = required_query(query, "key")?;
    let host = optional_nonempty_query(query, "hostSessionId")?;

    let run_id = if let Some(host) = host {
        // Reject a hostSessionId that belongs to a different seat.
        if let Some(session) = server.read()?.session(host)? {
            let s_scope = session["scopeRef"].as_str().unwrap_or("");
            let s_lane = hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("main"));
            if s_scope != scope || s_lane != bare_lane {
                return Err(ApiError::domain(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("hostSessionId {host} does not belong to {scope}/lane:{bare_lane}"),
                    Some(json!({
                        "field": "hostSessionId",
                        "hostSessionId": host,
                        "scopeRef": scope,
                        "laneRef": hrc_store::canonical_lane(bare_lane),
                    })),
                ));
            }
        }
        early_steer::keyed_run(server, host, key)?
    } else {
        early_steer::keyed_run_on_seat(server, scope, bare_lane, key)?
    };

    let Some(run_id) = run_id else {
        return Ok(Json(json!({"lookup": "miss"})).into_response());
    };

    if let Some(stored) = early_steer::stored(server, &run_id)? {
        let door = stored.receipt["effectiveDoor"]
            .as_str()
            .unwrap_or("steer")
            .to_owned();
        let (settled, status, receipt) =
            match early_steer::resolve_stored(server, &door, &run_id, "accepted", stored)? {
                StoredResolution::Unsettled(receipt) => (false, StatusCode::ACCEPTED, receipt),
                StoredResolution::Error(status, body) => (true, status, body),
                StoredResolution::ApiError(error) => {
                    let (status, body) = api_error_json(&error);
                    (true, status, body)
                }
                StoredResolution::Body { body, report } => {
                    let (status, receipt) = turns::project_accepted(server, body, true, report)?;
                    (true, status, receipt)
                }
            };
        return Ok(Json(json!({
            "lookup": "found",
            "settled": settled,
            "httpStatus": status.as_u16(),
            "receipt": receipt,
        }))
        .into_response());
    }

    // No steer_admissions row (e.g. a keyed `/v1/turns` run or legacy keyed send).
    let base = turns::replay_body(server, &run_id)?;
    let settled = {
        let run = db::run(&server.read()?.sqlite, &run_id)?;
        !run.as_ref()
            .map(|r| run_is_unsettled(server, r))
            .transpose()?
            .unwrap_or(false)
    };
    let (status, receipt) = turns::project_accepted(server, base, true, None)?;
    Ok(Json(json!({
        "lookup": "found",
        "settled": settled,
        "httpStatus": status.as_u16(),
        "receipt": receipt,
    }))
    .into_response())
}

#[derive(Clone)]
struct SummonEntry {
    settled: bool,
    http_status: u16,
    receipt: Value,
}

impl SummonEntry {
    fn to_nested_json(&self) -> Value {
        json!({
            "settled": self.settled,
            "httpStatus": self.http_status,
            "receipt": self.receipt,
        })
    }
}

fn newest_runtime_id(server: &Shared, host: &str) -> Result<Option<String>, ApiError> {
    Ok(server
        .read()?
        .sqlite
        .query_row(
            "SELECT runtime_id FROM runtimes WHERE host_session_id=? ORDER BY created_at DESC, runtime_id DESC LIMIT 1",
            [host],
            |r| r.get(0),
        )
        .optional()
        .map_err(anyhow::Error::from)?)
}

fn lookup_plain_summon(server: &Shared, key: &str) -> Result<Option<SummonEntry>, ApiError> {
    let db_key = format!("{CLAIM_KEY_PREFIX}{key}");
    let found = {
        let db = server.read()?;
        start::lookup_claim(&db, &db_key, &db_key)?
    };
    let Some(found) = found else {
        return Ok(None);
    };
    match found {
        ClaimLookup::Superseded { error, .. } => {
            let (status, body) = kernel::summon_failure_response(SummonFailure::from(error));
            Ok(Some(SummonEntry {
                settled: true,
                http_status: status.as_u16(),
                receipt: body,
            }))
        }
        ClaimLookup::Active {
            claim,
            session,
            lane,
        } => {
            let host = &claim.successor_host_session_id;
            let scope = &claim.claimed_scope;
            let session_ref = format!("{scope}/lane:{lane}");
            let slot = start::slot_token(scope, &claim.base_scope);
            let identity = server.read()?.identity(scope, &lane)?;
            let mut claim_json = json!({
                "slot": slot,
                "scopeRef": scope,
                "sessionRef": session_ref,
                "hostSessionId": host,
                "idempotencyKey": db_key,
                "replayed": true,
            });
            if !identity.is_null() {
                claim_json["identity"] = identity;
            }
            let in_flight = start::is_starting(host) || has_starting_op_or_runtime(server, host)?;
            let rt_id = newest_runtime_id(server, host)?;
            if let Some(rt_id) = rt_id {
                let mut started =
                    start::with_identity(server, attached::start_response(server, &rt_id)?)?;
                started["claim"] = claim_json;
                let receipt = hrc_domain::summon::start_answer(started, None)
                    .map_err(|e| ApiError::from(anyhow::anyhow!("{}", e.message)))?;
                return Ok(Some(SummonEntry {
                    settled: !in_flight,
                    http_status: if in_flight {
                        StatusCode::ACCEPTED.as_u16()
                    } else {
                        StatusCode::OK.as_u16()
                    },
                    receipt,
                }));
            }
            let (settled, http_status, status_str) = if in_flight {
                (false, StatusCode::ACCEPTED.as_u16(), "starting")
            } else {
                (true, StatusCode::OK.as_u16(), "not_started")
            };
            let receipt = json!({
                "session_ref": session_ref,
                "host_session_id": host,
                "runtime_id": Value::Null,
                "status": status_str,
                "replayed": true,
                "hrc": {
                    "hostSessionId": host,
                    "status": session["status"],
                    "claim": claim_json,
                },
            });
            Ok(Some(SummonEntry {
                settled,
                http_status,
                receipt,
            }))
        }
    }
}

fn lookup_resume_summon(server: &Shared, key: &str) -> Result<Option<SummonEntry>, ApiError> {
    let raw_key = format!("{RESUME_KEY_PREFIX}{key}");
    let db_key = format!("{}{raw_key}", resume::RESUME_CLAIM_PREFIX);
    let found = {
        let db = server.read()?;
        start::lookup_claim(&db, &db_key, &raw_key)?
    };
    let Some(found) = found else {
        return Ok(None);
    };
    match found {
        ClaimLookup::Superseded { error, .. } => {
            let (status, body) = kernel::summon_failure_response(SummonFailure::from(error));
            Ok(Some(SummonEntry {
                settled: true,
                http_status: status.as_u16(),
                receipt: body,
            }))
        }
        ClaimLookup::Active { claim, lane, .. } => {
            let host = &claim.successor_host_session_id;
            let session_ref = format!("{}/lane:{lane}", claim.claimed_scope);
            let mut resumed = resume::response_body(server, host, true)?;
            let in_flight = kernel::is_resume_in_flight(key)
                || start::is_starting(host)
                || has_starting_op_or_runtime(server, host)?;

            // Resume with message: check the keyed `/v1/turns` run on the successor.
            if let Some(run_id) = early_steer::keyed_run(server, host, &raw_key)? {
                let base = turns::replay_body(server, &run_id)?;
                let run_unsettled = {
                    let run = db::run(&server.read()?.sqlite, &run_id)?;
                    run.as_ref()
                        .map(|r| run_is_unsettled(server, r))
                        .transpose()?
                        .unwrap_or(false)
                };
                let (_, runtime) = turns::project_accepted(server, base, true, None)?;
                if in_flight || run_unsettled {
                    let rt_id = runtime.get("runtimeId").cloned().unwrap_or(Value::Null);
                    resumed["runtime"] = runtime;
                    return Ok(Some(SummonEntry {
                        settled: false,
                        http_status: StatusCode::ACCEPTED.as_u16(),
                        receipt: json!({
                            "session_ref": session_ref,
                            "host_session_id": host,
                            "runtime_id": rt_id,
                            "status": "starting",
                            "replayed": true,
                            "hrc": resumed,
                        }),
                    }));
                }
                if runtime["status"] == "failed" || runtime["outcome"] == "failed" {
                    let failure = hrc_domain::summon::failed_resume_run(resumed, runtime);
                    let (status, body) = kernel::summon_failure_response(SummonFailure {
                        code: failure.code,
                        message: failure.message,
                        details: failure.details,
                    });
                    return Ok(Some(SummonEntry {
                        settled: true,
                        http_status: status.as_u16(),
                        receipt: body,
                    }));
                }
                let receipt =
                    hrc_domain::summon::resume_answer(&session_ref, host, true, resumed, runtime)
                        .map_err(|e| ApiError::from(anyhow::anyhow!("{}", e.message)))?;
                return Ok(Some(SummonEntry {
                    settled: true,
                    http_status: StatusCode::OK.as_u16(),
                    receipt,
                }));
            }

            // Promptless resume, in-flight before `/v1/turns`, or first turn freed its key.
            let rt_id = newest_runtime_id(server, host)?;
            if let Some(rt_id) = rt_id {
                let runtime =
                    start::with_identity(server, attached::start_response(server, &rt_id)?)?;
                if in_flight {
                    resumed["runtime"] = runtime;
                    return Ok(Some(SummonEntry {
                        settled: false,
                        http_status: StatusCode::ACCEPTED.as_u16(),
                        receipt: json!({
                            "session_ref": session_ref,
                            "host_session_id": host,
                            "runtime_id": rt_id,
                            "status": "starting",
                            "replayed": true,
                            "hrc": resumed,
                        }),
                    }));
                }
                let receipt =
                    hrc_domain::summon::resume_answer(&session_ref, host, true, resumed, runtime)
                        .map_err(|e| ApiError::from(anyhow::anyhow!("{}", e.message)))?;
                return Ok(Some(SummonEntry {
                    settled: true,
                    http_status: StatusCode::OK.as_u16(),
                    receipt,
                }));
            }

            let (settled, http_status, status_str) = if in_flight {
                (false, StatusCode::ACCEPTED.as_u16(), "starting")
            } else {
                (true, StatusCode::OK.as_u16(), "not_started")
            };
            Ok(Some(SummonEntry {
                settled,
                http_status,
                receipt: json!({
                    "session_ref": session_ref,
                    "host_session_id": host,
                    "runtime_id": Value::Null,
                    "status": status_str,
                    "replayed": true,
                    "hrc": resumed,
                }),
            }))
        }
    }
}

fn format_summon_lookup(plain: Option<SummonEntry>, resume: Option<SummonEntry>) -> Value {
    match (plain, resume) {
        (None, None) => json!({"lookup": "miss"}),
        (Some(entry), None) => json!({
            "lookup": "found",
            "kind": "summon",
            "settled": entry.settled,
            "httpStatus": entry.http_status,
            "receipt": entry.receipt,
        }),
        (None, Some(entry)) => json!({
            "lookup": "found",
            "kind": "resume",
            "settled": entry.settled,
            "httpStatus": entry.http_status,
            "receipt": entry.receipt,
        }),
        (Some(s), Some(r)) => json!({
            "lookup": "found",
            "kind": "both",
            "settled": s.settled && r.settled,
            "receipt": {
                "summon": s.to_nested_json(),
                "resume": r.to_nested_json(),
            },
        }),
    }
}

fn json_with_home(body: Value, home: Option<&str>) -> Response {
    let mut response = Json(body).into_response();
    if let Some(home) = home
        && let Ok(value) = HeaderValue::from_str(home)
    {
        response.headers_mut().insert(HOME_NODE_HEADER, value);
    }
    response
}

fn peer_unreachable(home: &str, detail: impl Into<String>) -> ApiError {
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "session_home_unreachable",
        format!("session home {home} is unreachable"),
        Some(json!({"homeNodeId": home, "detail": detail.into(), "retryable": true})),
    )
}

async fn query_peer_summon(
    server: &Shared,
    peer: &FederationPeer,
    key: &str,
) -> Result<Value, ApiError> {
    let home = &peer.node_id;
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("key", key)
        .finish();
    let path = format!("{SUMMON_ROUTE}?{query}");
    let url = reqwest::Url::parse(&peer.endpoint)
        .and_then(|u| u.join(&path))
        .map_err(|e| peer_unreachable(home, e.to_string()))?;
    let response = tokio::time::timeout(
        PEER_TIMEOUT,
        server
            .federation
            .http_client()
            .get(url)
            .header("authorization", format!("Bearer {}", peer.token))
            .headers(request_headers())
            .send(),
    )
    .await
    .map_err(|_| peer_unreachable(home, "The operation was aborted."))?
    .map_err(|e| peer_unreachable(home, transport_text(&e)))?;
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::OK);
    let bytes = response
        .bytes()
        .await
        .map_err(|e| peer_unreachable(home, transport_text(&e)))?;
    if bytes.len() > MAX_PEER_BYTES {
        return Err(ApiError::domain(
            StatusCode::BAD_GATEWAY,
            "session_home_malformed",
            format!("session home {home} returned an oversized receipt response"),
            Some(json!({"homeNodeId": home, "maxBytes": MAX_PEER_BYTES, "retryable": true})),
        ));
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| {
        ApiError::domain(
            StatusCode::BAD_GATEWAY,
            "session_home_malformed",
            format!("session home {home} returned a non-JSON body"),
            Some(json!({"homeNodeId": home, "status": status.as_u16()})),
        )
    })?;
    if body.is_object() && body["ok"] == false {
        let error = body.get("error").cloned().unwrap_or(Value::Null);
        if status == StatusCode::NOT_FOUND && error["code"] == "not_found" {
            return Err(ApiError::domain(
                StatusCode::CONFLICT,
                "peer_upgrade_required",
                format!("session home {home} does not serve summon receipt lookup yet"),
                Some(json!({"homeNodeId": home, "retryable": false})),
            ));
        }
        return Err(peer_unreachable(
            home,
            format!("peer refused with {}: {error}", status.as_u16()),
        ));
    }
    if !status.is_success() || !body["lookup"].is_string() {
        return Err(peer_unreachable(
            home,
            format!(
                "peer returned unexpected receipt response ({})",
                status.as_u16()
            ),
        ));
    }
    Ok(body)
}

fn parse_peer_entries(body: &Value) -> (Option<SummonEntry>, Option<SummonEntry>) {
    let parse_nested = |v: &Value| -> Option<SummonEntry> {
        Some(SummonEntry {
            settled: v["settled"].as_bool()?,
            http_status: v["httpStatus"].as_u64()? as u16,
            receipt: v["receipt"].clone(),
        })
    };
    if body["lookup"] != "found" {
        return (None, None);
    }
    match body["kind"].as_str() {
        Some("summon") => (
            Some(SummonEntry {
                settled: body["settled"].as_bool().unwrap_or(true),
                http_status: body["httpStatus"].as_u64().unwrap_or(200) as u16,
                receipt: body["receipt"].clone(),
            }),
            None,
        ),
        Some("resume") => (
            None,
            Some(SummonEntry {
                settled: body["settled"].as_bool().unwrap_or(true),
                http_status: body["httpStatus"].as_u64().unwrap_or(200) as u16,
                receipt: body["receipt"].clone(),
            }),
        ),
        Some("both") => (
            parse_nested(&body["receipt"]["summon"]),
            parse_nested(&body["receipt"]["resume"]),
        ),
        _ => (None, None),
    }
}

/// `GET /v1/seats/summon/receipt?key[&scopeRef]`
pub async fn summon(
    server: &Shared,
    query: &HashMap<String, String>,
    local_only: bool,
) -> Result<Response, ApiError> {
    let key = required_query(query, "key")?;
    let scope = optional_nonempty_query(query, "scopeRef")?;

    // If scopeRef is given on a local socket call, route to that scope's home
    // directly so an unrelated unreachable peer does not fail the read.
    if !local_only
        && let Some(scope) = scope
        && server.federation.configured()
    {
        if let Some(home) = federation::foreign_read_home(server, scope).await? {
            let peer = server.federation.peer(&home).ok_or_else(|| {
                peer_unreachable(&home, "home peer is not declared in federation.json")
            })?;
            let body = query_peer_summon(server, peer, key).await?;
            return Ok(json_with_home(body, Some(&home)));
        }
        let plain = lookup_plain_summon(server, key)?;
        let resume = lookup_resume_summon(server, key)?;
        if plain.is_some() || resume.is_some() {
            return Ok(json_with_home(format_summon_lookup(plain, resume), None));
        }
        if let Some(home) = federation::seat_forward::summon_home(server, scope, None).await? {
            let peer = server.federation.peer(&home).ok_or_else(|| {
                peer_unreachable(&home, "home peer is not declared in federation.json")
            })?;
            let body = query_peer_summon(server, peer, key).await?;
            return Ok(json_with_home(body, Some(&home)));
        }
        return Ok(json_with_home(json!({"lookup": "miss"}), None));
    }

    let plain = lookup_plain_summon(server, key)?;
    let resume = lookup_resume_summon(server, key)?;
    if plain.is_some() || resume.is_some() || local_only || !server.federation.configured() {
        return Ok(json_with_home(format_summon_lookup(plain, resume), None));
    }

    let peers = server.federation.config.peers.clone();
    if peers.is_empty() {
        return Ok(json_with_home(json!({"lookup": "miss"}), None));
    }

    let mut tasks = JoinSet::new();
    for peer in peers {
        let server = server.clone();
        let key = key.to_owned();
        tasks.spawn(async move {
            let node_id = peer.node_id.clone();
            let result = query_peer_summon(&server, &peer, &key).await;
            (node_id, result)
        });
    }

    let mut found_plain: Option<(String, SummonEntry)> = None;
    let mut found_resume: Option<(String, SummonEntry)> = None;
    let mut first_error: Option<ApiError> = None;

    while let Some(joined) = tasks.join_next().await {
        let (node_id, result) = joined.map_err(anyhow::Error::from)?;
        match result {
            Ok(body) => {
                let (p, r) = parse_peer_entries(&body);
                if let Some(entry) = p
                    && found_plain.is_none()
                {
                    found_plain = Some((node_id.clone(), entry));
                }
                if let Some(entry) = r
                    && found_resume.is_none()
                {
                    found_resume = Some((node_id, entry));
                }
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    if found_plain.is_some() || found_resume.is_some() {
        let home = found_plain
            .as_ref()
            .or(found_resume.as_ref())
            .map(|(node, _)| node.as_str());
        let body = format_summon_lookup(
            found_plain.as_ref().map(|(_, e)| e.clone()),
            found_resume.as_ref().map(|(_, e)| e.clone()),
        );
        return Ok(json_with_home(body, home));
    }

    if let Some(error) = first_error {
        return Err(error);
    }

    Ok(json_with_home(json!({"lookup": "miss"}), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{
        dispatch_inner,
        federation::peer_listener,
        turns::admission::tests::{binding, server, server_on_node},
    };
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
    };
    use rusqlite::params;

    async fn get_json(server: &Shared, uri: &str) -> (StatusCode, Value) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = dispatch_inner(server, req, false).await;
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn post_json(server: &Shared, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = dispatch_inner(server, req, false).await;
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn store_snapshot(server: &Shared) -> Vec<(String, i64)> {
        let db = server.read().unwrap();
        let tables = [
            "sessions",
            "continuities",
            "runtimes",
            "runs",
            "steer_admissions",
            "roster_claims",
            "hrc_events",
            "runtime_operations",
        ];
        tables
            .iter()
            .map(|t| {
                let count: i64 = db
                    .sqlite
                    .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                    .unwrap();
                ((*t).to_owned(), count)
            })
            .collect()
    }

    fn seed_submission_fixture(server: &Shared, scope: &str) -> anyhow::Result<(String, String)> {
        let now = hrc_store::timestamp();
        server.write(|db| -> anyhow::Result<_> {
            let s1 = db.create_session(scope, "main")?.0;
            let h1 = s1["hostSessionId"].as_str().unwrap().to_owned();
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at,controller_kind,active_invocation_id)
                 VALUES('rt-1',?,?, 'main',1,'headless','ready',1,?,?, 'harness-broker','inv-1')",
                params![h1, scope, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,broker_protocol,broker_driver,invocation_state,capabilities_json,spec_hash,start_request_hash,selected_profile_hash,spec_projection_json,created_at,updated_at,execution_format)
                 VALUES('inv-1','op-1','rt-1','harness-broker/0.2','stub','ready','{}','h','h','h','{}',?,?, 'format1')",
                params![now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO runs(run_id,host_session_id,runtime_id,scope_ref,lane_ref,generation,transport,status,accepted_at,updated_at,invocation_id,dispatch_idempotency_key,broker_submission_id)
                 VALUES('run-settled',?,'rt-1',?,'main',1,'headless','completed',?,?, 'inv-1','k-settled','sub-settled')",
                params![h1, scope, now, now],
            )?;
            let settled_body = json!({
                "runId": "run-settled",
                "hostSessionId": h1,
                "generation": 1,
                "runtimeId": "rt-1",
                "transport": "headless",
                "supportsInFlightInput": true,
                "startIdentity": {"kind": "broker", "invocationId": "inv-1"},
                "observation": {
                    "lifecycle": {"selector": {"runId": "run-settled", "runtimeId": "rt-1", "generation": 1}, "fromSeq": 1},
                    "broker": {"selector": {"invocationId": "inv-1", "runId": "run-settled", "runtimeId": "rt-1", "generation": 1}, "afterSeq": 0}
                },
                "submissionId": "sub-settled",
                "admission": "admitted",
                "stage": "accepted",
                "status": "accepted",
                "replayed": false,
                "executionFormat": "format1"
            });
            let settled_receipt = json!({
                "admission": "admitted",
                "responseStage": "admitted",
                "submissionId": "sub-settled",
                "runId": "run-settled",
                "hostSessionId": h1,
                "generation": 1,
                "runtimeId": "rt-1",
                "effectiveDoor": "steer",
                "replayed": false
            });
            db.sqlite.execute(
                "INSERT INTO steer_admissions(run_id,submission_id,invocation_id,runtime_id,owner_epoch,request_json,receipt_json,route_result_json)
                 VALUES('run-settled','sub-settled','inv-1','rt-1',?,?,?,?)",
                params![
                    server.started_at,
                    json!({"target": format!("{scope}/lane:main"), "body": "hi", "idempotencyKey": "k-settled"}).to_string(),
                    settled_receipt.to_string(),
                    json!({"body": settled_body, "doorReport": {"effectiveDoor": "steer"}}).to_string(),
                ],
            )?;
            db.sqlite.execute(
                "INSERT INTO runs(run_id,host_session_id,runtime_id,scope_ref,lane_ref,generation,transport,status,accepted_at,updated_at,invocation_id,dispatch_idempotency_key)
                 VALUES('run-indet',?,'rt-1',?,'main',1,'headless','accepted',?,?, 'inv-1','k-indet')",
                params![h1, scope, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO steer_admissions(run_id,submission_id,invocation_id,runtime_id,owner_epoch,request_json,receipt_json,route_result_json)
                 VALUES('run-indet','sub-indet','inv-1','rt-1',?,?,?,?)",
                params![
                    server.started_at,
                    json!({"target": format!("{scope}/lane:main"), "body": "drop", "idempotencyKey": "k-indet"}).to_string(),
                    json!({"admission":"admitted","responseStage":"admitted","submissionId":"sub-indet","runId":"run-indet","hostSessionId":h1,"generation":1,"runtimeId":"rt-1","effectiveDoor":"steer","replayed":false}).to_string(),
                    json!({"status":503,"error":{"code":"runtime_unavailable","message":"broker timed out","detail":{"reason":"timeout"}}}).to_string(),
                ],
            )?;
            db.sqlite.execute(
                "INSERT INTO runs(run_id,host_session_id,runtime_id,scope_ref,lane_ref,generation,transport,status,accepted_at,updated_at,invocation_id,dispatch_idempotency_key)
                 VALUES('run-inflight',?,'rt-1',?,'main',1,'headless','accepted',?,?, 'inv-1','k-inflight')",
                params![h1, scope, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO steer_admissions(run_id,submission_id,invocation_id,runtime_id,owner_epoch,request_json,receipt_json,route_result_json)
                 VALUES('run-inflight','sub-inflight','inv-1','rt-1',?,?,?,NULL)",
                params![
                    server.started_at,
                    json!({"target": format!("{scope}/lane:main"), "body": "pending", "idempotencyKey": "k-inflight"}).to_string(),
                    json!({"admission":"admitted","responseStage":"admitted","submissionId":"sub-inflight","runId":"run-inflight","hostSessionId":h1,"generation":1,"runtimeId":"rt-1","effectiveDoor":"enqueue","replayed":false}).to_string(),
                ],
            )?;
            let h2 = "hsid-gen2".to_owned();
            db.sqlite.execute(
                "UPDATE sessions SET status='archived' WHERE host_session_id=?",
                [&h1],
            )?;
            db.sqlite.execute(
                "INSERT INTO sessions(host_session_id,scope_ref,lane_ref,generation,status,created_at,updated_at)
                 VALUES(?,?,'main',2,'archived',?,?)",
                params![h2, scope, now, now],
            )?;
            db.sqlite.execute(
                "UPDATE continuities SET active_host_session_id=? WHERE scope_ref=? AND lane_ref='main'",
                params![h2, scope],
            )?;
            Ok((h1, h2))
        })
    }

    /// Behavior test: submission receipt lookup returns the exact same answer
    /// as a repeat for settled, error/indeterminate, unsettled, fenced,
    /// unfenced, archived, and missing keys, without mutating the store.
    #[tokio::test]
    async fn submission_receipt_matches_repeat_and_mutates_nothing() -> anyhow::Result<()> {
        let (_scratch, server) = server("off", false)?;
        let scope = "agent:neon:project:hrc-runtime:task:T-18607";
        let (h1, h2) = seed_submission_fixture(&server, scope)?;

        let before = store_snapshot(&server);

        // Miss
        let (st, miss) = get_json(
            &server,
            &format!("{SUBMISSION_ROUTE}?scopeRef={scope}&laneRef=lane:main&key=k-missing"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(miss, json!({"lookup": "miss"}));

        // Unfenced lookup finds settled steer even on archived seat (gen 1)
        let (st, lookup_settled) = get_json(
            &server,
            &format!("{SUBMISSION_ROUTE}?scopeRef={scope}&laneRef=main&key=k-settled"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(lookup_settled["lookup"], "found");
        assert_eq!(lookup_settled["settled"], true);
        assert_eq!(lookup_settled["httpStatus"], 200);
        assert_eq!(lookup_settled["receipt"]["runId"], "run-settled");
        assert_eq!(lookup_settled["receipt"]["replayed"], true);
        assert_eq!(lookup_settled["receipt"]["outcome"], "completed");

        // Fenced lookup on gen 1 finds it; fenced lookup on gen 2 misses!
        let (st, fenced_hit) = get_json(
            &server,
            &format!(
                "{SUBMISSION_ROUTE}?scopeRef={scope}&laneRef=main&key=k-settled&hostSessionId={h1}"
            ),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(fenced_hit, lookup_settled);

        let (st, fenced_miss) = get_json(
            &server,
            &format!(
                "{SUBMISSION_ROUTE}?scopeRef={scope}&laneRef=main&key=k-settled&hostSessionId={h2}"
            ),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(fenced_miss, json!({"lookup": "miss"}));

        // Unsettled in-flight enqueue answers immediately without waiting
        let (st, inflight) = get_json(
            &server,
            &format!("{SUBMISSION_ROUTE}?scopeRef={scope}&laneRef=main&key=k-inflight"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(inflight["lookup"], "found");
        assert_eq!(inflight["settled"], false);
        assert_eq!(inflight["httpStatus"], 202);
        assert_eq!(inflight["receipt"]["runId"], "run-inflight");
        assert_eq!(inflight["receipt"]["effectiveDoor"], "enqueue");
        assert_eq!(inflight["receipt"]["replayed"], true);

        // Indeterminate error lookup
        let (st, indet) = get_json(
            &server,
            &format!("{SUBMISSION_ROUTE}?scopeRef={scope}&laneRef=main&key=k-indet"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(indet["lookup"], "found");
        assert_eq!(indet["settled"], true);
        assert_eq!(indet["httpStatus"], 503);
        assert_eq!(indet["receipt"]["error"]["code"], "runtime_unavailable");
        assert_eq!(
            indet["receipt"]["error"]["detail"]["reason"],
            early_steer::INDETERMINATE
        );

        // Store did not change after all those lookups!
        assert_eq!(store_snapshot(&server), before);

        // Now compare lookup directly against real repeat POSTs!
        let (rep_st, rep_body) = post_json(
            &server,
            "/v1/submissions/steer",
            json!({
                "target": format!("{scope}/lane:main"),
                "body": "repeat",
                "origin": {"principalRef": "agent:neon"},
                "idempotencyKey": "k-settled",
            }),
        )
        .await;
        assert_eq!(
            rep_st.as_u16(),
            lookup_settled["httpStatus"].as_u64().unwrap() as u16
        );
        assert_eq!(rep_body, lookup_settled["receipt"]);

        let (rep_indet_st, rep_indet_body) = post_json(
            &server,
            "/v1/submissions/steer",
            json!({
                "target": format!("{scope}/lane:main"),
                "body": "repeat",
                "origin": {"principalRef": "agent:neon"},
                "idempotencyKey": "k-indet",
            }),
        )
        .await;
        assert_eq!(
            rep_indet_st.as_u16(),
            indet["httpStatus"].as_u64().unwrap() as u16
        );
        assert_eq!(rep_indet_body, indet["receipt"]);

        Ok(())
    }

    /// Behavior test: summon receipt lookup handles plain, resume, shared key
    /// (both named), unsettled, superseded/archived, and missing keys, and
    /// answers identically on socket and peer listener without mutating store.
    #[tokio::test]
    async fn summon_receipt_handles_plain_resume_both_unsettled_and_superseded()
    -> anyhow::Result<()> {
        let (_scratch, server) = server_on_node("fixture-node")?;
        let scope = "agent:neon:project:hrc-runtime:task:T-18607-sum";
        let now = hrc_store::timestamp();
        let (h_plain, h_resume) = server.write(|db| -> anyhow::Result<_> {
            let s1 = db.create_session(scope, "main")?.0;
            let h1 = s1["hostSessionId"].as_str().unwrap().to_owned();
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-plain',?,?, 'main',1,'headless','ready',1,?,?)",
                params![h1, scope, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO roster_claims(idempotency_key,request_hash,base_scope,claimed_scope,successor_host_session_id,created_at)
                 VALUES('hrc-kernel-summon-req-shared','hash-plain',?,?,?,?)",
                params![scope, scope, h1, now],
            )?;

            let scope2 = "agent:neon:project:hrc-runtime:task:T-18607-res";
            let s2 = db.create_session(scope2, "main")?.0;
            let h2 = s2["hostSessionId"].as_str().unwrap().to_owned();
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-res',?,?, 'main',1,'headless','ready',1,?,?)",
                params![h2, scope2, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO roster_claims(idempotency_key,request_hash,base_scope,claimed_scope,successor_host_session_id,created_at)
                 VALUES('hrc-resume-continuation:hrc-kernel-summon-resume-req-shared','hash-res',?,?,?,?)",
                params![scope2, scope2, h2, now],
            )?;

            // Unsettled starting summon
            let scope3 = "agent:neon:project:hrc-runtime:task:T-18607-start";
            let s3 = db.create_session(scope3, "main")?.0;
            let h3 = s3["hostSessionId"].as_str().unwrap().to_owned();
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-starting',?,?, 'main',1,'headless','starting',1,?,?)",
                params![h3, scope3, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO roster_claims(idempotency_key,request_hash,base_scope,claimed_scope,successor_host_session_id,created_at)
                 VALUES('hrc-kernel-summon-req-starting','hash-start',?,?,?,?)",
                params![scope3, scope3, h3, now],
            )?;

            // Archived / superseded resume
            let scope4 = "agent:neon:project:hrc-runtime:task:T-18607-arch";
            let s4 = db.create_session(scope4, "main")?.0;
            let h4 = s4["hostSessionId"].as_str().unwrap().to_owned();
            db.sqlite.execute(
                "UPDATE sessions SET status='archived' WHERE host_session_id=?",
                [&h4],
            )?;
            db.sqlite.execute(
                "INSERT INTO roster_claims(idempotency_key,request_hash,base_scope,claimed_scope,successor_host_session_id,created_at)
                 VALUES('hrc-resume-continuation:hrc-kernel-summon-resume-req-arch','hash-arch',?,?,?,?)",
                params![scope4, scope4, h4, now],
            )?;

            Ok((h1, h2))
        })?;

        let before = store_snapshot(&server);

        // Miss
        let (st, miss) = get_json(&server, &format!("{SUMMON_ROUTE}?key=req-none")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(miss, json!({"lookup": "miss"}));

        // Both plain and resume share req-shared: both returned, each named
        let (st, both) = get_json(&server, &format!("{SUMMON_ROUTE}?key=req-shared")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(both["lookup"], "found");
        assert_eq!(both["kind"], "both");
        assert_eq!(both["settled"], true);
        assert_eq!(both["receipt"]["summon"]["settled"], true);
        assert_eq!(both["receipt"]["summon"]["httpStatus"], 200);
        assert_eq!(
            both["receipt"]["summon"]["receipt"]["host_session_id"],
            h_plain
        );
        assert_eq!(
            both["receipt"]["summon"]["receipt"]["runtime_id"],
            "rt-plain"
        );
        assert_eq!(both["receipt"]["summon"]["receipt"]["replayed"], true);
        assert_eq!(both["receipt"]["resume"]["settled"], true);
        assert_eq!(both["receipt"]["resume"]["httpStatus"], 200);
        assert_eq!(
            both["receipt"]["resume"]["receipt"]["host_session_id"],
            h_resume
        );
        assert_eq!(both["receipt"]["resume"]["receipt"]["runtime_id"], "rt-res");
        assert_eq!(both["receipt"]["resume"]["receipt"]["replayed"], true);

        // Peer listener returns identical JSON
        let peer_req = Request::builder()
            .uri(format!("{SUMMON_ROUTE}?key=req-shared"))
            .body(Body::empty())?;
        let peer_resp = peer_listener::route_for_test(&server, "other", peer_req).await;
        assert_eq!(peer_resp.status(), StatusCode::OK);
        let peer_body: Value =
            serde_json::from_slice(&to_bytes(peer_resp.into_body(), usize::MAX).await?)?;
        assert_eq!(peer_body, both);

        // Unsettled starting summon
        let (st, starting) = get_json(&server, &format!("{SUMMON_ROUTE}?key=req-starting")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(starting["lookup"], "found");
        assert_eq!(starting["kind"], "summon");
        assert_eq!(starting["settled"], false);
        assert_eq!(starting["httpStatus"], 202);
        assert_eq!(starting["receipt"]["runtime_id"], "rt-starting");
        assert_eq!(starting["receipt"]["status"], "starting");

        // Superseded / archived resume returns roster_claim_superseded (409)
        let (st, arch) = get_json(&server, &format!("{SUMMON_ROUTE}?key=req-arch")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(arch["lookup"], "found");
        assert_eq!(arch["kind"], "resume");
        assert_eq!(arch["settled"], true);
        assert_eq!(arch["httpStatus"], 409);
        assert_eq!(arch["receipt"]["error"]["code"], "roster_claim_superseded");

        // Store completely unchanged
        assert_eq!(store_snapshot(&server), before);
        Ok(())
    }

    /// Foreign home unreachable must return an error, never `miss`.
    #[tokio::test]
    async fn foreign_unreachable_home_returns_error_never_miss() -> anyhow::Result<()> {
        let (_scratch, server) = server("off", true)?;
        let remote = "agent:neon:project:hrc-runtime:task:remote-receipt";
        binding(&server, remote, "missing-peer", false)?;

        let (st, body) = get_json(
            &server,
            &format!("{SUBMISSION_ROUTE}?scopeRef={remote}&laneRef=main&key=k1"),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "session_home_unreachable");

        let (st, body) = get_json(
            &server,
            &format!("{SUMMON_ROUTE}?key=req-1&scopeRef={remote}"),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "session_home_unreachable");
        Ok(())
    }
}
