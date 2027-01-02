//! Run sweeps: POST /v1/runs/sweep-zombies and its 300 s recurring job
//! (sweep-handlers.ts, sweep-reconcile-zombie.ts, compiler-priming.ts).
use super::{
    ApiError, Shared, controller,
    projection::{db, events, turns as projected},
};
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};

const ZOMBIE_INTERVAL: Duration = Duration::from_secs(300);
const ZOMBIE_TIMEOUT_SECS: i64 = 1800;
const ZOMBIE_MESSAGE: &str = "run had no events for more than 30 minutes";

/// parseSweepZombieRunsRequest / parseReconcileActiveRunsRequest: (olderThan, dryRun).
pub fn request(body: &Value) -> Result<(Option<String>, bool), ApiError> {
    if !body.is_object() && !body.is_array() {
        return Err(ApiError::bad(
            "request body must be an object",
            Some(json!({})),
        ));
    }
    let older = match body.get("olderThan") {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(_) => {
            return Err(ApiError::bad(
                "olderThan must be a non-empty string",
                Some(json!({"field":"olderThan"})),
            ));
        }
    };
    let flag = |field: &str| match body.get(field) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ApiError::bad(
            format!("{field} must be a boolean"),
            Some(json!({"field":field})),
        )),
    };
    let dry_run = flag("dryRun")?;
    flag("yes")?;
    Ok((older, dry_run))
}

/// parseSweepDurationMs: `<number>(ms|s|m|h|d)?`, ms when unitless.
pub fn duration_ms(raw: &str) -> Result<i64, ApiError> {
    let raw = raw.trim();
    let split = raw
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(raw.len());
    let (number, unit) = raw.split_at(split);
    let valid_number = !number.is_empty()
        && number.chars().next().is_some_and(|c| c.is_ascii_digit())
        && number.matches('.').count() <= 1
        && !number.ends_with('.');
    let multiplier = match unit {
        "" | "ms" => 1.0,
        "s" => 1_000.0,
        "m" => 60_000.0,
        "h" => 3_600_000.0,
        "d" => 86_400_000.0,
        _ => 0.0,
    };
    let value: Option<f64> = number.parse().ok();
    match value {
        Some(v) if valid_number && multiplier > 0.0 => Ok((v * multiplier).floor().max(0.0) as i64),
        _ => Err(ApiError::bad(
            "olderThan must be a duration",
            Some(json!({"field":"olderThan"})),
        )),
    }
}

