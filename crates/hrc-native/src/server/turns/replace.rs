//! `mode: "replace"` of `/v1/sessions/revival` (T-18565): end a seat's live
//! session and continue an earlier one on the same seat, as a new generation.
//!
//! Everything is decided and done under the seat's start gate, and the request
//! is recorded before anything is told to stop. `refused` is decided only
//! before that, so a stop that was sent never reads back as a refusal. No
//! successor is made until the recorded processes of the old session are gone.
//!
//! An attempt that isn't running in this process is settled by whoever reads
//! it next, from evidence only ([`settle_from_evidence`]).
use super::{Attempt, accepted_seed, interactive_intent, launch, settle, sql, start_failed};
use crate::server::{
    ApiError, Shared, broker, context,
    federation::{
        seat_forward::{self, Forward},
        summon::{SummonRequest, with_summon_authority},
    },
    generations::{Generation, Seat, invalid, seat_of},
    hrcpty, lease,
    lifecycle::{admission_lease, authorize_principal},
    projection::db,
    resume, seat_restart,
};
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub const MODE: &str = "replace";
const UNREACHABLE: &str = "seat_home_unreachable";
/// How long a start has to show that the harness holds the conversation. The
/// slowest of 1,600 starts on max3 took 10 seconds to report it.
const CONFIRM_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// The generations the note names one by one.
const NOTE_LIMIT: usize = 20;

/// Requests this process is working on. Nobody else settles them.
#[derive(Default)]
pub struct InFlight(Mutex<HashSet<String>>);
struct Working<'a>(&'a InFlight, String);
impl InFlight {
    fn take(&self, id: &str) -> Option<Working<'_>> {
        let fresh = self.0.lock().unwrap().insert(id.to_owned());
        fresh.then(|| Working(self, id.to_owned()))
    }
}
impl Drop for Working<'_> {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().remove(&self.1);
    }
}

#[derive(Clone)]
struct Session {
    host: String,
    generation: i64,
}
impl Session {
    fn parse(value: &Value, field: &'static str) -> Result<Self, ApiError> {
        let host = value["hostSessionId"]
            .as_str()
            .filter(|s| !s.trim().is_empty());
        let generation = value["generation"].as_i64().filter(|n| *n > 0);
        match (host, generation, value.as_object().map(|m| m.len())) {
            (Some(host), Some(generation), Some(2)) => Ok(Self {
                host: host.to_owned(),
                generation,
            }),
            _ => Err(invalid(
                format!("{field} must be {{hostSessionId, generation}}"),
                field,
            )),
        }
    }
    fn wire(&self) -> Value {
        json!({"hostSessionId":self.host,"generation":self.generation})
    }
    fn is(&self, generation: &Generation) -> bool {
        self.host == generation.host && self.generation == generation.number
    }
}

#[derive(Clone)]
struct Request {
    id: String,
    scope: String,
    lane: String,
    resume: Session,
    stop: Option<Session>,
    on_behalf_of: Value,
}

impl Request {
    fn parse(body: &Value) -> Result<Self, ApiError> {
        let map = body
            .as_object()
            .ok_or_else(|| invalid("body must be a JSON object", "body"))?;
        let fields = [
            "mode",
            "scopeRef",
            "laneRef",
            "requestId",
            "resume",
            "stop",
            "onBehalfOf",
        ];
        if let Some(key) = map.keys().find(|k| !fields.contains(&k.as_str())) {
            return Err(invalid(format!("unknown field \"{key}\""), key));
        }
        let (id, scope, lane) = names(
            body["requestId"].as_str(),
            body["scopeRef"].as_str(),
            body.get("laneRef"),
        )?;
        let by = &body["onBehalfOf"];
        if !(by.is_object() || by.as_str().is_some_and(|s| !s.trim().is_empty())) {
            return Err(invalid("onBehalfOf is required", "onBehalfOf"));
        }
        let resume = Session::parse(&body["resume"], "resume")?;
        let stop = map
            .get("stop")
            .map(|stop| Session::parse(stop, "stop"))
            .transpose()?;
        if stop.as_ref().is_some_and(|stop| stop.host == resume.host) {
            return Err(invalid("stop and resume name the same session", "stop"));
        }
        Ok(Self {
            id,
            scope,
            lane,
            resume,
            stop,
            on_behalf_of: by.clone(),
        })
    }

