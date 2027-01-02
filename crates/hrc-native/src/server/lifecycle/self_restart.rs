//! POST /v1/runtimes/restart-self (self-restart.ts, T-09872). An agent arms a
//! restart of its own seat, named by the lifecycle credential it presents. The
//! intent binds to the broker turn active at arm time; only that turn's
//! committed, non-retained terminal claims it, and the claim rotates the session
//! and hands the successor a resume prompt through the semantic handoff door.
//!
//! Intents live in memory: a daemon restart between arm and turn end loses
//! them, and the agent re-arms. Bun claims from notifyEvent; native has no such
//! hook, so an observer scans committed hrc_events after a cursor while any
//! intent is armed.
use super::{
    ApiError, Shared, context, controller, handoff, lifecycle::credentials, projection::events,
    restart, stderr_json,
};
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::params;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Mutex, time::Duration};

/// A turn-bound restart intent, armed by the seat itself (handoff) or by the
/// seat-restart module (T-14486 door A). One map holds both sources.
#[derive(Clone)]
pub struct Intent {
    /// Identifies this arming, so an executor removes only its own entry.
    pub id: String,
    pub host: String,
    pub runtime_id: String,
    pub generation: i64,
    pub invocation_id: String,
    pub turn_id: String,
    pub source: Source,
}
#[derive(Clone)]
pub enum Source {
    /// The credential-bound self-restart and its seat handoff id.
    Handoff(String),
    Module(Module),
}
#[derive(Clone)]
pub struct Module {
    pub first_turn: Option<String>,
    pub provision: Option<serde_json::Map<String, Value>>,
    pub on_behalf_of: Value,
    pub key: Option<String>,
    pub armed_at: String,
    /// Claimed by its terminal; the entry stays until the outcome is known.
    pub executing: bool,
}
impl Intent {
    fn handoff_id(&self) -> &str {
        match &self.source {
            Source::Handoff(id) => id,
            Source::Module(_) => "",
        }
    }
}
#[derive(Default)]
pub struct State {
    /// One intent per host session, across both sources.
    pub intents: Mutex<HashMap<String, Intent>>,
    /// The last hrc_seq the executor has judged.
    cursor: Mutex<i64>,
    observer: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

enum Body {
    Arm(String),
    Cancel,
}
fn body(raw: &[u8]) -> Result<Body, ApiError> {
    let value = super::parse_body(raw)?;
    let Some(map) = value.as_object() else {
        return Err(ApiError::bad("body must be a JSON object", Some(json!({}))));
    };
    for key in map.keys() {
        if key != "handoffId" && key != "cancel" {
            return Err(ApiError::domain(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown_field",
                format!("unknown field \"{key}\""),
                Some(json!({"field":key})),
            ));
        }
    }
    let handoff = map.get("handoffId");
    if map.get("cancel") == Some(&Value::Bool(true)) && handoff.is_none() {
        return Ok(Body::Cancel);
    }
    if map.get("cancel").is_none()
        && let Some(id) = handoff
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Ok(Body::Arm(id.to_owned()));
    }
    Err(ApiError::bad(
        "body must be exactly {handoffId: string} or {cancel: true}",
        Some(json!({})),
    ))
}
fn refused(code: &str, message: String) -> ApiError {
    ApiError::domain(
        StatusCode::FORBIDDEN,
        "self_restart_refused",
        message,
        Some(json!({"refusal":code})),
    )
}
pub fn base(session: &Value, now: &str, runtime_id: &str) -> events::Ev {
    events::Ev {
        ts: now.to_owned(),
        host_session_id: session["hostSessionId"].as_str().unwrap_or("").to_owned(),
        scope_ref: session["scopeRef"].as_str().unwrap_or("").to_owned(),
        lane_ref: session["laneRef"].as_str().unwrap_or("").to_owned(),
        generation: session["generation"].as_i64().unwrap_or(0),
        runtime_id: Some(runtime_id.to_owned()),
        ..Default::default()
    }
}
pub fn append(
    server: &Shared,
    kind: &str,
    ev: &events::Ev,
    payload: &Value,
) -> Result<(), ApiError> {
    server.write(|db| events::append(&db.sqlite, kind, ev, payload))?;
    server.ledger_committed();
    Ok(())
}

