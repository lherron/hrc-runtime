//! Canonical projected seat record and its three routes (T-18593 Part 1):
//! - `GET /v1/seats/get?scopeRef&laneRef`
//! - `POST /v1/seats/read`
//! - `GET /v1/seats/page?cursor&limit`
//!
//! Served identically on the Unix socket and the peer listener; always answers
//! for this node only and never forwards.
use super::{
    ApiError, Server, broker, compile, control, controller, federation, input, lease, participants,
    revival, self_restart, surfaces, turns,
};
use crate::server::projection::db;
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use hrc_store::{
    Store, attention, canonical_lane, counts_as_activity, derive_identity,
    presentation::{hrcpty_info, tmux_info},
    preview,
    semantic::{self, TURN_ENDED_RAW_KINDS},
    status::{
        self, ClassifiedRuntimeStatus, classify_runtime_status, classify_session_state,
        is_live_runtime_state,
    },
    storage_lane,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const ROUTE_GET: &str = "/v1/seats/get";
pub const ROUTE_READ: &str = "/v1/seats/read";
pub const ROUTE_PAGE: &str = "/v1/seats/page";
pub const MAX_BATCH: usize = 200;

/// Single-seat GET handler.
pub fn get(server: &Server, query: &HashMap<String, String>) -> Result<Response, ApiError> {
    let scope = query
        .get("scopeRef")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad("scopeRef is required", Some(json!({"field":"scopeRef"}))))?;
    let raw_lane = query
        .get("laneRef")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let bare = storage_lane(raw_lane);
    if bare.is_empty() || bare.contains('/') {
        return Err(ApiError::bad(
            "laneRef must be a valid lane name",
            Some(json!({"field":"laneRef"})),
        ));
    }
    let canon_lane = canonical_lane(bare);
    let db = server.read()?;
    let now = Utc::now();
    let (node_id, ledger_incarnation_id, head_hrc_seq) = snapshot_header(server, &db)?;
    let Some(stored_lane) = resolve_stored_lane(&db, &node_id, scope, bare)? else {
        return Err(ApiError::domain(
            StatusCode::NOT_FOUND,
            "unknown_seat",
            "unknown seat",
            Some(json!({"scopeRef": scope, "laneRef": canon_lane})),
        ));
    };
    let seat = project_seat(server, &db, &node_id, scope, &stored_lane, now)?;
    Ok(Json(json!({
        "nodeId": node_id,
        "ledgerIncarnationId": ledger_incarnation_id,
        "headHrcSeq": head_hrc_seq,
        "seat": seat,
    }))
    .into_response())
}

/// Batched seat POST handler (at most 200 selectors).
pub fn read(server: &Server, body: &[u8]) -> Result<Response, ApiError> {
    let value = super::parse_read_body(body, &["seats"])?;
    let raw_seats = value
        .get("seats")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad("seats must be an array", Some(json!({"field":"seats"}))))?;
    if raw_seats.len() > MAX_BATCH {
        return Err(ApiError::bad(
            format!("seats must contain at most {MAX_BATCH} entries"),
            Some(json!({"field":"seats","max":MAX_BATCH})),
        ));
    }
    let mut requests = Vec::with_capacity(raw_seats.len());
    let mut seen = BTreeSet::new();
    for entry in raw_seats {
        let Some(obj) = entry.as_object() else {
            return Err(ApiError::bad(
                "each seat selector must be an object",
                Some(json!({"field":"seats"})),
            ));
        };
        let scope = obj
            .get("scopeRef")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::bad(
                    "seat selector scopeRef must be a nonempty string",
                    Some(json!({"field":"scopeRef"})),
                )
            })?;
        let lane = match obj.get("laneRef") {
            None | Some(Value::Null) => "main",
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() { "main" } else { trimmed }
            }
            Some(_) => {
                return Err(ApiError::bad(
                    "seat selector laneRef must be a string",
                    Some(json!({"field":"laneRef"})),
                ));
            }
        };
        let bare = storage_lane(lane);
        if bare.is_empty() || bare.contains('/') {
            return Err(ApiError::bad(
                "seat selector laneRef must be a valid lane name",
                Some(json!({"field":"laneRef"})),
            ));
        }
        let canon = canonical_lane(bare);
        if seen.insert((scope.to_owned(), canon.clone())) {
            requests.push((scope.to_owned(), bare.to_owned(), canon));
        }
    }
    let db = server.read()?;
    let now = Utc::now();
    let (node_id, ledger_incarnation_id, head_hrc_seq) = snapshot_header(server, &db)?;
    let mut seats = Vec::new();
    let mut missing = Vec::new();
    for (scope, bare, canon) in requests {
        match resolve_stored_lane(&db, &node_id, &scope, &bare)? {
            Some(stored_lane) => {
                seats.push(project_seat(
                    server,
                    &db,
                    &node_id,
                    &scope,
                    &stored_lane,
                    now,
                )?);
            }
            None => missing.push(json!({"scopeRef": scope, "laneRef": canon})),
        }
    }
    Ok(Json(json!({
        "nodeId": node_id,
        "ledgerIncarnationId": ledger_incarnation_id,
        "headHrcSeq": head_hrc_seq,
        "seats": seats,
        "missing": missing,
    }))
    .into_response())
}

/// Paginated working-set GET handler (live runtime or activity in last 24h).
pub fn page(server: &Server, query: &HashMap<String, String>) -> Result<Response, ApiError> {
    let limit = match query
        .get("limit")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        None => MAX_BATCH,
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=MAX_BATCH).contains(n))
            .ok_or_else(|| {
                ApiError::bad(
                    format!("limit must be an integer between 1 and {MAX_BATCH}"),
                    Some(json!({"field":"limit","value":raw})),
                )
            })?,
    };
    let after = match query
        .get("cursor")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => Some(decode_cursor(raw)?),
    };
    let db = server.read()?;
    let now = Utc::now();
    let cutoff_dt = now - Duration::hours(24);
    let cutoff = cutoff_dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let (node_id, ledger_incarnation_id, head_hrc_seq) = snapshot_header(server, &db)?;
    let candidates = working_set_candidates(&db, &node_id, &cutoff, after.as_ref())?;
    let mut seats = Vec::with_capacity(limit.min(candidates.len()));
    let mut last_key: Option<(String, String)> = None;
    let mut has_more = false;
    for (scope, stored_lane) in candidates {
        let seat = project_seat(server, &db, &node_id, &scope, &stored_lane, now)?;
        let has_live_runtime = !seat["activeRuntimeId"].is_null()
            || seat["runtimes"].as_array().is_some_and(|rows| {
                rows.iter().any(|r| {
                    r["runtimeState"]
                        .as_str()
                        .is_some_and(is_live_runtime_state)
                })
            });
        let recent_activity = seat["lastActivityAt"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at.with_timezone(&Utc) >= cutoff_dt);
        if !has_live_runtime && !recent_activity {
            continue;
        }
        if seats.len() == limit {
            has_more = true;
            break;
        }
        last_key = Some((scope, stored_lane));
        seats.push(seat);
    }
    let next_cursor = if has_more {
        last_key.map(|(scope, lane)| encode_cursor(&scope, &lane))
    } else {
        None
    };
    Ok(Json(json!({
        "nodeId": node_id,
        "ledgerIncarnationId": ledger_incarnation_id,
        "headHrcSeq": head_hrc_seq,
        "seats": seats,
        "nextCursor": next_cursor,
    }))
    .into_response())
}

fn snapshot_header(server: &Server, db: &Store) -> Result<(String, String, i64), ApiError> {
    Ok((
        server.federation.node_id().to_owned(),
        db.ledger_incarnation()?,
        db.allocated_hrc_seq()?,
    ))
}

fn encode_cursor(scope: &str, lane: &str) -> String {
    URL_SAFE_NO_PAD.encode(json!([scope, lane]).to_string())
}

fn decode_cursor(raw: &str) -> Result<(String, String), ApiError> {
    let invalid = || ApiError::bad("invalid cursor", Some(json!({"field":"cursor"})));
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| invalid())?;
    let (scope, lane): (String, String) = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if scope.is_empty() || lane.is_empty() {
        return Err(invalid());
    }
    Ok((scope, lane))
}

/// The placement rule of all three routes: this node doesn't answer for a seat
/// that is retired here or whose home is another node.
fn answers_for(db: &Store, node_id: &str, scope: &str) -> bool {
    federation::ledger_row(&db.sqlite, scope)
        .is_none_or(|place| place.state != "retired" && place.binding.home == node_id)
}

/// Resolve bare lane first, falling back to legacy literal `lane:<bare>` rows.
/// `None` when this node has no such seat or doesn't answer for it.
fn resolve_stored_lane(
    db: &Store,
    node_id: &str,
    scope: &str,
    bare: &str,
) -> Result<Option<String>, ApiError> {
    if !answers_for(db, node_id, scope) {
        return Ok(None);
    }
    if db.continuity_session(scope, bare)?.is_some() {
        return Ok(Some(bare.to_owned()));
    }
    let legacy = format!("lane:{bare}");
    if db.continuity_session(scope, &legacy)?.is_some() {
        return Ok(Some(legacy));
    }
    Ok(None)
}

