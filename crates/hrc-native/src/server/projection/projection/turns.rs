//! Turn/input dispositions -> runs and runtime ownership (turn-projection.ts,
//! runtime-state.ts, ask-bracket.ts, first-turn-watch.ts).
use super::{
    Ctx, Memory,
    db::{self, Completion, Rt, int, opt_text, run, text},
    events::{self, Ev},
    observe, owners, submissions,
};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

fn log(event: &str, data: Value) {
    crate::server::stderr_json("warn", "broker", event, data);
}

/// A run whose submission the broker settled `submission.lost`: handed to the
/// harness, but no turn confirmed it. Not `runtime_unavailable`: the runtime
/// may be healthy (T-13670 follow-up).
pub const SUBMISSION_LOST: &str = "submission_lost";
pub const ASK_TOOLS: [&str; 2] = ["AskUserQuestion", "request_user_input"];
pub fn is_ask_tool(name: Option<&str>) -> bool {
    name.is_some_and(|n| ASK_TOOLS.contains(&n))
}
pub const ASK_CLOSE_NOT_EXISTS: &str = "NOT EXISTS (SELECT 1 FROM broker_invocation_events cl WHERE cl.invocation_id = st.invocation_id AND cl.seq > st.seq AND cl.type IN ('tool.call.completed', 'tool.call.failed') AND cl.run_id IS st.run_id AND cl.harness_generation IS st.harness_generation AND cl.turn_attempt IS st.turn_attempt AND json_extract(cl.broker_event_json, '$.toolCallId') IS json_extract(st.broker_event_json, '$.toolCallId'))";
pub const ASK_TERMINAL_NOT_EXISTS: &str = "NOT EXISTS (SELECT 1 FROM broker_invocation_events tm WHERE tm.invocation_id = st.invocation_id AND tm.run_id IS st.run_id AND tm.seq > st.seq AND tm.type IN ('turn.completed', 'turn.failed', 'turn.interrupted'))";
/// hasOpenAskBracket(invocation, run)
pub fn open_ask(db: &Connection, invocation: &str, run_id: &str) -> Result<bool> {
    db::exists(
        db,
        &format!(
            "SELECT 1 FROM broker_invocation_events st WHERE st.invocation_id = ? AND st.run_id = ? AND st.type = 'tool.call.started' AND json_extract(st.broker_event_json, '$.name') IN (?, ?) AND {ASK_CLOSE_NOT_EXISTS} AND {ASK_TERMINAL_NOT_EXISTS} LIMIT 1"
        ),
        params![invocation, run_id, ASK_TOOLS[0], ASK_TOOLS[1]],
    )
}
/// runtimeHasAnyOpenAskBracket
pub fn any_open_ask(db: &Connection, rt: &Rt) -> Result<bool> {
    let Some(invocation) = rt.active_invocation_id.as_deref() else {
        return Ok(false);
    };
    db::exists(
        db,
        &format!(
            "SELECT 1 FROM broker_invocation_events st WHERE st.invocation_id = ? AND st.type = 'tool.call.started' AND json_extract(st.broker_event_json, '$.name') IN (?, ?) AND {ASK_CLOSE_NOT_EXISTS} AND {ASK_TERMINAL_NOT_EXISTS} LIMIT 1"
        ),
        params![invocation, ASK_TOOLS[0], ASK_TOOLS[1]],
    )
}

