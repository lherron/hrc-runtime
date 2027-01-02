//! POST /v1/runs/prepare-attached and /v1/runs/resume-attached
//! (turn-dispatch-attached-run-handlers.ts, broker/controller bc-events.ts
//! pauseForAttachedInvocationStart, bc-submission.ts attached start gate).
//!
//! The door the operator's `hrc run` uses: a birth parks after its start graph
//! commits, the daemon answers `prepared` with the attach descriptor, the CLI
//! attaches tmux and resumes, and only then does the invocation start. A live
//! seat answers `started` at once.
use super::{
    ApiError, Shared, broker, lease,
    projection::db,
    surfaces, turns,
    turns::{admission::unavailable, parse},
};
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, task::JoinHandle};
use uuid::Uuid;

const READY_TIMEOUT: Duration = Duration::from_millis(120_000);
const RESUME_TIMEOUT: Duration = Duration::from_millis(120_000);

/// A prepared start waiting for its resume (PendingAttachedRunOperation).
pub struct Pending {
    resume: oneshot::Sender<Result<(), String>>,
    result: JoinHandle<Result<Value, ApiError>>,
}

struct Request {
    host: String,
    intent: Value,
    fresh_pty: bool,
    allow_stale: bool,
    prompt: Option<String>,
}

/// parsePrepareAttachedRunRequest over parseEnsureRuntimeRequest.
fn request(body: &Value) -> Result<Request, ApiError> {
    if !body.is_object() && !body.is_array() {
        return Err(ApiError::bad(
            "request body must be an object",
            Some(json!({})),
        ));
    }
    let host = body["hostSessionId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::bad(
                "hostSessionId is required",
                Some(json!({"field":"hostSessionId"})),
            )
        })?
        .to_owned();
    if !body["intent"].is_object() && !body["intent"].is_array() {
        return Err(ApiError::domain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "missing_runtime_intent",
            "intent is required",
            Some(json!({})),
        ));
    }
    let fresh_pty = match body.get("restartStyle") {
        None => false,
        Some(v) if v == "reuse_pty" => false,
        Some(v) if v == "fresh_pty" => true,
        Some(_) => {
            return Err(ApiError::bad(
                "restartStyle must be \"reuse_pty\" or \"fresh_pty\"",
                Some(json!({})),
            ));
        }
    };
    let allow_stale = match body.get("allowStaleGeneration") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(ApiError::bad(
                "allowStaleGeneration must be a boolean",
                Some(json!({"field":"allowStaleGeneration"})),
            ));
        }
    };
    // parseRuntimeIntent runs in the return literal, after the two options.
    parse::require_harness(&body["intent"])?;
    let mut intent = parse::runtime_intent(&body["intent"]);
    if !intent["selection"].is_object() {
        intent["selection"] = json!({});
    }
    // The attached door always puts an operator terminal on the seat.
    intent["selection"]["presentation"] = true.into();
    let prompt = match body.get("prompt") {
        None => None,
        Some(Value::String(p)) => (!p.trim().is_empty()).then(|| p.clone()),
        Some(_) => {
            return Err(ApiError::bad(
                "prompt must be a string",
                Some(json!({"field":"prompt"})),
            ));
        }
    };
    Ok(Request {
        host,
        intent,
        fresh_pty,
        allow_stale,
        prompt,
    })
}

/// toStartRuntimeResponse
pub(in crate::server) fn start_response(
    server: &Shared,
    runtime_id: &str,
) -> Result<Value, ApiError> {
    let rt = super::runtimes::runtime(server, runtime_id)?;
    let mut out = json!({});
    if let Some(identity) = rt.get("identity") {
        out["identity"] = identity.clone();
    }
    for key in ["runtimeId", "hostSessionId", "transport", "status"] {
        out[key] = rt[key].clone();
    }
    out["supportsInFlightInput"] = rt["supportsInflightInput"].clone();
    Ok(out)
}

/// startRuntimeForSession on the attached door: the scope's live broker
/// runtime is selected as-is; otherwise a promptless birth parks on the gate.
pub async fn start(
    server: &Shared,
    session: Value,
    intent: Value,
    gate: Option<&Mutex<Option<broker::AttachGate>>>,
) -> Result<Value, ApiError> {
    start_carrying(server, session, intent, gate, None)
        .await
        .map(|(started, _)| started)
}