    /// What a repeat of this request has to match.
    fn stored(&self) -> Value {
        let mut out = json!({"mode":MODE,"scopeRef":self.scope,"laneRef":self.lane,"resume":self.resume.wire()});
        if let Some(stop) = &self.stop {
            out["stop"] = stop.wire();
        }
        out
    }

    /// An answer this node gives for a request that has no record here.
    fn unrecorded(&self, outcome: &str, code: &str, message: &str) -> Value {
        let mut out = json!({"requestId":self.id,"outcome":outcome,"resumed":self.resume.wire(),"code":code,"message":message});
        if let Some(stop) = self.stop.as_ref().filter(|_| outcome == "unknown") {
            out["stopped"] = stop.wire();
        }
        out
    }
}

fn names(
    id: Option<&str>,
    scope: Option<&str>,
    lane: Option<&Value>,
) -> Result<(String, String, String), ApiError> {
    let id = id
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("requestId must be a non-empty string", "requestId"))?;
    let lane = match lane {
        None => None,
        Some(lane) => Some(
            lane.as_str()
                .ok_or_else(|| invalid("laneRef must be a lane", "laneRef"))?,
        ),
    };
    let (scope, lane) = seat_of(scope, lane)?;
    Ok((id.to_owned(), scope.to_owned(), lane.to_owned()))
}

fn conflict(id: &str) -> ApiError {
    ApiError::domain(
        StatusCode::CONFLICT,
        "idempotency_key_conflict",
        "requestId already belongs to a different request",
        Some(json!({"requestId":id})),
    )
}

/// The errors a caller can act on. Any other one leaves the outcome unknown.
fn callers_mistake(code: &str) -> bool {
    matches!(
        code,
        "not_authorized" | "invalid_input" | "idempotency_key_conflict" | "request_not_found"
    )
}

/// Another node's answer is a receipt, or an error the caller can act on.
fn answered(status: StatusCode, answer: &Value) -> bool {
    status.is_success() && answer["outcome"].is_string()
        || answer["error"]["code"]
            .as_str()
            .is_some_and(callers_mistake)
}

fn known(
    result: Result<Value, ApiError>,
    unknown: impl FnOnce(&str, &str) -> Value,
) -> Result<Value, ApiError> {
    match result {
        Err(error) if !callers_mistake(error.code) => Ok(unknown(error.code, &error.message)),
        other => other,
    }
}

/// `POST`, on the node the caller reached.
pub async fn door(server: &Shared, headers: &HeaderMap, body: Value) -> Result<Response, ApiError> {
    authorize_principal(
        server,
        headers,
        "resume an earlier session in place of the live one",
        seat_restart::MODULE_PRINCIPAL,
        seat_restart::MODULE_SCOPE,
    )?;
    let request = Request::parse(&body)?;
    let refused = |cause: &str| {
        let answer = request.unrecorded("refused", UNREACHABLE, cause);
        Ok(Json(answer).into_response())
    };
    let home = match seat_forward::door_home(server, &body).await {
        Ok(home) => home,
        Err(error) => return refused(&error.message),
    };
    let Some(home) = home else {
        return post(server, body).await;
    };
    match seat_forward::forward_replace(server, &home, body).await {
        Forward::Answered(status, answer) if answered(status, &answer) => {
            Ok((status, Json(answer)).into_response())
        }
        Forward::NotSent(cause) => refused(&cause),
        Forward::Answered(_, answer) => Ok(Json(
            request.unrecorded(
                "unknown",
                answer["error"]["code"]
                    .as_str()
                    .unwrap_or("home_answer_unreadable"),
                answer["error"]["message"]
                    .as_str()
                    .unwrap_or("the seat's machine gave no readable answer"),
            ),
        )
        .into_response()),
        Forward::Lost(cause) => {
            Ok(Json(request.unrecorded("unknown", "home_answer_lost", &cause)).into_response())
        }
    }
}

