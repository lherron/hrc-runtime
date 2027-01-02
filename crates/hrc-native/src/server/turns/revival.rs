//! Exact local revival of a reaped generation. The journal owns the binding;
//! a subsequent session on the same seat never becomes this request's result.
use super::{
    ApiError, Shared, broker, compile, federation, hrcpty, lifecycle::authorize_principal,
    projection::db, restart, resume, seat_restart,
};
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashMap;

#[path = "replace.rs"]
pub mod replace;

pub const ROUTE: &str = "/v1/sessions/revival";

fn sql<T>(result: rusqlite::Result<T>) -> Result<T, ApiError> {
    Ok(result.map_err(anyhow::Error::from)?)
}

struct Fence<'a> {
    host: &'a str,
    generation: i64,
    key: Option<&'a str>,
}

impl Fence<'_> {
    fn detail(&self) -> Value {
        let mut detail =
            json!({"expectedHostSessionId":self.host,"expectedGeneration":self.generation});
        if let Some(key) = self.key {
            detail["requestId"] = key.into();
        }
        detail
    }

    fn conflict(&self) -> ApiError {
        ApiError::domain(
            StatusCode::CONFLICT,
            "idempotency_key_conflict",
            "requestId already belongs to a different revival request",
            Some(self.detail()),
        )
    }

    fn missing(&self) -> ApiError {
        ApiError::domain(
            StatusCode::NOT_FOUND,
            "request_not_found",
            "no revival attempt has that requestId",
            Some(self.detail()),
        )
    }
}

fn required<'a>(value: Option<&'a str>, field: &str) -> Result<&'a str, ApiError> {
    value.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
        ApiError::bad(
            format!("{field} must be a non-empty string"),
            Some(json!({"field":field})),
        )
    })
}

fn generation(value: Option<i64>) -> Result<i64, ApiError> {
    value.filter(|n| *n > 0).ok_or_else(|| {
        ApiError::bad(
            "expectedGeneration must be a positive integer",
            Some(json!({"field":"expectedGeneration"})),
        )
    })
}

fn identity(session: &Value, runtime: Option<&str>, node: &str) -> Value {
    let scope = session["scopeRef"].as_str().unwrap_or_default();
    let lane = hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("main"));
    let mut address = json!({
        "scopeRef":scope, "laneRef":session["laneRef"], "sessionRef":format!("{scope}/lane:{lane}"),
        "hostSessionId":session["hostSessionId"], "generation":session["generation"], "nodeId":node
    });
    if let Some(runtime) = runtime {
        address["runtimeId"] = runtime.into();
    }
    address
}

fn head(db: &hrc_store::Store, session: &Value) -> Result<Option<Value>, ApiError> {
    let host: Option<String> = sql(db
        .sqlite
        .query_row(
            "SELECT active_host_session_id FROM continuities WHERE scope_ref=? AND lane_ref=?",
            params![
                session["scopeRef"].as_str(),
                hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("main"))
            ],
            |r| r.get(0),
        )
        .optional())?
    .flatten();
    match host {
        Some(host) => Ok(db.session(&host)?),
        None => Ok(None),
    }
}

fn latest_runtimes(db: &hrc_store::Store, session: &Value) -> Result<Vec<Value>, ApiError> {
    // Newest birth wins among terminal rows. Any live row wins over terminal
    // rows, including a birth still starting or a runtime draining.
    let mut rows = db.runtimes_where(
        "host_session_id=? AND generation=? AND scope_ref=? AND lane_ref=?",
        params![
            session["hostSessionId"].as_str(),
            session["generation"].as_i64(),
            session["scopeRef"].as_str(),
            hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("main"))
        ],
    )?;
    rows.sort_unstable_by(|a, b| {
        runtime_live(b)
            .cmp(&runtime_live(a))
            .then_with(|| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()))
            .then_with(|| b["runtimeId"].as_str().cmp(&a["runtimeId"].as_str()))
    });
    Ok(rows)
}

fn runtime_live(runtime: &Value) -> bool {
    runtime["status"]
        .as_str()
        .is_some_and(|s| !hrc_store::status::LISTED_TERMINAL.contains(&s))
}

fn current_identity(db: &hrc_store::Store, session: &Value, node: &str) -> Result<Value, ApiError> {
    let rows = latest_runtimes(db, session)?;
    Ok(identity(
        session,
        rows.first().and_then(|r| r["runtimeId"].as_str()),
        node,
    ))
}

pub(in crate::server) fn reuse_disabled(db: &Connection, host: &str) -> Result<bool, ApiError> {
    sql(db.query_row(
        "SELECT continuation_reuse_disabled FROM sessions WHERE host_session_id=?",
        [host],
        |r| r.get(0),
    ))
}