/// The host session's newest runtime, after its liveness is settled, when a
/// start would select it.
async fn live_runtime(server: &Shared, host: &str) -> Result<Option<db::Rt>, ApiError> {
    let newest = || -> Result<Option<db::Rt>, ApiError> {
        let db = server.read()?;
        let id: Option<String> = db
            .sqlite
            .query_row(
                "SELECT runtime_id FROM runtimes WHERE host_session_id=? ORDER BY created_at DESC, runtime_id DESC LIMIT 1",
                [host],
                |r| r.get(0),
            )
            .optional()
            .map_err(anyhow::Error::from)?;
        Ok(match id {
            Some(id) => db::runtime(&db.sqlite, &id)?,
            None => None,
        })
    };
    let Some(rt) = newest()? else {
        return Ok(None);
    };
    lease::reconcile_liveness(server, &rt.runtime_id).await?;
    Ok(newest()?.filter(|r| {
        r.controller_kind.as_deref() == Some("harness-broker")
            && r.status != "failed"
            && !lease::unavailable(&r.status)
    }))
}

/// `fresh_pty` (`--force-restart`): end the live runtime and keep its
/// conversation, so the start that follows births a runtime that resumes it.
/// ASP admits the selection first: a start it would refuse leaves the live
/// seat alone. The caller needs the terminate door's authority over the
/// runtime it ends. Returns the session as the retirement left it.
pub async fn replace_live(
    server: &Shared,
    headers: &HeaderMap,
    session: Value,
    intent: &Value,
) -> Result<Value, ApiError> {
    let host = session["hostSessionId"].as_str().unwrap_or("").to_owned();
    let _seat = broker::session_gate(server, &session).await;
    broker::require_active_host(server, &session)?;
    let Some(rt) = live_runtime(server, &host).await? else {
        return Ok(session);
    };
    super::lifecycle::authorize_operator(
        server,
        headers,
        "replace a live runtime",
        Some(&rt.runtime_id),
    )?;
    let current = || -> Result<Value, ApiError> {
        server
            .read()?
            .session(&host)?
            .ok_or_else(|| ApiError::missing_host(&host))
    };
    let session = current()?;
    let seed = super::revival::effective_seed(&server.read()?.sqlite, &session)?;
    broker::admit_selection(server, &session, intent, &seed).await?;
    super::control::retire(server, &rt, "replaced by a forced restart", "force-restart").await?;
    current()
}

/// A caller prompt and its minted run (T-14472, claim-and-start coldBirth).
/// It rides a birth only when this start births inside the continuity gate.
pub struct Carry<'a> {
    pub prompt: &'a str,
    pub run_id: &'a str,
    /// A repeat of a recorded claim: an earlier attempt may have delivered it.
    pub replayed: bool,
}

/// Selection admitted by ASP before an exact Force startup. A fresh operation
/// expects no reusable conversation. An exact reopen keeps the admitted seed.
pub struct SuccessorStart {
    pub selection: Value,
    pub seed: Value,
    pub fresh: bool,
    pub staged_selection: Option<Value>,
}

impl SuccessorStart {
    pub fn conflict(&self, session: &Value, reason: &str, observed: &Value) -> ApiError {
        ApiError::domain(
            StatusCode::CONFLICT,
            "successor_provision_conflict",
            "the exact successor cannot start with the admitted selection and conversation",
            Some(
                json!({"hostSessionId":session["hostSessionId"],"generation":session["generation"],
                "reason":reason,"requestedSelection":Self::selection(&self.selection),
                "observedSelection":Self::selection(observed)}),
            ),
        )
    }

    fn selection(selection: &Value) -> Value {
        if selection["harness"].as_str().is_none() || selection["model"].as_str().is_none() {
            return Value::Null;
        }
        json!({"harness":selection["harness"],"modelProvider":selection["modelProvider"],
            "model":selection["model"],"reasoningEffort":selection["reasoningEffort"]})
    }

    pub fn check_seed(&self, db: &hrc_store::Store, session: &Value) -> Result<(), ApiError> {
        let host = session["hostSessionId"].as_str().unwrap_or_default();
        let current = db
            .session(host)?
            .ok_or_else(|| ApiError::missing_host(host))?;
        if super::revival::effective_seed(&db.sqlite, &current)? != self.seed {
            return Err(self.conflict(session, "continuation_changed", &Value::Null));
        }
        Ok(())
    }