/// `GET`, on the node the caller reached. Only the seat's home can say that it
/// never recorded the request.
pub async fn get(
    server: &Shared,
    query: &HashMap<String, String>,
    peer: bool,
) -> Result<Response, ApiError> {
    let lane = query.get("laneRef").map(|lane| json!(lane));
    let (id, scope, lane) = names(
        query.get("requestId").map(String::as_str),
        query.get("scopeRef").map(String::as_str),
        lane.as_ref(),
    )?;
    let unknown = |code: &str, message: &str| json!({"requestId":id,"outcome":"unknown","code":code,"message":message});
    match seat_forward::door_home(server, &json!({"scopeRef":scope})).await {
        Ok(None) => {}
        Err(error) => return Ok(Json(unknown(UNREACHABLE, &error.message)).into_response()),
        // A forwarded read never forwards again.
        Ok(Some(home)) if peer => {
            let cause = format!("the seat is homed on {home}");
            return Ok(Json(unknown(UNREACHABLE, &cause)).into_response());
        }
        Ok(Some(home)) => {
            let cause = match seat_forward::read_replace(server, &home, query).await {
                Ok((status, answer)) if answered(status, &answer) => {
                    return Ok((status, Json(answer)).into_response());
                }
                Ok((status, _)) => format!("{home} gave no readable answer (HTTP {status})"),
                Err(cause) => cause,
            };
            return Ok(Json(unknown(UNREACHABLE, &cause)).into_response());
        }
    }
    let read = async {
        let attempt = Attempt::read(&server.read()?.sqlite, &id)?.ok_or_else(|| {
            ApiError::domain(
                StatusCode::NOT_FOUND,
                "request_not_found",
                "this machine never recorded that request",
                Some(json!({"requestId":id})),
            )
        })?;
        if attempt.request["mode"] != MODE
            || attempt.request["scopeRef"] != scope
            || attempt.request["laneRef"] != lane
        {
            return Err(conflict(&id));
        }
        receipt(server, &id).await
    };
    known(read.await, unknown).map(|answer| Json(answer).into_response())
}

/// `POST` on the seat's home.
pub async fn post(server: &Shared, body: Value) -> Result<Response, ApiError> {
    let request = Request::parse(&body)?;
    let result = async {
        if let Some(attempt) = Attempt::read(&server.read()?.sqlite, &request.id)? {
            same(&attempt, &request)?;
            return receipt(server, &request.id).await;
        }
        // The detached task owns the work even if the caller stops waiting.
        let (task_server, task_request) = (server.clone(), request.clone());
        tokio::spawn(async move { run(&task_server, &task_request).await })
            .await
            .map_err(anyhow::Error::from)?
    };
    known(result.await, |code, message| {
        request.unrecorded("unknown", code, message)
    })
    .map(|answer| Json(answer).into_response())
}

fn same(attempt: &Attempt, request: &Request) -> Result<(), ApiError> {
    let mut recorded = attempt.request.clone();
    if let Some(map) = recorded.as_object_mut() {
        map.remove("onBehalfOf");
        map.remove("currentSession");
    }
    if recorded == request.stored() {
        Ok(())
    } else {
        Err(conflict(&request.id))
    }
}

/// A refusal is this request's outcome, and nothing else changes.
struct Refusal {
    code: &'static str,
    message: String,
    current: Option<Value>,
}

async fn run(server: &Shared, request: &Request) -> Result<Value, ApiError> {
    let _admission = admission_lease(server)?;
    let _write = server.owner_writes.enter().ok_or_else(|| {
        ApiError::domain(
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime_unavailable",
            "the HRC owner is shutting down",
            None,
        )
    })?;
    let source = server.read()?.session(&request.resume.host)?;
    let applied = source.map_or(Value::Null, |s| s["lastAppliedIntentJson"].clone());
    let summon = SummonRequest {
        scope_ref: &request.scope,
        lane_ref: Some(&request.lane),
        path: "archived-successor",
        intent: "implicit",
        known_session: Some(true),
        origin: Some("local"),
        capability_hint: Some(json!({"placement":applied["placement"]})),
        provision: applied.get("provision").cloned(),
    };
    let entered = AtomicBool::new(false);
    let result = with_summon_authority(server, summon, || async {
        entered.store(true, Ordering::SeqCst);
        let _seat = broker::seat_gate(server, &request.scope, &request.lane).await;
        under_gate(server, request).await
    })
    .await;
    match result {
        // The summon gate refused the seat here, before anything was checked.
        Err(error) if !entered.load(Ordering::SeqCst) => {
            let code = if error.status.is_server_error() {
                UNREACHABLE
            } else {
                "unsupported_launch_target"
            };
            let refusal = Refusal {
                code,
                message: error.message,
                current: None,
            };
            refuse(server, request, &refusal)?;
        }
        other => other?,
    }
    receipt(server, &request.id).await
}