fn state_with(rt: &Rt, f: impl FnOnce(&mut Value)) -> Option<Value> {
    let mut state = rt.state.clone().filter(Value::is_object)?;
    f(&mut state);
    Some(state)
}
/// setRuntimeStatus
pub fn set_status(
    db: &Connection,
    runtime_id: &str,
    status: &str,
    occurred_at: &str,
    updated_at: &str,
) -> Result<()> {
    let Some(rt) = db::runtime(db, runtime_id)? else {
        return Ok(());
    };
    if hrc_store::status::LISTED_TERMINAL.contains(&rt.status.as_str()) {
        return Ok(());
    }
    let mut cols = vec![
        ("status", text(status)),
        ("status_changed_at", text(occurred_at)),
    ];
    cols.extend(db::activity_cols(db, runtime_id, occurred_at, updated_at)?);
    if let Some(state) = state_with(&rt, |s| {
        s["status"] = status.into();
        s["updatedAt"] = updated_at.into();
    }) {
        cols.push(("runtime_state_json", text(state.to_string())));
    }
    db::update_runtime(db, runtime_id, &cols)
}
fn may_name_active_run(db: &Connection, run_id: &str, rt: &Rt) -> Result<bool> {
    // Bun's reservation registry is in-memory; projection is token-free, so only
    // app runs are bound to their persisted tuple (clauses B/C).
    let Some(r) = run(db, run_id)? else {
        return Ok(true);
    };
    if !r.scope_ref.starts_with("app:") {
        return Ok(true);
    }
    Ok(r.host_session_id == rt.host_session_id
        && r.generation == rt.generation
        && r.runtime_id.as_ref().is_none_or(|id| *id == rt.runtime_id)
        && r.operation_id
            .as_ref()
            .is_none_or(|op| Some(op) == rt.active_operation_id.as_ref()))
}
/// claimRuntimeTurnOwnership
pub fn claim(db: &Connection, ctx: &Ctx, run_id: &str, occurred_at: &str, now: &str) -> Result<()> {
    let Some(rt) = db::runtime(db, &ctx.runtime_id)? else {
        return Ok(());
    };
    if rt.generation != ctx.generation
        || hrc_store::status::LISTED_TERMINAL.contains(&rt.status.as_str())
    {
        return Ok(());
    }
    if rt
        .active_operation_id
        .as_ref()
        .is_some_and(|op| *op != ctx.operation_id)
    {
        return Ok(());
    }
    if let Some(active) = rt.active_run_id.as_deref()
        && active != run_id
        && run(db, active)?.is_some_and(|r| r.completed_at.is_none())
    {
        return Ok(());
    }
    if !may_name_active_run(db, run_id, &rt)? {
        log(
            "broker.run_handle_refused",
            json!({"runtimeId":rt.runtime_id,"runId":run_id,"hostSessionId":rt.host_session_id,"generation":rt.generation,"operationId":rt.active_operation_id}),
        );
        return Ok(());
    }
    let mut cols = vec![
        ("status", text("busy")),
        ("status_changed_at", text(occurred_at)),
        ("active_run_id", text(run_id)),
    ];
    cols.extend(db::activity_cols(db, &ctx.runtime_id, occurred_at, now)?);
    if let Some(state) = state_with(&rt, |s| {
        s["status"] = "busy".into();
        s["activeRunId"] = run_id.into();
        s["updatedAt"] = now.into();
    }) {
        cols.push(("runtime_state_json", text(state.to_string())));
    }
    db::update_runtime(db, &ctx.runtime_id, &cols)
}
/// clearRuntimeTurnOwnership
pub fn clear_ownership(db: &Connection, rt: &Rt, occurred_at: &str, now: &str) -> Result<()> {
    // Release the settled run while preserving any final runtime status.
    let status = if hrc_store::status::LISTED_TERMINAL.contains(&rt.status.as_str()) {
        rt.status.as_str()
    } else {
        "ready"
    };
    let mut cols = vec![
        ("active_run_id", opt_text(None)),
        ("status", text(status)),
        ("status_changed_at", text(occurred_at)),
    ];
    cols.extend(db::activity_cols(db, &rt.runtime_id, occurred_at, now)?);
    if let Some(state) = state_with(rt, |s| {
        if let Some(map) = s.as_object_mut() {
            map.shift_remove("activeRunId");
        }
        s["status"] = status.into();
        s["updatedAt"] = now.into();
    }) {
        cols.push(("runtime_state_json", text(state.to_string())));
    }
    db::update_runtime(db, &rt.runtime_id, &cols)
}
fn belongs_to_active(rt: &Rt, ctx: &Ctx, invocation: &str) -> bool {
    rt.active_invocation_id
        .as_deref()
        .is_none_or(|i| i == invocation)
        && rt
            .active_operation_id
            .as_deref()
            .is_none_or(|o| o == ctx.operation_id)
}
fn open_bracket_at(db: &Connection, invocation: &str, seq: i64) -> Result<bool> {
    let n: i64 = db.query_row("SELECT COUNT(*) FROM broker_invocation_events AS started WHERE started.invocation_id = ? AND started.type = 'turn.started' AND started.seq <= ? AND NOT EXISTS (SELECT 1 FROM broker_invocation_events AS terminal WHERE terminal.invocation_id = started.invocation_id AND terminal.type IN ('turn.completed', 'turn.failed', 'turn.interrupted') AND terminal.seq > started.seq AND terminal.seq <= ?)", params![invocation, seq, seq], |r| r.get(0))?;
    Ok(n > 0)
}
/// markRuntimeTurnTerminal
#[allow(clippy::too_many_arguments)]
pub fn mark_terminal(
    db: &Connection,
    ctx: &Ctx,
    envelope: &Value,
    run_id: Option<&str>,
    occurred_at: &str,
    now: &str,
    exact_owner: bool,
    newer_turn_active: bool,
) -> Result<()> {
    let Some(rt) = db::runtime(db, &ctx.runtime_id)? else {
        return Ok(());
    };
    if rt.generation != ctx.generation {
        return Ok(());
    }
    let invocation = envelope["invocationId"].as_str().unwrap_or("");
    let seq = envelope["seq"].as_i64().unwrap_or(0);
    let status = match envelope["type"].as_str() {
        Some("turn.completed") => "completed",
        Some("turn.failed") => "failed",
        _ => "cancelled",
    };
    let mut ended = Vec::new();
    let target_turn_id = owners::turn_id(envelope);
    for (superseded_turn_id, superseded_run_id) in owners::superseded_turns(db, envelope)? {
        let closed_run = superseded_run_id
            .as_deref()
            .filter(|id| Some(*id) != run_id);
        if let Some(superseded) = closed_run {
            db::mark_run_completed(
                db,
                superseded,
                Completion {
                    status,
                    completed_at: occurred_at,
                    updated_at: now,
                    error_code: None,
                    error_message: None,
                },
            )?;
            log(
                "broker.event_mapper.superseded_turn_run_ended",
                json!({"invocationId":invocation,"seq":seq,"supersededRunId":superseded,"supersededTurnId":superseded_turn_id,"terminalRunId":run_id,"status":status}),
            );
            ended.push(superseded.to_owned());
        }
        if !hrc_store::turn_endings::turn_has_ending(
            db,
            Some(&ctx.runtime_id),
            closed_run,
            Some(&superseded_turn_id),
            0,
        )? {
            let mut ev = ctx.ev(now);
            ev.run_id = closed_run.map(str::to_owned);
            let mut reap_payload = json!({
                "turnId": superseded_turn_id,
                "invocationId": invocation,
                "runtimeId": ctx.runtime_id,
                "reason": "superseded_by_later_turn",
                "source": "superseded-turn",
            });
            if let Some(rid) = closed_run {
                reap_payload["runId"] = rid.into();
            }
            if let Some(by) = &target_turn_id {
                reap_payload["supersededByTurnId"] = by.as_str().into();
            }
            events::append(db, "turn.reaped", &ev, &reap_payload)?;
        }
    }
    if newer_turn_active {
        return Ok(());
    }
    if let Some(active) = &rt.active_run_id
        && ended.contains(active)
    {
        if !belongs_to_active(&rt, ctx, invocation) || any_open_ask(db, &rt)? {
            return Ok(());
        }
        return clear_ownership(db, &rt, occurred_at, now);
    }
    let Some(run_id) = run_id else {
        if rt.active_run_id.is_some() || !belongs_to_active(&rt, ctx, invocation) {
            return Ok(());
        }
        if any_open_ask(db, &rt)? {
            return Ok(());
        }
        return clear_ownership(db, &rt, occurred_at, now);
    };
    if let Some(active) = rt.active_run_id.clone()
        && active != run_id
    {
        if exact_owner {
            return Ok(());
        }
        if belongs_to_active(&rt, ctx, invocation)
            && !open_bracket_at(db, invocation, seq)?
            && !any_open_ask(db, &rt)?
        {
            let failed = run(db, &active)?.is_some_and(|r| r.completed_at.is_none());
            if failed {
                let message = format!(
                    "run {run_id} reached its turn terminal (seq {seq}) while this run still owned runtime {}; this run's own turn terminal was never projected",
                    ctx.runtime_id
                );
                hrc_store::turn_endings::reap_run_open_turns(
                    db,
                    &active,
                    now,
                    "run_mismatch",
                    "run-mismatch",
                    Some("run_mismatch"),
                )?;
                db::mark_run_completed(
                    db,
                    &active,
                    Completion {
                        status: "failed",
                        completed_at: occurred_at,
                        updated_at: now,
                        error_code: Some("run_mismatch"),
                        error_message: Some(&message),
                    },
                )?;
            }
            log(
                "broker.event_mapper.runtime_unwedged_on_run_mismatch",
                json!({"runtimeId":ctx.runtime_id,"invocationId":invocation,"seq":seq,"activeRunId":active,"terminalRunId":run_id,"failedActiveRun":failed}),
            );
            clear_ownership(db, &rt, occurred_at, now)?;
        }
        return Ok(());
    }
    if any_open_ask(db, &rt)? {
        return Ok(());
    }
    clear_ownership(db, &rt, occurred_at, now)
}