    pub fn check_plan(
        &self,
        session: &Value,
        selection: &Value,
        seed: &Value,
    ) -> Result<(), ApiError> {
        let observed = Self::selection(selection);
        if observed.is_null() || observed != Self::selection(&self.selection) {
            return Err(self.conflict(session, "selection_mismatch", selection));
        }
        if !self.matches_seed(seed) {
            return Err(self.conflict(session, "continuation_mismatch", selection));
        }
        Ok(())
    }

    fn matches_seed(&self, frozen: &Value) -> bool {
        if self.seed.is_null() {
            return frozen.is_null();
        }
        let family = |v: &Value| {
            v["provider"]
                .as_str()
                .and_then(super::compile::provider_family)
        };
        frozen["key"] == self.seed["key"]
            && frozen["kind"] == self.seed["kind"]
            && family(frozen) == family(&self.seed)
    }

    fn check_live(
        &self,
        server: &Shared,
        session: &Value,
        rt: &db::Rt,
        claim_intent: Option<&Value>,
    ) -> Result<(), ApiError> {
        let store = server.read()?;
        let Some(invocation) = &rt.active_invocation_id else {
            return Err(self.conflict(session, "frozen_selection_unavailable", &Value::Null));
        };
        let frozen: Option<(String, String)> = store
            .sqlite
            .query_row(
                "SELECT json_extract(preparation_json, '$.admission.plan.selection'),
                    COALESCE(json_extract(spec_projection_json, '$.continuation'), 'null')
             FROM broker_invocations JOIN runtime_operations USING (operation_id)
             WHERE invocation_id=? AND broker_invocations.runtime_id=?
               AND startup_method='broker.startInvocationFromRequest'
               AND json_type(preparation_json, '$.admission.plan.selection')='object'",
                (invocation, &rt.runtime_id),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(anyhow::Error::from)?;
        let Some((selection, spec)) = frozen else {
            return Err(self.conflict(session, "frozen_selection_unavailable", &Value::Null));
        };
        let selection: Value = serde_json::from_str(&selection).map_err(anyhow::Error::from)?;
        let frozen_seed: Value = serde_json::from_str(&spec).map_err(anyhow::Error::from)?;
        let observed = Self::selection(&selection);
        let requested = Self::selection(&self.selection);
        let compatible = if let Some(intent) = claim_intent {
            let explicit = |field: &str, raw_field: &str| {
                intent["selection"][field].is_string()
                    || intent["summonDirectives"][raw_field].is_string()
            };
            requested["harness"] == observed["harness"]
                && requested["model"] == observed["model"]
                && (!explicit("modelProvider", "model_provider")
                    || requested["modelProvider"] == observed["modelProvider"])
                && (!explicit("reasoningEffort", "reasoning_effort")
                    || requested["reasoningEffort"] == observed["reasoningEffort"])
        } else {
            requested == observed
        };
        if observed.is_null() || !compatible {
            return Err(self.conflict(session, "selection_mismatch", &selection));
        }
        if claim_intent.is_some() {
            return Ok(());
        }
        let host = session["hostSessionId"].as_str().unwrap_or_default();
        let current = store
            .session(host)?
            .ok_or_else(|| ApiError::missing_host(host))?;
        let seed = super::revival::effective_seed(&store.sqlite, &current)?;
        if self.fresh && !frozen_seed.is_null() {
            return Err(self.conflict(session, "continuation_mismatch", &selection));
        }
        // A fresh birth can subsequently publish its own continuation. A
        // desktop binding has no event from this invocation and cannot prove it.
        if seed != self.seed || !self.matches_seed(&frozen_seed) {
            let reported: bool = store
                .sqlite
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM broker_invocation_events
                 WHERE invocation_id=?1 AND type='continuation.updated'
                   AND projection_status='applied' AND evidence_origin IS NULL
                   AND json_extract(broker_event_json, '$.key')=?2
                   AND json_extract(broker_event_json, '$.provider')=?3)",
                    (invocation, seed["key"].as_str(), seed["provider"].as_str()),
                    |row| row.get(0),
                )
                .map_err(anyhow::Error::from)?;
            if !reported {
                return Err(self.conflict(session, "continuation_changed", &selection));
            }
        }
        Ok(())
    }
}

pub async fn start_successor(
    server: &Shared,
    session: Value,
    intent: Value,
    carry: Option<Carry<'_>>,
    successor: &SuccessorStart,
) -> Result<(Value, Option<Value>), ApiError> {
    start_selected(
        server,
        session,
        intent,
        None,
        carry,
        SelectionCheck::Successor(successor),
    )
    .await
}