async fn under_gate(server: &Shared, request: &Request) -> Result<(), ApiError> {
    if let Some(attempt) = Attempt::read(&server.read()?.sqlite, &request.id)? {
        return same(&attempt, request);
    }
    let unproven = settle_others(server, request).await?;
    let node = server.federation.node_id();
    let load = || -> Result<Seat, ApiError> {
        Seat::load(&*server.read()?, node, &request.scope, &request.lane, |g| {
            g.host == request.resume.host
        })
    };
    let seat = load()?;
    let source = match admit(&seat, request, &unproven, node) {
        Ok(source) => source,
        Err(refusal) => return refuse(server, request, &refusal),
    };
    let harness = seat.generations[source].harness().unwrap_or_default();
    let prior = server
        .read()?
        .session(&request.resume.host)?
        .ok_or_else(|| ApiError::missing_host(&request.resume.host))?;
    let host = format!("hsid-{}", uuid::Uuid::new_v4());
    let intent = interactive_intent(&prior, harness);
    let seed = accepted_seed(&prior["continuation"]);
    // Recorded before anything is told to stop.
    let _working = server.replacing.take(&request.id);
    record(server, request, &host, "unknown", None, &intent, &seed)?;

    if let Some(head) = seat.head() {
        for id in head.live_runtimes().chain(unproven.iter().cloned()) {
            let runtime = db::runtime(&server.read()?.sqlite, &id)?;
            let Some(runtime) = runtime else { continue };
            if !context::end_proven(server, &runtime, "session-replaced").await? {
                let message = "the live session was told to stop, but its process has not ended";
                let error =
                    ApiError::domain(StatusCode::CONFLICT, "stop_unconfirmed", message, None);
                return settle(server, &request.id, "unknown", Some(error), None);
            }
        }
        context::unbind_surfaces(server, &head.host, "session-replaced")?;
    }

    let seat = load()?;
    let number = seat.generations.first().map_or(1, |g| g.number + 1);
    let note = note(&seat, request, number);
    let displaced = seat
        .head()
        .map(|g| g.host.clone())
        .filter(|head| *head != request.resume.host);
    server.write(|store| {
        let tx = sql(store.sqlite.unchecked_transaction())?;
        let mut event = json!({"created":true,"priorHostSessionId":request.resume.host,"reason":"session-revival",
            "mode":MODE,"requestId":request.id,"source":seat_restart::SOURCE,"onBehalfOf":request.on_behalf_of});
        if let Some(displaced) = &displaced {
            event["displacedHostSessionId"] = displaced.as_str().into();
        }
        resume::mint_as(&tx, &host, &prior, number, Some(&intent), Some(&prior["continuation"]), event)?;
        sql(tx.commit())
    })?;
    server.ledger_committed();
    let attempt = Attempt::read(&server.read()?.sqlite, &request.id)?
        .ok_or_else(|| ApiError::missing_host(&host))?;
    launch(server, &request.id, attempt, note.as_deref()).await
}