/// Compare the native tuple without its observation timestamp or any other metadata.
pub(super) fn effective_seed(db: &Connection, session: &Value) -> Result<Value, ApiError> {
    let host = session["hostSessionId"].as_str().unwrap_or_default();
    if reuse_disabled(db, host)? {
        return Ok(Value::Null);
    }
    let c = &session["continuation"];
    if compile::usable_conversation(c).is_none() {
        return Ok(Value::Null);
    }
    Ok(accepted_seed(c))
}

/// The interactive harness that continues what `driver` ran.
pub(in crate::server) fn interactive_harness(driver: &str) -> Option<&'static str> {
    match driver {
        "codex-app-server" | "codex-hrcpty" | "codex" => Some("codex-hrcpty"),
        "claude-code-hrcpty" | "claude-code-tmux" | "claude-hrcpty" | "claude-code" => {
            Some("claude-hrcpty")
        }
        "antigravity-hrcpty" | "antigravity-cli-hrcpty" | "antigravity-acp" | "antigravity" => {
            Some("antigravity-hrcpty")
        }
        "muse-hrcpty" | "muse-cli-hrcpty" => Some("muse-hrcpty"),
        _ => None,
    }
}

/// What a birth on `continuation` has to start with.
fn accepted_seed(c: &Value) -> Value {
    json!({"provider":c["provider"],"kind":c["kind"],"key":c["key"]})
}

struct Eligibility {
    wire: Value,
    prior: Option<Value>,
    seed: Value,
    harness: Option<&'static str>,
}

fn eligibility(
    db: &hrc_store::Store,
    fence: &Fence<'_>,
    node: &str,
) -> Result<Eligibility, ApiError> {
    let mut out = Eligibility {
        wire: json!({"state":"unavailable","canContinue":false,"canRecap":false}),
        prior: db.session(fence.host)?,
        seed: Value::Null,
        harness: None,
    };
    let Some(prior) = &out.prior else {
        out.wire["reason"] = "unknown_session".into();
        return Ok(out);
    };
    let current = head(db, prior)?;
    if let Some(current) = &current {
        out.wire["currentSession"] = current_identity(db, current, node)?;
    }
    if current
        .as_ref()
        .is_none_or(|c| c["hostSessionId"] != fence.host)
        || prior["generation"] != fence.generation
    {
        out.wire["state"] = "stale".into();
        out.wire["reason"] = "stale_context".into();
        return Ok(out);
    }
    let scope = prior["scopeRef"].as_str().unwrap_or_default();
    let lane = hrc_store::storage_lane(prior["laneRef"].as_str().unwrap_or("main"));
    if federation::ledger_row(&db.sqlite, scope)
        .is_some_and(|place| place.state == "retired" || place.binding.home != node)
    {
        out.wire.as_object_mut().unwrap().remove("currentSession");
        out.wire["reason"] = "unsupported_launch_target".into();
        return Ok(out);
    }
    let rows = latest_runtimes(db, prior)?;
    let Some(runtime) = rows.first() else {
        if !db.seat_has_run(scope, lane)? {
            out.wire["reason"] = "never_started".into();
            return Ok(out);
        }
        if db.target_birth_refusal(scope, lane)?.is_some()
            || db.participant_registration_by_scope(scope)?.is_some()
            || !prior["lastAppliedIntentJson"].is_object()
        {
            out.wire["reason"] = "unsupported_launch_target".into();
            return Ok(out);
        }
        out.seed = effective_seed(&db.sqlite, prior)?;
        if out.seed.is_null() {
            out.wire["state"] = "reaped".into();
            out.wire["continueReason"] = if reuse_disabled(&db.sqlite, fence.host)? {
                "continuation_dropped"
            } else {
                "no_resumable_continuation"
            }
            .into();
        } else {
            out.harness =
                compile::usable_conversation(&out.seed).and_then(compile::provider_harness);
            if out.harness.is_none() {
                out.wire["reason"] = "unsupported_launch_target".into();
                return Ok(out);
            }
            out.wire["state"] = "reaped".into();
            out.wire["canContinue"] = true.into();
        }
        out.wire["recapReason"] = "transcript_unavailable".into();
        return Ok(out);
    };
    if runtime_live(runtime) {
        out.wire["reason"] = "runtime_live".into();
        return Ok(out);
    }
    out.harness = runtime["runtimeStateJson"]["invocation"]["driver"]
        .as_str()
        .or_else(|| runtime["runtimeStateJson"]["selection"]["harness"].as_str())
        .and_then(interactive_harness);
    if out.harness.is_none()
        || runtime["controllerKind"] != "harness-broker"
        || hrc_store::participant_served(&runtime["runtimeStateJson"])
        || db.target_birth_refusal(scope, lane)?.is_some()
        || db.participant_registration_by_scope(scope)?.is_some()
        || !prior["lastAppliedIntentJson"].is_object()
    {
        out.wire["reason"] = "unsupported_launch_target".into();
        return Ok(out);
    }

    out.wire["state"] = "reaped".into();
    out.seed = effective_seed(&db.sqlite, prior)?;
    if out.seed.is_null() {
        out.wire["continueReason"] = if reuse_disabled(&db.sqlite, fence.host)? {
            "continuation_dropped"
        } else {
            "no_resumable_continuation"
        }
        .into();
    } else {
        out.wire["canContinue"] = true.into();
    }
    let transcript = sql(db.sqlite.query_row(
        "SELECT EXISTS(SELECT 1 FROM broker_invocation_events
          WHERE runtime_id=? AND type IN ('user.message','assistant.message.completed')
            AND json_valid(broker_event_json))",
        [runtime["runtimeId"].as_str()],
        |r| r.get::<_, bool>(0),
    ))?;
    if transcript {
        out.wire["canRecap"] = true.into();
        out.wire["transcriptRuntimeId"] = runtime["runtimeId"].clone();
    } else {
        out.wire["recapReason"] = "transcript_unavailable".into();
    }
    Ok(out)
}