pub async fn start_claim(
    server: &Shared,
    session: Value,
    intent: Value,
    carry: Option<Carry<'_>>,
) -> Result<(Value, Option<Value>), ApiError> {
    let directives = super::compile::summon_directives(&intent).unwrap_or(Value::Null);
    let explicit = (intent["selection"]["harness"].is_string()
        || directives["harness"].is_string())
        && (intent["selection"]["model"].is_string() || directives["model"].is_string());
    let check = if explicit {
        SelectionCheck::Claim
    } else {
        SelectionCheck::None
    };
    start_selected(server, session, intent, None, carry, check).await
}

enum SelectionCheck<'a> {
    None,
    Claim,
    Successor(&'a SuccessorStart),
}

/// `start` that may carry a prompt into the birth it makes. The second value
/// is the birth's delivery evidence (runId, the launch run's broker
/// submissionId) when this call's birth carried the prompt, and None when the
/// start selected a live runtime and delivered nothing.
pub async fn start_carrying(
    server: &Shared,
    session: Value,
    intent: Value,
    gate: Option<&Mutex<Option<broker::AttachGate>>>,
    carry: Option<Carry<'_>>,
) -> Result<(Value, Option<Value>), ApiError> {
    start_selected(server, session, intent, gate, carry, SelectionCheck::None).await
}

async fn start_selected(
    server: &Shared,
    mut session: Value,
    intent: Value,
    gate: Option<&Mutex<Option<broker::AttachGate>>>,
    carry: Option<Carry<'_>>,
    check: SelectionCheck<'_>,
) -> Result<(Value, Option<Value>), ApiError> {
    let successor = match check {
        SelectionCheck::Successor(successor) => Some(successor),
        _ => None,
    };
    let requested_tools = super::compile::requested_tools(&intent)?;
    // The attached door marks the selected seat operator-attach-pending.
    let attach_door = gate.is_some();
    let host = session["hostSessionId"].as_str().unwrap_or("").to_owned();
    // T-12418: select-or-birth is one decision per continuity (broker::seat_gate).
    let seat = broker::session_gate(server, &session).await;
    broker::require_active_host(server, &session)?;
    if successor.is_some() {
        let current = server
            .read()?
            .session(&host)?
            .ok_or_else(|| ApiError::missing_host(&host))?;
        if current["generation"] != session["generation"] {
            return Err(ApiError::domain(
                StatusCode::CONFLICT,
                "stale_context",
                "the successor generation changed",
                Some(
                    json!({"hostSessionId":host,"expectedGeneration":session["generation"],
                    "activeGeneration":current["generation"]}),
                ),
            ));
        }
        session = current;
    }
    // A runtime is on record before anything launches, so only a repeat that
    // finds none may carry its prompt: an earlier attempt could have sent it
    // (T-18447). A lone live runtime is the first attempt's own.
    let recorded: i64 = server
        .read()?
        .sqlite
        .query_row(
            "SELECT COUNT(*) FROM runtimes WHERE host_session_id=?",
            [&host],
            |r| r.get(0),
        )
        .map_err(anyhow::Error::from)?;
    let repeat = carry.as_ref().is_some_and(|c| c.replayed);
    let withheld = || json!({"delivered":false,"reason":"delivery_not_confirmed"});
    if let Some(rt) = live_runtime(server, &host).await? {
        if let Some(successor) = successor {
            successor.check_live(server, &session, &rt, None)?;
            if carry.is_some() {
                return Err(ApiError::domain(
                    StatusCode::CONFLICT,
                    "first_turn_birth_lost",
                    "a competing birth won the successor; no first turn was delivered",
                    Some(
                        json!({"hostSessionId":host,"generation":session["generation"],"runtimeId":rt.runtime_id}),
                    ),
                ));
            }
        } else if matches!(check, SelectionCheck::Claim) {
            let selection =
                broker::admit_selection(server, &session, &intent, &Value::Null).await?;
            let admitted = SuccessorStart {
                selection,
                seed: Value::Null,
                fresh: false,
                staged_selection: None,
            };
            admitted.check_live(server, &session, &rt, Some(&intent))?;
        }
        super::compile::require_runtime_tools(server, &rt, requested_tools)?;
        drop(seat);
        turns::publish_presentation(server, &rt.runtime_id, attach_door)?;
        return Ok((
            start_response(server, &rt.runtime_id)?,
            (repeat && recorded > 1).then(withheld),
        ));
    }
    let withhold = repeat && recorded > 0;
    let carry = carry.filter(|_| !withhold);
    if let Some(successor) = successor {
        let db = server.read()?;
        successor.check_seed(&db, &session)?;
        if let Some(rt) = db
            .runtimes_where("host_session_id=?", [&host])?
            .into_iter()
            .find(|r| {
                r["status"]
                    .as_str()
                    .is_some_and(|s| s != "failed" && !lease::unavailable(s))
            })
        {
            return Err(successor.conflict(
                &session,
                "runtime_already_serving",
                &rt["runtimeStateJson"]["selection"],
            ));
        }
    }
    // Only a birth inside the gate carries the prompt (T-12418 single birth).
    let (prompt, run_id) = match &carry {
        Some(c) => (c.prompt, c.run_id.to_owned()),
        None => ("", format!("run-{}", Uuid::new_v4())),
    };
    let attach = gate.and_then(|g| g.lock().unwrap().take());
    let birth = broker::Birth {
        session,
        intent,
        prompt,
        run_id: &run_id,
        idempotency: None,
        origin: None,
        submission_origin: None,
        door: Some("invoke"),
        response_format: None,
        first_turn_timeout_ms: None,
        early_steer: None,
        attach,
    };
    let body = match successor {
        Some(successor) => broker::birth_successor(server, birth, successor).await,
        None => broker::birth(server, birth).await,
    };
    drop(seat);
    let body = body?;
    let runtime_id = body["runtimeId"].as_str().unwrap_or("").to_owned();
    // The birth published its presentation; the attached door publishes again
    // (attachedRunSelected), an ordinary start does not.
    if attach_door {
        turns::publish_presentation(server, &runtime_id, true)?;
    }
    // A run-carrying birth returns only with the launch run's submission id.
    let delivered = (!prompt.is_empty())
        .then(|| json!({"runId":body["runId"],"submissionId":body["submissionId"]}))
        .or_else(|| withhold.then(withheld));
    Ok((start_response(server, &runtime_id)?, delivered))
}