/// A harness that no longer has the conversation can still start and then exit:
/// Claude does, about three seconds later. The start counts once the harness
/// reports the conversation, or has lived for [`CONFIRM_WAIT`] (Muse reports it
/// only with its first turn).
pub(super) async fn confirm(server: &Shared, id: &str, runtime: &Value) -> Result<(), ApiError> {
    let rt = db::runtime(&server.read()?.sqlite, runtime.as_str().unwrap_or_default())?
        .ok_or_else(|| ApiError::missing_host("the resumed session's runtime"))?;
    let deadline = tokio::time::Instant::now() + CONFIRM_WAIT;
    while tokio::time::Instant::now() < deadline && !reported(server, &rt)? {
        if let Some(said) = harness_exited(&rt).await {
            return refused_by_harness(server, id, &rt, &said).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    settle(server, id, "started", None, None)
}

fn reported(server: &Shared, rt: &db::Rt) -> Result<bool, ApiError> {
    sql(server.read()?.sqlite.query_row(
        "SELECT EXISTS(SELECT 1 FROM broker_invocation_events INDEXED BY idx_broker_invocation_events_invocation_type_seq
         WHERE invocation_id=? AND type='continuation.updated')",
        [&rt.active_invocation_id],
        |r| r.get(0),
    ))
}

/// The last lines on the screen of a harness that has exited. None while it
/// runs, or when its supervisor doesn't answer.
async fn harness_exited(rt: &db::Rt) -> Option<String> {
    let (socket, pid) = hrcpty::substrate(rt)?;
    let status = lease::hrcpty_status(&socket, pid).await?;
    lease::hrcpty_dead_reason(rt, Some(&status))?;
    let screen = hrcpty::capture(&socket).await.unwrap_or_default();
    let lines: Vec<&str> = screen["text"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    Some(lines[lines.len().saturating_sub(3)..].join(" "))
}

/// Its supervisor keeps the screen of an exited harness, so end that as well:
/// nothing may be left running on the seat.
async fn refused_by_harness(
    server: &Shared,
    id: &str,
    rt: &db::Rt,
    said: &str,
) -> Result<(), ApiError> {
    context::end_proven(server, rt, "resume-refused-by-harness").await?;
    let message = if said.is_empty() {
        "the agent's program exited right after it was started".to_owned()
    } else {
        format!("the agent's program exited right after it was started: {said}")
    };
    start_failed(server, id, "harness_exited", &message)
}

/// The source to resume, or why the request changes nothing.
fn admit(
    seat: &Seat,
    request: &Request,
    unproven: &Option<String>,
    node: &str,
) -> Result<usize, Refusal> {
    let refusal = |code, message: &str| Refusal {
        code,
        message: message.to_owned(),
        current: None,
    };
    let stale = |message: &str| {
        Refusal {
        current: seat.head().map(|head| {
            let session = json!({"scopeRef":seat.scope,"laneRef":hrc_store::canonical_lane(&seat.lane),
                                 "hostSessionId":head.host,"generation":head.number});
            super::identity(&session, head.running().map(|r| r.id.as_str()), node)
        }),
        ..refusal("stale_context", message)
    }
    };
    let head = seat.head();
    match &request.stop {
        Some(stop) if !head.is_some_and(|head| stop.is(head)) => {
            return Err(stale("the seat has moved to another session"));
        }
        None if unproven.is_some() || head.is_some_and(|head| head.running().is_some()) => {
            return Err(stale("a session is running on the seat"));
        }
        _ => {}
    }
    let source = seat
        .find(&request.resume.host)
        .filter(|i| request.resume.is(&seat.generations[*i]))
        .ok_or_else(|| refusal("unknown_session", "the seat has no such session"))?;
    match seat.refusal(source) {
        None => Ok(source),
        Some("current") => Err(stale("the session to resume is running")),
        Some("continued_later") => Err(refusal(
            "continued_later",
            "this conversation was already continued later",
        )),
        Some(code) => Err(refusal(code, "this conversation can't be resumed")),
    }
}

fn refuse(server: &Shared, request: &Request, refusal: &Refusal) -> Result<(), ApiError> {
    let host = format!("hsid-{}", uuid::Uuid::new_v4());
    record(
        server,
        request,
        &host,
        "refused",
        Some(refusal),
        &Value::Null,
        &Value::Null,
    )
}

fn record(
    server: &Shared,
    request: &Request,
    host: &str,
    outcome: &str,
    refusal: Option<&Refusal>,
    intent: &Value,
    seed: &Value,
) -> Result<(), ApiError> {
    let mut stored = request.stored();
    stored["onBehalfOf"] = request.on_behalf_of.clone();
    if let Some(current) = refusal.and_then(|r| r.current.as_ref()) {
        stored["currentSession"] = current.clone();
    }
    server.write(|store| {
        sql(store.sqlite.execute(
            "INSERT INTO session_revivals(request_id,request_json,successor_host_session_id,intent_json,continuation_json,outcome,code,message)
             VALUES (?,?,?,?,?,?,?,?)",
            params![request.id, stored.to_string(), host, intent.to_string(), seed.to_string(), outcome,
                refusal.map(|r| r.code), refusal.map(|r| r.message.as_str())],
        ))
    })?;
    Ok(())
}

/// Settle the seat's other open requests. Answers the runtime a stop is still
/// not proven for: it counts as running whatever a sweep wrote on its row.
async fn settle_others(server: &Shared, request: &Request) -> Result<Option<String>, ApiError> {
    let open: Vec<String> = {
        let db = server.read()?;
        let mut stmt = sql(db.sqlite.prepare(
            "SELECT request_id FROM session_revivals WHERE outcome='unknown' AND json_extract(request_json,'$.mode')=?
             AND json_extract(request_json,'$.scopeRef')=? AND json_extract(request_json,'$.laneRef')=?",
        ))?;
        sql(stmt
            .query_map(params![MODE, request.scope, request.lane], |r| r.get(0))
            .and_then(Iterator::collect))?
    };
    let mut unproven = None;
    for id in open {
        settle_from_evidence(server, &id).await?;
        let db = server.read()?;
        let Some(attempt) = Attempt::read(&db.sqlite, &id)? else {
            continue;
        };
        if attempt.outcome == "unknown"
            && attempt.code.as_deref() == Some("stop_unconfirmed")
            && let Some(runtime) = newest_runtime(&db, &attempt.request["stop"]["hostSessionId"])?
        {
            unproven = Some(runtime);
        }
    }
    Ok(unproven)
}

fn newest_runtime(db: &hrc_store::Store, host: &Value) -> Result<Option<String>, ApiError> {
    sql(db
        .sqlite
        .query_row(
            "SELECT runtime_id FROM runtimes WHERE host_session_id=? ORDER BY created_at DESC, runtime_id DESC LIMIT 1",
            [host.as_str()],
            |r| r.get(0),
        )
        .optional())
}

/// Settle an attempt this process isn't working on:
/// - `started`, if the new session's runtime is live or took a turn;
/// - start failed, if the session to stop has ended with its processes gone,
///   or none was named, and the new session has no live runtime.
///
/// Otherwise it stays unknown.
async fn settle_from_evidence(server: &Shared, id: &str) -> Result<(), ApiError> {
    let Some(_working) = server.replacing.take(id) else {
        return Ok(());
    };
    let Some(attempt) = Attempt::read(&server.read()?.sqlite, id)? else {
        return Ok(());
    };
    if attempt.outcome != "unknown" {
        return Ok(());
    }
    let Some(_write) = server.owner_writes.enter() else {
        return Ok(());
    };
    let (runtimes, took_turn): (Vec<db::Rt>, bool) = {
        let db = server.read()?;
        let runtimes = db
            .runtimes_where("host_session_id=?", [&attempt.host])?
            .iter()
            .map(db::rt_record)
            .filter(context::live)
            .collect();
        let took_turn = sql(db.sqlite.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE host_session_id=? AND started_at IS NOT NULL)",
            [&attempt.host],
            |r| r.get(0),
        ))?;
        (runtimes, took_turn)
    };
    if took_turn {
        return settle(server, id, "started", None, None);
    }
    if let Some(rt) = runtimes.first() {
        if let Some(said) = harness_exited(rt).await {
            return refused_by_harness(server, id, rt, &said).await;
        }
        let running = ["ready", "busy", "idle", "awaiting_input"];
        // A start or an end still in progress proves nothing yet.
        return if running.contains(&rt.status.as_str()) {
            settle(server, id, "started", None, None)
        } else {
            Ok(())
        };
    }
    if let Some(host) = attempt.request["stop"]["hostSessionId"].as_str() {
        let runtimes = {
            let db = server.read()?;
            let newest = newest_runtime(&db, &json!(host))?;
            db.runtimes_where("host_session_id=?", [host])?
                .iter()
                .map(db::rt_record)
                .filter(|rt| context::live(rt) || newest.as_ref() == Some(&rt.runtime_id))
                .collect::<Vec<_>>()
        };
        for runtime in runtimes {
            if !context::end_if_gone(server, &runtime, "session-replaced").await? {
                return Ok(());
            }
        }
    }
    let error = match (&attempt.code, attempt.message) {
        (Some(code), message) if code != "stop_unconfirmed" => {
            return start_failed(server, id, code, &message.unwrap_or_default());
        }
        _ => "the earlier conversation was not started",
    };
    start_failed(server, id, "not_started", error)
}

