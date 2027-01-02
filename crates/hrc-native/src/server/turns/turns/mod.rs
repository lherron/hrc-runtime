//! Turn doors: POST /v1/turns (turn-dispatch-runtime-handlers.ts handleDispatchTurn)
//! and the submission doors (turn-dispatch-submission-handlers.ts handleSubmission),
//! with Bun's public receipt and wait-stage projection.
pub mod admission;
pub(in crate::server) mod early_steer;
pub mod parse;
pub(crate) mod route;
pub(super) mod startup_timing;
pub use route::publish_presentation;

use crate::server::{ApiError, Shared, projection::db};
use admission::{Admitted, Outcome, Request, Target};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

fn terminal_outcome(status: &str) -> Option<&'static str> {
    match status {
        "completed" => Some("completed"),
        "failed" => Some("failed"),
        "cancelled" => Some("cancelled"),
        "zombie" => Some("zombie"),
        _ => None,
    }
}

/// publicDispatchBody: stage/status/replayed/outcome/error over the receipt.
fn public_body(
    mut body: Value,
    stage: &str,
    replayed: bool,
    run: Option<&db::Run>,
    error: Option<(Option<String>, Option<String>)>,
) -> Value {
    let outcome = run.and_then(|r| terminal_outcome(&r.status));
    let status = match stage {
        "accepted" => "accepted",
        "turn_started" => "started",
        _ => outcome.unwrap_or("failed"),
    };
    body["stage"] = stage.into();
    body["status"] = status.into();
    body["replayed"] = replayed.into();
    if let Some(o) = outcome {
        body["outcome"] = o.into();
    }
    if let Some((code, Some(message))) = error {
        let mut e = json!({});
        if let Some(c) = code {
            e["code"] = c.into();
        }
        e["message"] = message.into();
        body["error"] = e;
    }
    body
}
/// The run row and its (error_code, error_message).
type RunError = (Option<db::Run>, Option<(Option<String>, Option<String>)>);
fn run_error(server: &Shared, run_id: &str) -> Result<RunError, ApiError> {
    let db = server.read()?;
    let run = db::run(&db.sqlite, run_id)?;
    let error: Option<(Option<String>, Option<String>)> = db
        .sqlite
        .query_row(
            "SELECT error_code, error_message FROM runs WHERE run_id=?",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    Ok((run, error))
}

/// dispatchPublicSubmission: the receipt as accepted, or terminal when the run already is.
fn dispatched(server: &Shared, body: Value, require_submission: bool) -> Result<Value, ApiError> {
    if require_submission && (body.get("submissionId").is_none() || body.get("admission").is_none())
    {
        return Err(admission::unavailable(
            "broker submission returned no admission identity",
            json!({"hostSessionId":body["hostSessionId"],"runId":body["runId"]}),
        ));
    }
    let run_id = body["runId"].as_str().unwrap_or("").to_owned();
    let (run, error) = run_error(server, &run_id)?;
    let stage = if run
        .as_ref()
        .and_then(|r| terminal_outcome(&r.status))
        .is_some()
    {
        "terminal"
    } else {
        "accepted"
    };
    Ok(public_body(body, stage, false, run.as_ref(), error))
}

/// replayDispatchBody (idempotent replay of a recorded run).
pub fn replay_body(server: &Shared, run_id: &str) -> Result<Value, ApiError> {
    let db = server.read()?;
    let run = db::run(&db.sqlite, run_id)?
        .ok_or_else(|| admission::unavailable("idempotency replay disappeared", json!({})))?;
    let runtime = match &run.runtime_id {
        Some(id) => db::runtime(&db.sqlite, id)?,
        None => None,
    };
    let invocation = run.invocation_id.clone().or_else(|| {
        runtime
            .as_ref()
            .and_then(|r| r.active_invocation_id.clone())
    });
    let first: Option<i64> = db
        .sqlite
        .query_row(
            "SELECT MIN(hrc_seq) FROM hrc_events WHERE run_id=?",
            [run_id],
            |r| r.get(0),
        )
        .map_err(anyhow::Error::from)?;
    let first = match first {
        Some(s) => s,
        None => db
            .sqlite
            .query_row(
                "SELECT COALESCE(MAX(hrc_seq),0)+1 FROM hrc_events",
                [],
                |r| r.get(0),
            )
            .map_err(anyhow::Error::from)?,
    };
    let mut body =
        json!({"runId":run.run_id,"hostSessionId":run.host_session_id,"generation":run.generation});
    if let Some(id) = &run.runtime_id {
        body["runtimeId"] = id.as_str().into();
    }
    body["transport"] = runtime
        .as_ref()
        .map_or(run.transport.clone(), |r| r.transport.clone())
        .into();
    body["supportsInFlightInput"] = match &runtime {
        None => false,
        Some(r) if r.transport == "headless" => false,
        Some(r) => {
            db.sqlite
                .query_row(
                    "SELECT supports_inflight_input FROM runtimes WHERE runtime_id=?",
                    [&r.runtime_id],
                    |x| x.get::<_, i64>(0),
                )
                .map_err(anyhow::Error::from)?
                != 0
        }
    }
    .into();
    match (&invocation, &runtime) {
        (Some(i), _) => body["startIdentity"] = json!({"kind":"broker","invocationId":i}),
        (None, Some(_)) => body["startIdentity"] = json!({"kind":"sdk"}),
        _ => {}
    }
    let mut selector = json!({"runId":run.run_id});
    if let Some(id) = &run.runtime_id {
        selector["runtimeId"] = id.as_str().into();
    }
    selector["generation"] = run.generation.into();
    let mut observation = json!({"lifecycle":{"selector":selector,"fromSeq":first}});
    if let (Some(i), Some(rt)) = (&invocation, &run.runtime_id) {
        observation["broker"] = json!({"selector":{"invocationId":i,"runId":run.run_id,"runtimeId":rt,"generation":run.generation},"afterSeq":0});
    }
    body["observation"] = observation;
    if let Some(s) = &run.broker_submission_id {
        body["submissionId"] = s.as_str().into();
        body["admission"] = "admitted".into();
    }
    let error: Option<(Option<String>, Option<String>)> = db
        .sqlite
        .query_row(
            "SELECT error_code, error_message FROM runs WHERE run_id=?",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let stage = if terminal_outcome(&run.status).is_some() {
        "terminal"
    } else {
        "accepted"
    };
    let mut out = public_body(body, stage, true, Some(&run), error);
    if let Some(i) = &invocation {
        out["executionFormat"] = db::invocation(&db.sqlite, i)?
            .map_or("format1".into(), |x| x.execution_format)
            .into();
    }
    Ok(out)
}

/// submissionDisposition/terminalStatus over the invocation ledger.
fn settle(
    server: &Shared,
    invocation: &str,
    run_id: &str,
    submission: &str,
    turn_terminal: bool,
) -> Result<Option<Value>, ApiError> {
    let db = server.read()?;
    let mut stmt = db.sqlite.prepare("SELECT type, broker_event_json, run_id FROM broker_invocation_events WHERE invocation_id=? ORDER BY seq ASC").map_err(anyhow::Error::from)?;
    let rows: Vec<(String, Value, Option<String>)> = stmt
        .query_map([invocation], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(anyhow::Error::from)?
        .filter_map(Result::ok)
        .map(|(t, p, r)| (t, serde_json::from_str(&p).unwrap_or(Value::Null), r))
        .collect();
    let disposition = rows.iter().find_map(|(t, p, _)| {
        if p["submissionId"] != submission {
            return None;
        }
        let turn = p["turnId"].as_str();
        match t.as_str() {
            "submission.executed" => turn.map(|x| json!({"type":"executed","turnId":x})),
            "submission.absorbed" => turn.map(|x| json!({"type":"absorbed","turnId":x})),
            "submission.rejected" => Some(json!({"type":"rejected","reason":p["reason"].as_str().unwrap_or("rejected")})),
            "submission.expired" => Some(json!({"type":"expired"})),
            "submission.cancelled" => Some(json!({"type":"cancelled"})),
            "submission.lost" => Some(json!({"type":"lost","reason":p["reason"].as_str().unwrap_or("turn-correlation-lost")})),
            _ => None,
        }
    });
    let Some(disposition) = disposition else {
        let failed =
            db::run(&db.sqlite, run_id)?.is_some_and(|r| db::terminal_run_status(&r.status));
        return Ok(failed.then(|| json!({})));
    };
    if (disposition["type"] != "executed" && disposition["type"] != "absorbed") || !turn_terminal {
        return Ok(Some(json!({"disposition":disposition})));
    }
    let turn = disposition["turnId"].as_str().unwrap_or("");
    let terminal = rows.iter().find_map(|(t, p, r)| {
        if p["turnId"] != turn {
            return None;
        }
        let status = match t.as_str() {
            "turn.completed" => "completed",
            "turn.failed" => "failed",
            "turn.interrupted" => "interrupted",
            _ => return None,
        };
        Some((status, r.clone()))
    });
    let Some((status, terminal_run)) = terminal else {
        // HRC can finish the run itself (zombie, first-turn missing, reaped,
        // invocation end) with no broker turn terminal to follow; settle on
        // the disposition then, or a terminal wait never returns.
        let finished =
            db::run(&db.sqlite, run_id)?.is_some_and(|r| db::terminal_run_status(&r.status));
        return Ok(finished.then(|| json!({"disposition":disposition})));
    };
    let final_run = if disposition["type"] == "absorbed" {
        terminal_run.unwrap_or_else(|| run_id.to_owned())
    } else {
        run_id.to_owned()
    };
    let message = final_message(&db.sqlite, &final_run)?;
    let mut t = json!({"turnId":turn,"status":status});
    if !message.is_empty() {
        t["finalMessage"] = message.into();
    }
    Ok(Some(json!({"disposition":disposition,"terminal":t})))
}
/// projectSemanticTurnResponse(...).body: the last final message, else the
/// last non-empty one, else the runtime buffer, else the run error.
/// `projection/transcript.rs` selects its own text and joins it differently.
pub fn final_message(conn: &rusqlite::Connection, run_id: &str) -> anyhow::Result<String> {
    let mut stmt = conn.prepare("SELECT payload_json FROM hrc_events WHERE run_id=? AND event_kind='turn.message' ORDER BY hrc_seq ASC")?;
    let segments: Vec<(String, bool)> = stmt
        .query_map([run_id], |r| r.get::<_, String>(0))?
        .filter_map(Result::ok)
        .map(|p| serde_json::from_str::<Value>(&p).unwrap_or(Value::Null))
        .map(|p| {
            let content = &p["message"]["content"];
            let text = match content {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .map(|x| {
                        x.as_str()
                            .map(str::to_owned)
                            .or_else(|| x["text"].as_str().map(str::to_owned))
                            .unwrap_or_default()
                    })
                    .collect(),
                _ => String::new(),
            };
            (text, p["final"] == true)
        })
        .filter(|(t, _)| !t.is_empty())
        .collect();
    let chosen = segments
        .iter()
        .rev()
        .find(|(_, f)| *f)
        .or(segments.last())
        .map(|(t, _)| t.clone());
    let text = match chosen {
        Some(t) => t,
        None => {
            let buffered: String = conn
                .prepare("SELECT text FROM runtime_buffers WHERE run_id=? ORDER BY chunk_seq ASC")?
                .query_map([run_id], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            if buffered.is_empty() {
                conn.query_row(
                    "SELECT COALESCE(error_message,'') FROM runs WHERE run_id=?",
                    [run_id],
                    |r| r.get(0),
                )
                .unwrap_or_default()
            } else {
                buffered
            }
        }
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    Ok(if units.len() > 16 * 1024 {
        String::from_utf16_lossy(&units[..16 * 1024])
    } else {
        text
    })
}

/// projectSubmissionResponse
fn project_submission(dispatch: Value, projection: &Value) -> Value {
    if dispatch.get("submissionId").is_none() || dispatch.get("admission").is_none() {
        return dispatch;
    }
    let disposition = projection.get("disposition");
    let reason = dispatch.get("reason").cloned();
    if dispatch["admission"] == "rejected" {
        let mut out = json!({"submissionId":dispatch["submissionId"],"admission":"rejected"});
        if let Some(r) = &reason {
            out["reason"] = r.clone();
        }
        if let Some(e) = dispatch.get("deliveryEvidence") {
            out["deliveryEvidence"] = e.clone();
        }
        if let Some(k) = dispatch.get("keyLookup") {
            out["keyLookup"] = k.clone();
        }
        out["disposition"] = disposition.cloned().unwrap_or_else(
            || json!({"type":"rejected","reason":reason.clone().unwrap_or(json!("rejected"))}),
        );
        return out;
    }
    if disposition.is_some_and(|d| {
        ["rejected", "expired", "cancelled", "lost"]
            .iter()
            .any(|t| d["type"] == *t)
    }) {
        let mut out = json!({"submissionId":dispatch["submissionId"],"admission":"admitted"});
        if let Some(r) = &reason {
            out["reason"] = r.clone();
        }
        out["disposition"] = disposition.cloned().unwrap();
        return out;
    }
    let mut out = dispatch;
    out["admission"] = "admitted".into();
    if let Value::Object(p) = projection {
        for (k, v) in p {
            out[k] = v.clone();
        }
    }
    out
}

/// Project a dispatch receipt at `stage = "accepted"` (or `"terminal"` if the
/// run is already terminal), enriching `executionFormat`, without waiting.
/// Shared by `wait_stage` and receipt lookup.
pub(in crate::server) fn project_accepted(
    server: &Shared,
    mut base: Value,
    replayed: bool,
    door_report: Option<Value>,
) -> Result<(StatusCode, Value), ApiError> {
    if let Some(i) = base["observation"]["broker"]["selector"]["invocationId"]
        .as_str()
        .map(str::to_owned)
    {
        let format = {
            let db = server.read()?;
            db::invocation(&db.sqlite, &i)?.map(|x| x.execution_format)
        };
        base["executionFormat"] = format
            .ok_or_else(|| {
                admission::unavailable(
                    "broker response has no persisted invocation format",
                    json!({"code":"execution_format_unproved","invocationId":i}),
                )
            })?
            .into();
    }
    let mut dispatch = base.clone();
    dispatch["replayed"] = replayed.into();
    let status = if base["stage"] == "accepted" && base["admission"] != "rejected" {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    let mut body = project_submission(dispatch, &json!({}));
    if let Some(Value::Object(r)) = door_report {
        for (k, v) in r {
            body[k] = v;
        }
    }
    Ok((status, body))
}

/// waitForPublicDispatchStage
async fn wait_stage(
    server: &Shared,
    base: Value,
    requested: &str,
    replayed: bool,
    door_report: Option<Value>,
) -> Result<Response, ApiError> {
    let invocation = base["observation"]["broker"]["selector"]["invocationId"]
        .as_str()
        .map(str::to_owned);
    let submission = base["submissionId"].as_str().map(str::to_owned);
    if requested == "accepted"
        || (base["stage"] == "terminal" && (submission.is_none() || invocation.is_none()))
    {
        let (status, body) = project_accepted(server, base, replayed, door_report)?;
        return Ok((status, Json(body)).into_response());
    }
    let mut base = base;
    if let Some(i) = &invocation {
        let format = {
            let db = server.read()?;
            db::invocation(&db.sqlite, i)?.map(|x| x.execution_format)
        };
        base["executionFormat"] = format
            .ok_or_else(|| {
                admission::unavailable(
                    "broker response has no persisted invocation format",
                    json!({"code":"execution_format_unproved","invocationId":i}),
                )
            })?
            .into();
    }
    let with_report = |mut body: Value| {
        if let Some(Value::Object(r)) = &door_report {
            for (k, v) in r {
                body[k] = v.clone();
            }
        }
        body
    };
    let (Some(submission), Some(invocation)) = (submission, invocation) else {
        return Err(admission::unavailable(
            "dispatch wait requires broker submission identity",
            json!({"runId":base["runId"],"requested":requested}),
        ));
    };
    let run_id = base["runId"].as_str().unwrap_or("").to_owned();
    let mut wake = server.ledger.subscribe();
    let projection = loop {
        if let Some(p) = settle(
            server,
            &invocation,
            &run_id,
            &submission,
            requested == "terminal",
        )? {
            break p;
        }
        let _ = tokio::time::timeout(Duration::from_millis(250), wake.changed()).await;
    };
    match projection["disposition"]["type"].as_str() {
        Some("executed" | "absorbed") => {
            startup_timing::field("outcome", "started");
            startup_timing::mark("executionObservedMs");
        }
        Some(disposition) => {
            startup_timing::field("outcome", "refused");
            startup_timing::field(
                "reason",
                projection["disposition"]["reason"]
                    .as_str()
                    .unwrap_or(disposition),
            );
        }
        None => {}
    }
    let (run, error) = run_error(server, &run_id)?;
    let joined = if projection["disposition"]["type"] == "absorbed" {
        projection["terminal"]["status"].as_str().map(|s| match s {
            "completed" => "completed",
            "failed" => "failed",
            _ => "cancelled",
        })
    } else {
        None
    };
    let mut dispatch = public_body(base, requested, replayed, run.as_ref(), error);
    if dispatch.get("outcome").is_none()
        && let Some(j) = joined
    {
        dispatch["outcome"] = j.into();
    }
    Ok((
        StatusCode::OK,
        Json(with_report(project_submission(dispatch, &projection))),
    )
        .into_response())
}

enum Admit {
    /// (receipt, replayed, public door report)
    Receipt(Value, bool, Option<Value>),
    Rejected(Value),
}
/// The admission + route + record shared by every door. Returns `(result, key_lookup_missed)`.
async fn admitted(
    server: &Shared,
    req: Request<'_>,
    options: route::Options<'_>,
    require_submission: bool,
) -> (Result<Admit, ApiError>, bool) {
    let (result, mut trace) = admission::admit(server, &req).await;
    startup_timing::mark("admissionDecisionMs");
    let missed = trace.key_lookup_missed();
    let plan = match result {
        Err(error) => {
            let error = admission::send_refusal(server, &req, &trace, error);
            admission::record(server, &req, &mut trace, Outcome::Refused(&error));
            return (Err(error), missed);
        }
        Ok(Admitted::Replayed(body)) => {
            startup_timing::field("outcome", "replayed");
            startup_timing::field("runId", body["runId"].clone());
            startup_timing::field("runtimeId", body["runtimeId"].clone());
            admission::record(server, &req, &mut trace, Outcome::Replayed);
            return (Ok(Admit::Receipt(body, true, None)), missed);
        }
        Ok(Admitted::Rejected { code, body }) => {
            startup_timing::field("outcome", "refused");
            startup_timing::field("reason", code);
            admission::record(server, &req, &mut trace, Outcome::RefusedWith(code));
            return (Ok(Admit::Rejected(body)), missed);
        }
        Ok(Admitted::Plan(plan)) => plan,
    };
    startup_timing::mark("admittedMs");
    let door_report = public_door_report(req.intent, &plan.door_report);
    let mut routed = match route::execute(server, &plan, &options)
        .await
        .and_then(|b| dispatched(server, b, require_submission))
    {
        Ok(body) => body,
        Err(error) => {
            let error = admission::send_refusal(server, &req, &trace, error);
            admission::record(server, &req, &mut trace, admission::failed(&error));
            return (Err(error), missed);
        }
    };
    if routed["admission"] == "rejected" {
        admission::mark_rejected_send(&req, &trace, &mut routed);
    }
    if let Some(requested) = plan.door_report.get("requestedDoor") {
        server.write(|db| {
            let s = &plan.session;
            let mut payload = json!({});
            if let Some(rt) = routed["runtimeId"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| plan.report_runtime.as_ref().map(|r| r.runtime_id.clone()))
            {
                payload["runtimeId"] = rt.into();
            }
            if let Some(i) = routed["observation"]["broker"]["selector"]["invocationId"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    plan.report_runtime
                        .as_ref()
                        .and_then(|r| r.active_invocation_id.clone())
                })
            {
                payload["invocationId"] = i.into();
            }
            if let Some(sub) = routed.get("submissionId") {
                payload["submissionId"] = sub.clone();
            }
            payload["requestedDoor"] = requested.clone();
            payload["effectiveDoor"] = plan.effective_door.as_str().into();
            payload["reason"] = plan.door_report["downgradeReason"].clone();
            if let Some(e) = options.submission_origin.and_then(|o| o.get("envelopeId")) {
                payload["envelopeId"] = e.clone();
            }
            let ev = crate::server::projection::events::Ev {
                ts: hrc_store::timestamp(),
                host_session_id: s["hostSessionId"].as_str().unwrap_or("").into(),
                scope_ref: s["scopeRef"].as_str().unwrap_or("").into(),
                lane_ref: hrc_store::storage_lane(s["laneRef"].as_str().unwrap_or("")).into(),
                generation: s["generation"].as_i64().unwrap_or(0),
                runtime_id: payload["runtimeId"].as_str().map(str::to_owned),
                run_id: plan.run_id.clone(),
                ..Default::default()
            };
            let _ = crate::server::projection::events::append(
                &db.sqlite,
                "submission.door_downgraded",
                &ev,
                &payload,
            );
        });
    }
    admission::record(
        server,
        &req,
        &mut trace,
        Outcome::Routed {
            accepted: routed["admission"] != "rejected",
        },
    );
    startup_timing::field("runtimeId", routed["runtimeId"].clone());
    if routed["admission"] == "rejected" {
        startup_timing::field("outcome", "refused");
        if let Some(reason) = routed["reason"].as_str() {
            startup_timing::field("reason", reason);
        }
    } else {
        startup_timing::field("outcome", "accepted");
    }
    (Ok(Admit::Receipt(routed, false, door_report)), missed)
}

/// publicDoorReport: a steer reports its door (always `steer`); an invoke
/// reports only its downgrade to enqueue.
fn public_door_report(requested: &str, report: &Value) -> Option<Value> {
    match report.get("requestedDoor") {
        Some(r) => Some(
            json!({"effectiveDoor":report["effectiveDoor"],"requestedDoor":r,"downgradeReason":report["downgradeReason"]}),
        ),
        None => (requested == "steer").then(|| json!({"effectiveDoor":"steer"})),
    }
}

fn free_run_key(server: &Shared, run_id: &str) {
    match server.write(|db| {
        db.sqlite.execute(
            "UPDATE runs SET dispatch_idempotency_key=NULL WHERE run_id=?",
            [run_id],
        )
    }) {
        Ok(0) => {}
        Ok(_) => server.ledger_committed(),
        Err(error) => crate::server::controller::log(
            "error",
            "turns.idempotency_key.release_failed",
            json!({"runId":run_id,"error":error.to_string()}),
        ),
    }
}

/// POST /v1/turns
pub async fn dispatch_turn(server: &Shared, body: Value) -> Result<Response, ApiError> {
    let req = parse::dispatch(&body)?;
    startup_timing::field("hostSessionId", req.host.as_str());
    startup_timing::field("waitFor", req.wait_for.as_str());
    let session = {
        let db = server.read()?;
        db.session(&req.host)?
            .ok_or_else(|| ApiError::missing_host(&req.host))?
    };
    let run_id = format!("run-{}", Uuid::new_v4());
    startup_timing::field("runId", run_id.as_str());
    let mut intent = req.runtime_intent.clone();
    if let (Some(a), Some(i)) = (&req.attachments, intent.as_mut()) {
        i["attachments"] = a.clone();
    }
    let principal = req
        .origin
        .as_ref()
        .and_then(|o| o["actor"].as_str())
        .map(str::to_owned);
    let _ = principal;
    let options = route::Options {
        run_id: &run_id,
        prompt: &req.prompt,
        wait_for_completion: req.wait_for != "accepted",
        origin: req.origin.as_ref(),
        submission_origin: None,
        response_format: req.response_format.as_ref(),
        fresh_context: None,
        ttl_ms: None,
        // The caller's policy, as on the submission doors: none means open.
        turn_policy: req.turn_policy.as_deref(),
        idempotency_key: req.idempotency_key.as_deref(),
        repair: req.repair.as_ref(),
        first_turn_timeout_ms: req.first_turn_timeout_ms,
        attach: None,
        headless: false,
        early_steer: None,
    };
    let admission = Request {
        door: "turns",
        intent: "invoke",
        target: Target::Session(session),
        fences: req.fences.as_ref(),
        idempotency_key: req.idempotency_key.as_deref(),
        established: req.established.as_deref(),
        fresh_context: None,
        runtime_intent: intent.as_ref(),
        allow_stale_generation: req.allow_stale_generation,
        run_id: Some(run_id.clone()),
        origin: None,
    };
    let has_key = req.idempotency_key.is_some();
    let key_gate = match req.idempotency_key.as_deref() {
        Some(key) => Some(
            crate::server::broker::keyed_gate(server, format!("turns\0{}\0{key}", req.host)).await,
        ),
        None => None,
    };
    let (receipt, replayed, report) = match admitted(server, admission, options, false).await.0 {
        Ok(Admit::Receipt(receipt, replayed, report)) => {
            if has_key && !replayed && receipt["admission"] == "rejected" {
                free_run_key(server, &run_id);
            }
            (receipt, replayed, report)
        }
        Ok(Admit::Rejected(body)) => return Ok(Json(body).into_response()),
        Err(error) => {
            if has_key && admission::is_not_written(&error) {
                free_run_key(server, &run_id);
            }
            return Err(error);
        }
    };
    drop(key_gate);
    wait_stage(server, receipt, &req.wait_for, replayed, report).await
}

/// resolveSubmissionTarget
pub(super) fn submission_target(
    server: &Shared,
    target: &str,
    allow_host: bool,
) -> Result<Option<Value>, ApiError> {
    if allow_host {
        let db = server.read()?;
        if let Some(exact) = db.session(target)? {
            let active = db.continuity_session(
                exact["scopeRef"].as_str().unwrap_or(""),
                exact["laneRef"].as_str().unwrap_or(""),
            )?;
            return Ok(Some(active.unwrap_or(exact)));
        }
    }
    crate::server::runtime_views::find_target_session(server, target)
}

/// POST /v1/submissions/{steer,enqueue,invoke,preempt}
pub async fn submission(server: &Shared, door: &str, body: Value) -> Result<Response, ApiError> {
    let req = parse::submission(&body, door).map_err(|error| {
        if matches!(door, "steer" | "enqueue") {
            admission::not_written(error)
        } else {
            error
        }
    })?;
    if let Some(forwarded) = crate::server::federation::steer::route(server, &req).await? {
        return Ok(forwarded);
    }
    submission_here(server, door, req, body).await
}

/// A submission for a seat this node answers for. A keyed steer or enqueue (or
/// an admitted-stage steer) runs on its own task so its receipt and delivery
/// result outlive a dropped connection (T-16601, T-18577).
pub(in crate::server) async fn submission_here(
    server: &Shared,
    door: &str,
    req: parse::Submission,
    body: Value,
) -> Result<Response, ApiError> {
    let keyed_send = matches!(door, "steer" | "enqueue") && req.idempotency_key.is_some();
    if req.wait_for_admission || req.fences.is_some() || keyed_send {
        let server = server.clone();
        let door = door.to_owned();
        let answer_at_admission = req.wait_for_admission;
        let (reply, receipt) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            let pending = early_steer::Pending::new(door.clone(), body, reply, answer_at_admission);
            run_submission(&server, &door, req, Some(&pending)).await
        });
        if answer_at_admission && let Ok(receipt) = receipt.await {
            return Ok((StatusCode::ACCEPTED, Json(receipt)).into_response());
        }
        return worker.await.map_err(anyhow::Error::from)?;
    }
    Box::pin(run_submission(server, door, req, None)).await
}

/// The successor that carries an archived seat's conversation on, or starts
/// afresh when it was dropped or never had one.
pub(super) async fn reopened(server: &Shared, session: Value) -> Result<Value, ApiError> {
    let seat = format!(
        "{}/lane:{}",
        session["scopeRef"].as_str().unwrap_or(""),
        hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("main"))
    );
    let intent = session["lastAppliedIntentJson"].clone();
    Ok(
        crate::server::targets::ensure_target_session(server, &seat, &intent, false, None)
            .await?
            .unwrap_or(session),
    )
}

async fn run_submission(
    server: &Shared,
    door: &str,
    req: parse::Submission,
    early: Option<&early_steer::Pending>,
) -> Result<Response, ApiError> {
    let is_send = matches!(door, "steer" | "enqueue");
    let fenced = req.fences.is_some();
    let session = submission_target(server, &req.target, door != "steer")
        .and_then(|found| {
            found.ok_or_else(|| {
                admission::unavailable(
                    "submission target is unavailable",
                    json!({"target":req.target,"door":door}),
                )
            })
        })
        .map_err(|error| {
            if is_send {
                admission::not_written(error)
            } else {
                error
            }
        })?;
    let scope = session["scopeRef"].as_str().unwrap_or("").to_owned();
    let lane = hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("main")).to_owned();
    // A fenced steer's key lives under the host session it was sent to; the
    // gate is per seat so concurrent fenced and unfenced sends with the same
    // key still deliver once (T-18577).
    let host = req
        .fences
        .as_ref()
        .and_then(|f| f["expectedHostSessionId"].as_str())
        .or(session["hostSessionId"].as_str())
        .unwrap_or("")
        .to_owned();
    if let Some(early) = early
        && let Some(key) = req.idempotency_key.as_deref()
    {
        early.hold_key(server, &scope, &lane, key).await;
    }
    let run_id = format!("run-{}", Uuid::new_v4());
    let principal = req.origin["principalRef"].as_str().unwrap_or("");
    let operator = admission::is_operator(principal);
    let kind = if operator || principal.starts_with("human:") {
        "human"
    } else if principal.starts_with("agent:") {
        "agent"
    } else {
        "system"
    };
    let run_origin = json!({"actor":principal,"kind":kind});
    let options = route::Options {
        run_id: &run_id,
        prompt: &req.body,
        wait_for_completion: req.wait,
        origin: Some(&run_origin),
        submission_origin: Some(&req.origin),
        response_format: req.response_format.as_ref(),
        fresh_context: req.fresh_context,
        ttl_ms: req.ttl_ms,
        turn_policy: req.turn_policy.as_deref(),
        idempotency_key: req.idempotency_key.as_deref(),
        repair: None,
        first_turn_timeout_ms: None,
        attach: None,
        headless: false,
        early_steer: early,
    };
    let admission = Request {
        door: "submission",
        intent: door,
        target: Target::Session(session),
        fences: req.fences.as_ref(),
        idempotency_key: req.idempotency_key.as_deref(),
        established: req.established.as_deref(),
        fresh_context: req.fresh_context,
        runtime_intent: req.runtime_intent.as_ref(),
        allow_stale_generation: false,
        run_id: Some(run_id.clone()),
        origin: Some(&req.origin),
    };
    let (routed, key_lookup_missed) = admitted(server, admission, options, true).await;
    let stage = if req.wait_for_admission {
        "admitted"
    } else if req.wait {
        "terminal"
    } else {
        "accepted"
    };
    if let Some(early) = early {
        early_steer::finish(server, &run_id, req.idempotency_key.is_some(), &routed);
        early.release_key();
    }
    let (receipt, replayed, mut report) = match routed {
        Ok(Admit::Receipt(receipt, replayed, report)) => (receipt, replayed, report),
        Ok(Admit::Rejected(mut body)) => {
            if door == "steer" {
                body["responseStage"] = stage.into();
            }
            return Ok(Json(body).into_response());
        }
        Err(error) => {
            // The unique run key is the final arbiter if a contender on
            // another door wrote the same key after our lookup missed.
            if is_send
                && key_lookup_missed
                && let Some(key) = req.idempotency_key.as_deref()
            {
                let other = if fenced {
                    early_steer::keyed_run(server, &host, key)?
                } else {
                    early_steer::keyed_run_on_seat(server, &scope, &lane, key)?
                };
                if let Some(other) = other
                    && other != run_id
                {
                    if let Some(stored) = early_steer::stored(server, &other)? {
                        return early_steer::replay(server, door, &other, stage, stored).await;
                    }
                    return Err(admission::unavailable(
                        "another submission already holds this idempotency key",
                        json!({"runId":other,"reason":early_steer::INDETERMINATE}),
                    ));
                }
            }
            return Err(error);
        }
    };
    if is_send
        && replayed
        && let Some(run) = receipt["runId"].as_str()
        && let Some(stored) = early_steer::stored(server, run)?
    {
        return early_steer::replay(server, door, run, stage, stored).await;
    }
    if door != "steer" {
        return wait_stage(server, receipt, stage, replayed, report).await;
    }
    // A key from a legacy request can be replayed after its broker receipt
    // exists, but it never retroactively acquires an early owner receipt.
    if stage == "admitted" && receipt["submissionId"].is_null() {
        return Err(admission::unavailable(
            "existing steer has not recorded its broker receipt",
            json!({"runId":receipt["runId"],"reason":"steer_receipt_pending"}),
        ));
    }
    let stage = if stage == "admitted" {
        "accepted"
    } else {
        stage
    };
    report.get_or_insert_with(|| json!({}))["responseStage"] = stage.into();
    wait_stage(server, receipt, stage, replayed, report).await
}

/// The literal-flush door (handleBrokerLiteralInputBySelector): admission as
/// door literal-flush with intent enqueue, delivered into the literal runtime.
/// `after` builds the door's response from the dispatch body before the
/// admission record, as Bun's route callback does.
pub async fn literal_flush(
    server: &Shared,
    session: Value,
    rt: &db::Rt,
    prompt: &str,
    run_id: &str,
    after: impl FnOnce(&Value) -> Result<Value, ApiError>,
) -> Result<Value, ApiError> {
    let req = Request {
        door: "literal-flush",
        intent: "enqueue",
        target: Target::Session(session),
        fences: None,
        idempotency_key: None,
        established: None,
        fresh_context: None,
        runtime_intent: None,
        allow_stale_generation: false,
        run_id: Some(run_id.to_owned()),
        origin: None,
    };
    let (result, mut trace) = admission::admit(server, &req).await;
    let plan = match result {
        Err(error) => {
            admission::record(server, &req, &mut trace, Outcome::Refused(&error));
            return Err(error);
        }
        Ok(Admitted::Rejected { code, body }) => {
            admission::record(server, &req, &mut trace, Outcome::RefusedWith(code));
            return Ok(body);
        }
        Ok(Admitted::Replayed(body)) => {
            admission::record(server, &req, &mut trace, Outcome::Replayed);
            return Ok(body);
        }
        Ok(Admitted::Plan(plan)) => plan,
    };
    let options = route::Options {
        run_id,
        prompt,
        wait_for_completion: false,
        origin: None,
        submission_origin: None,
        response_format: None,
        fresh_context: None,
        ttl_ms: None,
        turn_policy: None,
        idempotency_key: None,
        repair: None,
        first_turn_timeout_ms: None,
        attach: None,
        headless: false,
        early_steer: None,
    };
    // A participant flush joins its reconnect and delivers into the runtime
    // its linkage names (plan.participant?.runtime ?? runtime).
    let participant = match crate::server::participants::delivery::target(server, &plan.session)
        .await
        .transpose()
    {
        Ok(rt) => rt,
        Err(error) => {
            admission::record(server, &req, &mut trace, admission::failed(&error));
            return Err(error);
        }
    };
    // enrichDispatchTurnResponse only: no public receipt projection here.
    let body = match route::deliver(server, &plan, participant.as_ref().unwrap_or(rt), &options)
        .await
        .and_then(|b| {
            if b["runId"].is_string() {
                Ok(b)
            } else {
                Err(admission::unavailable(
                    "dispatch returned no runId",
                    json!({}),
                ))
            }
        }) {
        Ok(body) => body,
        Err(error) => {
            admission::record(server, &req, &mut trace, admission::failed(&error));
            return Err(error);
        }
    };
    let value = after(&body)?;
    admission::record(
        server,
        &req,
        &mut trace,
        Outcome::Routed {
            accepted: body["admission"] != "rejected",
        },
    );
    Ok(value)
}

/// The attached door with a prompt (handlePrepareAttachedRun → executeAdmittedTurn):
/// admission as door prepare-attached / intent invoke, then the turn routes
/// into the live seat or a birth parked on `gate`.
pub async fn attached_turn(
    server: &Shared,
    session: Value,
    intent: &Value,
    prompt: &str,
    allow_stale_generation: bool,
    gate: &std::sync::Mutex<Option<crate::server::broker::AttachGate>>,
) -> Result<Value, ApiError> {
    let run_id = format!("run-{}", Uuid::new_v4());
    let req = Request {
        door: "prepare-attached",
        intent: "invoke",
        target: Target::Session(session),
        fences: None,
        idempotency_key: None,
        established: None,
        fresh_context: None,
        runtime_intent: Some(intent),
        allow_stale_generation,
        run_id: Some(run_id.clone()),
        origin: None,
    };
    let (result, mut trace) = admission::admit(server, &req).await;
    let plan = match result {
        Err(error) => {
            admission::record(server, &req, &mut trace, Outcome::Refused(&error));
            return Err(error);
        }
        Ok(Admitted::Rejected { code, body }) => {
            admission::record(server, &req, &mut trace, Outcome::RefusedWith(code));
            return Ok(body);
        }
        Ok(Admitted::Replayed(body)) => {
            admission::record(server, &req, &mut trace, Outcome::Replayed);
            return Ok(body);
        }
        Ok(Admitted::Plan(plan)) => plan,
    };
    let options = route::Options {
        run_id: &run_id,
        prompt,
        wait_for_completion: false,
        origin: None,
        submission_origin: None,
        response_format: None,
        fresh_context: None,
        ttl_ms: None,
        turn_policy: None,
        idempotency_key: None,
        repair: None,
        first_turn_timeout_ms: None,
        attach: Some(gate),
        headless: false,
        early_steer: None,
    };
    let body = match route::execute(server, &plan, &options).await {
        Ok(body) => body,
        Err(error) => {
            admission::record(server, &req, &mut trace, admission::failed(&error));
            return Err(error);
        }
    };
    admission::record(
        server,
        &req,
        &mut trace,
        Outcome::Routed {
            accepted: body["admission"] != "rejected",
        },
    );
    Ok(body)
}

/// continueAdmittedTurn for an accepted cold-boot run: the existing durable
/// receipt supplies provenance, so no admission runs; the owed prompt goes
/// into the run's own runtime (executeHeadlessBrokerInputTurn).
pub async fn continue_cold(
    server: &Shared,
    session: Value,
    rt: &db::Rt,
    run_id: &str,
    cold: &Value,
) -> Result<Value, ApiError> {
    let dispatch = &cold["dispatch"];
    let requested = dispatch["submissionDoor"].as_str().unwrap_or("invoke");
    // The admitted run's door, decided where admission decides it.
    let (door_report, lifecycle_from_seq) = {
        let db = server.read()?;
        let (report, _) = admission::door_report(&db.sqlite, &session, requested)?;
        let seq = db
            .sqlite
            .query_row(
                "SELECT COALESCE(MAX(hrc_seq),0)+1 FROM hrc_events",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(anyhow::Error::from)?;
        (report, seq)
    };
    let door = door_report["effectiveDoor"]
        .as_str()
        .unwrap_or(requested)
        .to_owned();
    let plan = admission::Plan {
        session,
        effective_door: door,
        door_report,
        report_runtime: None,
        run_id: Some(run_id.to_owned()),
        intent: Value::Null,
        requested_tools: None,
        observation: admission::Observation {
            lifecycle_from_seq,
            broker_after: Default::default(),
        },
    };
    let prompt = cold["prompt"].as_str().unwrap_or("");
    let options = route::Options {
        run_id,
        prompt,
        wait_for_completion: false,
        origin: None,
        submission_origin: dispatch.get("submissionOrigin").filter(|v| v.is_object()),
        response_format: cold.get("responseFormat").filter(|v| v.is_object()),
        fresh_context: dispatch["freshContext"].as_bool(),
        ttl_ms: dispatch["ttlMs"].as_i64(),
        turn_policy: dispatch["turnPolicy"].as_str(),
        idempotency_key: dispatch["dispatchIdempotencyKey"].as_str(),
        repair: None,
        first_turn_timeout_ms: None,
        attach: None,
        headless: true,
        early_steer: None,
    };
    route::deliver(server, &plan, rt, &options).await
}