struct Attempt {
    request: Value,
    host: String,
    intent: Value,
    seed: Value,
    outcome: String,
    operation: Option<String>,
    code: Option<String>,
    message: Option<String>,
    first_turn: Value,
    start_revision: i64,
}

fn json_column(row: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Value> {
    let raw: Option<String> = row.get(i)?;
    raw.map(|s| {
        serde_json::from_str(&s).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
        })
    })
    .transpose()
    .map(|v| v.unwrap_or(Value::Null))
}

impl Attempt {
    fn read(db: &Connection, key: &str) -> Result<Option<Self>, ApiError> {
        sql(db.query_row(
            "SELECT request_json, successor_host_session_id, intent_json, continuation_json,
              outcome, operation_id, code, message, first_turn_json, start_revision FROM session_revivals WHERE request_id=?",
            [key],
            |row| Ok(Self {
                request: json_column(row, 0)?, host: row.get(1)?, intent: json_column(row, 2)?,
                seed: json_column(row, 3)?, outcome: row.get(4)?, operation: row.get(5)?,
                code: row.get(6)?, message: row.get(7)?, first_turn: json_column(row, 8)?,
                    start_revision: row.get(9)?,
            }),
        ).optional())
    }

    fn check(&self, fence: &Fence<'_>, body: Option<&Value>, retry: bool) -> Result<(), ApiError> {
        if self.request["hostSessionId"] != fence.host
            || self.request["expectedGeneration"] != fence.generation
            || body.is_some_and(|v| {
                if retry {
                    v["mode"] != self.request["mode"]
                        || ["firstTurn", "transcriptRuntimeId", "onBehalfOf"]
                            .iter()
                            .any(|key| v.get(key).is_some())
                } else {
                    *v != self.request
                }
            })
        {
            return Err(fence.conflict());
        }
        Ok(())
    }
}