/// handleRestartSelf: arm or cancel the caller's own restart.
pub async fn handle(
    server: &Shared,
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let body = body(raw)?;
    let binding = credentials::verify_caller(server, headers).map_err(|e| {
        stderr_json(
            "warn",
            "session",
            "session.restart_refused",
            json!({"refusal":e.code,"attributedCaller":headers.get("x-hrc-lifecycle-session-ref").and_then(|v|v.to_str().ok())}),
        );
        refused(
            e.code,
            format!("hrc restartme restarts only the calling agent runtime ({})", e.detail),
        )
    })?;
    let (runtime, session) = {
        let db = server.read()?;
        let Some(runtime) = db.runtime(&binding.runtime_id)? else {
            return Err(refused(
                "credential_revoked",
                "the calling runtime is no longer recorded".into(),
            ));
        };
        let host = runtime["hostSessionId"].as_str().unwrap_or("").to_owned();
        let session = db
            .session(&host)?
            .ok_or_else(|| ApiError::missing_host(&host))?;
        (runtime, session)
    };
    let host = session["hostSessionId"].as_str().unwrap_or("").to_owned();
    let runtime_id = binding.runtime_id.as_str();
    let now = hrc_store::timestamp();

    let handoff_id = match body {
        Body::Cancel => {
            let removed = {
                let mut intents = server.self_restart.intents.lock().unwrap();
                match intents.get(&host).map(|i| &i.source) {
                    Some(Source::Handoff(_)) => intents.remove(&host),
                    _ => None,
                }
            };
            if let Some(r) = &removed {
                append(
                    server,
                    "session.restart_cancelled",
                    &base(&session, &now, runtime_id),
                    &json!({"handoffId":r.handoff_id(),"runtimeId":r.runtime_id,"generation":r.generation,"invocationId":r.invocation_id,"turnId":r.turn_id}),
                )?;
            }
            let mut out =
                json!({"outcome":"cancelled","hostSessionId":host,"cancelled":removed.is_some()});
            if let Some(r) = removed {
                out["handoffId"] = r.handoff_id().into();
            }
            return Ok(Json(out).into_response());
        }
        Body::Arm(id) => id,
    };

    // Validate at the authority boundary, after resolving the credential's seat.
    // Only an HRC seat handoff arms a restart; wrkq's own handoff rows are not read.
    let stored = server
        .read()?
        .resolve_seat_handoff(
            &handoff_id,
            Some((
                string(&session["scopeRef"]).as_str(),
                string(&session["laneRef"]).as_str(),
            )),
        )
        .map_err(|e| match e.downcast_ref::<hrc_store::HandoffRefusal>() {
            Some(r) => {
                let mut error = refused(r.code, r.message.clone());
                error.detail = Some(json!({"refusal":r.code,"matches":r.detail["matches"]}));
                error
            }
            None => e.into(),
        })?;
    let Some(value) = stored else {
        return Err(refused(
            "handoff_not_found",
            format!(
                "no HRC seat handoff {handoff_id}; create one with `prae seat handoff create` or `hrc handoff create`"
            ),
        ));
    };
    if value["scopeRef"] != session["scopeRef"]
        || hrc_store::storage_lane(string(&value["laneRef"]).as_str())
            != hrc_store::storage_lane(string(&session["laneRef"]).as_str())
    {
        return Err(refused(
            "handoff_scope_mismatch",
            "handoff belongs to a different seat".into(),
        ));
    }
    let handoff_id = string(&value["id"]);
    if value["state"] != "pending" {
        return Err(refused(
            "handoff_not_pending",
            "handoff is not pending".into(),
        ));
    }

    // Same refusal as fresh-context against a participant: rotation would move
    // the address off a process HRC does not own.
    restart::refuse_participant(server, &session, "self-restart")?;

    // Read before the probe: a terminal that commits while the probe is in
    // flight then still lands after the cursor.
    let floor = high_water(server)?;
    // Bind to the broker turn active NOW: a human-typed interactive turn has a
    // turnId and no run, so runs.activeRunId cannot stand in.
    let probe = if runtime["controllerKind"] == "harness-broker" {
        Some(controller::seat::probe(server, runtime_id, "explicit-probe").await)
    } else {
        None
    };
    let (invocation_id, turn_id) = match &probe {
        Some(Ok(r)) if r["seat"]["state"] == "turn-active" => {
            (string(&r["invocationId"]), string(&r["seat"]["turnId"]))
        }
        _ => {
            let observed = match &probe {
                None => format!(
                    "controller {} has no broker seat",
                    runtime["controllerKind"].as_str().unwrap_or("unknown")
                ),
                Some(Ok(r)) => format!("seat is {}", string(&r["seat"]["state"])),
                Some(Err(e)) => format!("seat probe failed: {}", string(&e["message"])),
            };
            return Err(refused(
                "no_active_turn",
                format!(
                    "hrc restartme must run inside an active turn of the calling runtime ({observed})"
                ),
            ));
        }
    };
    let generation = session["generation"].as_i64().unwrap_or(0);
    let intent = Intent {
        id: uuid::Uuid::new_v4().to_string(),
        host: host.clone(),
        runtime_id: runtime_id.to_owned(),
        generation,
        invocation_id: invocation_id.clone(),
        turn_id: turn_id.clone(),
        source: Source::Handoff(handoff_id.clone()),
    };
    let replaced = arm(
        server,
        intent,
        floor,
        &session,
        &now,
        |replaced| json!({"handoffId":handoff_id,"runtimeId":runtime_id,"generation":generation,"invocationId":invocation_id,"turnId":turn_id,"armedBy":binding.scope_ref,"replaced":replaced}),
    )?;
    Ok(Json(json!({"outcome":"armed","handoffId":handoff_id,"hostSessionId":host,"runtimeId":runtime_id,"generation":generation,"invocationId":invocation_id,"turnId":turn_id,"armedAt":now,"replaced":replaced})).into_response())
}
/// Insert a turn-bound intent (one per host, either source), record
/// session.restart_armed, then look the bound terminal up once directly: a
/// terminal the observer judged before the insert still claims it (T-14486).
/// Returns whether the replaced intent bound the same turn.
pub fn arm(
    server: &Shared,
    intent: Intent,
    floor: i64,
    session: &Value,
    now: &str,
    payload: impl FnOnce(bool) -> Value,
) -> Result<bool, ApiError> {
    let (host, id) = (intent.host.clone(), intent.id.clone());
    let replaced = {
        let mut intents = server.self_restart.intents.lock().unwrap();
        if intents.is_empty() {
            // Nothing armed means nothing was judged since the observer idled;
            // the bound turn's terminal cannot precede the pre-probe floor.
            *server.self_restart.cursor.lock().unwrap() = floor;
        }
        intents
            .insert(host.clone(), intent.clone())
            .is_some_and(|p| {
                p.runtime_id == intent.runtime_id
                    && p.invocation_id == intent.invocation_id
                    && p.turn_id == intent.turn_id
            })
    };
    append(
        server,
        "session.restart_armed",
        &base(session, now, &intent.runtime_id),
        &payload(replaced),
    )?;
    if let Some(seq) = landed(server, &intent, floor)?
        && let Some(claimed) = take(server, &host, |i| i.id == id)
    {
        dispatch(server, claimed, seq);
    }
    Ok(replaced)
}