/// What happened to the request, settled first if it can be.
async fn receipt(server: &Shared, id: &str) -> Result<Value, ApiError> {
    settle_from_evidence(server, id).await?;
    let db = server.read()?;
    let attempt =
        Attempt::read(&db.sqlite, id)?.ok_or_else(|| ApiError::missing_host("the request"))?;
    // The table's `start_retry` is a start that failed with nothing running.
    let outcome = match attempt.outcome.as_str() {
        "start_retry" => "start_failed",
        other => other,
    };
    let mut out = json!({"requestId":id,"outcome":outcome,"resumed":attempt.request["resume"]});
    if outcome != "refused"
        && let Some(stop) = attempt.request.get("stop")
    {
        out["stopped"] = stop.clone();
    }
    if outcome == "started" {
        if let Some(session) = db.session(&attempt.host)? {
            let runtime = match &attempt.operation {
                Some(operation) => sql(db
                    .sqlite
                    .query_row(
                        "SELECT runtime_id FROM runtime_operations WHERE operation_id=?",
                        [operation],
                        |r| r.get::<_, String>(0),
                    )
                    .optional())?,
                None => None,
            };
            out["session"] =
                super::identity(&session, runtime.as_deref(), server.federation.node_id());
        }
        return Ok(out);
    }
    for (field, value) in [("code", &attempt.code), ("message", &attempt.message)] {
        if let Some(value) = value {
            out[field] = value.as_str().into();
        }
    }
    if let Some(current) = attempt.request.get("currentSession") {
        out["currentSession"] = current.clone();
    }
    Ok(out)
}