fn receipt(
    db: &hrc_store::Store,
    key: &str,
    attempt: &Attempt,
    node: &str,
) -> Result<Value, ApiError> {
    let mut answer =
        json!({"requestId":key,"mode":attempt.request["mode"],"outcome":attempt.outcome});
    for (field, value) in [("code", &attempt.code), ("message", &attempt.message)] {
        if let Some(value) = value {
            answer[field] = value.as_str().into();
        }
    }
    if !attempt.first_turn.is_null() {
        answer["firstTurn"] = attempt.first_turn.clone();
    }
    let Some(session) = db.session(&attempt.host)? else {
        answer["outcome"] = "unknown".into();
        return Ok(answer);
    };
    // Positive execution evidence must name our own frozen operation. A
    // desktop runtime on the same host is never evidence for this request.
    let operation: Option<(String, String, Option<String>)> = match &attempt.operation {
        Some(operation) => sql(db.sqlite.query_row(
            "SELECT runtime_id, status, run_id FROM runtime_operations WHERE operation_id=? AND host_session_id=? AND generation=?",
            params![operation, attempt.host, session["generation"].as_i64()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional())?,
        None => None,
    };
    if let Some((_, status, Some(run))) = &operation
        && status == "completed"
    {
        let submission: Option<String> = sql(db
            .sqlite
            .query_row(
                "SELECT broker_submission_id FROM runs WHERE run_id=? AND operation_id=?",
                params![run, attempt.operation],
                |r| r.get(0),
            )
            .optional())?
        .flatten();
        if let Some(submission) = submission {
            answer["firstTurn"] =
                json!({"delivered":true,"via":"birth","runId":run,"submissionId":submission});
        }
    }
    answer["session"] = identity(&session, None, node);
    let current = head(db, &session)?;
    if current
        .as_ref()
        .is_none_or(|c| c["hostSessionId"] != attempt.host)
        || session["status"] != "active"
    {
        answer["outcome"] = "refused".into();
        answer["code"] = "stale_context".into();
        answer["message"] = "the bound successor is no longer current".into();
        if let Some(current) = current {
            answer["currentSession"] = current_identity(db, &current, node)?;
        }
    } else if let Some((runtime, status, _)) = &operation
        && status == "completed"
        && matches!(attempt.outcome.as_str(), "started" | "unknown")
    {
        if db::runtime(&db.sqlite, runtime)?
            .is_some_and(|rt| interactive(&rt, attempt.operation.as_deref()))
        {
            answer["outcome"] = "started".into();
            let fields = answer.as_object_mut().unwrap();
            fields.remove("code");
            fields.remove("message");
            answer["session"]["runtimeId"] = runtime.as_str().into();
        } else if attempt.outcome == "started" {
            answer["outcome"] = "refused".into();
            answer["code"] = "runtime_unavailable".into();
            answer["message"] = "the revival runtime is no longer live".into();
        }
    } else if attempt.outcome == "started" {
        answer["outcome"] = "unknown".into();
    }
    Ok(answer)
}

fn interactive(rt: &db::Rt, operation: Option<&str>) -> bool {
    matches!(rt.status.as_str(), "ready" | "busy" | "idle")
        && rt.transport == "hrcpty"
        && rt.controller_kind.as_deref() == Some("harness-broker")
        && rt.active_operation_id.as_deref() == operation
        && rt.active_invocation_id.is_some()
        && hrcpty::substrate(rt).is_some()
}

pub(super) fn successor_changed() -> ApiError {
    ApiError::domain(
        StatusCode::CONFLICT,
        "revival_successor_changed",
        "the bound successor's conversation or runtime changed",
        None,
    )
}

pub async fn get(
    server: &Shared,
    query: &HashMap<String, String>,
    peer: bool,
) -> Result<Response, ApiError> {
    if query.get("mode").is_some_and(|mode| mode == replace::MODE) {
        return replace::get(server, query, peer).await;
    }
    let fence = Fence {
        host: required(
            query.get("hostSessionId").map(String::as_str),
            "hostSessionId",
        )?,
        generation: generation(query.get("expectedGeneration").and_then(|s| s.parse().ok()))?,
        key: query
            .get("requestId")
            .map(|key| required(Some(key), "requestId"))
            .transpose()?,
    };
    if let Some(scope) = query.get("scopeRef") {
        federation::seat_forward::check_host_scope(server, &json!({"scopeRef":scope}), fence.host)?;
    }
    let store = server.read()?;
    let node = server.federation.node_id();
    let value = match fence.key {
        Some(key) => {
            let attempt = Attempt::read(&store.sqlite, key)?.ok_or_else(|| fence.missing())?;
            attempt.check(&fence, None, false)?;
            receipt(&store, key, &attempt, node)?
        }
        None => eligibility(&store, &fence, node)?.wire,
    };
    Ok(Json(value).into_response())
}

fn unavailable(fence: &Fence<'_>, wire: &Value, mode: &str) -> ApiError {
    let reason = wire[if mode == "recap" {
        "recapReason"
    } else {
        "continueReason"
    }]
    .as_str()
    .or_else(|| wire["reason"].as_str());
    let (status, code) = match reason {
        Some("stale_context") => (StatusCode::CONFLICT, "stale_context"),
        Some("runtime_live") => (StatusCode::CONFLICT, "runtime_live"),
        Some("unknown_session") => (StatusCode::NOT_FOUND, "unknown_session"),
        Some("never_started") => (StatusCode::UNPROCESSABLE_ENTITY, "never_started"),
        Some("continuation_dropped") => (StatusCode::UNPROCESSABLE_ENTITY, "continuation_dropped"),
        Some("no_resumable_continuation") => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_resumable_continuation",
        ),
        Some("transcript_unavailable") => {
            (StatusCode::UNPROCESSABLE_ENTITY, "transcript_unavailable")
        }
        _ => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_launch_target",
        ),
    };
    let mut detail = fence.detail();
    if let Some(current) = wire.get("currentSession") {
        detail["currentSession"] = current.clone();
    }
    ApiError::domain(
        status,
        code,
        "the requested session is not eligible for this revival",
        Some(detail),
    )
}