fn elapsed(since: Instant) -> f64 {
    (since.elapsed().as_secs_f64() * 10_000.0).round() / 10.0
}

/// runtimeIdFromAttachedRunResult
fn result_runtime(result: &Value) -> Option<String> {
    result["runtimeId"].as_str().map(str::to_owned)
}

pub async fn prepare(
    server: &Shared,
    headers: &HeaderMap,
    body: Value,
) -> Result<Response, ApiError> {
    let req = request(&body)?;
    let session = {
        let db = server.read()?;
        db.session(&req.host)?
    }
    .ok_or_else(|| ApiError::missing_host(&req.host))?;
    let session = if req.prompt.is_none() {
        super::context::auto_rotate(server, session, req.allow_stale, "prepare-attached-run")
            .await?
    } else {
        session
    };
    let session = if req.fresh_pty {
        replace_live(server, headers, session, &req.intent).await?
    } else {
        session
    };
    let started_at = Instant::now();
    let pending_start_id = format!("attached-{}", Uuid::new_v4());
    let (ready_tx, ready_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    let gate = broker::AttachGate {
        pending_start_id: pending_start_id.clone(),
        ready: ready_tx,
        resume: resume_rx,
    };
    let operation = {
        let server = server.clone();
        let session = session.clone();
        tokio::spawn(async move {
            let gate = Mutex::new(Some(gate));
            match req.prompt {
                Some(prompt) => {
                    turns::attached_turn(
                        &server,
                        session,
                        &req.intent,
                        &prompt,
                        req.allow_stale,
                        &gate,
                    )
                    .await
                }
                None => start(&server, session, req.intent, Some(&gate)).await,
            }
        })
    };
    let save_at = Instant::now();
    let mut phases = vec![json!({"id":"save-preparation","status":"ok","ms":elapsed(save_at)})];
    let broker_at = Instant::now();
    let mut operation = operation;
    let ids = |runtime: Option<&str>| {
        let mut ids = json!({"pendingStartId":pending_start_id,"hostSessionId":req.host});
        if let Some(r) = runtime {
            ids["runtimeId"] = r.into();
        }
        ids
    };
    // The race: the gate reports ready (prepared) or the operation finishes
    // without one (a live seat: started).
    let ready = tokio::select! {
        ready = ready_rx => ready.ok(),
        _ = tokio::time::sleep(READY_TIMEOUT) => {
            operation.abort();
            return Err(fail(unavailable(
                format!("attached broker start did not become ready within {}ms", READY_TIMEOUT.as_millis()),
                json!({"pendingStartId":pending_start_id,"timeoutMs":READY_TIMEOUT.as_millis() as u64}),
            ), phases, ids(None), started_at));
        }
    };
    match ready {
        Some(runtime_id) => {
            phases.push(json!({"id":"broker-start","status":"ok","ms":elapsed(broker_at)}));
            phases.push(json!({"id":"broker-ready","status":"ok","ms":elapsed(broker_at),"limitMs":READY_TIMEOUT.as_millis() as u64}));
            let attach = surfaces::descriptor_value(server, &runtime_id, false)?;
            server.attached.lock().unwrap().insert(
                pending_start_id.clone(),
                Pending {
                    resume: resume_tx,
                    result: operation,
                },
            );
            // The resume deadline: an unclaimed prepared start is cancelled.
            let expiry = server.clone();
            let id = pending_start_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(RESUME_TIMEOUT).await;
                if let Some(p) = expiry.attached.lock().unwrap().remove(&id) {
                    let _ = p
                        .resume
                        .send(Err(format!("attached run resume deadline expired: {id}")));
                }
            });
            Ok(Json(json!({"status":"prepared","pendingStartId":pending_start_id,"hostSessionId":req.host,"runtimeId":runtime_id,"attach":attach,"diagnostics":{"releases":{},"ids":ids(Some(&runtime_id)),"phases":phases}})).into_response())
        }
        None => {
            // No gate fired: the operation either finished or failed first.
            let result = match (&mut operation).await {
                Ok(r) => r,
                Err(e) => Err(anyhow::anyhow!("attached run task failed: {e}").into()),
            };
            drop(resume_tx);
            let result = match result {
                Ok(r) => r,
                Err(error) => {
                    phases.push(json!({"id":"broker-start","status":"error","ms":elapsed(broker_at),"reason":error.message}));
                    phases.push(json!({"id":"broker-ready","status":"not-reached","reason":"broker start failed"}));
                    return Err(fail(error, phases, ids(None), started_at));
                }
            };
            phases.push(json!({"id":"broker-start","status":"ok","ms":elapsed(broker_at)}));
            phases.push(json!({"id":"broker-ready","status":"skipped","reason":"start completed without an attach gate"}));
            let runtime_id = result_runtime(&result).ok_or_else(|| {
                ApiError::from(anyhow::anyhow!(
                    "attached start completed without runtime identity"
                ))
            })?;
            let attach = surfaces::descriptor_value(server, &runtime_id, false)?;
            Ok(Json(json!({"status":"started","result":result,"attach":attach,"diagnostics":{"releases":{},"ids":ids(Some(&runtime_id)),"phases":phases}})).into_response())
        }
    }
}