/// compilerPrimingSubmissionId: the frozen v2 admission's initial input.
fn priming_submission(db: &Connection, rt: &db::Rt) -> Option<String> {
    let operation = rt.active_operation_id.as_deref()?;
    // Only inspect the schema tag and HRC-minted input ID, never the payload.
    let raw: String = db
        .query_row(
            "SELECT preparation_json FROM runtime_operations WHERE operation_id=?",
            [operation],
            |r| r.get(0),
        )
        .ok()?;
    let p: Value = serde_json::from_str(&raw).ok()?;
    if p["admission"]["plan"]["schemaVersion"] != "agent-runtime-plan/v2" {
        return None;
    }
    p["admission"]["execution"]["dispatchRequest"]["startRequest"]["initialInput"]["inputId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// isCompilerPrimingActive: the priming submission has neither failed nor
/// reached a terminal turn.
pub fn priming_active(db: &Connection, rt: &db::Rt) -> rusqlite::Result<bool> {
    let (Some(invocation), Some(submission)) = (
        rt.active_invocation_id.as_deref(),
        priming_submission(db, rt),
    ) else {
        return Ok(false);
    };
    let mut stmt = db.prepare(
        "SELECT type, broker_event_json FROM broker_invocation_events WHERE invocation_id=? ORDER BY seq ASC",
    )?;
    let rows = stmt
        .query_map([invocation], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut turn = None;
    for (kind, raw) in &rows {
        let p: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
        if p["submissionId"] != submission.as_str() {
            continue;
        }
        if matches!(
            kind.as_str(),
            "submission.rejected"
                | "submission.withdrawn"
                | "submission.expired"
                | "submission.cancelled"
                | "submission.lost"
        ) {
            return Ok(false);
        }
        if kind == "submission.executed"
            && let Some(t) = p["turnId"].as_str()
        {
            turn = Some(t.to_owned());
        }
    }
    let Some(turn) = turn else { return Ok(true) };
    let terminal = rows.iter().any(|(kind, raw)| {
        matches!(
            kind.as_str(),
            "turn.completed" | "turn.failed" | "turn.interrupted"
        ) && serde_json::from_str::<Value>(raw).unwrap_or(Value::Null)["turnId"] == turn.as_str()
    });
    Ok(!terminal)
}

struct Candidate {
    run: db::Run,
    observed_at: String,
    source: &'static str,
    latest_event_at: Option<String>,
}

/// latestObservedRunActivity, with the cold-birth priming clock.
pub fn observed(
    db: &Connection,
    run: &db::Run,
) -> rusqlite::Result<(String, &'static str, Option<String>)> {
    if run.status == "accepted"
        && run.dispatched_input_id.is_none()
        && let Some(runtime_id) = &run.runtime_id
        && let Ok(Some(rt)) = db::runtime(db, runtime_id)
        && priming_active(db, &rt)?
    {
        let latest_runtime: Option<String> = db
            .query_row(
                "SELECT ts FROM hrc_events WHERE runtime_id=? ORDER BY ts DESC, hrc_seq DESC LIMIT 1",
                [runtime_id],
                |r| r.get(0),
            )
            .optional()?;
        let latest_broker: Option<String> = db
            .query_row(
                "SELECT time FROM broker_invocation_events WHERE runtime_id=? ORDER BY time DESC, id DESC LIMIT 1",
                [runtime_id],
                |r| r.get(0),
            )
            .optional()?;
        let newest = [
            latest_runtime.clone(),
            latest_broker,
            rt.last_activity_at.clone(),
            run.accepted_at.clone(),
            Some(run.updated_at.clone()),
        ]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_empty())
        .max();
        if let Some(at) = newest {
            return Ok((at, "runtime_event", latest_runtime));
        }
    }
    let latest: Option<String> = db
        .query_row(
            "SELECT ts FROM hrc_events WHERE run_id=? ORDER BY ts DESC, hrc_seq DESC LIMIT 1",
            [&run.run_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match latest {
        Some(ts) => (ts.clone(), "event", Some(ts)),
        None => match (&run.started_at, &run.accepted_at) {
            (Some(s), _) => (s.clone(), "started_at", None),
            (None, Some(a)) => (a.clone(), "accepted_at", None),
            _ => (run.updated_at.clone(), "updated_at", None),
        },
    })
}

fn pending_permission(
    db: &Connection,
    invocation: &str,
    run_id: &str,
    active_run_id: Option<&str>,
) -> anyhow::Result<bool> {
    db::exists(
        db,
        "SELECT 1 FROM broker_invocation_events AS request
         WHERE request.invocation_id=?1 AND request.type='permission.requested'
           AND (request.run_id=?2 OR (request.run_id IS NULL AND ?2=?3))
           AND NOT EXISTS (
             SELECT 1 FROM broker_invocation_events AS close
             WHERE close.invocation_id=request.invocation_id AND close.seq>request.seq
               AND close.type IN ('permission.resolved','permission.cancelled')
               AND json_extract(close.broker_event_json,'$.permissionRequestId')=
                   json_extract(request.broker_event_json,'$.permissionRequestId')
           ) LIMIT 1",
        params![invocation, run_id, active_run_id],
    )
}

fn candidates(db: &Connection, cutoff_ms: i64) -> anyhow::Result<Vec<Candidate>> {
    let ids: Vec<String> = db
        .prepare("SELECT run_id FROM runs WHERE status IN ('accepted','started','running') AND transport='headless' AND completed_at IS NULL ORDER BY updated_at ASC, run_id ASC")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for id in ids {
        let Some(run) = db::run(db, &id)? else {
            continue;
        };
        if let Some(candidate) = candidate(db, run, cutoff_ms)? {
            out.push(candidate);
        }
    }
    Ok(out)
}

fn candidate(db: &Connection, run: db::Run, cutoff_ms: i64) -> anyhow::Result<Option<Candidate>> {
    if run.completed_at.is_some()
        || !matches!(run.status.as_str(), "accepted" | "started" | "running")
        || run.transport != "headless"
    {
        return Ok(None);
    }
    if let Some(runtime_id) = &run.runtime_id
        && let Some(rt) = db::runtime(db, runtime_id)?
    {
        if controller::external_lifecycle(&rt) {
            return Ok(None);
        }
        // A run parked on a user prompt is silent while it waits.
        if let Some(invocation) = &rt.active_invocation_id
            && (projected::open_ask(db, invocation, &run.run_id)?
                || pending_permission(db, invocation, &run.run_id, rt.active_run_id.as_deref())?)
        {
            return Ok(None);
        }
    }
    let (observed_at, source, latest_event_at) = observed(db, &run)?;
    Ok(db::parse_ms(&observed_at)
        .filter(|ms| *ms <= cutoff_ms)
        .map(|_| Candidate {
            run,
            observed_at,
            source,
            latest_event_at,
        }))
}

/// The seat state its live broker reports for the runtime this run owns; None
/// when the run owns none or the broker does not answer. Records no seat
/// observation, and keeps the binding when a probe fails.
async fn live_seat(server: &Shared, run: &db::Run) -> anyhow::Result<Option<String>> {
    let Some(runtime_id) = &run.runtime_id else {
        return Ok(None);
    };
    let runtime = {
        let store = server.read()?;
        db::runtime(&store.sqlite, runtime_id)?
    };
    let Some(rt) = runtime.filter(|rt| {
        rt.controller_kind.as_deref() == Some("harness-broker")
            // An active turn does not protect other queued runs on this runtime.
            && rt.active_run_id.as_deref() == Some(&run.run_id)
    }) else {
        return Ok(None);
    };
    let Some(invocation) = rt.active_invocation_id.as_deref() else {
        return Ok(None);
    };
    if run
        .invocation_id
        .as_deref()
        .is_some_and(|id| id != invocation)
    {
        return Ok(None);
    }
    let bound = controller::PROBE_TIMEOUT;
    let probe = async {
        let client = if let Some((id, client)) = controller::active(server, runtime_id)
            && id == invocation
            && !client.is_closed()
        {
            client
        } else {
            let state = rt.state_object();
            let hosting = super::startup::hosting(&state, rt.generation)?;
            let path = Path::new(hosting.endpoint["socketPath"].as_str()?);
            let (client, _events) = super::rpc::JsonRpc::connect_broker(
                path,
                bound,
                controller::permission_handler(Arc::downgrade(server)),
            )
            .await
            .ok()?;
            super::broker::hello(&client, &state["executionRelease"])
                .await
                .ok()?;
            client
        };
        client
            .request_within("seat.probe", json!({"invocationId":invocation}), bound)
            .await
            .ok()
    };
    Ok(tokio::time::timeout(bound, probe)
        .await
        .ok()
        .flatten()
        .filter(|reply| reply["invocationId"] == invocation)
        .and_then(|reply| reply["seat"]["state"].as_str().map(str::to_owned)))
}

fn result(c: &Candidate, status: &str) -> Value {
    let mut r = json!({"type":"run","runId":c.run.run_id,"hostSessionId":c.run.host_session_id});
    if let Some(rt) = &c.run.runtime_id {
        r["runtimeId"] = rt.as_str().into();
    }
    r["status"] = status.into();
    r["observedAt"] = c.observed_at.as_str().into();
    r["observedSource"] = c.source.into();
    r["runtimeOwnershipCleared"] = false.into();
    r
}

/// zombieRun: claim the run, clear the runtime's ownership, record turn.zombied.
/// A runtime whose broker still answers goes back to ready: only its run was
/// lost, and stale would refuse every later delivery to a live seat.
fn zombie(db: &Connection, c: &Candidate, threshold: i64, live: bool) -> anyhow::Result<Value> {
    let now = hrc_store::timestamp();
    let claimed = db.execute(
        "UPDATE runs SET status='zombie', completed_at=?, updated_at=?, error_code='run_zombie_timeout', error_message=? WHERE run_id=? AND status IN ('accepted','started','running') AND transport='headless' AND completed_at IS NULL",
        params![now, now, ZOMBIE_MESSAGE, c.run.run_id],
    )?;
    if claimed == 0 {
        return Ok(result(c, "skipped"));
    }
    let rt = match &c.run.runtime_id {
        Some(id) => db::runtime(db, id)?,
        None => None,
    };
    let mut cleared = false;
    let mut runtime_status = None;
    if let Some(rt) = rt.filter(|r| r.active_run_id.as_deref() == Some(&c.run.run_id)) {
        if live {
            projected::clear_ownership(db, &rt, &now, &now)?;
            cleared = true;
            runtime_status = db::runtime(db, &rt.runtime_id)?.map(|r| r.status);
        } else {
            runtime_status = Some("stale".to_owned());
            cleared = db.execute(
                "UPDATE runtimes SET active_run_id=NULL, status='stale', updated_at=?, last_activity_at=? WHERE runtime_id=? AND active_run_id=?",
                params![now, now, rt.runtime_id, c.run.run_id],
            )? > 0;
        }
    }
    let open_turn = hrc_store::turn_endings::open_turns_for_run(db, &c.run.run_id)?
        .into_iter()
        .next();
    let mut payload = json!({"runId":c.run.run_id});
    if let Some(tid) = open_turn.as_ref().and_then(|t| t.turn_id.as_deref()) {
        payload["turnId"] = tid.into();
    }
    if let Some(inv) = open_turn
        .as_ref()
        .and_then(|t| t.invocation_id.as_deref())
        .or(c.run.invocation_id.as_deref())
    {
        payload["invocationId"] = inv.into();
    }
    if let Some(id) = &c.run.runtime_id {
        payload["runtimeId"] = id.as_str().into();
    }
    payload["thresholdSeconds"] = threshold.into();
    payload["lastObservedAt"] = c.observed_at.as_str().into();
    payload["observedSource"] = c.source.into();
    if let Some(at) = &c.latest_event_at {
        payload["latestEventAt"] = at.as_str().into();
    }
    if c.source != "event" {
        payload["fallbackTimestampSource"] = c.source.into();
    }
    payload["runtimeOwnershipCleared"] = cleared.into();
    if let Some(s) = &runtime_status {
        payload["runtimeStatus"] = s.as_str().into();
    }
    let ev = events::Ev {
        ts: now,
        host_session_id: c.run.host_session_id.clone(),
        scope_ref: c.run.scope_ref.clone(),
        lane_ref: c.run.lane_ref.clone(),
        generation: c.run.generation,
        runtime_id: c.run.runtime_id.clone(),
        run_id: Some(c.run.run_id.clone()),
        transport: matches!(c.run.transport.as_str(), "sdk" | "tmux" | "headless")
            .then(|| c.run.transport.clone()),
        error_code: Some("run_zombie_timeout".into()),
        ..Default::default()
    };
    events::append(db, "turn.zombied", &ev, &payload)?;
    if open_turn
        .as_ref()
        .and_then(|t| t.turn_id.as_deref())
        .is_none()
    {
        let mut ch_ev = ev;
        ch_ev.error_code = None;
        events::append(
            db,
            "session.changed",
            &ch_ev,
            &json!({"cause":"run_zombied","runId":c.run.run_id,"runtimeId":c.run.runtime_id}),
        )?;
    }
    let mut r = result(c, "zombied");
    r["runtimeOwnershipCleared"] = cleared.into();
    if let Some(s) = runtime_status {
        r["runtimeStatus"] = s.into();
    }
    Ok(r)
}

/// Only an admitted, still unresolved submission is eligible. input.accepted
/// is the broker's write boundary, irrespective of the run's current status.
pub(super) fn unwritten_submission(
    db: &Connection,
    run: &db::Run,
) -> anyhow::Result<Option<(String, String, String)>> {
    let (Some(runtime), Some(invocation), Some(submission)) = (
        &run.runtime_id,
        &run.invocation_id,
        &run.broker_submission_id,
    ) else {
        return Ok(None);
    };
    let Some(rt) = db::runtime(db, runtime)? else {
        return Ok(None);
    };
    if rt.controller_kind.as_deref() != Some("harness-broker")
        || rt.active_invocation_id.as_deref() != Some(invocation)
    {
        return Ok(None);
    }
    let eligible = db::exists(
        db,
        "SELECT 1 FROM submission_admissions
         WHERE submission_id=?1 AND runtime_id=?2 AND invocation_id=?3 AND disposition IS NULL
           AND NOT EXISTS (
             SELECT 1 FROM broker_invocation_events
             WHERE type='input.accepted' AND runtime_id=?2 AND invocation_id=?3
               AND CASE WHEN json_valid(broker_event_json) THEN json_extract(broker_event_json,'$.inputId') END=?1
           )",
        params![submission, runtime, invocation],
    )?;
    Ok(eligible.then(|| (runtime.clone(), invocation.clone(), submission.clone())))
}

/// Settle withdrawal before turn.zombied wakes delivery consumers. The RPC
/// response can race the independent event projector, so also wait for the
/// broker's own disposition to commit. Both waits share one three-second cap.
/// Also run by reconcile-active before it fails a queued run as abandoned,
/// so its held submission is released the same way (`trigger` names which).
pub(super) async fn withdraw_zombie(server: &Shared, run: &db::Run) -> anyhow::Result<()> {
    withdraw_unwritten(server, run, "run_zombie_timeout").await
}
pub(super) async fn withdraw_unwritten(
    server: &Shared,
    run: &db::Run,
    trigger: &str,
) -> anyhow::Result<()> {
    let target = {
        let db = server.read()?;
        // Re-read after earlier candidates' RPCs; their events may settle us.
        match db::run(&db.sqlite, &run.run_id)? {
            Some(current)
                if current.completed_at.is_none()
                    && matches!(current.status.as_str(), "accepted" | "started" | "running") =>
            {
                unwritten_submission(&db.sqlite, &current)?
            }
            _ => None,
        }
    };
    let Some((runtime, invocation, submission)) = target else {
        return Ok(());
    };
    let bound = Duration::from_secs(3);
    let attempt = tokio::time::timeout(bound, async {
        let reply = controller::submit::withdraw_within(
            server, &runtime, json!({"submissionId":submission}), trigger, bound,
        ).await.map_err(|e| (e.code, e.message))?;
        if reply["outcome"] == "withdrawn" {
            loop {
                let committed: bool = {
                    let db = server.read().map_err(|e| ("projection_error".to_owned(), e.to_string()))?;
                    db.sqlite.query_row(
                        "SELECT EXISTS(SELECT 1 FROM broker_invocation_events WHERE invocation_id=? AND runtime_id=? AND type='submission.withdrawn' AND json_extract(broker_event_json,'$.submissionId')=?)",
                        params![invocation, runtime, submission], |r| r.get(0),
                    ).map_err(|e| ("projection_error".to_owned(), e.to_string()))?
                };
                if committed { break; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        Ok(reply)
    }).await;
    let (outcome, reason) = match attempt {
        Ok(Ok(reply)) => (
            reply["outcome"].clone(),
            reply
                .get("reason")
                .or_else(|| reply.get("state"))
                .cloned()
                .unwrap_or(json!(trigger)),
        ),
        Ok(Err((code, reason))) => (json!(code), json!(reason)),
        Err(_) => (
            json!("timeout"),
            json!("withdrawal RPC or broker event projection did not settle within 3000ms"),
        ),
    };
    super::stderr_json(
        "info",
        "broker",
        "broker.zombie_withdraw",
        json!({"runId":run.run_id,"submissionId":submission,"outcome":outcome,"reason":reason,"trigger":trigger}),
    );
    Ok(())
}

/// sweepZombieRunsOnce
pub async fn sweep_zombies(
    server: &Shared,
    older_ms: i64,
    dry_run: bool,
    threshold: i64,
) -> Result<Value, ApiError> {
    let cutoff = chrono::Utc::now().timestamp_millis() - older_ms;
    let found = {
        let db = server.read()?;
        candidates(&db.sqlite, cutoff)?
    };
    let mut results = Vec::new();
    for c in &found {
        if dry_run {
            results.push(result(c, "matched"));
            continue;
        }
        // Never hold the store mutex or zombie transaction across broker I/O.
        let seat = live_seat(server, &c.run).await?;
        if matches!(seat.as_deref(), Some("turn-active" | "turn-observed")) {
            let now = chrono::Utc::now().timestamp_millis();
            let silence = db::parse_ms(&c.observed_at).map(|at| (now - at) as f64 / 1000.0);
            super::stderr_json(
                "info",
                "sweep",
                "run.zombie_skipped_live_broker",
                json!({"runId":c.run.run_id,"runtimeId":c.run.runtime_id,"silenceSeconds":silence}),
            );
            results.push(result(c, "skipped"));
            continue;
        }
        if let Err(e) = withdraw_zombie(server, &c.run).await {
            super::stderr_json(
                "warn",
                "broker",
                "broker.zombie_withdraw_check_failed",
                json!({"runId":c.run.run_id,"error":e.to_string()}),
            );
        }
        let outcome = server.write(|db| {
            let tx = db.sqlite.unchecked_transaction()?;
            // A turn may have advanced while the broker RPCs were in flight.
            let r = match db::run(&tx, &c.run.run_id)? {
                Some(run) => match candidate(&tx, run, cutoff)? {
                    Some(current) => zombie(&tx, &current, threshold, seat.is_some())?,
                    None => result(c, "skipped"),
                },
                None => result(c, "skipped"),
            };
            tx.commit()?;
            anyhow::Ok(r)
        });
        results.push(outcome.unwrap_or_else(|e| {
            let mut r = result(c, "error");
            r["errorCode"] = "internal_error".into();
            r["errorMessage"] = e.to_string().into();
            r
        }));
    }
    if !dry_run && !found.is_empty() {
        server.ledger_committed();
    }
    let count = |s: &str| results.iter().filter(|r| r["status"] == s).count();
    let summary = json!({"type":"summary","matched":found.len(),"zombied":count("zombied"),"skipped":count("skipped"),"errors":count("error")});
    Ok(json!({"ok":true,"results":results,"summary":summary}))
}

/// POST /v1/runs/sweep-zombies
pub async fn handle_sweep_zombies(server: &Shared, body: Value) -> Result<Response, ApiError> {
    let (older, dry_run) = request(&body)?;
    let older_ms = duration_ms(older.as_deref().unwrap_or("30m"))?;
    Ok(Json(sweep_zombies(server, older_ms, dry_run, older_ms / 1000).await?).into_response())
}

/// startZombieRunSweeper: once at boot, then every 300 s.
pub fn start(server: &Shared) {
    let server = server.clone();
    tokio::spawn(async move {
        loop {
            if server
                .controller
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            let Some(_write) = server.owner_writes.enter() else {
                return;
            };
            if let Err(e) = sweep_zombies(
                &server,
                ZOMBIE_TIMEOUT_SECS * 1000,
                false,
                ZOMBIE_TIMEOUT_SECS,
            )
            .await
            {
                super::stderr_json(
                    "warn",
                    "sweep",
                    "run.zombie_sweep_failed",
                    json!({"error":e.message}),
                );
            }
            // The fence covers the pass, never the cadence wait.
            drop(_write);
            tokio::time::sleep(ZOMBIE_INTERVAL).await;
        }
    });
}

const SESSION_RETENTION_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const TMUX_AGING_INTERVAL: Duration = Duration::from_secs(300);
const SESSION_RECENCY: &str = "MAX(COALESCE((SELECT si.last_activity_at FROM session_index si WHERE si.host_session_id = s.host_session_id), ''), COALESCE((SELECT MAX(COALESCE(r.last_activity_at, r.created_at)) FROM runtimes r WHERE r.host_session_id = s.host_session_id), ''), s.created_at)";
const SESSION_HOLDS_RUNTIME: &str = "EXISTS (
    SELECT 1 FROM runtimes r2 WHERE r2.host_session_id = s.host_session_id AND (
        r2.active_run_id IS NOT NULL OR r2.status NOT IN ('terminated', 'dead', 'stale', 'crashed', 'detached')
        OR (r2.status='detached' AND CASE WHEN json_valid(r2.runtime_state_json) THEN
            json_extract(r2.runtime_state_json,'$.lifecycleOwner')='external'
            OR json_extract(r2.runtime_state_json,'$.participant.lifecycleOwner')='externally-owned'
        END)
    )
)";

/// resolveSessionIdleArchiveDays (HRC_SESSION_IDLE_ARCHIVE_DAYS, default 7)
fn idle_archive_days() -> f64 {
    std::env::var("HRC_SESSION_IDLE_ARCHIVE_DAYS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0)
        .unwrap_or(7.0)
}

/// archiveIdleSessions: writes sessions.status and nothing else; never deletes.
pub fn archive_idle_sessions(server: &Shared, days: f64) -> anyhow::Result<Value> {
    let since = chrono::Utc::now() - chrono::Duration::milliseconds((days * 86_400_000.0) as i64);
    let since = since.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let now = hrc_store::timestamp();
    let (idle, rows) = {
        let db = server.read()?;
        let idle_sql = format!(
            "SELECT s.host_session_id FROM sessions s WHERE s.status = 'active' \
             AND {SESSION_RECENCY} < ? AND NOT {SESSION_HOLDS_RUNTIME}"
        );
        let idle: std::collections::HashSet<String> = db
            .sqlite
            .prepare(&idle_sql)?
            .query_map([&since], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let rows: Vec<(String, String, String, Option<String>)> = db
            .sqlite
            .prepare(
                "SELECT host_session_id, scope_ref, status, continuation_json FROM sessions \
                 ORDER BY created_at ASC, host_session_id ASC",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        (idle, rows)
    };
    let (mut primary, mut not_idle, mut no_continuation, mut app) = (0, 0, 0, 0);
    let mut candidates = Vec::new();
    for (host, scope, status, continuation) in rows {
        if status != "active" {
            continue;
        }
        if scope.strip_prefix("app:").is_some_and(|id| !id.is_empty()) {
            app += 1;
            continue;
        }
        let task = hrc_store::derive_identity(&scope)["taskId"]
            .as_str()
            .map(str::to_owned);
        if task.as_deref().is_none_or(|t| t == "primary") {
            primary += 1;
            continue;
        }
        if !idle.contains(&host) {
            not_idle += 1;
            continue;
        }
        let has_key = continuation
            .as_deref()
            .and_then(|c| serde_json::from_str::<Value>(c).ok())
            .is_some_and(|c| c["key"].as_str().is_some_and(|key| !key.is_empty()));
        if !has_key {
            no_continuation += 1;
            continue;
        }
        candidates.push((host, scope, continuation));
    }
    let archived = if candidates.is_empty() {
        0
    } else {
        server.write(|db| -> anyhow::Result<usize> {
            let tx = db.sqlite.unchecked_transaction()?;
            let mut archive = tx.prepare(&format!(
                "UPDATE sessions AS s SET status='archived', updated_at=? \
                 WHERE host_session_id=? AND scope_ref=? AND status='active' AND continuation_json=? \
                 AND {SESSION_RECENCY} < ? AND NOT {SESSION_HOLDS_RUNTIME}"
            ))?;
            let mut archived = 0;
            for (host, scope, continuation) in candidates {
                let changed = archive.execute(params![now, host, scope, continuation, since])?;
                if changed > 0 {
                    archived += changed;
                    if let Ok((lane, generation)) = tx.query_row(
                        "SELECT lane_ref, generation FROM sessions WHERE host_session_id=?",
                        [&host],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                    ) {
                        let ev = events::Ev {
                            ts: now.clone(),
                            host_session_id: host,
                            scope_ref: scope,
                            lane_ref: lane,
                            generation,
                            ..Default::default()
                        };
                        events::append(
                            &tx,
                            "session.archived",
                            &ev,
                            &json!({"reason":"idle_retention_sweep"}),
                        )?;
                    }
                }
            }
            drop(archive);
            tx.commit()?;
            Ok(archived)
        })?
    };
    Ok(
        json!({"archived":archived,"skippedPrimary":primary,"skippedNotIdle":not_idle,"skippedNoContinuation":no_continuation,"skippedApp":app}),
    )
}

pub(super) fn falsy(value: Option<String>) -> bool {
    value.is_some_and(|v| {
        ["0", "false", "no", "off", "disabled"].contains(&v.trim().to_lowercase().as_str())
    })
}

/// startSessionRetentionSweep and startTmuxAging (tmux, then hrcpty seats,
/// T-12236): once at boot, then on cadence.
pub fn start_retention(server: &Shared) {
    if std::env::var("HRC_SESSION_RETENTION_SWEEP_ENABLED").as_deref() != Ok("0") {
        let server = server.clone();
        tokio::spawn(async move {
            while !server
                .controller
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                let Some(_write) = server.owner_writes.enter() else {
                    return;
                };
                let days = idle_archive_days();
                match archive_idle_sessions(&server, days) {
                    Ok(mut r) => {
                        r["idleThresholdDays"] = if days.fract() == 0.0 {
                            json!(days as i64)
                        } else {
                            json!(days)
                        };
                        server.ledger_committed();
                        super::stderr_json("info", "sweep", "session.retention_sweep_complete", r);
                    }
                    Err(e) => super::stderr_json(
                        "warn",
                        "sweep",
                        "session.retention_sweep_failed",
                        json!({"idleThresholdDays":days,"error":e.to_string()}),
                    ),
                }
                // The fence covers the pass, never the cadence wait.
                drop(_write);
                tokio::time::sleep(SESSION_RETENTION_INTERVAL).await;
            }
        });
    }
    if !falsy(std::env::var("HRC_TMUX_AGING_ENABLED").ok())
        && super::runtimes::stale_threshold_sec() > 0
    {
        let server = server.clone();
        tokio::spawn(async move {
            while !server
                .controller
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                let Some(_write) = server.owner_writes.enter() else {
                    return;
                };
                if let Err(e) = super::maintenance::tmux_aging(&server).await {
                    super::stderr_json(
                        "warn",
                        "sweep",
                        "runtime.tmux_aging_failed",
                        json!({"error":e.message}),
                    );
                }
                if let Err(e) = super::maintenance::hrcpty_aging(&server).await {
                    super::stderr_json(
                        "warn",
                        "sweep",
                        "runtime.hrcpty_aging_failed",
                        json!({"error":e.message}),
                    );
                }
                // The fence covers the pass, never the cadence wait.
                drop(_write);
                tokio::time::sleep(TMUX_AGING_INTERVAL).await;
            }
        });
    }
}

#[cfg(test)]
#[path = "submission_terminal_tests.rs"]
mod submission_terminal_tests;

#[cfg(test)]
mod idle_archive_tests {
    use crate::server::turns::admission::tests::server;

    /// A retired seat keeps its index row and loses its continuity. One such
    /// session used to fail the whole pass on every boot.
    #[tokio::test]
    async fn a_session_without_a_continuity_does_not_stop_the_sweep() -> anyhow::Result<()> {
        let (_scratch, server) = server("off", false)?;
        server.write(|db| -> anyhow::Result<()> {
            for task in ["T-1", "T-2"] {
                db.create_session(&format!("agent:cody:project:p:task:{task}"), "main")?;
            }
            Ok(db.sqlite.execute_batch(
                r#"UPDATE sessions SET continuation_json='{"key":"k"}', created_at='2020-01-01T00:00:00.000Z';
                   UPDATE session_index SET last_activity_at='2020-01-01T00:00:00.000Z';
                   DELETE FROM continuities WHERE scope_ref='agent:cody:project:p:task:T-1';"#,
            )?)
        })?;
        assert_eq!(super::archive_idle_sessions(&server, 7.0)?["archived"], 2);
        let index: Vec<(String, String)> = server
            .read()?
            .sqlite
            .prepare("SELECT agent_id, effective_status FROM session_index")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(index, vec![("cody".into(), "inactive".into()); 2]);
        Ok(())
    }
}