fn require_eligible(
    fence: &Fence<'_>,
    body: &Value,
    eligible: &Eligibility,
) -> Result<(), ApiError> {
    let recap = body["mode"] == "recap";
    let flag = if recap { "canRecap" } else { "canContinue" };
    if eligible.wire[flag] != true {
        return Err(unavailable(
            fence,
            &eligible.wire,
            body["mode"].as_str().unwrap_or_default(),
        ));
    }
    if recap && body["transcriptRuntimeId"] != eligible.wire["transcriptRuntimeId"] {
        return Err(ApiError::domain(
            StatusCode::CONFLICT,
            "stale_context",
            "the transcript runtime does not match the exact reaped predecessor",
            Some(fence.detail()),
        ));
    }
    Ok(())
}

/// The model, provider and effort the predecessor's newest runtime resolved,
/// as summon directive keys. None when that runtime recorded no model.
fn predecessor_model(
    db: &hrc_store::Store,
    host: Option<&str>,
) -> Result<Option<serde_json::Map<String, Value>>, ApiError> {
    let Some(prior) = host.map(|h| db.session(h)).transpose()?.flatten() else {
        return Ok(None);
    };
    let Some(runtime) = latest_runtimes(db, &prior)?.into_iter().next() else {
        return Ok(None);
    };
    let selection = &runtime["runtimeStateJson"]["selection"];
    if !selection["model"].is_string() {
        return Ok(None);
    }
    let mut out = serde_json::Map::new();
    for (wire, directive) in [
        ("modelProvider", "model_provider"),
        ("model", "model"),
        ("reasoningEffort", "reasoning_effort"),
    ] {
        if let Some(v) = selection.get(wire).filter(|v| v.is_string()) {
            out.insert(directive.into(), v.clone());
        }
    }
    Ok(Some(out))
}

fn interactive_intent(prior: &Value, harness: &str) -> Value {
    let mut intent = super::context::without_operator_choice(super::context::without_directives(
        prior["lastAppliedIntentJson"].clone(),
    ));
    let map = intent.as_object_mut().unwrap();
    for key in [
        "selection",
        "execution",
        "initialPrompt",
        "omitPriming",
        "attachments",
    ] {
        map.shift_remove(key);
    }
    intent["harness"]["interactive"] = true.into();
    intent["summonDirectives"] = json!({"harness":harness});
    intent
}

fn mint(server: &Shared, fence: &Fence<'_>, body: &Value, key: &str) -> Result<Attempt, ApiError> {
    let node = server.federation.node_id();
    let mode = body["mode"].as_str().unwrap_or_default();
    let attempt = server.write(|store| {
        let tx = sql(store.sqlite.unchecked_transaction())?;
        if let Some(attempt) = Attempt::read(&tx, key)? {
            attempt.check(fence, Some(body), false)?;
            return Ok(None);
        }
        let eligible = eligibility(store, fence, node)?;
        require_eligible(fence, body, &eligible)?;
        let prior = eligible.prior.as_ref().unwrap();
        let Some(next) = fence.generation.checked_add(1) else {
            return Err(ApiError::bad("generation cannot advance", Some(fence.detail())));
        };
        let intent = interactive_intent(prior, eligible.harness.expect("eligible harness"));
        let continue_session = mode == "continue";
        let seed = if continue_session { eligible.seed } else { Value::Null };
        let mut event = json!({"created":true,"priorHostSessionId":fence.host,"reason":"session-revival","requestId":key,"mode":mode});
        if !continue_session {
            event["source"] = seat_restart::SOURCE.into();
            event["onBehalfOf"] = body["onBehalfOf"].clone();
            event["transcriptRuntimeId"] = body["transcriptRuntimeId"].clone();
        }
        let host = resume::mint_in(&tx, prior, next, Some(&intent),
            continue_session.then_some(&prior["continuation"]), event)?;
        sql(tx.execute(
            "INSERT INTO session_revivals(request_id,request_json,successor_host_session_id,intent_json,continuation_json,outcome) VALUES (?,?,?,?,?,'unknown')",
            params![key, body.to_string(), host, intent.to_string(), seed.to_string()],
        ))?;
        sql(tx.commit())?;
        Ok::<_, ApiError>(Some(host))
    })?;
    if attempt.is_some() {
        server.ledger_committed();
    }
    Attempt::read(&server.read()?.sqlite, key)?.ok_or_else(|| fence.missing())
}

/// Who reached the recap door: a local caller, whose headers carry the
/// module's identity, or the seat's home receiving an origin-authorized
/// forward (T-17111), whose origin already ran that check.
#[derive(Clone, Copy)]
pub enum Caller<'a> {
    Local(&'a HeaderMap),
    Peer,
}