/// Indexed working-set superset ordered by `(scope_ref, lane_ref)`.
/// Excludes `app:%` scopes and scopes this node doesn't answer for.
fn working_set_candidates(
    db: &Store,
    node_id: &str,
    cutoff: &str,
    after: Option<&(String, String)>,
) -> Result<Vec<(String, String)>, ApiError> {
    let sql = format!(
        "WITH recent_hosts(host_session_id) AS (
            SELECT host_session_id FROM sessions INDEXED BY idx_sessions_created_at WHERE created_at >= ?1
            UNION
            SELECT host_session_id FROM session_index INDEXED BY idx_session_index_page WHERE last_activity_at >= ?1
            UNION
            SELECT host_session_id FROM runtimes WHERE {}
         )
         SELECT c.scope_ref, c.lane_ref
         FROM recent_hosts h
         JOIN continuities c ON c.active_host_session_id = h.host_session_id
         WHERE c.scope_ref NOT LIKE 'app:%'
         ORDER BY c.scope_ref ASC, c.lane_ref ASC",
        status::available_sql()
    );
    let mut stmt = db.sqlite.prepare(&sql).map_err(anyhow::Error::from)?;
    let rows = stmt
        .query_map([cutoff], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(anyhow::Error::from)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(anyhow::Error::from)?;
    // Deduplicate logical lanes (prefer bare spelling over legacy `lane:` prefix).
    let mut deduped: BTreeMap<(String, String), String> = BTreeMap::new();
    for (scope, lane) in rows {
        if !answers_for(db, node_id, &scope) {
            continue;
        }
        let canon = canonical_lane(&lane);
        let key = (scope, canon);
        deduped
            .entry(key)
            .and_modify(|existing| {
                if existing.starts_with("lane:") && !lane.starts_with("lane:") {
                    *existing = lane.clone();
                }
            })
            .or_insert(lane);
    }
    let mut out: Vec<(String, String)> = deduped
        .into_iter()
        .map(|((scope, _), stored_lane)| (scope, stored_lane))
        .collect();
    out.sort_unstable();
    if let Some((after_scope, after_lane)) = after {
        out.retain(|(s, l)| (s.as_str(), l.as_str()) > (after_scope.as_str(), after_lane.as_str()));
    }
    Ok(out)
}

struct SessionFacts {
    disposition: Option<String>,
    disposition_at: Option<String>,
    participant_held: bool,
    effective_status: String,
    execution_mode: String,
    index_last_activity: String,
    has_run: bool,
    has_resumable_continuation: bool,
}