pub fn first_turn_started(db: &Connection, runtime_id: &str, generation: i64, at: &str) {
    if let Err(error) = db.execute(
        "UPDATE runtime_first_turn_watch SET first_turn_at = ?, updated_at = ? WHERE runtime_id = ? AND generation = ? AND first_turn_at IS NULL",
        params![at, at, runtime_id, generation],
    ) {
        log(
            "runtime.first_turn_watch_clear_failed",
            json!({"runtimeId":runtime_id,"generation":generation,"error":error.to_string()}),
        );
    }
}
pub fn disarm_first_turn(
    db: &Connection,
    runtime_id: &str,
    generation: i64,
    reason: &str,
    at: &str,
) {
    match db.execute(
        "UPDATE runtime_first_turn_watch SET disarmed_at = ?, disarm_reason = ?, updated_at = ? WHERE runtime_id = ? AND generation = ? AND first_turn_at IS NULL AND first_turn_missing_tripped_at IS NULL AND disarmed_at IS NULL",
        params![at, reason, at, runtime_id, generation],
    ) {
        Ok(n) if n > 0 => crate::server::stderr_json(
            "info",
            "broker",
            "runtime.first_turn_watch_disarmed",
            json!({"runtimeId":runtime_id,"generation":generation,"reason":reason}),
        ),
        Ok(_) => {}
        Err(error) => log(
            "runtime.first_turn_watch_disarm_failed",
            json!({"runtimeId":runtime_id,"generation":generation,"error":error.to_string()}),
        ),
    }
}