/// `POST /v1/sessions/revival`. A recap for a seat homed on another node is
/// authorized here and runs there.
pub async fn door(server: &Shared, headers: &HeaderMap, body: Value) -> Result<Response, ApiError> {
    if body["mode"] == replace::MODE {
        return replace::door(server, headers, body).await;
    }
    if body["mode"] == "recap"
        && let Some(home) = federation::seat_forward::door_home(server, &body).await?
    {
        authorize(server, Caller::Local(headers), &body)?;
        return federation::seat_forward::forward_door(server, &home, "revival", body).await;
    }
    post(server, Caller::Local(headers), body).await
}

pub async fn post(server: &Shared, caller: Caller<'_>, body: Value) -> Result<Response, ApiError> {
    if body["mode"] == replace::MODE {
        return replace::post(server, body).await;
    }
    // The routing selector is checked against the host, never stored.
    let mut body = body;
    let scope = body
        .as_object_mut()
        .and_then(|m| m.remove("scopeRef"))
        .map(|scope| json!({"scopeRef":scope}));
    let map = body
        .as_object()
        .ok_or_else(|| ApiError::bad("body must be a JSON object", None))?;
    seat_restart::unknown_fields(
        map,
        &[
            "hostSessionId",
            "expectedGeneration",
            "requestId",
            "mode",
            "retryStart",
            "firstTurn",
            "transcriptRuntimeId",
            "onBehalfOf",
        ],
    )?;
    let key = required(body["requestId"].as_str(), "requestId")?;
    let fence = Fence {
        host: required(body["hostSessionId"].as_str(), "hostSessionId")?,
        generation: generation(body["expectedGeneration"].as_i64())?,
        key: Some(key),
    };
    if let Some(scope) = &scope {
        federation::seat_forward::check_host_scope(server, scope, fence.host)?;
    }
    let retry = match map.get("retryStart") {
        None => false,
        Some(Value::Bool(true)) => true,
        _ => {
            return Err(ApiError::bad(
                "retryStart must be true when present",
                Some(fence.detail()),
            ));
        }
    };
    let node = server.federation.node_id();
    let (original, retry_revision) = {
        let store = server.read()?;
        let attempt = Attempt::read(&store.sqlite, key)?;
        if let Some(attempt) = &attempt {
            attempt.check(&fence, Some(&body), retry)?;
            authorize(server, caller, &body)?;
            // Ordinary replays only observe, including while a launch is in flight.
            let answer = receipt(&store, key, attempt, node)?;
            if !retry || answer["outcome"] != "start_retry" {
                return Ok(Json(answer).into_response());
            }
        } else {
            authorize(server, caller, &body)?;
            if retry {
                return Err(fence.missing());
            }
            require_eligible(&fence, &body, &eligibility(&store, &fence, node)?)?;
        }
        let original = store
            .session(fence.host)?
            .ok_or_else(|| ApiError::missing_host(fence.host))?;
        (original, attempt.map(|a| a.start_revision))
    };
    // The detached task owns the launch even if the caller loses the reply.
    let task_server = server.clone();
    let job = tokio::spawn(async move {
        let server = &task_server;
        // Replays have already returned. Cover both mint and retry through launch.
        let _admission = (body["mode"] == "recap")
            .then(|| crate::server::lifecycle::admission_lease(server))
            .transpose()?;
        let _write = server.owner_writes.enter().ok_or_else(|| {
            ApiError::domain(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime_unavailable",
                "the HRC owner is shutting down",
                None,
            )
        })?;
        let fence = Fence {
            host: body["hostSessionId"].as_str().unwrap_or_default(),
            generation: body["expectedGeneration"].as_i64().unwrap_or_default(),
            key: body["requestId"].as_str(),
        };
        let key = fence.key.unwrap_or_default();
        let scope = original["scopeRef"].as_str().unwrap_or_default();
        let lane = hrc_store::storage_lane(original["laneRef"].as_str().unwrap_or("main"));
        let summon = federation::summon::SummonRequest {
            scope_ref: scope,
            lane_ref: Some(lane),
            path: "archived-successor",
            intent: "implicit",
            known_session: Some(true),
            origin: Some("local"),
            capability_hint: Some(
                json!({"placement":original["lastAppliedIntentJson"]["placement"]}),
            ),
            provision: original["lastAppliedIntentJson"].get("provision").cloned(),
        };
        federation::summon::with_summon_authority(server, summon, || async {
            let _seat = broker::seat_gate(server, scope, lane).await;
            let existing = Attempt::read(&server.read()?.sqlite, key)?;
            match existing {
                Some(attempt) => {
                    attempt.check(&fence, Some(&body), retry)?;
                    if retry
                        && attempt.outcome == "start_retry"
                        && retry_revision == Some(attempt.start_revision)
                    {
                        launch(server, key, attempt, None).await?;
                    }
                }
                None if retry => return Err(fence.missing()),
                None => {
                    restart::refuse_participant(server, &original, "session revival")?;
                    let attempt = mint(server, &fence, &body, key)?;
                    launch(server, key, attempt, None).await?;
                }
            }
            let db = server.read()?;
            let attempt = Attempt::read(&db.sqlite, key)?.ok_or_else(|| fence.missing())?;
            receipt(&db, key, &attempt, server.federation.node_id())
        })
        .await
    });
    Ok(Json(job.await.map_err(anyhow::Error::from)??).into_response())
}