fn load_session_facts(
    db: &Store,
    node_id: &str,
    scope: &str,
    stored_lane: &str,
    bare: &str,
    host: &str,
    session: &Value,
) -> Result<SessionFacts, ApiError> {
    let (disposition, disposition_at, participant_held) = db
        .sqlite
        .query_row(
            "SELECT disposition, disposition_at, state='held' FROM participant_address_reservations WHERE scope_ref=? AND lane_ref=?",
            params![scope, bare],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()
        .map_err(anyhow::Error::from)?
        .unwrap_or((None, None, false));

    let (effective_status, execution_mode, index_last_activity) = db
        .sqlite
        .query_row(
            "SELECT effective_status, execution_mode, last_activity_at FROM session_index WHERE host_session_id=?",
            [host],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(anyhow::Error::from)?
        .unwrap_or_else(|| {
            (
                "inactive".to_owned(),
                "nonInteractive".to_owned(),
                session["updatedAt"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        });

    let has_run = db.seat_has_run(scope, stored_lane)?;
    let reuse_disabled = revival::reuse_disabled(&db.sqlite, host)?;
    let may_start = !participant_held
        && answers_for(db, node_id, scope)
        && db.participant_registration_by_scope(scope)?.is_none();
    let has_resumable_continuation = may_start
        && !reuse_disabled
        && compile::usable_conversation(&session["continuation"]).is_some();

    Ok(SessionFacts {
        disposition,
        disposition_at,
        participant_held,
        effective_status,
        execution_mode,
        index_last_activity,
        has_run,
        has_resumable_continuation,
    })
}

/// Project one canonical seat record inside the caller's read snapshot.
pub(crate) fn project_seat(
    server: &Server,
    db: &Store,
    node_id: &str,
    scope: &str,
    stored_lane: &str,
    now: DateTime<Utc>,
) -> Result<Value, ApiError> {
    let session = db
        .continuity_session(scope, stored_lane)?
        .ok_or_else(|| anyhow::anyhow!("continuity disappeared during snapshot read"))?;
    let host = session["hostSessionId"].as_str().unwrap_or_default();
    let generation = session["generation"].as_i64().unwrap_or_default();
    let bare = storage_lane(stored_lane);
    let canon_lane = canonical_lane(bare);
    let session_ref = format!("{scope}/lane:{bare}");
    let cutoff = (now - Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    let identity = db.optional_identity(scope, stored_lane)?;
    let (agent_ref, project_ref, task_id) = identity_refs(scope, identity.as_ref());
    let metadata = db.metadata(scope, stored_lane)?["metadata"].clone();
    let title = metadata
        .get("title")
        .filter(|v| v.is_string())
        .cloned()
        .unwrap_or(Value::Null);
    let seat_state = db.seat_state(scope, stored_lane)?;
    let SessionFacts {
        disposition,
        disposition_at,
        participant_held,
        effective_status,
        execution_mode,
        index_last_activity,
        has_run,
        has_resumable_continuation,
    } = load_session_facts(db, node_id, scope, stored_lane, bare, host, &session)?;

    // Load all runtimes in this generation or in the 24h/live window.
    let seat_runtimes = load_seat_runtimes(db, scope, bare, host, &cutoff)?;
    let current_gen_runtimes: Vec<&Value> = seat_runtimes
        .iter()
        .filter(|r| {
            r["hostSessionId"].as_str() == Some(host)
                && r["generation"].as_i64() == Some(generation)
        })
        .collect();
    let live_rt = current_gen_runtimes
        .iter()
        .rev()
        .copied()
        .find(|r| is_live_runtime_state(classify_and_log(r).runtime_state));
    let state_source = live_rt.or_else(|| current_gen_runtimes.last().copied());
    let (runtime_state, runtime_end_reason) = match state_source {
        Some(r) => {
            let c = classify_and_log(r);
            (c.runtime_state, c.runtime_end_reason)
        }
        None => ("none", None),
    };

    let raw_session_status = session["status"].as_str().unwrap_or("archived");
    let session_state = classify_session_state(raw_session_status);
    let mobile = mobile_status(
        raw_session_status,
        live_rt.and_then(|r| r["status"].as_str()),
    );

    // Event-derived fields for the current generation (walking back from newest).
    let newest_raw = newest_raw_event(db, host, generation)?;
    let last_hrc_seq = newest_raw
        .as_ref()
        .and_then(|e| e["hrcSeq"].as_i64())
        .unwrap_or(0);
    let (latest_event, attention_val) =
        project_display_event(db, newest_raw.as_ref(), live_rt.is_some())?;
    let (as_of_hrc_seq, semantic_activity_at) = newest_semantic_position(db, host, generation)?;
    let last_activity_at = semantic_activity_at
        .or_else(|| (!index_last_activity.is_empty()).then_some(index_last_activity))
        .or_else(|| {
            live_rt
                .and_then(|r| r["lastActivityAt"].as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| session["createdAt"].as_str().map(str::to_owned));

    let last_turn = project_last_turn(db, host, generation)?;
    let last_turn_at = last_turn
        .as_ref()
        .and_then(|t| t["endedAt"].as_str())
        .map(str::to_owned);
    let last_turn_seq = last_turn
        .as_ref()
        .and_then(|t| t["hrcSeq"].as_i64())
        .unwrap_or(0);
    let active_turn =
        project_active_turn(db, host, generation, live_rt, runtime_state, last_turn_seq)?;
    let last_message = project_last_message(db, host, generation, as_of_hrc_seq)?;
    let context_reading = project_settled_context(db, host, generation, None, last_turn.as_ref())?;

    let window_until = if live_rt.is_some() {
        Value::Null
    } else {
        last_activity_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|at| {
                (at.with_timezone(&Utc) + Duration::hours(24))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                    .into()
            })
            .unwrap_or(Value::Null)
    };

    let handoff = db
        .seat_record_handoff(scope, stored_lane, now)?
        .unwrap_or(Value::Null);
    let armed_restart = self_restart::armed_restart_for_host(server, host).unwrap_or(Value::Null);
    let open_asks = db
        .open_asks_annotation(scope, stored_lane)?
        .unwrap_or(Value::Null);

    let live_rt_db = live_rt.map(db::rt_record);
    let capabilities = project_capabilities(
        server,
        db,
        node_id,
        &session,
        stored_lane,
        live_rt_db.as_ref(),
    )?;

    let included_runtimes: Vec<Value> = seat_runtimes
        .iter()
        .filter(|r| {
            is_live_runtime_state(classify_and_log(r).runtime_state)
                || runtime_activity_time(r).is_some_and(|at| at >= cutoff.as_str())
        })
        .map(|r| {
            project_embedded_runtime(
                db,
                node_id,
                &session_ref,
                &agent_ref,
                &project_ref,
                identity.as_ref(),
                &title,
                &metadata,
                r,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let generations = project_generations(db, &session, &included_runtimes)?;

    Ok(assemble_seat_record(SeatFields {
        scope,
        canon_lane: &canon_lane,
        session_ref: &session_ref,
        node_id,
        agent_ref,
        project_ref,
        task_id,
        identity,
        seat_state: &seat_state,
        title,
        metadata,
        session: &session,
        host,
        generation,
        has_run,
        has_resumable_continuation,
        session_state,
        raw_session_status,
        runtime_state,
        runtime_end_reason,
        capabilities,
        window_until,
        live_rt,
        execution_mode,
        effective_status,
        mobile,
        active_turn,
        last_turn,
        last_message,
        context_reading,
        last_turn_at,
        last_activity_at,
        disposition,
        disposition_at,
        participant_held,
        attention: attention_val,
        handoff,
        armed_restart,
        open_asks,
        as_of_hrc_seq,
        last_hrc_seq,
        latest_event,
        runtimes: included_runtimes,
        generations,
    }))
}

struct SeatFields<'a> {
    scope: &'a str,
    canon_lane: &'a str,
    session_ref: &'a str,
    node_id: &'a str,
    agent_ref: Value,
    project_ref: Value,
    task_id: Value,
    identity: Option<Value>,
    seat_state: &'a Value,
    title: Value,
    metadata: Value,
    session: &'a Value,
    host: &'a str,
    generation: i64,
    has_run: bool,
    has_resumable_continuation: bool,
    session_state: &'static str,
    raw_session_status: &'a str,
    runtime_state: &'static str,
    runtime_end_reason: Option<&'static str>,
    capabilities: Value,
    window_until: Value,
    live_rt: Option<&'a Value>,
    execution_mode: String,
    effective_status: String,
    mobile: &'static str,
    active_turn: Option<Value>,
    last_turn: Option<Value>,
    last_message: Option<Value>,
    context_reading: Option<Value>,
    last_turn_at: Option<String>,
    last_activity_at: Option<String>,
    disposition: Option<String>,
    disposition_at: Option<String>,
    participant_held: bool,
    attention: Option<Value>,
    handoff: Value,
    armed_restart: Value,
    open_asks: Value,
    as_of_hrc_seq: i64,
    last_hrc_seq: i64,
    latest_event: Option<Value>,
    runtimes: Vec<Value>,
    generations: Vec<Value>,
}

fn assemble_seat_record(f: SeatFields<'_>) -> Value {
    let (
        active_runtime_id,
        runtime_status,
        active_invocation_id,
        execution,
        transport,
        attach,
        hrcpty,
        tmux,
    ) = if let Some(rt) = f.live_rt {
        (
            rt["runtimeId"].clone(),
            rt["status"].clone(),
            rt.get("activeInvocationId").cloned().unwrap_or(Value::Null),
            rt.get("execution").cloned().unwrap_or(Value::Null),
            rt.get("transport").cloned().unwrap_or(Value::Null),
            surfaces::stream_attach(rt, f.node_id).unwrap_or(Value::Null),
            hrcpty_info(rt).unwrap_or(Value::Null),
            tmux_info(rt).unwrap_or(Value::Null),
        )
    } else {
        (
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        )
    };
    let mut out = serde_json::Map::with_capacity(56);
    out.insert("scopeRef".into(), json!(f.scope));
    out.insert("laneRef".into(), json!(f.canon_lane));
    out.insert("sessionRef".into(), json!(f.session_ref));
    out.insert("nodeId".into(), json!(f.node_id));
    out.insert("agentRef".into(), f.agent_ref);
    out.insert("projectRef".into(), f.project_ref);
    out.insert("taskId".into(), f.task_id);
    out.insert("identity".into(), f.identity.unwrap_or(Value::Null));
    out.insert(
        "kind".into(),
        f.seat_state.get("kind").cloned().unwrap_or(Value::Null),
    );
    out.insert("title".into(), f.title);
    out.insert("metadata".into(), f.metadata);
    out.insert("hostSessionId".into(), json!(f.host));
    out.insert("generation".into(), json!(f.generation));
    out.insert(
        "priorHostSessionId".into(),
        f.session
            .get("priorHostSessionId")
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("createdAt".into(), f.session["createdAt"].clone());
    out.insert("hasRun".into(), json!(f.has_run));
    out.insert(
        "hasResumableContinuation".into(),
        json!(f.has_resumable_continuation),
    );
    out.insert("sessionState".into(), json!(f.session_state));
    out.insert("runtimeState".into(), json!(f.runtime_state));
    out.insert("runtimeEndReason".into(), json!(f.runtime_end_reason));
    out.insert("capabilities".into(), f.capabilities);
    out.insert("windowUntil".into(), f.window_until);
    out.insert("activeRuntimeId".into(), active_runtime_id.clone());
    out.insert("runtimeId".into(), active_runtime_id);
    out.insert("runtimeStatus".into(), runtime_status);
    out.insert("activeInvocationId".into(), active_invocation_id);
    out.insert("execution".into(), execution);
    out.insert("executionMode".into(), json!(f.execution_mode));
    out.insert("transport".into(), transport);
    out.insert("attach".into(), attach);
    out.insert("hrcpty".into(), hrcpty);
    out.insert("tmux".into(), tmux);
    out.insert("activeTurn".into(), f.active_turn.unwrap_or(Value::Null));
    out.insert("lastTurn".into(), f.last_turn.unwrap_or(Value::Null));
    out.insert("lastMessage".into(), f.last_message.unwrap_or(Value::Null));
    out.insert(
        "contextReading".into(),
        f.context_reading.unwrap_or(Value::Null),
    );
    out.insert("lastTurnAt".into(), json!(f.last_turn_at));
    out.insert("lastActivityAt".into(), json!(f.last_activity_at));
    out.insert(
        "work".into(),
        f.seat_state.get("work").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "workEtag".into(),
        f.seat_state.get("workEtag").cloned().unwrap_or(Value::Null),
    );
    out.insert("disposition".into(), json!(f.disposition));
    out.insert("dispositionAt".into(), json!(f.disposition_at));
    out.insert("participantHeld".into(), json!(f.participant_held));
    out.insert("attention".into(), f.attention.unwrap_or(Value::Null));
    out.insert("handoff".into(), f.handoff);
    out.insert("armedRestart".into(), f.armed_restart);
    out.insert("openAsks".into(), f.open_asks);
    out.insert("asOfHrcSeq".into(), json!(f.as_of_hrc_seq));
    out.insert("displayRef".into(), json!(f.session_ref));
    out.insert("status".into(), json!(f.mobile));
    out.insert("summaryStatus".into(), json!(f.mobile));
    out.insert("sessionStatus".into(), json!(f.raw_session_status));
    out.insert("effectiveStatus".into(), json!(f.effective_status));
    out.insert("lastHrcSeq".into(), json!(f.last_hrc_seq));
    out.insert("latestEvent".into(), f.latest_event.unwrap_or(Value::Null));
    out.insert("runtimes".into(), json!(f.runtimes));
    out.insert("generations".into(), json!(f.generations));
    Value::Object(out)
}

fn classify_and_log(runtime: &Value) -> ClassifiedRuntimeStatus {
    let raw = runtime["status"].as_str().unwrap_or("");
    let classified = classify_runtime_status(raw);
    if classified.unknown {
        super::stderr_json(
            "warn",
            "seats",
            "seat.runtime_status.unknown",
            json!({"runtimeId": runtime["runtimeId"], "status": raw}),
        );
    }
    classified
}

fn identity_refs(scope: &str, identity: Option<&Value>) -> (Value, Value, Value) {
    let derived = derive_identity(scope);
    let source = identity.unwrap_or(&derived);
    let agent = source["agentId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|id| {
            if id.starts_with("agent:") {
                json!(id)
            } else {
                json!(format!("agent:{id}"))
            }
        })
        .unwrap_or(Value::Null);
    let project = source["projectId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|id| json!(id))
        .unwrap_or(Value::Null);
    let task = source["taskId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|id| json!(id))
        .unwrap_or(Value::Null);
    (agent, project, task)
}

fn mobile_status(session_status: &str, live_rt_status: Option<&str>) -> &'static str {
    let status = session_status.to_lowercase();
    if status.contains("stale") {
        return "stale";
    }
    if ["inactive", "archived", "closed", "terminated"]
        .iter()
        .any(|s| status.contains(s))
    {
        return "inactive";
    }
    match live_rt_status {
        Some("detached") => "detached",
        Some("stale") => "stale",
        Some("idle" | "ready" | "starting" | "running" | "busy" | "awaiting_input") => "active",
        _ => "inactive",
    }
}

fn runtime_activity_time(r: &Value) -> Option<&str> {
    [
        "lastActivityAt",
        "statusChangedAt",
        "updatedAt",
        "createdAt",
    ]
    .iter()
    .find_map(|k| r[*k].as_str().filter(|s| !s.is_empty()))
}

fn load_seat_runtimes(
    db: &Store,
    scope: &str,
    bare_lane: &str,
    current_host: &str,
    cutoff: &str,
) -> Result<Vec<Value>, ApiError> {
    let legacy_lane = format!("lane:{bare_lane}");
    let clause = format!(
        "scope_ref = ?1 AND lane_ref IN (?2, ?3) AND (host_session_id = ?4 OR {} OR COALESCE(last_activity_at, status_changed_at, updated_at, created_at) >= ?5)",
        status::available_sql()
    );
    Ok(db.runtimes_where(
        &clause,
        params![scope, bare_lane, legacy_lane, current_host, cutoff],
    )?)
}

fn newest_raw_event(db: &Store, host: &str, generation: i64) -> Result<Option<Value>, ApiError> {
    let q = HashMap::from([
        ("hostSessionId".to_owned(), host.to_owned()),
        ("generation".to_owned(), generation.to_string()),
    ]);
    Ok(db.event_history(&q, 0, None, Some(1), true, true)?.pop())
}

fn project_display_event(
    db: &Store,
    newest_raw: Option<&Value>,
    live_runtime_present: bool,
) -> Result<(Option<Value>, Option<Value>), ApiError> {
    let Some(raw) = newest_raw else {
        return Ok((None, None));
    };
    let Some(display) = db.display_turn(raw)? else {
        return Ok((None, None));
    };
    let context = if preview::is_result(&display) {
        let q = HashMap::from([
            (
                "hostSessionId".to_owned(),
                raw["hostSessionId"].as_str().unwrap_or("").to_owned(),
            ),
            ("generation".to_owned(), raw["generation"].to_string()),
        ]);
        let before = display["hrcSeq"].as_i64().map(|s| s.saturating_add(1));
        db.event_history(&q, 0, before, Some(10), true, true)?
    } else {
        Vec::new()
    };
    let prev = preview::preview(&display, &context);
    let latest = json!({
        "kind": display["eventKind"],
        "at": display["ts"],
        "preview": prev,
    });
    let att = attention::fold_attention(&display, live_runtime_present);
    Ok((Some(latest), att))
}

/// Walk back from the generation's newest semantic rows to find:
/// - `asOfHrcSeq`: newest semantic event's `hrcSeq` (0 if none)
/// - `lastActivityAt`: newest semantic event with `counts_as_activity == true`
fn newest_semantic_position(
    db: &Store,
    host: &str,
    generation: i64,
) -> Result<(i64, Option<String>), ApiError> {
    let sql = format!(
        "SELECT hrc_seq, event_kind, ts, payload_json
         FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
         WHERE host_session_id = ?1 AND generation = ?2
           AND evidence_origin IS NULL
           AND event_kind IN ({})
         ORDER BY hrc_seq DESC",
        semantic::semantic_raw_kinds_sql()
    );
    let mut stmt = db.sqlite.prepare(&sql).map_err(anyhow::Error::from)?;
    let mut rows = stmt
        .query(params![host, generation])
        .map_err(anyhow::Error::from)?;
    let mut as_of: Option<i64> = None;
    let mut activity_at: Option<String> = None;
    while let Some(r) = rows.next().map_err(anyhow::Error::from)? {
        let seq: i64 = r.get(0).map_err(anyhow::Error::from)?;
        let kind: String = r.get(1).map_err(anyhow::Error::from)?;
        let ts: String = r.get(2).map_err(anyhow::Error::from)?;
        let raw_payload: Option<String> = r.get(3).map_err(anyhow::Error::from)?;
        let payload: Value = raw_payload
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        if semantic::semantic_kind(&kind, None, Some(generation), &payload).is_none() {
            continue;
        }
        if as_of.is_none() {
            as_of = Some(seq);
        }
        if activity_at.is_none() && counts_as_activity(&kind, None, &payload) {
            activity_at = Some(ts);
        }
        if as_of.is_some() && activity_at.is_some() {
            break;
        }
    }
    Ok((as_of.unwrap_or(0), activity_at))
}

struct LastTurnRow {
    hrc_seq: i64,
    kind: String,
    ended_at: String,
    run_id_col: Option<String>,
    raw_payload: Option<String>,
}

fn project_last_turn(db: &Store, host: &str, generation: i64) -> Result<Option<Value>, ApiError> {
    let mut stmt = db
        .sqlite
        .prepare_cached(
            "SELECT hrc_seq, event_kind, ts, run_id, payload_json
             FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
             WHERE host_session_id = ?1 AND generation = ?2
               AND evidence_origin IS NULL
               AND event_kind IN (?3, ?4, ?5)
             ORDER BY hrc_seq DESC",
        )
        .map_err(anyhow::Error::from)?;
    let mut rows = stmt
        .query(params![
            host,
            generation,
            TURN_ENDED_RAW_KINDS[0],
            TURN_ENDED_RAW_KINDS[1],
            TURN_ENDED_RAW_KINDS[2]
        ])
        .map_err(anyhow::Error::from)?;
    while let Some(r) = rows.next().map_err(anyhow::Error::from)? {
        let row = LastTurnRow {
            hrc_seq: r.get(0).map_err(anyhow::Error::from)?,
            kind: r.get(1).map_err(anyhow::Error::from)?,
            ended_at: r.get(2).map_err(anyhow::Error::from)?,
            run_id_col: r.get(3).map_err(anyhow::Error::from)?,
            raw_payload: r.get(4).map_err(anyhow::Error::from)?,
        };
        let payload: Value = row
            .raw_payload
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let Some(outcome) = semantic::turn_ended_outcome(&row.kind, &payload) else {
            continue;
        };
        let turn_id = payload["turnId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let run_id = row.run_id_col.or_else(|| {
            payload["runId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let invocation_id = payload["invocationId"].as_str().filter(|s| !s.is_empty());
        let submission_ids =
            turn_submission_ids(db, invocation_id, turn_id.as_deref(), run_id.as_deref())?;
        return Ok(Some(json!({
            "turnId": turn_id,
            "runId": run_id,
            "outcome": outcome,
            "endedAt": row.ended_at,
            "hrcSeq": row.hrc_seq,
            "submissionIds": submission_ids,
        })));
    }
    Ok(None)
}

fn turn_submission_ids(
    db: &Store,
    invocation_id: Option<&str>,
    turn_id: Option<&str>,
    run_id: Option<&str>,
) -> Result<Vec<String>, ApiError> {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    if let (Some(inv), Some(tid)) = (invocation_id, turn_id) {
        let mut stmt = db
            .sqlite
            .prepare_cached(
                "SELECT broker_event_json
                 FROM broker_invocation_events INDEXED BY idx_broker_invocation_events_invocation_type_seq
                 WHERE invocation_id = ?1
                   AND type IN ('submission.executed', 'submission.absorbed')
                 ORDER BY seq ASC",
            )
            .map_err(anyhow::Error::from)?;
        let rows = stmt
            .query_map([inv], |r| r.get::<_, String>(0))
            .map_err(anyhow::Error::from)?;
        for raw in rows {
            let raw = raw.map_err(anyhow::Error::from)?;
            if let Ok(p) = serde_json::from_str::<Value>(&raw)
                && p["turnId"].as_str() == Some(tid)
                && let Some(sub) = p["submissionId"].as_str().filter(|s| !s.is_empty())
                && seen.insert(sub.to_owned())
            {
                ids.push(sub.to_owned());
            }
        }
    }
    if ids.is_empty()
        && let Some(rid) = run_id
    {
        let mut stmt = db
            .sqlite
            .prepare_cached(
                "SELECT broker_submission_id FROM runs
                 WHERE (run_id = ?1 OR coalesced_into_run_id = ?1)
                   AND broker_submission_id IS NOT NULL
                 ORDER BY accepted_at ASC, run_id ASC",
            )
            .map_err(anyhow::Error::from)?;
        let rows = stmt
            .query_map([rid], |r| r.get::<_, String>(0))
            .map_err(anyhow::Error::from)?;
        for sub in rows {
            let sub = sub.map_err(anyhow::Error::from)?;
            if !sub.is_empty() && seen.insert(sub.clone()) {
                ids.push(sub);
            }
        }
    }
    Ok(ids)
}

fn project_active_turn(
    db: &Store,
    host: &str,
    generation: i64,
    live_rt: Option<&Value>,
    runtime_state: &str,
    last_turn_seq: i64,
) -> Result<Option<Value>, ApiError> {
    let Some(rt) = live_rt else {
        return Ok(None);
    };
    let active_run_id = rt["activeRunId"].as_str().filter(|s| !s.is_empty());
    let active_run = match active_run_id {
        Some(rid) => db::run(&db.sqlite, rid)?.filter(|r| {
            r.completed_at.is_none()
                && matches!(r.status.as_str(), "accepted" | "started" | "running")
        }),
        None => None,
    };
    let working = matches!(runtime_state, "working" | "awaiting_input");
    if working {
        let started: Option<(String, Option<String>, Option<String>)> = db
            .sqlite
            .query_row(
                "SELECT ts, run_id, payload_json
                 FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
                 WHERE host_session_id = ?1 AND generation = ?2
                   AND hrc_seq > ?3
                   AND evidence_origin IS NULL
                   AND event_kind = 'turn.started'
                 ORDER BY hrc_seq DESC LIMIT 1",
                params![host, generation, last_turn_seq],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(anyhow::Error::from)?;
        if let Some((ts, ev_run_id, raw_payload)) = started {
            let payload: Value = raw_payload
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let turn_id = payload["turnId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let run_id = ev_run_id.or_else(|| active_run.as_ref().map(|r| r.run_id.clone()));
            return Ok(Some(json!({
                "turnId": turn_id,
                "runId": run_id,
                "state": "started",
                "startedAt": ts,
            })));
        }
    }
    if let Some(run) = active_run {
        if run.status == "accepted" {
            return Ok(Some(json!({
                "turnId": Value::Null,
                "runId": run.run_id,
                "state": "accepted",
                "startedAt": Value::Null,
            })));
        }
        return Ok(Some(json!({
            "turnId": Value::Null,
            "runId": run.run_id,
            "state": "started",
            "startedAt": run.started_at,
        })));
    }
    Ok(None)
}

fn project_last_message(
    db: &Store,
    host: &str,
    generation: i64,
    as_of_hrc_seq: i64,
) -> Result<Option<Value>, ApiError> {
    if as_of_hrc_seq <= 0 {
        return Ok(None);
    }
    let row: Option<(i64, String, String, Option<String>)> = db
        .sqlite
        .query_row(
            "SELECT hrc_seq, event_kind, ts, payload_json
             FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
             WHERE host_session_id = ?1 AND generation = ?2
               AND hrc_seq <= ?3
               AND evidence_origin IS NULL
               AND event_kind IN ('turn.user_prompt', 'turn.message')
             ORDER BY hrc_seq DESC LIMIT 1",
            params![host, generation, as_of_hrc_seq],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    let Some((hrc_seq, kind, ts, raw_payload)) = row else {
        return Ok(None);
    };
    let payload: Value = raw_payload
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let role = if kind == "turn.user_prompt" {
        "user"
    } else {
        payload["message"]["role"].as_str().unwrap_or("assistant")
    };
    let synthetic = json!({"eventKind": kind, "payload": payload});
    let prev = preview::preview(&synthetic, &[]);
    Ok(Some(json!({
        "role": role,
        "preview": prev,
        "at": ts,
        "hrcSeq": hrc_seq,
    })))
}

/// Settled `contextReading`: last `runtime.context.updated` at or before
/// `lastTurn.hrcSeq`, or matching `lastTurn.turnId` with the same `ts`
/// (written in the same transaction right after `turn.completed`).
fn project_settled_context(
    db: &Store,
    host: &str,
    generation: i64,
    runtime_id: Option<&str>,
    last_turn: Option<&Value>,
) -> Result<Option<Value>, ApiError> {
    let Some(lt) = last_turn else {
        return Ok(None);
    };
    let lt_seq = lt["hrcSeq"].as_i64().unwrap_or(0);
    let lt_ts = lt["endedAt"].as_str().unwrap_or("");
    let lt_turn_id = lt["turnId"].as_str();

    // 1. Check same-transaction reading right after `turn.ended` (same ts + turnId).
    if let Some(tid) = lt_turn_id {
        let mut stmt = db
            .sqlite
            .prepare_cached(
                "SELECT ts, payload_json
                 FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
                 WHERE host_session_id = ?1 AND generation = ?2
                   AND hrc_seq > ?3
                   AND evidence_origin IS NULL
                   AND event_kind = 'runtime.context.updated'
                   AND ts = ?4
                   AND (?5 IS NULL OR runtime_id = ?5)
                 ORDER BY hrc_seq DESC LIMIT 4",
            )
            .map_err(anyhow::Error::from)?;
        let rows = stmt
            .query_map(params![host, generation, lt_seq, lt_ts, runtime_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map_err(anyhow::Error::from)?;
        for row in rows {
            let (ts, raw) = row.map_err(anyhow::Error::from)?;
            if let Some(payload) = raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                && payload["turnId"].as_str() == Some(tid)
                && let Some(valid) = normalize_context_reading(&payload, &ts)
            {
                return Ok(Some(valid));
            }
        }
    }

    // 2. Otherwise newest `runtime.context.updated` at or before `lastTurn.hrcSeq`.
    let row: Option<(String, Option<String>)> = db
        .sqlite
        .query_row(
            "SELECT ts, payload_json
             FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
             WHERE host_session_id = ?1 AND generation = ?2
               AND hrc_seq <= ?3
               AND evidence_origin IS NULL
               AND event_kind = 'runtime.context.updated'
               AND (?4 IS NULL OR runtime_id = ?4)
             ORDER BY hrc_seq DESC LIMIT 1",
            params![host, generation, lt_seq, runtime_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    let Some((ts, raw)) = row else {
        return Ok(None);
    };
    let Some(payload) = raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return Ok(None);
    };
    Ok(normalize_context_reading(&payload, &ts))
}

fn normalize_context_reading(v: &Value, fallback_ts: &str) -> Option<Value> {
    let safe_int = |x: &Value, min: f64| {
        x.as_f64().is_some_and(|n| {
            n.is_finite() && n.fract() == 0.0 && n >= min && n <= 9_007_199_254_740_991.0
        })
    };
    if !v.is_object() || !v["turnId"].is_string() || !safe_int(&v["usedTokens"], 0.0) {
        return None;
    }
    if v.get("windowTokens").is_some_and(|w| !safe_int(w, 1.0)) {
        return None;
    }
    let observed_at = v
        .get("observedAt")
        .and_then(Value::as_str)
        .filter(|s| DateTime::parse_from_rfc3339(s).is_ok())
        .or_else(|| {
            DateTime::parse_from_rfc3339(fallback_ts)
                .ok()
                .map(|_| fallback_ts)
        })?;
    let mut out = json!({
        "turnId": v["turnId"],
        "usedTokens": v["usedTokens"],
        "observedAt": observed_at,
    });
    if let Some(w) = v.get("windowTokens") {
        out["windowTokens"] = w.clone();
    }
    let m = &v["model"];
    if m.is_object()
        && m["id"].is_string()
        && matches!(
            m["source"].as_str(),
            Some("provider-response" | "harness-config")
        )
    {
        out["model"] = json!({"id": m["id"], "source": m["source"]});
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn project_embedded_runtime(
    db: &Store,
    node_id: &str,
    session_ref: &str,
    agent_ref: &Value,
    project_ref: &Value,
    identity: Option<&Value>,
    title: &Value,
    metadata: &Value,
    r: &Value,
) -> Result<Value, ApiError> {
    let runtime_id = r["runtimeId"].as_str().unwrap_or_default();
    let host = r["hostSessionId"].as_str().unwrap_or_default();
    let generation = r["generation"].as_i64().unwrap_or_default();
    let scope = r["scopeRef"].as_str().unwrap_or_default();
    let lane = canonical_lane(r["laneRef"].as_str().unwrap_or("main"));
    let classified = classify_and_log(r);
    let live = is_live_runtime_state(classified.runtime_state);

    let rt_last_turn = project_runtime_last_turn(db, host, generation, runtime_id)?;
    let context_reading = project_settled_context(
        db,
        host,
        generation,
        Some(runtime_id),
        rt_last_turn.as_ref(),
    )?;
    let last_activity_at = runtime_last_activity(db, r)?;

    let (attach, hrcpty, tmux) = if live {
        (
            surfaces::stream_attach(r, node_id).unwrap_or(Value::Null),
            hrcpty_info(r).unwrap_or(Value::Null),
            tmux_info(r).unwrap_or(Value::Null),
        )
    } else {
        (Value::Null, Value::Null, Value::Null)
    };
    let operator_surfaces = if live {
        db.operator_surfaces(runtime_id)?
    } else {
        Vec::new()
    };

    Ok(json!({
        "runtimeId": runtime_id,
        "hostSessionId": host,
        "scopeRef": scope,
        "laneRef": lane,
        "sessionRef": session_ref,
        "nodeId": node_id,
        "agentRef": agent_ref,
        "projectRef": project_ref,
        "generation": generation,
        "transport": r.get("transport").cloned().unwrap_or(Value::Null),
        "harness": r.get("harness").cloned().unwrap_or(Value::Null),
        "provider": r.get("provider").cloned().unwrap_or(Value::Null),
        "execution": r.get("execution").cloned().unwrap_or(Value::Null),
        "status": r.get("status").cloned().unwrap_or(Value::Null),
        "runtimeState": classified.runtime_state,
        "runtimeEndReason": classified.runtime_end_reason,
        "statusChangedAt": r.get("statusChangedAt").cloned().unwrap_or(Value::Null),
        "createdAt": r.get("createdAt").cloned().unwrap_or(Value::Null),
        "lastActivityAt": last_activity_at,
        "supportsInflightInput": r.get("supportsInflightInput").cloned().unwrap_or(json!(false)),
        "controllerKind": r.get("controllerKind").cloned().unwrap_or(Value::Null),
        "contextReading": context_reading.unwrap_or(Value::Null),
        "attach": attach,
        "hrcpty": hrcpty,
        "tmux": tmux,
        "identity": identity.cloned().unwrap_or(Value::Null),
        "title": title,
        "operatorSurfaces": operator_surfaces,
        "presentation": r.get("presentation").cloned().unwrap_or(Value::Null),
        "metadata": metadata,
    }))
}

fn project_runtime_last_turn(
    db: &Store,
    host: &str,
    generation: i64,
    runtime_id: &str,
) -> Result<Option<Value>, ApiError> {
    let row: Option<(i64, String, Option<String>)> = db
        .sqlite
        .query_row(
            "SELECT hrc_seq, ts, payload_json
             FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
             WHERE host_session_id = ?1 AND generation = ?2
               AND runtime_id = ?3
               AND evidence_origin IS NULL
               AND event_kind IN (?4, ?5, ?6)
             ORDER BY hrc_seq DESC LIMIT 1",
            params![
                host,
                generation,
                runtime_id,
                TURN_ENDED_RAW_KINDS[0],
                TURN_ENDED_RAW_KINDS[1],
                TURN_ENDED_RAW_KINDS[2]
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    let Some((hrc_seq, ts, raw_payload)) = row else {
        return Ok(None);
    };
    let turn_id = raw_payload
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|p| p["turnId"].as_str().map(str::to_owned));
    Ok(Some(json!({
        "hrcSeq": hrc_seq,
        "endedAt": ts,
        "turnId": turn_id,
    })))
}

/// A runtime's `lastActivityAt` in the record. The retire door computes it
/// again to check a caller's `expectLastActivityAt`.
pub(crate) fn runtime_last_activity(db: &Store, r: &Value) -> Result<Option<String>, ApiError> {
    let host = r["hostSessionId"].as_str().unwrap_or_default();
    let generation = r["generation"].as_i64().unwrap_or_default();
    let runtime_id = r["runtimeId"].as_str().unwrap_or_default();
    Ok(runtime_semantic_activity(db, host, generation, runtime_id)?
        .or_else(|| r["createdAt"].as_str().map(str::to_owned)))
}

fn runtime_semantic_activity(
    db: &Store,
    host: &str,
    generation: i64,
    runtime_id: &str,
) -> Result<Option<String>, ApiError> {
    let sql = format!(
        "SELECT event_kind, ts, payload_json
         FROM hrc_events INDEXED BY idx_hrc_events_host_session_generation_seq
         WHERE host_session_id = ?1 AND generation = ?2
           AND runtime_id = ?3
           AND evidence_origin IS NULL
           AND event_kind IN ({})
         ORDER BY hrc_seq DESC",
        semantic::semantic_raw_kinds_sql()
    );
    let mut stmt = db.sqlite.prepare(&sql).map_err(anyhow::Error::from)?;
    let mut rows = stmt
        .query(params![host, generation, runtime_id])
        .map_err(anyhow::Error::from)?;
    while let Some(r) = rows.next().map_err(anyhow::Error::from)? {
        let kind: String = r.get(0).map_err(anyhow::Error::from)?;
        let ts: String = r.get(1).map_err(anyhow::Error::from)?;
        let raw_payload: Option<String> = r.get(2).map_err(anyhow::Error::from)?;
        let payload: Value = raw_payload
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        if semantic::semantic_kind(&kind, None, Some(generation), &payload).is_some()
            && counts_as_activity(&kind, None, &payload)
        {
            return Ok(Some(ts));
        }
    }
    Ok(None)
}

fn project_generations(
    db: &Store,
    current_session: &Value,
    included_runtimes: &[Value],
) -> Result<Vec<Value>, ApiError> {
    let mut by_host: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let current_host = current_session["hostSessionId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    by_host.entry(current_host).or_default();
    for rt in included_runtimes {
        let host = rt["hostSessionId"].as_str().unwrap_or_default().to_owned();
        let rid = rt["runtimeId"].as_str().unwrap_or_default().to_owned();
        by_host.entry(host).or_default().push(rid);
    }
    let mut out = Vec::with_capacity(by_host.len());
    for (host, mut runtime_ids) in by_host {
        runtime_ids.sort();
        runtime_ids.dedup();
        let row = if host == current_session["hostSessionId"].as_str().unwrap_or("") {
            Some((
                current_session["generation"].as_i64().unwrap_or(0),
                current_session["createdAt"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ))
        } else {
            db.sqlite
                .query_row(
                    "SELECT generation, created_at FROM sessions WHERE host_session_id=?",
                    [&host],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(anyhow::Error::from)?
        };
        if let Some((generation, created_at)) = row {
            out.push((
                generation,
                host.clone(),
                json!({
                    "hostSessionId": host,
                    "generation": generation,
                    "createdAt": created_at,
                    "runtimeIds": runtime_ids,
                }),
            ));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(out.into_iter().map(|(_, _, v)| v).collect())
}

// Capabilities — derived directly from the send doors' own admission checks.

fn project_capabilities(
    server: &Server,
    db: &Store,
    node_id: &str,
    session: &Value,
    stored_lane: &str,
    live_rt: Option<&db::Rt>,
) -> Result<Value, ApiError> {
    let scope = session["scopeRef"].as_str().unwrap_or_default();
    let blocked = |reason: &str, literal: bool, interrupt: bool| {
        json!({
            "steer": false,
            "literalInput": literal,
            "queueInput": false,
            "imageInput": false,
            "interrupt": interrupt,
            "canStartTurn": false,
            "reason": reason,
        })
    };

    if let Some(place) = federation::ledger_row(&db.sqlite, scope) {
        if place.state == "retired" {
            return Ok(blocked("session_retired", false, false));
        }
        if place.binding.home != node_id {
            return Ok(blocked("foreign_home", false, false));
        }
    }

    let literal_input = input::literal_target_in(server, db, session)?
        .is_some_and(|rt| !controller::is_terminating(server, &rt.runtime_id));
    let interrupt = live_rt.is_some_and(|rt| {
        !controller::is_terminating(server, &rt.runtime_id) && control::can_interrupt_runtime(rt)
    });

    // Participant resolution (R7.6) precedes ordinary reuse/birth.
    let delivery = participants::delivery::resolve_in(server, db, session)?;
    let target_rt = match &delivery {
        Some(participants::delivery::Delivery::Refused { reason, .. }) => {
            return Ok(blocked(reason, literal_input, interrupt));
        }
        Some(d) => d.runtime(),
        None => live_rt,
    };

    if let Some(rt) = target_rt {
        if controller::is_terminating(server, &rt.runtime_id) || rt.status == "stopping" {
            return Ok(blocked("runtime_stopping", false, false));
        }
        let is_broker = rt.controller_kind.as_deref() == Some("harness-broker");
        let classes = if is_broker {
            turns::admission::admission_classes(&db.sqlite, rt)
        } else {
            None
        };
        let steer = !lease::unavailable(&rt.status)
            && classes
                .as_ref()
                .is_none_or(|c| c.iter().any(|x| x == "steer"));
        let queue_input = !lease::unavailable(&rt.status)
            && if is_broker {
                classes
                    .as_ref()
                    .is_some_and(|c| c.iter().any(|x| x == "queue"))
            } else {
                steer
            };
        let image_input = steer;
        let can_start_turn = steer
            && !turns::route::runtime_turn_live(
                &db.sqlite,
                rt,
                rt.active_invocation_id.as_deref(),
                None,
            )?;
        return Ok(json!({
            "steer": steer,
            "literalInput": literal_input,
            "queueInput": queue_input,
            "imageInput": image_input,
            "interrupt": interrupt,
            "canStartTurn": can_start_turn,
            "reason": Value::Null,
        }));
    }

    // Stopped or archived seat with no live runtime: can text start it?
    if db.target_birth_refusal(scope, stored_lane)?.is_some() {
        return Ok(blocked(
            "participant_address_held",
            literal_input,
            interrupt,
        ));
    }
    if broker::validate_birth_intent(&session["lastAppliedIntentJson"]).is_err() {
        return Ok(blocked("missing_runtime_intent", literal_input, interrupt));
    }
    Ok(json!({
        "steer": true,
        "literalInput": literal_input,
        "queueInput": true,
        "imageInput": true,
        "interrupt": interrupt,
        "canStartTurn": true,
        "reason": Value::Null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{
        dispatch_inner,
        turns::admission::tests::{binding, server_on_node},
    };
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        http::StatusCode,
    };
    use hrc_store::{EventWrite, append_event};

    async fn get_seat(server: &crate::server::Shared, scope: &str) -> (StatusCode, Value) {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("scopeRef", scope)
            .finish();
        let req = Request::builder()
            .uri(format!("/v1/seats/get?{query}"))
            .body(Body::empty())
            .unwrap();
        let resp = dispatch_inner(server, req, false).await;
        let status = resp.status();
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, body)
    }

    #[tokio::test]
    async fn stopped_archived_stopping_detached_and_capabilities_rules() -> anyhow::Result<()> {
        let (_scratch, server) = server_on_node("node-a")?;
        let now = hrc_store::timestamp();
        let scope_stopped = "agent:neon:project:p:task:T-00001";
        let scope_no_intent = "agent:neon:project:p:task:T-00002";
        let scope_stopping = "agent:neon:project:p:task:T-00003";
        let scope_detached = "agent:neon:project:p:task:T-00004";
        let scope_no_queue = "agent:neon:project:p:task:T-00005";
        let scope_newest_wins = "agent:neon:project:p:task:T-00006";

        server.write(|db| -> anyhow::Result<()> {
            // 1. Archived seat with complete intent -> steer/queue/image/canStartTurn true.
            let (s1, _) = db.create_session(scope_stopped, "main")?;
            let h1 = s1["hostSessionId"].as_str().unwrap();
            db.sqlite.execute(
                "UPDATE sessions SET status='archived', last_applied_intent_json=? WHERE host_session_id=?",
                params![json!({"placement":{"node":"node-a"}}).to_string(), h1],
            )?;
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-crashed',?,?,'main',1,'headless','crashed',0,?,?)",
                params![h1, scope_stopped, now, now],
            )?;

            // 2. Stopped seat with no intent -> missing_runtime_intent.
            db.create_session(scope_no_intent, "main")?;

            // 3. Stopping runtime -> runtimeState == stopping, steer/queue false, reason runtime_stopping.
            let (s3, _) = db.create_session(scope_stopping, "main")?;
            let h3 = s3["hostSessionId"].as_str().unwrap();
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-stopping',?,?,'main',1,'headless','stopping',0,?,?)",
                params![h3, scope_stopping, now, now],
            )?;

            // 4. Detached runtime -> runtimeState == detached, activeRuntimeId == null.
            let (s4, _) = db.create_session(scope_detached, "main")?;
            let h4 = s4["hostSessionId"].as_str().unwrap();
            db.sqlite.execute(
                "UPDATE sessions SET last_applied_intent_json=? WHERE host_session_id=?",
                params![json!({"placement":{"node":"node-a"}}).to_string(), h4],
            )?;
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-det',?,?,'main',1,'hrcpty','detached',1,?,?)",
                params![h4, scope_detached, now, now],
            )?;

            // 5. Broker runtime without `queue` class -> steer true, queueInput false, canStartTurn true.
            let (s5, _) = db.create_session(scope_no_queue, "main")?;
            let h5 = s5["hostSessionId"].as_str().unwrap();
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,active_invocation_id,created_at,updated_at)
                 VALUES('rt-noq',?,?,'main',1,'headless','ready',0,'harness-broker','inv-noq',?,?)",
                params![h5, scope_no_queue, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,broker_protocol,broker_driver,invocation_state,capabilities_json,spec_hash,start_request_hash,selected_profile_hash,spec_projection_json,created_at,updated_at)
                 VALUES('inv-noq','op','rt-noq','harness-broker/0.2','codex','ready',?,'h','h','h','{}',?,?)",
                params![json!({"admission":{"classes":["steer","exclusive"]}}).to_string(), now, now],
            )?;

            // 6. Newest-created live runtime wins over lexicographically greater id.
            let (s6, _) = db.create_session(scope_newest_wins, "main")?;
            let h6 = s6["hostSessionId"].as_str().unwrap();
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-zzz-older',?,?,'main',1,'headless','ready',0,'2027-01-02T00:00:01.000Z','2027-01-02T00:00:01.000Z')",
                params![h6, scope_newest_wins],
            )?;
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,created_at,updated_at)
                 VALUES('rt-aaa-newer',?,?,'main',1,'headless','busy',0,'2027-01-02T00:00:02.000Z','2027-01-02T00:00:02.000Z')",
                params![h6, scope_newest_wins],
            )?;
            Ok(())
        })?;

        let (st, b) = get_seat(&server, scope_stopped).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(b["seat"]["sessionState"], "archived");
        assert_eq!(b["seat"]["runtimeState"], "none");
        assert_eq!(b["seat"]["runtimeEndReason"], "crashed");
        assert_eq!(b["seat"]["activeRuntimeId"], Value::Null);
        assert_eq!(b["seat"]["capabilities"]["steer"], true);
        assert_eq!(b["seat"]["capabilities"]["queueInput"], true);
        assert_eq!(b["seat"]["capabilities"]["imageInput"], true);
        assert_eq!(b["seat"]["capabilities"]["canStartTurn"], true);
        assert_eq!(b["seat"]["capabilities"]["reason"], Value::Null);

        let (_, b) = get_seat(&server, scope_no_intent).await;
        assert_eq!(b["seat"]["capabilities"]["steer"], false);
        assert_eq!(
            b["seat"]["capabilities"]["reason"],
            "missing_runtime_intent"
        );

        let (_, b) = get_seat(&server, scope_stopping).await;
        assert_eq!(b["seat"]["runtimeState"], "stopping");
        assert_eq!(b["seat"]["capabilities"]["steer"], false);
        assert_eq!(b["seat"]["capabilities"]["queueInput"], false);
        assert_eq!(b["seat"]["capabilities"]["reason"], "runtime_stopping");

        let (_, b) = get_seat(&server, scope_detached).await;
        assert_eq!(b["seat"]["runtimeState"], "detached");
        assert_eq!(b["seat"]["runtimeEndReason"], Value::Null);
        assert_eq!(b["seat"]["activeRuntimeId"], Value::Null);
        assert_eq!(b["seat"]["attach"], Value::Null);
        assert_eq!(b["seat"]["capabilities"]["steer"], true);

        let (_, b) = get_seat(&server, scope_no_queue).await;
        assert_eq!(b["seat"]["runtimeState"], "idle");
        assert_eq!(b["seat"]["capabilities"]["steer"], true);
        assert_eq!(b["seat"]["capabilities"]["queueInput"], false);
        assert_eq!(b["seat"]["capabilities"]["canStartTurn"], true);

        let (_, b) = get_seat(&server, scope_newest_wins).await;
        assert_eq!(b["seat"]["activeRuntimeId"], "rt-aaa-newer");
        assert_eq!(b["seat"]["runtimeState"], "working");

        // Unknown seat -> 404 unknown_seat.
        let (st, b) = get_seat(&server, "agent:ghost:project:p:task:T-99999").await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(b["error"]["code"], "unknown_seat");

        // Pagination with limit=2 across 6 seats walks every seat once.
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let uri = match &cursor {
                Some(c) => format!("/v1/seats/page?limit=2&cursor={c}"),
                None => "/v1/seats/page?limit=2".to_owned(),
            };
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let resp = dispatch_inner(&server, req, false).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let page: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            for s in page["seats"].as_array().unwrap() {
                collected.push(s["scopeRef"].as_str().unwrap().to_owned());
            }
            cursor = page["nextCursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(collected.len(), 6);
        Ok(())
    }

    async fn call(server: &crate::server::Shared, req: Request) -> (StatusCode, Value) {
        let resp = dispatch_inner(server, req, false).await;
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// Ask the retire door as its module.
    async fn retire(
        server: &crate::server::Shared,
        runtime_id: &str,
        expect: &Value,
    ) -> (StatusCode, Value) {
        let body = json!({"runtimeId":runtime_id,"expectLastActivityAt":expect,
                          "trigger":"t","rule":"r","policyRevision":"1"});
        let req = Request::builder()
            .method("POST")
            .uri("/v1/runtimes/retire")
            .header("x-hrc-principal-ref", "agent:seat-retirement")
            .header(
                "x-hrc-session-ref",
                "agent:seat-retirement:project:hrc-runtime",
            )
            .body(Body::from(body.to_string()))
            .unwrap();
        call(server, req).await
    }

    #[tokio::test]
    async fn retire_door_accepts_the_records_activity_only_while_it_is_current()
    -> anyhow::Result<()> {
        let (_scratch, server) = server_on_node("node-a")?;
        let scope = "agent:neon:project:p:task:T-00020";
        let event = |ts: &'static str, kind: &'static str| {
            server.write(|db| -> anyhow::Result<()> {
                append_event(
                    &db.sqlite,
                    &EventWrite {
                        ts,
                        host_session_id: db.continuity_session(scope, "main")?.unwrap()
                            ["hostSessionId"]
                            .as_str(),
                        scope_ref: Some(scope),
                        lane_ref: Some("main"),
                        generation: Some(1),
                        runtime_id: Some("rt-idle"),
                        category: "turn",
                        event_kind: kind,
                        payload_json: &json!({"success":true,"turnId":ts}).to_string(),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
        };
        server.write(|db| -> anyhow::Result<()> {
            let (s, _) = db.create_session(scope, "main")?;
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,last_activity_at,created_at,updated_at)
                 VALUES('rt-idle',?,?,'main',1,'headless','ready',0,'2027-01-02T10:00:05.000Z','2027-01-02T09:00:00.000Z','2027-01-02T10:00:05.000Z')",
                params![s["hostSessionId"].as_str(), scope],
            )?;
            Ok(())
        })?;
        event("2027-01-02T10:00:00.000Z", "turn.completed")?;
        let (_, b) = get_seat(&server, scope).await;
        let old = b["seat"]["runtimes"][0]["lastActivityAt"].clone();
        assert_eq!(old, "2027-01-02T10:00:00.000Z");

        // The seat works again: the value the caller read is no longer the record's.
        event("2027-01-02T10:30:00.000Z", "turn.completed")?;
        let (st, b) = retire(&server, "rt-idle", &old).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(b["error"]["code"], "activity_changed");

        // The current value passes the fence, but never the guards.
        let (_, b) = get_seat(&server, scope).await;
        let current = b["seat"]["runtimes"][0]["lastActivityAt"].clone();
        let status = |s: &'static str| {
            server.write(|db| -> anyhow::Result<()> {
                db.sqlite.execute("UPDATE runtimes SET status=?", [s])?;
                Ok(())
            })
        };
        status("busy")?;
        let (st, b) = retire(&server, "rt-idle", &current).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(b["error"]["code"], "not_ready");
        status("ready")?;
        let (st, b) = retire(&server, "rt-idle", &current).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["retired"], true);
        Ok(())
    }

    #[tokio::test]
    async fn a_seat_homed_elsewhere_or_retired_here_is_unknown_on_every_route() -> anyhow::Result<()>
    {
        let (_scratch, server) = server_on_node("node-a")?;
        let here = "agent:mable:project:p:task:here";
        let away = "agent:mable:project:p:task:minisvc";
        let retired = "agent:mable:project:p:task:retired";
        let unplaced = "agent:mable:project:p:task:unplaced";
        for scope in [here, away, retired, unplaced] {
            server.write(|db| db.create_session(scope, "main").map(|_| ()))?;
        }
        binding(&server, here, "node-a", false)?;
        binding(&server, away, "node-b", false)?;
        binding(&server, retired, "node-a", true)?;

        for (scope, expected) in [
            (here, StatusCode::OK),
            (unplaced, StatusCode::OK),
            (away, StatusCode::NOT_FOUND),
            (retired, StatusCode::NOT_FOUND),
        ] {
            let (st, b) = get_seat(&server, scope).await;
            assert_eq!(st, expected, "{scope}");
            if st == StatusCode::NOT_FOUND {
                assert_eq!(b["error"]["code"], "unknown_seat", "{scope}");
            }
        }
        let scopes = |v: &Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|s| s["scopeRef"].as_str().unwrap().to_owned())
                .collect()
        };
        let seats: Vec<Value> = [here, away, retired, unplaced]
            .iter()
            .map(|s| json!({"scopeRef":s}))
            .collect();
        let req = Request::builder()
            .method("POST")
            .uri(ROUTE_READ)
            .body(Body::from(json!({"seats":seats}).to_string()))?;
        let (_, b) = call(&server, req).await;
        assert_eq!(scopes(&b["seats"]), [here, unplaced]);
        assert_eq!(scopes(&b["missing"]), [away, retired]);
        let req = Request::builder().uri(ROUTE_PAGE).body(Body::empty())?;
        let (_, b) = call(&server, req).await;
        assert_eq!(scopes(&b["seats"]), [here, unplaced]);
        Ok(())
    }

    #[tokio::test]
    async fn participant_held_follows_the_reservation_and_each_change_has_an_event()
    -> anyhow::Result<()> {
        let (_scratch, server) = server_on_node("node-a")?;
        let scope = "agent:arris:project:p:task:T-00021";
        server.write(|db| db.create_session(scope, "main").map(|_| ()))?;
        let (_, free) = get_seat(&server, scope).await;
        assert_eq!(free["seat"]["participantHeld"], false);

        let body =
            json!({"requestedSessionRef":scope,"hostIncarnationId":"host-1","workspaceCwd":"/tmp"});
        let joined = server.write(|db| db.register_direct_participant(&body, "node-a"))?;
        assert!(matches!(joined, hrc_store::ParticipantJoin::Registered(_)));
        let (_, held) = get_seat(&server, scope).await;
        assert_eq!(held["seat"]["participantHeld"], true);
        assert!(held["seat"]["asOfHrcSeq"].as_i64() > free["seat"]["asOfHrcSeq"].as_i64());

        // The host ended, so the operator may release the address.
        server.write(|db| -> anyhow::Result<()> {
            db.sqlite
                .execute("UPDATE participant_host_bindings SET state='RETIRED',retired_at='now',disposition_reason='test'", [])?;
            let released =
                db.release_participant_address(scope, "main", "node-a", "agent:mable", "test")?;
            assert!(matches!(
                released,
                hrc_store::ParticipantRelease::Released(_)
            ));
            Ok(())
        })?;
        let (_, released) = get_seat(&server, scope).await;
        assert_eq!(released["seat"]["participantHeld"], false);
        assert!(released["seat"]["asOfHrcSeq"].as_i64() > held["seat"]["asOfHrcSeq"].as_i64());
        Ok(())
    }

    #[tokio::test]
    async fn context_reading_stays_settled_during_next_turn_and_activity_skips_non_activity()
    -> anyhow::Result<()> {
        let (_scratch, server) = server_on_node("node-a")?;
        let scope = "agent:neon:project:p:task:T-00010";
        server.write(|db| -> anyhow::Result<()> {
            let (s, _) = db.create_session(scope, "main")?;
            let h = s["hostSessionId"].as_str().unwrap();
            let push = |ts: &str, kind: &str, payload: Value, origin: Option<&str>| {
                append_event(
                    &db.sqlite,
                    &EventWrite {
                        ts,
                        host_session_id: Some(h),
                        scope_ref: Some(scope),
                        lane_ref: Some("main"),
                        generation: Some(1),
                        category: if kind.starts_with("turn.") {
                            "turn"
                        } else {
                            "runtime"
                        },
                        event_kind: kind,
                        evidence_origin: origin,
                        payload_json: &payload.to_string(),
                        ..Default::default()
                    },
                )
            };
            push(
                "2027-01-02T10:00:00.000Z",
                "turn.completed",
                json!({"success":true,"turnId":"t-1"}),
                None,
            )?;
            // Same-tx reading right after turn.completed -> picked up!
            push(
                "2027-01-02T10:00:00.000Z",
                "runtime.context.updated",
                json!({"turnId":"t-1","usedTokens":500,"windowTokens":10000}),
                None,
            )?;
            // Later post-turn reading (different ts) -> ignored!
            push(
                "2027-01-02T10:00:01.000Z",
                "runtime.context.updated",
                json!({"turnId":"t-1","usedTokens":555,"windowTokens":10000}),
                None,
            )?;
            // Mid-turn reading during next turn -> ignored!
            push(
                "2027-01-02T10:01:00.000Z",
                "turn.started",
                json!({"turnId":"t-2"}),
                None,
            )?;
            push(
                "2027-01-02T10:01:05.000Z",
                "runtime.context.updated",
                json!({"turnId":"t-2","usedTokens":999,"windowTokens":10000}),
                None,
            )?;
            // Tool call & non-activity & retained rows -> do not move asOfHrcSeq or lastActivityAt.
            push(
                "2027-01-02T10:01:10.000Z",
                "turn.tool_call",
                json!({"toolName":"Bash"}),
                None,
            )?;
            push(
                "2027-01-02T10:01:15.000Z",
                "session.continuation_changed",
                json!({"hasRun":true}),
                None,
            )?;
            push(
                "2027-01-02T10:01:20.000Z",
                "turn.completed",
                json!({"success":true,"turnId":"t-old"}),
                Some("retained"),
            )?;
            Ok(())
        })?;

        let (_, b) = get_seat(&server, scope).await;
        let seat = &b["seat"];
        assert_eq!(seat["contextReading"]["turnId"], "t-1");
        assert_eq!(seat["contextReading"]["usedTokens"], 500);
        assert_eq!(seat["lastTurn"]["turnId"], "t-1");
        assert_eq!(seat["lastTurnAt"], "2027-01-02T10:00:00.000Z");
        // lastActivityAt is turn.started (newest semantic event with counts_as_activity == true),
        // NOT session.continuation_changed (counts_as_activity == false) or retained turn.completed!
        assert_eq!(seat["lastActivityAt"], "2027-01-02T10:01:00.000Z");
        Ok(())
    }

    #[tokio::test]
    async fn unstarted_reaped_and_zombied_do_not_replace_last_turn_and_draining_does_not_alter_capabilities()
    -> anyhow::Result<()> {
        let (_scratch, server) = server_on_node("node-a")?;
        let scope = "agent:neon:project:p:task:T-00011";
        server.write(|db| -> anyhow::Result<()> {
            let (s, _) = db.create_session(scope, "main")?;
            let host = s["hostSessionId"].as_str().unwrap().to_owned();
            db.sqlite.execute(
                "UPDATE sessions SET last_applied_intent_json=? WHERE host_session_id=?",
                params![json!({"placement":{"node":"node-a"}}).to_string(), host],
            )?;
            let push = |ts: &str, kind: &'static str, payload: Value| -> anyhow::Result<i64> {
                append_event(
                    &db.sqlite,
                    &EventWrite {
                        ts,
                        host_session_id: Some(&host),
                        scope_ref: Some(scope),
                        lane_ref: Some("main"),
                        generation: Some(1),
                        category: "turn",
                        event_kind: kind,
                        payload_json: &payload.to_string(),
                        ..Default::default()
                    },
                )
            };
            push(
                "2027-01-02T10:00:00.000Z",
                "turn.completed",
                json!({"success":true,"turnId":"t-real"}),
            )?;
            // Unstarted runs closed without a turnId must neither replace lastTurn
            // nor advance asOfHrcSeq.
            push(
                "2027-01-02T10:01:00.000Z",
                "turn.reaped",
                json!({"runId":"run-unstarted-1","reason":"runtime_unavailable"}),
            )?;
            push(
                "2027-01-02T10:02:00.000Z",
                "turn.zombied",
                json!({"runId":"run-unstarted-2","reason":"run_zombie_timeout"}),
            )?;
            Ok(())
        })?;

        let (_, before_drain) = get_seat(&server, scope).await;
        assert_eq!(before_drain["seat"]["lastTurn"]["turnId"], "t-real");
        assert_eq!(before_drain["seat"]["lastTurn"]["outcome"], "completed");
        assert_eq!(
            before_drain["seat"]["asOfHrcSeq"],
            before_drain["seat"]["lastTurn"]["hrcSeq"]
        );
        assert_eq!(before_drain["seat"]["capabilities"]["steer"], true);
        assert_eq!(before_drain["seat"]["capabilities"]["reason"], Value::Null);

        // Draining is a fact about the node, not the seat: capabilities stay unchanged.
        server
            .lifecycle
            .admission
            .close(&json!({"operationId":"op-drain","reason":"shutdown"}))
            .await
            .expect("close admission");
        let (_, during_drain) = get_seat(&server, scope).await;
        assert_eq!(
            during_drain["seat"]["capabilities"],
            before_drain["seat"]["capabilities"]
        );

        // A started turn that IS reaped with a turnId DOES become lastTurn.
        server.write(|db| -> anyhow::Result<()> {
            let host: String = db.sqlite.query_row(
                "SELECT host_session_id FROM sessions WHERE scope_ref=?",
                [scope],
                |r| r.get(0),
            )?;
            append_event(
                &db.sqlite,
                &EventWrite {
                    ts: "2027-01-02T10:03:00.000Z",
                    host_session_id: Some(&host),
                    scope_ref: Some(scope),
                    lane_ref: Some("main"),
                    generation: Some(1),
                    category: "turn",
                    event_kind: "turn.reaped",
                    payload_json:
                        &json!({"turnId":"t-started-reaped","reason":"runtime_terminated"})
                            .to_string(),
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;
        let (_, after_started_reap) = get_seat(&server, scope).await;
        assert_eq!(
            after_started_reap["seat"]["lastTurn"]["turnId"],
            "t-started-reaped"
        );
        assert_eq!(after_started_reap["seat"]["lastTurn"]["outcome"], "reaped");
        Ok(())
    }
}