/// A runtime_unavailable failure carries the phases, ids, failing phase and elapsed time.
fn fail(mut error: ApiError, phases: Vec<Value>, ids: Value, started: Instant) -> ApiError {
    if error.code == "runtime_unavailable" {
        let mut detail = error.detail.take().unwrap_or(json!({}));
        let failing = phases
            .iter()
            .find(|p| p["status"] == "error")
            .map(|p| p["id"].clone());
        detail["phases"] = Value::Array(phases);
        detail["ids"] = ids;
        if detail.get("failingPhase").is_none()
            && let Some(f) = failing
        {
            detail["failingPhase"] = f;
        }
        detail["elapsedMs"] = elapsed(started).into();
        error.detail = Some(detail);
    }
    error
}

pub async fn resume(server: &Shared, body: Value) -> Result<Response, ApiError> {
    if !body.is_object() && !body.is_array() {
        return Err(ApiError::bad(
            "request body must be an object",
            Some(json!({})),
        ));
    }
    let id = body["pendingStartId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::bad(
                "pendingStartId is required",
                Some(json!({"field":"pendingStartId"})),
            )
        })?
        .to_owned();
    let Some(pending) = server.attached.lock().unwrap().remove(&id) else {
        return Err(unavailable(
            "attached run is not pending",
            json!({"pendingStartId":id,"route":"attached-run"}),
        ));
    };
    if pending.resume.send(Ok(())).is_err() {
        return Err(unavailable(
            format!("attached broker start is not pending: {id}"),
            json!({"pendingStartId":id,"code":"broker_attached_start_not_pending","route":"attached-run"}),
        ));
    }
    let result = match pending.result.await {
        Ok(r) => r?,
        Err(e) => return Err(anyhow::anyhow!("attached run task failed: {e}").into()),
    };
    Ok(Json(json!({"status":"started","result":result})).into_response())
}