fn authorize(server: &Shared, caller: Caller<'_>, body: &Value) -> Result<(), ApiError> {
    match body["mode"].as_str() {
        Some("recap") => {
            if let Caller::Local(headers) = caller {
                authorize_principal(
                    server,
                    headers,
                    "revive a reaped session with recap",
                    seat_restart::MODULE_PRINCIPAL,
                    seat_restart::MODULE_SCOPE,
                )?;
            }
            if body["retryStart"] != true {
                required(body["transcriptRuntimeId"].as_str(), "transcriptRuntimeId")?;
                required(body["firstTurn"].as_str(), "firstTurn")?;
                let by = &body["onBehalfOf"];
                if !(by.is_object() || by.as_str().is_some_and(|s| !s.trim().is_empty())) {
                    return Err(ApiError::bad(
                        "onBehalfOf is required",
                        Some(json!({"field":"onBehalfOf"})),
                    ));
                }
            }
        }
        Some("continue") => {
            if ["firstTurn", "transcriptRuntimeId", "onBehalfOf"]
                .iter()
                .any(|field| body.get(field).is_some())
            {
                return Err(ApiError::bad("recap fields require mode recap", None));
            }
        }
        _ => {
            return Err(ApiError::bad(
                "mode must be continue or recap",
                Some(json!({"field":"mode"})),
            ));
        }
    }
    Ok(())
}

fn settle(
    server: &Shared,
    key: &str,
    outcome: &str,
    error: Option<ApiError>,
    first_turn: Option<Value>,
) -> Result<(), ApiError> {
    server.write(|db| sql(db.sqlite.execute(
        "UPDATE session_revivals SET outcome=?,code=?,message=?,first_turn_json=CASE WHEN json_extract(first_turn_json,'$.delivered')=1
                 THEN first_turn_json ELSE COALESCE(?,first_turn_json) END WHERE request_id=?",
        params![outcome, error.as_ref().map(|e| e.code), error.map(|e| e.message), first_turn.map(|v| v.to_string()), key],
    )))?;
    Ok(())
}

fn start_failed(server: &Shared, key: &str, code: &str, message: &str) -> Result<(), ApiError> {
    server.write(|db| {
        sql(db.sqlite.execute(
            "UPDATE session_revivals SET outcome='start_retry',code=?,message=? WHERE request_id=? AND outcome='unknown'",
            params![code, message, key],
        ))
    })?;
    Ok(())
}

/// Positive broker acceptance is independent of snapshot and launch readback.
pub(super) fn accepted(
    server: &Shared,
    key: &str,
    run_id: &str,
    submission_id: &str,
) -> Result<(), ApiError> {
    server.write(|db| {
        sql(db.sqlite.execute(
            "UPDATE session_revivals SET first_turn_json=? WHERE request_id=?",
            params![
                json!({"delivered":true,"via":"birth","runId":run_id,"submissionId":submission_id})
                    .to_string(),
                key
            ],
        ))
    })?;
    Ok(())
}