fn late_start(
    db: &Connection,
    ctx: &Ctx,
    run: &db::Run,
    envelope: &Value,
    occurred_at: &str,
    now: &str,
) -> Result<()> {
    if run.started_at.is_some() || run.error_code.as_deref() != Some("first_turn_missing") {
        crate::server::stderr_json(
            "info",
            "broker",
            "runtime.turn_started_after_run_terminal",
            json!({"runtimeId":ctx.runtime_id,"generation":ctx.generation,"runId":run.run_id,"terminalStatus":run.status,"terminalErrorCode":run.error_code}),
        );
        return Ok(());
    }
    let trip: Option<i64> = db
        .query_row(
            "SELECT trip_event_seq FROM runtime_first_turn_watch WHERE runtime_id=? AND generation=?",
            params![ctx.runtime_id, ctx.generation],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    log(
        "runtime.first_turn_missing_late_start",
        json!({"runtimeId":ctx.runtime_id,"generation":ctx.generation,"runId":run.run_id,"terminalStatus":run.status,"terminalErrorCode":run.error_code,"tripEventSeq":trip}),
    );
    let mut ev = ctx.ev(now);
    ev.run_id = Some(run.run_id.clone());
    let mut payload = json!({"runId":run.run_id,"invocationId":envelope["invocationId"],"seq":envelope["seq"],"startedAt":occurred_at,"terminalStatus":run.status});
    if let Some(code) = &run.error_code {
        payload["terminalErrorCode"] = code.as_str().into();
    }
    if let Some(at) = &run.completed_at {
        payload["terminalCompletedAt"] = at.as_str().into();
    }
    if let Some(trip) = trip {
        payload["tripEventSeq"] = trip.into();
    }
    events::append(db, "first_turn_missing.late_start", &ev, &payload)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_disposition(
    db: &Connection,
    ctx: &Ctx,
    envelope: &Value,
    submission: &str,
    disposition: &str,
    reason: Option<&str>,
    at: &str,
    now: &str,
    only_if_open: bool,
    proven_not_written: bool,
    landed_run_id: Option<&str>,
) -> Result<bool> {
    let invocation = envelope["invocationId"].as_str().filter(|s| !s.is_empty());
    let turn_id = owners::turn_id(envelope);
    submissions::settle(
        db,
        &submissions::Settle {
            submission_id: submission,
            disposition,
            reason,
            author: "broker",
            at,
            now,
            only_if_open,
            proven_not_written,
            runtime_id: Some(&ctx.runtime_id),
            invocation_id: invocation,
            run_id: ctx.run_id.as_deref(),
            landed_run_id,
            turn_id: turn_id.as_deref(),
            door: None,
            admission_class: None,
            origin: None,
            envelope_id: None,
            admitted_at: None,
            session_ctx: Some(submissions::SessionCtx {
                host_session_id: &ctx.host_session_id,
                scope_ref: &ctx.scope_ref,
                lane_ref: &ctx.lane_ref,
                generation: ctx.generation,
            }),
        },
    )
}
fn upsert_admission(
    db: &Connection,
    submission: &str,
    run_id: &str,
    ctx: &Ctx,
    invocation: &str,
    at: &str,
) -> Result<()> {
    submissions::upsert_admission(
        db,
        &submissions::Admission {
            submission_id: submission,
            run_id: Some(run_id),
            runtime_id: Some(&ctx.runtime_id),
            invocation_id: Some(invocation),
            door: None,
            envelope_id: None,
            admitted_at: at,
            input_id: None,
            admission_class: None,
            origin: None,
        },
    )
}
/// Ensure a launch-carried start submission (whose broker submissionId was
/// unknown at `finish_broker_start`) has an `accepted` milestone and
/// `submission_admissions` row before its first disposition settles it.
pub(super) fn ensure_launch_submission_admitted(
    db: &Connection,
    ctx: &Ctx,
    invocation: &str,
    run_id: &str,
    submission_id: &str,
    origin: Option<&Value>,
    now: &str,
) -> Result<()> {
    let exists = db::exists(
        db,
        "SELECT 1 FROM submission_admissions WHERE submission_id = ?",
        [submission_id],
    )?;
    if exists {
        return Ok(());
    }
    let fallback_origin = if origin.is_none() {
        db.query_row(
            "SELECT origin_actor FROM runs WHERE run_id = ?",
            [run_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .map(|actor| json!({"principalRef": actor, "scopeRef": ctx.scope_ref}))
    } else {
        None
    };
    let effective_origin = origin.or(fallback_origin.as_ref());
    submissions::upsert_admission(
        db,
        &submissions::Admission {
            submission_id,
            run_id: Some(run_id),
            runtime_id: Some(&ctx.runtime_id),
            invocation_id: Some(invocation),
            door: Some("invoke"),
            envelope_id: effective_origin.and_then(|o| o["envelopeId"].as_str()),
            admitted_at: now,
            input_id: None,
            admission_class: Some("exclusive"),
            origin: effective_origin,
        },
    )?;
    observe::update_submission(
        db,
        &observe::Submission {
            runtime_id: &ctx.runtime_id,
            invocation_id: invocation,
            submission_id,
            input_id: None,
            run_id: Some(run_id),
            door: "invoke",
            admission_class: Some("exclusive"),
            origin: effective_origin,
            observed_at: now,
        },
        |_| json!({"admissionClass":"exclusive","acceptedAt":now,"lastMilestone":"accepted"}),
    )?;
    Ok(())
}
fn complete_if_open(db: &Connection, run_id: &str, c: Completion<'_>) -> Result<()> {
    if run(db, run_id)?.is_some_and(|r| r.completed_at.is_none()) {
        db::mark_run_completed(db, run_id, c)?;
    }
    Ok(())
}

/// Apply a non-landed terminal to its submission in live or retained projection.
pub(super) fn project_submission_terminal(
    db: &Connection,
    envelope: &Value,
    ctx: &Ctx,
    now: &str,
) -> Result<()> {
    let Some(disposition) = envelope["type"]
        .as_str()
        .and_then(|s| s.strip_prefix("submission."))
    else {
        return Ok(());
    };
    let payload = &envelope["payload"];
    let Some(submission) = owners::payload_submission_id(payload) else {
        return Ok(());
    };
    let time = envelope["time"].as_str().unwrap_or(now);
    let proven_not_written = payload["deliveryEvidence"].as_str() == Some("not_written");
    let settled_new = record_disposition(
        db,
        ctx,
        envelope,
        &submission,
        disposition,
        payload["reason"].as_str(),
        time,
        now,
        ctx.evidence_origin.is_some(),
        proven_not_written,
        None,
    )?;
    let Some(run_id) = ctx.run_id.as_deref() else {
        return Ok(());
    };
    let invocation = envelope["invocationId"].as_str().unwrap_or("");
    let Some(row) = run(db, run_id)?.filter(|r| {
        r.completed_at.is_none()
            && r.runtime_id.as_deref() == Some(ctx.runtime_id.as_str())
            && r.invocation_id.as_deref() == Some(invocation)
    }) else {
        return Ok(());
    };
    let named = row
        .broker_submission_id
        .as_deref()
        .or(row.dispatched_input_id.as_deref())
        .or(row.minted_submission_id.as_deref());
    // A launch-carried input may settle before its first executed event can
    // bind the ID to the run. Its native admission already names the run.
    let belongs = match named {
        Some(id) => id == submission,
        None if row.launch_carried_invoke() => db::exists(
            db,
            "SELECT 1 FROM broker_invocation_events
             WHERE invocation_id=? AND seq<? AND type='admission.requested' AND run_id=?
               AND json_extract(broker_event_json,'$.submissionId')=?
               AND json_extract(broker_event_json,'$.origin.principalRef')='legacy:invocation.input'",
            params![invocation, envelope["seq"].as_i64(), run_id, submission],
        )?,
        None => false,
    };
    if !belongs {
        return Ok(());
    }
    let reason = payload["reason"].as_str();
    let reaped_started = hrc_store::turn_endings::reap_run_open_turns(
        db,
        run_id,
        now,
        reason.unwrap_or(disposition),
        "submission-terminal",
        None,
    )?;
    let never_started = complete_submission_terminal(db, &row, disposition, reason, time, now)?;
    if never_started {
        db.execute("UPDATE runtimes SET active_run_id = NULL, updated_at = ? WHERE runtime_id = ? AND active_run_id = ?", params![now, ctx.runtime_id, run_id])?;
        if reaped_started == 0 {
            let mut ev = ctx.ev(now);
            ev.error_code = reason.map(str::to_owned);
            events::append(
                db,
                "turn.reaped",
                &ev,
                &json!({"runId":run_id,"runtimeId":ctx.runtime_id,"invocationId":invocation,"submissionId":submission,"reason":reason,"finalizedRunStatus":"failed","source":"accepted-run-recovery"}),
            )?;
        }
    }
    if !settled_new && reaped_started == 0 {
        // The run closed on a later broker terminal (e.g. submission.withdrawn
        // after queue.withdrawn already emitted submission.settled), or closed
        // an unstarted run whose turn.reaped carries no turnId.
        events::append(
            db,
            "session.changed",
            &ctx.ev(now),
            &json!({"cause":"submission_run_closed","runId":run_id,"submissionId":submission,"disposition":disposition}),
        )?;
    }
    Ok(())
}

/// The run transition shared by broker and HRC-authored submission terminals.
pub(in crate::server) fn complete_submission_terminal(
    db: &Connection,
    row: &db::Run,
    disposition: &str,
    reason: Option<&str>,
    time: &str,
    now: &str,
) -> Result<bool> {
    if row.completed_at.is_some() {
        return Ok(false);
    }
    let never_started = disposition == "withdrawn"
        && reason == Some("accepted_run_never_started")
        && row.status == "accepted"
        && row.started_at.is_none();
    let (status, code, message) = match disposition {
        "lost" => (
            "failed",
            Some(SUBMISSION_LOST),
            Some(reason.unwrap_or("turn-correlation-lost")),
        ),
        "withdrawn" if never_started => (
            "failed",
            reason,
            Some("accepted broker submission was withdrawn before a turn started"),
        ),
        "withdrawn" => ("cancelled", Some("submission_withdrawn"), reason),
        "cancelled" => ("cancelled", None, reason),
        _ => ("failed", None, reason),
    };
    db::mark_run_completed(
        db,
        &row.run_id,
        Completion {
            status,
            completed_at: if never_started { now } else { time },
            updated_at: now,
            error_code: code,
            error_message: message,
        },
    )?;
    Ok(never_started)
}

pub(super) fn project_queue_disposition(
    db: &Connection,
    ctx: &Ctx,
    envelope: &Value,
    now: &str,
) -> Result<()> {
    if let (Some(submission), Some(disposition)) = (
        owners::payload_submission_id(&envelope["payload"]),
        envelope["type"]
            .as_str()
            .and_then(|s| s.strip_prefix("queue.")),
    ) {
        let at = envelope["time"].as_str().unwrap_or(now);
        // `queue.cancelled`, `queue.withdrawn`, and `queue.expired` are emitted
        // only for a message the broker still held in its queue: typed proof of
        // `not_written`.
        record_disposition(
            db,
            ctx,
            envelope,
            &submission,
            disposition,
            envelope["payload"]["reason"].as_str(),
            at,
            now,
            true,
            true,
            None,
        )?;
    }
    Ok(())
}

/// markInvocationReadyAfterTerminal
fn ready_after_terminal(db: &Connection, ctx: &Ctx, envelope: &Value, now: &str) -> Result<()> {
    let Some(rt) = db::runtime(db, &ctx.runtime_id)? else {
        return Ok(());
    };
    if rt.generation != ctx.generation
        || hrc_store::status::LISTED_TERMINAL.contains(&rt.status.as_str())
        || rt.active_run_id.is_some()
        || owners::other_open_turn(db, envelope)?
    {
        return Ok(());
    }
    db::update_invocation(
        db,
        envelope["invocationId"].as_str().unwrap_or(""),
        &[
            ("invocation_state", text("ready")),
            ("updated_at", text(now)),
        ],
    )
}

/// updateLifecyclePosition
pub fn lifecycle_position(
    db: &Connection,
    invocation: &str,
    runtime_id: &str,
    occurred_at: &str,
    now: &str,
    cols: &[(&str, rusqlite::types::Value)],
) -> Result<()> {
    db::update_runtime(
        db,
        runtime_id,
        &db::activity_cols(db, runtime_id, occurred_at, now)?,
    )?;
    let mut cols = cols.to_vec();
    cols.push(("updated_at", text(now)));
    db::update_invocation(db, invocation, &cols)
}

/// projectTurn (format1).
// Keep the envelope-kind dispatch table together for auditing projection coverage.
#[allow(clippy::too_many_lines)]
pub fn project(
    db: &Connection,
    mem: &mut Memory,
    envelope: &Value,
    ctx: &Ctx,
    now: &str,
) -> Result<()> {
    let invocation = envelope["invocationId"].as_str().unwrap_or("");
    let kind = envelope["type"].as_str().unwrap_or("");
    let payload = &envelope["payload"];
    let time = envelope["time"].as_str().unwrap_or(now);
    let run_id = ctx.run_id.as_deref();
    match kind {
        "input.accepted" | "input.rejected" | "input.queued" => {
            if let Some(r) = run_id {
                db::update_run(db, r, &[("updated_at", text(now))])?;
            }
        }
        "submission.executed" | "submission.absorbed" => {
            let executed = kind == "submission.executed";
            let sub = owners::payload_submission_id(payload);
            let turn_owner = owners::exact_turn_owner(db, envelope)?;
            if let Some(r) = run_id {
                let row = run(db, r)?;
                let launch = row.as_ref().is_some_and(db::Run::launch_carried_invoke);
                let mut cols = vec![("updated_at", text(now))];
                if executed
                    && launch
                    && row
                        .as_ref()
                        .is_some_and(|x| x.broker_submission_id.is_none())
                    && let Some(sub) = &sub
                {
                    cols.push(("broker_submission_id", text(sub.as_str())));
                    ensure_launch_submission_admitted(db, ctx, invocation, r, sub, None, now)?;
                }
                db::update_run(db, r, &cols)?;
                if let Some(sub) = &sub {
                    upsert_admission(db, sub, r, ctx, invocation, now)?;
                }
                if executed {
                    db::update_invocation(
                        db,
                        invocation,
                        &[("run_id", text(r)), ("updated_at", text(now))],
                    )?;
                    if let Some(owner) = &turn_owner {
                        owners::settle_prior_absorbed(db, envelope, owner, now)?;
                    }
                }
            }
            if !executed && let Some(owner) = &turn_owner {
                owners::settle_absorbed(db, envelope, owner, now)?;
            }
            if let Some(sub) = &sub {
                let landed_run = if executed {
                    turn_owner.as_deref().or(run_id)
                } else {
                    turn_owner.as_deref()
                };
                record_disposition(
                    db,
                    ctx,
                    envelope,
                    sub,
                    if executed { "executed" } else { "absorbed" },
                    payload["reason"].as_str(),
                    time,
                    now,
                    false,
                    false,
                    landed_run,
                )?;
            }
        }
        "submission.rejected"
        | "submission.withdrawn"
        | "submission.expired"
        | "submission.cancelled"
        | "submission.lost" => {
            project_submission_terminal(db, envelope, ctx, now)?;
        }
        "turn.started" => {
            first_turn_started(db, &ctx.runtime_id, ctx.generation, time);
            if let Some(r) = run_id {
                match run(db, r)? {
                    Some(row) if row.completed_at.is_some() => {
                        late_start(db, ctx, &row, envelope, time, now)?
                    }
                    _ => db::update_run(
                        db,
                        r,
                        &[
                            ("status", text("running")),
                            ("started_at", text(time)),
                            ("updated_at", text(now)),
                        ],
                    )?,
                }
                claim(db, ctx, r, time, now)?;
            } else if let Some(rt) = db::runtime(db, &ctx.runtime_id)?
                && rt.generation == ctx.generation
                && rt.active_run_id.is_none()
                && rt
                    .active_operation_id
                    .as_deref()
                    .is_none_or(|o| o == ctx.operation_id)
                && rt
                    .active_invocation_id
                    .as_deref()
                    .is_none_or(|i| i == invocation)
            {
                set_status(db, &ctx.runtime_id, "busy", time, now)?;
            }
            db::update_invocation(
                db,
                invocation,
                &[
                    ("invocation_state", text("turn_active")),
                    ("updated_at", text(now)),
                ],
            )?;
        }
        "turn.attributed" => {
            if let Some(owner) = owners::exact_turn_owner(db, envelope)? {
                owners::settle_prior_absorbed(db, envelope, &owner, now)?;
                if payload["ownership"] == "own"
                    && let Some(row) = run(db, &owner)?
                    && row.completed_at.is_none()
                {
                    if row.status == "accepted" || row.status == "started" {
                        db::update_run(
                            db,
                            &owner,
                            &[
                                ("status", text("running")),
                                ("started_at", text(time)),
                                ("updated_at", text(now)),
                            ],
                        )?;
                    }
                    claim(db, ctx, &owner, time, now)?;
                    db::update_invocation(
                        db,
                        invocation,
                        &[
                            ("invocation_state", text("turn_active")),
                            ("updated_at", text(now)),
                        ],
                    )?;
                    let mut ev = ctx.ev(now);
                    ev.run_id = Some(owner.clone());
                    events::append(
                        db,
                        "session.changed",
                        &ev,
                        &json!({"cause":"turn_attributed","runId":owner,"turnId":owners::turn_id(envelope)}),
                    )?;
                }
            }
        }
        "turn.completed" | "turn.failed" | "turn.interrupted" => {
            let (status, outcome) = match kind {
                "turn.completed" => ("completed", "completed"),
                "turn.failed" => ("failed", "failed"),
                _ => ("cancelled", "cancelled"),
            };
            if let Some(r) = run_id {
                complete_if_open(
                    db,
                    r,
                    Completion {
                        status,
                        completed_at: time,
                        updated_at: now,
                        error_code: None,
                        error_message: if kind == "turn.failed" {
                            payload["message"].as_str()
                        } else {
                            None
                        },
                    },
                )?;
                mem.next_chunk.remove(r);
            } else {
                owners::settle_unowned_steers(db, envelope, outcome, now)?;
            }
            mark_terminal(
                db,
                ctx,
                envelope,
                run_id,
                time,
                now,
                owners::turn_id(envelope).is_some(),
                owners::other_open_turn(db, envelope)?,
            )?;
            ready_after_terminal(db, ctx, envelope, now)?;
        }
        "turn.retry" => {
            let mut cols = Vec::new();
            if let Some(g) = payload["toHarnessGeneration"].as_i64() {
                cols.push(("current_harness_generation", int(g)));
            }
            if let Some(a) = payload["toAttempt"].as_i64() {
                cols.push(("current_turn_attempt", int(a)));
            }
            lifecycle_position(db, invocation, &ctx.runtime_id, time, now, &cols)?;
        }
        _ => {}
    }
    Ok(())
}

/// The derived ask-bracket rows (T-01946), appended after the canonical event.
pub fn emit_derived(
    db: &Connection,
    kind: &str,
    envelope: &Value,
    ev: &Ev,
    tool: (&Value, &Value),
) -> Result<()> {
    let mut payload = json!({"toolUseId":tool.0,"toolName":tool.1,"invocationId":envelope["invocationId"],"seq":envelope["seq"]});
    for key in ["harnessGeneration", "turnAttempt"] {
        if let Some(v) = envelope.get(key) {
            payload[key] = v.clone();
        }
    }
    events::append(db, kind, ev, &payload)?;
    Ok(())
}

/// armFirstTurnWatch (first-turn-watch.ts): one deadline per generation, never
/// re-armed once its first turn started.
pub fn arm_first_turn(
    db: &Connection,
    identity: &Value,
    session: &Value,
    transport: &str,
    timeout_ms: Option<i64>,
) {
    let runtime = identity["runtimeId"].as_str().unwrap_or("");
    let generation = identity["generation"].as_i64().unwrap_or(0);
    let result: Result<()> = (|| {
        if db::exists(
            db,
            "SELECT 1 FROM runs WHERE runtime_id = ? AND generation = ? AND started_at IS NOT NULL LIMIT 1",
            params![runtime, generation],
        )? {
            return Ok(());
        }
        let timeout = timeout_ms.filter(|t| *t > 0).unwrap_or_else(|| {
            std::env::var("HRC_FIRST_TURN_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(120_000)
        });
        let now = hrc_store::timestamp();
        let Some(at) = db::parse_ms(&now) else {
            return Ok(());
        };
        let deadline = chrono::DateTime::from_timestamp_millis(at + timeout)
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_default();
        let armed = db.execute(
            "INSERT INTO runtime_first_turn_watch (runtime_id, generation, host_session_id, scope_ref, lane_ref, run_id, invocation_id, transport, priming_dispatched_at, first_turn_deadline_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(runtime_id, generation) DO UPDATE SET run_id = COALESCE(runtime_first_turn_watch.run_id, excluded.run_id), invocation_id = COALESCE(runtime_first_turn_watch.invocation_id, excluded.invocation_id), transport = COALESCE(runtime_first_turn_watch.transport, excluded.transport), priming_dispatched_at = excluded.priming_dispatched_at, first_turn_deadline_at = excluded.first_turn_deadline_at, updated_at = excluded.updated_at WHERE runtime_first_turn_watch.priming_dispatched_at IS NULL AND runtime_first_turn_watch.first_turn_at IS NULL AND runtime_first_turn_watch.first_turn_missing_tripped_at IS NULL AND runtime_first_turn_watch.disarmed_at IS NULL",
            params![runtime, generation, session["hostSessionId"].as_str(), session["scopeRef"].as_str(), session["laneRef"].as_str().map(hrc_store::storage_lane), identity["runId"].as_str(), identity["invocationId"].as_str(), transport, now, deadline, now, now],
        )?;
        if armed > 0 {
            crate::server::stderr_json(
                "info",
                "runtime",
                "runtime.first_turn_watch_armed",
                json!({"runtimeId":runtime,"generation":generation,"scopeRef":session["scopeRef"],"runId":identity["runId"],"timeoutMs":timeout,"firstTurnDeadlineAt":deadline}),
            );
        }
        Ok(())
    })();
    if let Err(error) = result {
        log(
            "runtime.first_turn_watch_arm_failed",
            json!({"runtimeId":runtime,"generation":generation,"error":error.to_string()}),
        );
    }
}