/// The bound turn's committed, non-retained terminal after `floor`, if any.
fn landed(server: &Shared, intent: &Intent, floor: i64) -> Result<Option<i64>, ApiError> {
    let db = server.read()?;
    let mut stmt = db
        .sqlite
        .prepare(
            "SELECT hrc_seq, payload_json FROM hrc_events WHERE hrc_seq > ? AND host_session_id = ? AND runtime_id = ? AND event_kind IN ('turn.completed','turn.failed','turn.interrupted') AND (evidence_origin IS NULL OR evidence_origin != 'retained') ORDER BY hrc_seq ASC",
        )
        .map_err(anyhow::Error::from)?;
    let rows: Vec<(i64, Option<String>)> = stmt
        .query_map(params![floor, intent.host, intent.runtime_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(anyhow::Error::from)?
        .collect::<Result<_, _>>()
        .map_err(anyhow::Error::from)?;
    Ok(rows.into_iter().find_map(|(seq, payload)| {
        let payload: Value = payload
            .and_then(|p| serde_json::from_str(&p).ok())
            .unwrap_or(Value::Null);
        (payload["invocationId"].as_str() == Some(intent.invocation_id.as_str())
            && payload["turnId"].as_str() == Some(intent.turn_id.as_str()))
        .then_some(seq)
    }))
}

/// Claim the host's armed intent when `matches` holds, under the map lock: a
/// handoff intent leaves the map, a module intent turns executing and stays
/// until its executor records the outcome.
fn take(server: &Shared, host: &str, matches: impl FnOnce(&Intent) -> bool) -> Option<Intent> {
    let mut intents = server.self_restart.intents.lock().unwrap();
    claim_locked(&mut intents, host, matches)
}
fn claim_locked(
    intents: &mut HashMap<String, Intent>,
    host: &str,
    matches: impl FnOnce(&Intent) -> bool,
) -> Option<Intent> {
    let intent = intents.get_mut(host)?;
    if !matches(intent) {
        return None;
    }
    if let Source::Module(m) = &mut intent.source {
        if m.executing {
            return None;
        }
        m.executing = true;
        return Some(intent.clone());
    }
    intents.remove(host)
}

/// Remove an executed module intent, if the entry is still that arming.
pub fn finished(server: &Shared, host: &str, id: &str) {
    let mut intents = server.self_restart.intents.lock().unwrap();
    if intents.get(host).is_some_and(|i| i.id == id) {
        intents.remove(host);
    }
}

/// Run a claimed intent's execute path, detached so the projection that
/// produced the terminal is never held up by (or re-entered from) its own
/// teardown.
fn dispatch(server: &Shared, intent: Intent, seq: i64) {
    let server = server.clone();
    tokio::spawn(async move {
        if let Source::Module(_) = intent.source {
            super::seat_restart::execute_armed(&server, intent, seq).await;
            return;
        }
        let (host, handoff_id) = (intent.host.clone(), intent.handoff_id().to_owned());
        if let Err(error) = execute(&server, intent, seq).await {
            stderr_json(
                "warn",
                "session",
                "session.restart_failed",
                json!({"hostSessionId":host,"handoffId":handoff_id,"error":error.message}),
            );
        }
    });
}

/// The seat row's view of a module intent (T-14486 `armedRestart`).
pub fn armed_restart_for_host(server: &super::Server, host: &str) -> Option<Value> {
    let intents = server.self_restart.intents.lock().unwrap();
    match intents.get(host).map(|i| &i.source) {
        Some(Source::Module(m)) => Some(json!({
            "state": if m.executing { "executing" } else { "armed" },
            "armedAt": m.armed_at,
            "onBehalfOf": m.on_behalf_of
        })),
        _ => None,
    }
}

/// The seat row's view of a module intent (T-14486 `armedRestart`).
pub fn armed_restart(server: &super::Server, rows: &mut [Value]) {
    let intents = server.self_restart.intents.lock().unwrap();
    if intents.is_empty() {
        return;
    }
    for row in rows {
        let Some(host) = row["hostSessionId"].as_str() else {
            continue;
        };
        if let Some(Source::Module(m)) = intents.get(host).map(|i| &i.source) {
            row["armedRestart"] = json!({"state":if m.executing {"executing"} else {"armed"},"armedAt":m.armed_at,"onBehalfOf":m.on_behalf_of});
        }
    }
}
fn string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
pub fn high_water(server: &Shared) -> Result<i64, ApiError> {
    let db = server.read()?;
    Ok(db
        .sqlite
        .query_row("SELECT COALESCE(MAX(hrc_seq),0) FROM hrc_events", [], |r| {
            r.get(0)
        })
        .map_err(anyhow::Error::from)?)
}

/// maybeExecuteSelfRestart over committed rows: a non-retained terminal whose
/// runtime, invocation and turn match an armed intent claims it (delete-
/// returning); any other terminal leaves it armed.
fn claim(server: &Shared) -> anyhow::Result<Vec<(Intent, i64)>> {
    let state = &server.self_restart;
    loop {
        if state.intents.lock().unwrap().is_empty() {
            return Ok(Vec::new());
        }
        let after = *state.cursor.lock().unwrap();
        let rows: Vec<(i64, String, Option<String>, Option<String>)> = {
            let db = server.read()?;
            let mut stmt = db.sqlite.prepare(
            "SELECT hrc_seq, host_session_id, runtime_id, payload_json FROM hrc_events WHERE hrc_seq > ? AND event_kind IN ('turn.completed','turn.failed','turn.interrupted') AND (evidence_origin IS NULL OR evidence_origin != 'retained') ORDER BY hrc_seq ASC LIMIT 500",
        )?;
            stmt.query_map(params![after], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?
        };
        let drained = rows.len() < 500;
        let mut claimed = Vec::new();
        let mut intents = state.intents.lock().unwrap();
        let mut cursor = state.cursor.lock().unwrap();
        for (seq, host, runtime, payload) in rows {
            *cursor = seq;
            let payload: Value = payload
                .and_then(|p| serde_json::from_str(&p).ok())
                .unwrap_or(Value::Null);
            let matches = |i: &Intent| {
                runtime.as_deref() == Some(i.runtime_id.as_str())
                    && payload["invocationId"].as_str() == Some(i.invocation_id.as_str())
                    && payload["turnId"].as_str() == Some(i.turn_id.as_str())
            };
            if let Some(intent) = claim_locked(&mut intents, &host, matches) {
                claimed.push((intent, seq));
            }
        }
        if drained || !claimed.is_empty() {
            return Ok(claimed);
        }
        // No match in this full page: drain the next page without a timer.
    }
}

fn seat_handoff_prompt(value: &Value, prior_generation: i64, next_generation: i64) -> String {
    let id = value["id"].as_str().unwrap();
    let etag = &value["etag"];
    let title = match value["title"].as_str().unwrap_or("").trim() {
        "" => String::new(),
        title => format!(" ({title})"),
    };
    format!(
        "Fresh context after self-restart (generation {prior_generation} → {next_generation}). Pending seat handoff {id}{title}, etag {etag}. Read it with `prae seat handoff get {id} --json`, absorb it, acknowledge it with `prae seat handoff acknowledge {id} --if-match {etag} -m 'Consumed; <retained context>'` (a prae that predates `-m` takes `--note` instead), then continue the work it describes."
    )
}

/// executeSelfRestart: rotate (no relaunch, continuation dropped), deliver the
/// resume prompt to the successor once, then record what happened.
async fn execute(server: &Shared, intent: Intent, terminal_seq: i64) -> Result<(), ApiError> {
    let session = {
        let db = server.read()?;
        db.session(&intent.host)?
            .ok_or_else(|| ApiError::missing_host(&intent.host))?
    };
    let rotation = context::rotate(
        server,
        &session,
        context::Rotation {
            relaunch: false,
            drop_continuation: true,
            runtime_intent: None,
            reason: Some("self-restart".into()),
            claim: None,
            forwarded: None,
        },
    )
    .await?;
    let next = context::session(server, &rotation)?;
    let prior_generation = session["generation"].as_i64().unwrap_or(0);
    let next_generation = next["generation"].as_i64().unwrap_or(0);
    let pending = server.read()?.pending_seat_handoff(
        next["scopeRef"].as_str().unwrap_or(""),
        next["laneRef"].as_str().unwrap_or("main"),
    )?;
    // A handoff created after the arm replaces the armed one.
    let prompted = pending.as_ref().map(|value| value["id"].clone());
    let prompt = if let Some(value) = pending {
        seat_handoff_prompt(&value, prior_generation, next_generation)
    } else {
        format!(
            "Fresh context after self-restart (generation {prior_generation} → {next_generation}). Seat handoff {} was armed for this restart and is no longer pending. Read it with `prae seat handoff get {} --json`, then continue the work it describes.",
            intent.handoff_id(),
            intent.handoff_id()
        )
    };
    let session_ref = format!(
        "{}/lane:{}",
        next["scopeRef"].as_str().unwrap_or(""),
        hrc_store::storage_lane(next["laneRef"].as_str().unwrap_or("main"))
    );
    let delivery = match handoff::submit(
        server,
        &json!({"from":{"kind":"entity","entity":"system"},"to":{"kind":"session","sessionRef":session_ref},"body":prompt}),
    )
    .await
    {
        Ok(started) => {
            json!({"messageId":started["messageId"],"runId":started["runId"],"runtimeId":started["runtimeId"]})
        }
        Err(error) => json!({"error":error.message,"errorCode":error.code}),
    };
    append(
        server,
        "session.restart_executed",
        &base(&session, &hrc_store::timestamp(), &intent.runtime_id),
        &json!({"handoffId":intent.handoff_id(),"promptedHandoffId":prompted,"priorHostSessionId":intent.host,"nextHostSessionId":next["hostSessionId"],"priorGeneration":prior_generation,"nextGeneration":next_generation,"invocationId":intent.invocation_id,"turnId":intent.turn_id,"terminalHrcSeq":terminal_seq,"delivery":delivery}),
    )
}

pub fn start(server: &Shared) {
    assert!(!server.front, "front cannot execute self-restarts");
    let owned = server.clone();
    let mut wake = server.ledger.subscribe();
    let task = tokio::spawn(async move {
        let mut retry = false;
        loop {
            if retry {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                    r = wake.changed() => { if r.is_err() { return; } }
                }
            }
            wake.borrow_and_update();
            retry = false;
            if owned
                .controller
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            let claimed = match claim(&owned) {
                Ok(c) => c,
                Err(error) => {
                    stderr_json(
                        "warn",
                        "session",
                        "session.restart_claim_failed",
                        json!({"error":error.to_string()}),
                    );
                    retry = true;
                    continue;
                }
            };
            let had_claims = !claimed.is_empty();
            for (intent, seq) in claimed {
                dispatch(&owned, intent, seq);
            }
            // A full terminal page may have more intents behind the claims.
            if had_claims {
                continue;
            }
            if !retry && wake.changed().await.is_err() {
                return;
            }
        }
    });
    *server.self_restart.observer.lock().unwrap() = Some(task);
}
pub async fn stop(server: &Shared) {
    let task = server.self_restart.observer.lock().unwrap().take();
    if let Some(task) = task {
        task.abort();
        let _ = task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successor_prompt_names_the_handoff_without_its_body() {
        let handoff = json!({"id":"H-test", "etag":3, "title":"Resume", "body":"Retained context"});
        let prompt = seat_handoff_prompt(&handoff, 1, 2);
        assert_eq!(
            prompt,
            "Fresh context after self-restart (generation 1 → 2). Pending seat handoff H-test (Resume), etag 3. Read it with `prae seat handoff get H-test --json`, absorb it, acknowledge it with `prae seat handoff acknowledge H-test --if-match 3 -m 'Consumed; <retained context>'` (a prae that predates `-m` takes `--note` instead), then continue the work it describes."
        );
        assert!(!prompt.contains("Retained context"));
        let untitled = json!({"id":"H-x", "etag":1, "title":"", "body":"b"});
        assert!(seat_handoff_prompt(&untitled, 4, 5).contains("Pending seat handoff H-x, etag 1."));
    }
}