/// The caller holds the continuity gate from the binding/read through birth.
async fn launch(
    server: &Shared,
    key: &str,
    attempt: Attempt,
    note: Option<&str>,
) -> Result<(), ApiError> {
    // A replace has stopped a session by now, so nothing here is a refusal.
    let replace = attempt.request["mode"] == replace::MODE;
    let refused = if replace { "start_retry" } else { "refused" };
    let session = {
        let db = server.read()?;
        let session = db
            .session(&attempt.host)?
            .ok_or_else(|| ApiError::missing_host(&attempt.host))?;
        if session["status"] != "active"
            || head(&db, &session)?.is_none_or(|head| head["hostSessionId"] != attempt.host)
        {
            return Ok(());
        }
        if effective_seed(&db.sqlite, &session)? != attempt.seed
            || latest_runtimes(&db, &session)?.iter().any(runtime_live)
        {
            return settle(server, key, refused, Some(successor_changed()), None);
        }
        session
    };
    if attempt.outcome == "start_retry" {
        // Claim exactly the revision observed by this caller. A failed retry
        // can return to start_retry while a duplicate is still queued.
        let claimed = server.write(|db| sql(db.sqlite.execute(
            "UPDATE session_revivals SET outcome='unknown',operation_id=NULL,code=NULL,message=NULL,start_revision=start_revision+1,
             first_turn_json=CASE WHEN json_extract(first_turn_json,'$.delivered')=1 THEN first_turn_json END
             WHERE request_id=? AND outcome='start_retry' AND start_revision=?",
            params![key, attempt.start_revision],
        )))?;
        if claimed == 0 {
            return Ok(());
        }
    }
    let prompt = if attempt.first_turn["delivered"] == true {
        ""
    } else {
        attempt.request["firstTurn"].as_str().unwrap_or_default()
    };
    let run = format!("run-{}", uuid::Uuid::new_v4());
    let origin = json!({"actor":seat_restart::MODULE_PRINCIPAL,"kind":seat_restart::SOURCE,"causationRef":key});
    let birth = |intent: Value| broker::Birth {
        session: session.clone(),
        intent,
        prompt,
        run_id: &run,
        idempotency: None,
        origin: (!prompt.is_empty()).then_some(&origin),
        submission_origin: None,
        door: Some("invoke"),
        response_format: None,
        first_turn_timeout_ms: None,
        early_steer: None,
        attach: None,
    };
    let revival = broker::Revival {
        key,
        seed: &attempt.seed,
        note,
    };
    let mut result = broker::birth_revival(server, birth(attempt.intent.clone()), revival).await;
    // The revival pins the predecessor's harness and lets the model follow the
    // profile, as a resume does. When ASP refuses the profile's model under
    // that harness (a profile that moved to another provider), keep the model
    // and effort the predecessor runtime ran with. The compile refused before
    // anything was written, so exactly one second birth is safe.
    if let Err(error) = &result
        && compile::profile_model_refused(error)
        && attempt.intent["summonDirectives"]["model"].is_null()
    {
        let ran = {
            let db = server.read()?;
            let prior = attempt.request["hostSessionId"]
                .as_str()
                .or_else(|| attempt.request["resume"]["hostSessionId"].as_str());
            predecessor_model(&db, prior)?
        };
        if let Some(ran) = ran {
            let mut intent = attempt.intent.clone();
            for (k, v) in ran {
                intent["summonDirectives"][k] = v;
            }
            result = broker::birth_revival(server, birth(intent), revival).await;
        }
    }
    match result {
        Ok(body) if replace => replace::confirm(server, key, &body["runtimeId"]).await,
        Ok(body) => {
            let first_turn = (!prompt.is_empty() && body["submissionId"].is_string()).then(||
                json!({"delivered":true,"via":"birth","runId":body["runId"],"submissionId":body["submissionId"]}));
            settle(server, key, "started", None, first_turn)
        }
        Err(error)
            if matches!(
                error.code,
                "revival_successor_changed" | "unsupported_launch_target" | "aspd_compile_rejected"
            ) =>
        {
            settle(
                server,
                key,
                refused,
                Some(error),
                (!prompt.is_empty()).then(|| json!({"delivered":false,"reason":"launch_refused"})),
            )
        }
        Err(error) => {
            let db = server.read()?;
            let attempt = Attempt::read(&db.sqlite, key)?.expect("revival attempt was committed");
            // The broker must commit its graph before sending invocation.start.
            // A missing record for an assigned operation proves nothing.
            let unsent = match attempt.operation {
                None => true,
                Some(op) => sql(db
                    .sqlite
                    .query_row(
                        "SELECT o.status='prepared' OR (o.status='failed' AND
                         EXISTS(SELECT 1 FROM runtimes r WHERE r.runtime_id=o.runtime_id
                                AND r.lifecycle_terminal_reason='broker_start_refused'))
                     FROM runtime_operations o WHERE o.operation_id=?",
                        [op],
                        |r| r.get::<_, bool>(0),
                    )
                    .optional())?
                .unwrap_or(false),
            };
            let outcome = if unsent { "start_retry" } else { "unknown" };
            let first_turn = (unsent && !prompt.is_empty())
                .then(|| json!({"delivered":false,"reason":"launch_failed"}));
            let message = if replace {
                error.message.as_str()
            } else {
                "the revival runtime did not confirm startup"
            };
            let error = ApiError::domain(error.status, error.code, message, None);
            settle(server, key, outcome, Some(error), first_turn)
        }
    }
}