/// `2027-01-01T19:31:42.388Z` as `2027-01-01 19:31 UTC`.
fn at(timestamp: &str) -> String {
    match (timestamp.get(..10), timestamp.get(11..16)) {
        (Some(day), Some(time)) => format!("{day} {time} UTC"),
        _ => timestamp.to_owned(),
    }
}

/// What the resumed conversation is told, once. It stays in that
/// conversation's history, so it uses only generation numbers and absolute
/// times. None when nothing ran in between.
fn note(seat: &Seat, request: &Request, number: i64) -> Option<String> {
    let source = seat.find(&request.resume.host)?;
    let between: Vec<usize> = (0..source)
        .filter(|i| seat.generations[*i].took_turn)
        .collect();
    if between.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = between
        .iter()
        .take(NOTE_LIMIT)
        .map(|i| {
            let g = &seat.generations[*i];
            let end = seat
                .ended_at(*i)
                .map_or_else(String::new, |t| format!(" to {}", at(t)));
            format!("- generation {}: {}{end}", g.number, at(&g.created_at))
        })
        .collect();
    lines.reverse();
    if between.len() > NOTE_LIMIT {
        lines.insert(
            0,
            format!("- {} earlier generations", between.len() - NOTE_LIMIT),
        );
    }
    Some(format!(
        "Note from HRC: this conversation ended as generation {} at {} and was resumed as generation {number} at {}. In between, this seat ran other conversations, which this one has not seen:\n{}\nFiles and tasks may have changed in that time.",
        request.resume.generation,
        at(seat.ended_at(source).unwrap_or_default()),
        at(&hrc_store::timestamp()),
        lines.join("\n"),
    ))
}
