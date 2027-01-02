//! Routing an admitted turn: deliver into the live broker seat, or birth one
//! (turn-dispatch-admitted-turn.ts, broker-interactive-input-turn.ts,
//! broker-headless-input-turn.ts, presentation-publish.ts).
use super::admission::{Plan, unavailable};
use crate::server::{
    ApiError, Shared, broker,
    controller::{self, submit::Submit},
    hrcpty, lease,
    projection::{db, events, turns as projected},
};
use axum::http::StatusCode;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone, Copy)]
pub struct Options<'a> {
    pub run_id: &'a str,
    pub prompt: &'a str,
    pub wait_for_completion: bool,
    /// Run origin {actor, kind, causationRef}.
    pub origin: Option<&'a Value>,
    /// Broker submission origin {principalRef, scopeRef?, envelopeId?}.
    pub submission_origin: Option<&'a Value>,
    pub response_format: Option<&'a Value>,
    pub fresh_context: Option<bool>,
    pub ttl_ms: Option<i64>,
    pub turn_policy: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
    pub repair: Option<&'a Value>,
    pub first_turn_timeout_ms: Option<i64>,
    /// The attached door's gate, taken by the birth (attachBeforeInvocationStart).
    pub attach: Option<&'a std::sync::Mutex<Option<broker::AttachGate>>>,
    /// executeHeadlessBrokerInputTurn whatever the runtime transport (a
    /// verified continuation of an accepted headless run).
    pub headless: bool,
    pub early_steer: Option<&'a super::early_steer::Pending>,
}

/// How long a delivery waits for a closing seat before it gives up.
const CLOSING_WAIT: Duration = Duration::from_secs(20);

/// [`reusable`], once a seat that is closing has closed. Its caller then births
/// on the kept continuation instead of writing into a harness about to exit.
async fn settled_reusable(server: &Shared, host: &str) -> Result<Option<db::Rt>, ApiError> {
    let deadline = tokio::time::Instant::now() + CLOSING_WAIT;
    loop {
        match reusable(server, host).await? {
            Some(rt)
                if controller::is_terminating(server, &rt.runtime_id)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            found => return Ok(found),
        }
    }
}

/// findReusableProducerSelectedRuntime: the latest live broker runtime, after a
/// leased tmux seat proves its harness live.
async fn reusable(server: &Shared, host: &str) -> Result<Option<db::Rt>, ApiError> {
    let latest = {
        let db = server.read()?;
        let ids: Vec<String> = db
            .sqlite
            .prepare("SELECT runtime_id FROM runtimes WHERE host_session_id=? ORDER BY created_at ASC, runtime_id ASC")
            .and_then(|mut s| s.query_map([host], |r| r.get(0))?.collect())
            .map_err(anyhow::Error::from)?;
        let mut found = None;
        for id in ids {
            if let Some(rt) = db::runtime(&db.sqlite, &id)?
                && rt.controller_kind.as_deref() == Some("harness-broker")
                && rt.status != "failed"
                && !lease::unavailable(&rt.status)
            {
                found = Some(rt);
            }
        }
        found
    };
    let Some(rt) = latest else { return Ok(None) };
    if rt.transport != "tmux" && rt.transport != "hrcpty" {
        return Ok(Some(rt));
    }
    lease::reconcile_liveness(server, &rt.runtime_id).await?;
    let db = server.read()?;
    Ok(db::runtime(&db.sqlite, &rt.runtime_id)?.filter(|r| !lease::unavailable(&r.status)))
}

/// publishPresentation: fold the record and announce runtime.presentation.
pub fn publish_presentation(
    server: &Shared,
    runtime_id: &str,
    attach_pending: bool,
) -> anyhow::Result<()> {
    let published = server.write(|db| -> anyhow::Result<bool> {
        let Some(rt) = db::runtime(&db.sqlite, runtime_id)? else {
            return Ok(false);
        };
        let hosting = crate::server::runtime_views::hosting(
            &json!({"runtimeStateJson":rt.state_object(),"generation":rt.generation}),
        );
        let kind = hosting
            .as_ref()
            .map(|h| h["presentation"]["kind"].clone())
            .unwrap_or(Value::Null);
        // T-12046: an hrcpty seat attaches through its supervisor socket.
        let hrcpty = kind == "hrcpty";
        let attachable = kind == "tmux-tui" || kind == "observer" || hrcpty;
        let previous: Value = db
            .sqlite
            .query_row(
                "SELECT presentation_json FROM runtimes WHERE runtime_id=?",
                [runtime_id],
                |r| r.get::<_, Option<String>>(0),
            )?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let session = db.session(&rt.host_session_id)?.unwrap_or(Value::Null);
        let presentation = &session["lastAppliedIntentJson"]["presentation"];
        let viewer_window = presentation
            .get("viewerWindow")
            .or_else(|| previous.get("viewerWindow"))
            .cloned();
        let mut record = json!({"operatorAttachable":attachable,"viewerRequested":if presentation["operator"]=="none"{false}else{previous["viewerRequested"]==true || !attach_pending}});
        if let Some(w) = viewer_window {
            record["viewerWindow"] = w;
        }
        let now = hrc_store::timestamp();
        db::update_runtime(
            &db.sqlite,
            runtime_id,
            &[
                ("presentation_json", db::text(record.to_string())),
                ("updated_at", db::text(now.as_str())),
            ],
        )?;
        let mut payload =
            json!({"invocation":{"operatorAttachPending":attach_pending},"presentation":record});
        if hrcpty {
            let p = &hosting.as_ref().unwrap()["presentation"];
            payload["hrcpty"] =
                json!({"socketPath":p["socketPath"],"attachCommand":p["attachCommand"]});
        } else if attachable && let Some(socket) = lease::socket_path(&rt) {
            let session_name = lease::session_name(&rt);
            let target = match rt
                .tmux
                .as_ref()
                .and_then(|t| t["windowName"].as_str())
                .filter(|w| !w.is_empty())
            {
                Some(w) => format!("{session_name}:{w}"),
                None if kind == "tmux-tui"
                    && hosting
                        .as_ref()
                        .is_some_and(|h| h["substrate"]["kind"] == "leased-tmux") =>
                {
                    format!(
                        "{}:tui",
                        hosting.as_ref().unwrap()["substrate"]["sessionName"]
                            .as_str()
                            .unwrap_or("")
                    )
                }
                None => session_name,
            };
            payload["tmux"] = json!({"socketPath":socket,"attachTarget":target});
        }
        let title =
            db.metadata(&rt.scope_ref, hrc_store::storage_lane(&rt.lane_ref))?["metadata"]["title"]
                .clone();
        if title.is_string() {
            payload["title"] = title;
        }
        let ev = events::Ev {
            ts: now,
            host_session_id: rt.host_session_id.clone(),
            scope_ref: rt.scope_ref.clone(),
            lane_ref: rt.lane_ref.clone(),
            generation: rt.generation,
            runtime_id: Some(runtime_id.into()),
            ..Default::default()
        };
        events::append(&db.sqlite, "runtime.presentation", &ev, &payload)?;
        Ok(true)
    })?;
    if published {
        server.ledger_committed();
    }
    Ok(())
}

fn run_active(status: &str) -> bool {
    matches!(status, "accepted" | "started" | "running")
}

/// The seat is mid-turn: its invocation or last seat probe reports a live
/// turn, or an active run (other than `exclude_run_id`) owns the runtime.
/// Shared by `turn_live` and seat `capabilities.canStartTurn`.
pub(crate) fn runtime_turn_live(
    conn: &rusqlite::Connection,
    rt: &db::Rt,
    invocation: Option<&str>,
    exclude_run_id: Option<&str>,
) -> anyhow::Result<bool> {
    if let Some(invocation) = invocation {
        if db::invocation(conn, invocation)?.is_some_and(|i| {
            i.invocation_state == "turn_active" || i.invocation_state == "awaiting_input"
        }) {
            return Ok(true);
        }
        let probe = &rt.state_object()["brokerDispatchDiagnostics"]["liveSeatProbe"];
        if probe["invocationId"] == invocation
            && (probe["state"] == "turn-active" || probe["state"] == "turn-observed")
        {
            return Ok(true);
        }
    }
    Ok(match rt.active_run_id.as_deref() {
        Some(active) if exclude_run_id != Some(active) => db::run(conn, active)?
            .is_some_and(|r| r.completed_at.is_none() && run_active(&r.status)),
        _ => false,
    })
}

/// The seat is mid-turn: its invocation or last seat probe reports a live
/// turn, or another active run owns the runtime. A steer then joins that turn.
fn turn_live(
    conn: &rusqlite::Connection,
    rt: &db::Rt,
    invocation: &str,
    run_id: &str,
) -> anyhow::Result<bool> {
    let Some(current) = db::runtime(conn, &rt.runtime_id)? else {
        return Ok(false);
    };
    runtime_turn_live(conn, &current, Some(invocation), Some(run_id))
}

/// Commit the run and its input identity before offering the input to the broker.
fn record_input_run(
    server: &Shared,
    plan: &Plan,
    rt: &db::Rt,
    o: &Options<'_>,
    invocation: &str,
    route: &str,
    transport: &str,
) -> Result<String, ApiError> {
    let session = &plan.session;
    let door = plan.effective_door.as_str();
    // The submission id, minted and committed before the call so the run's
    // events are found by id however they interleave with the reply
    // (T-13704). Attribution only: admission is still written from the reply.
    let minted = o.early_steer.map_or_else(
        || format!("hrc-{}", uuid::Uuid::new_v4()),
        |early| early.submission_id.clone(),
    );
    let early_receipt = o
        .early_steer
        .map(|early| early.receipt(session, o.run_id, &rt.runtime_id, &plan.door_report));
    server.write(|db| -> Result<(), ApiError> {
        let tx = db.sqlite.transaction().map_err(anyhow::Error::from)?;
        if o.early_steer.is_some() {
            let host = session["hostSessionId"].as_str().unwrap_or("");
            let active = db::exists(
                &tx,
                "SELECT 1 FROM sessions s JOIN continuities c ON c.active_host_session_id=s.host_session_id
                 JOIN runtimes r ON r.host_session_id=s.host_session_id
                 WHERE s.status='active' AND s.host_session_id=? AND r.runtime_id=? AND r.active_invocation_id=?",
                params![host, rt.runtime_id, invocation],
            )?;
            if !active {
                return Err(unavailable("steer target changed before admission", json!({"runtimeId":rt.runtime_id})));
            }
        }
        // A seat being ended takes no new run. The retire door marks it before
        // it checks for unfinished runs, and both checks hold the write lock.
        if controller::is_terminating(server, &rt.runtime_id) {
            return Err(super::admission::not_written(unavailable(
                "the seat is closing; nothing was sent",
                json!({"runtimeId":rt.runtime_id,"runId":o.run_id,"route":route,"retryable":true}),
            )));
        }
        let now = hrc_store::timestamp();
        match db::run(&tx, o.run_id)? {
            Some(r) if r.status != "accepted" => {
                return Err(unavailable(
                    "preaccepted broker input is not dispatchable",
                    json!({"runtimeId":rt.runtime_id,"runId":o.run_id,"status":r.status,"route":route}),
                ));
            }
            Some(_) => db::update_run(
                &tx,
                o.run_id,
                &[
                    ("runtime_id", db::text(rt.runtime_id.as_str())),
                    ("invocation_id", db::text(invocation)),
                    (
                        "operation_id",
                        db::opt_text(rt.active_operation_id.as_deref()),
                    ),
                    ("minted_submission_id", db::text(minted.as_str())),
                    ("updated_at", db::text(now.as_str())),
                ],
            )?,
            None => {
                tx.execute(
                    "INSERT INTO runs (run_id, host_session_id, runtime_id, scope_ref, lane_ref, generation, transport, status, accepted_at, updated_at, invocation_id, operation_id, dispatch_idempotency_key, origin_actor, origin_kind, origin_causation_ref, execution_format, minted_submission_id) VALUES (?, ?, ?, ?, ?, ?, ?, 'accepted', ?, ?, ?, ?, ?, ?, ?, ?, 'format1', ?)",
                    params![o.run_id, session["hostSessionId"].as_str(), rt.runtime_id, session["scopeRef"].as_str(), session["laneRef"].as_str().map(hrc_store::storage_lane), session["generation"].as_i64(), transport, now, now, invocation, rt.active_operation_id, o.idempotency_key, o.origin.and_then(|x| x["actor"].as_str()), o.origin.and_then(|x| x["kind"].as_str()), o.origin.and_then(|x| x["causationRef"].as_str()), minted],
                ).map_err(anyhow::Error::from)?;
            }
        }
        if let Some(repair) = o.repair {
            tx
                .execute(
                    "UPDATE runs SET correlation_json=? WHERE run_id=?",
                    params![repair.to_string(), o.run_id],
                )
                .map_err(anyhow::Error::from)?;
        }
        // A steer that starts a turn arms the first-turn watch like an invoke;
        // one absorbed into a live turn does not.
        if door != "enqueue"
            && (door != "steer" || !turn_live(&tx, rt, invocation, o.run_id)?)
        {
            let identity = json!({"runtimeId":rt.runtime_id,"generation":session["generation"],"runId":o.run_id,"invocationId":invocation});
            projected::arm_first_turn(
                &tx,
                &identity,
                session,
                transport,
                o.first_turn_timeout_ms,
            );
        }
        let ev = events::Ev {
            ts: hrc_store::timestamp(),
            host_session_id: session["hostSessionId"].as_str().unwrap_or("").into(),
            scope_ref: session["scopeRef"].as_str().unwrap_or("").into(),
            lane_ref: hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("")).into(),
            generation: session["generation"].as_i64().unwrap_or(0),
            runtime_id: Some(rt.runtime_id.clone()),
            run_id: Some(o.run_id.to_owned()),
            transport: Some(if transport == "tmux" { "tmux" } else { "headless" }.into()),
            ..Default::default()
        };
        if transport != "tmux" {
            events::append(
                &tx,
                "turn.user_prompt",
                &ev,
                &events::user_prompt_payload(o.prompt),
            )?;
        }
        events::append(
            &tx,
            "session.changed",
            &ev,
            &json!({"cause":"run_accepted","runId":o.run_id,"runtimeId":rt.runtime_id}),
        )?;
        if let (Some(early), Some(receipt)) = (o.early_steer, &early_receipt) {
            early.record(&server.started_at, receipt)
                .insert(&tx, o.run_id, invocation, &rt.runtime_id)?;
        }
        tx.commit().map_err(anyhow::Error::from)?;
        Ok(())
    })?;
    server.ledger_committed();
    if let (Some(early), Some(receipt)) = (o.early_steer, early_receipt) {
        early.publish(receipt);
    }
    Ok(minted)
}

/// executeInteractiveBrokerInputTurn / executeHeadlessBrokerInputTurn
async fn input_turn(
    server: &Shared,
    plan: &Plan,
    rt: &db::Rt,
    o: &Options<'_>,
) -> Result<Value, ApiError> {
    super::startup_timing::field("runtimeId", rt.runtime_id.as_str());
    super::startup_timing::field("brokerPath", "reuse");
    let interactive = rt.transport == "tmux" && !o.headless;
    let (label, route, transport) = if interactive {
        ("interactive", "interactive-broker", "tmux")
    } else {
        ("headless", "broker", "headless")
    };
    let session = &plan.session;
    let Some(invocation) = rt.active_invocation_id.clone() else {
        return Err(ApiError::domain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "broker_descriptor_absent",
            format!("{label} broker runtime has no active invocation descriptor"),
            Some(json!({"runtimeId":rt.runtime_id,"runId":o.run_id,"route":route})),
        ));
    };
    crate::server::response_format::assert_runtime(server, rt, o.response_format, route)?;
    let door = plan.effective_door.as_str();
    let minted = record_input_run(server, plan, rt, o, &invocation, route, transport)?;
    let principal = session["scopeRef"].as_str().unwrap_or("");
    let fallback_origin = json!({"principalRef":o.origin.and_then(|x| x["actor"].as_str()).unwrap_or("system:hrc"),"scopeRef":principal});
    let origin = o.submission_origin.cloned().unwrap_or(fallback_origin);
    let result = controller::submit::submit(
        server,
        Submit {
            runtime_id: &rt.runtime_id,
            expected_invocation: (plan.requested_tools.is_some() || o.early_steer.is_some())
                .then_some(invocation.as_str()),
            run_id: Some(o.run_id),
            submission_id: &minted,
            require_minted_id: o.early_steer.is_some_and(|early| early.answer_at_admission),
            door,
            body: o.prompt,
            origin: &origin,
            response_format: o.response_format.filter(|f| f["kind"] == "json_schema"),
            fresh_context: o.fresh_context,
            ttl_ms: o.ttl_ms,
            turn_policy: o.turn_policy,
        },
    )
    .await;
    let base = |status: &str| json!({"runId":o.run_id,"hostSessionId":session["hostSessionId"],"generation":session["generation"],"runtimeId":rt.runtime_id,"transport":transport,"status":status,"supportsInFlightInput":interactive});
    let response = match result {
        Ok(response) => response,
        Err(error)
            if error.code == controller::submit::SUBMISSION_SETTLED
                || error.code == controller::submit::SUBMISSION_TIMEOUT =>
        {
            if error.code == controller::submit::SUBMISSION_TIMEOUT
                && let Some(api) =
                    submission_timeout(server, rt, o.run_id, &invocation, route, error)
            {
                return Err(api);
            }
            return committed(server, o.run_id, base, label, route);
        }
        Err(error) => {
            return Err(input_failure(
                server,
                rt,
                o.run_id,
                &invocation,
                label,
                route,
                error,
            ));
        }
    };
    let submission = response["submissionId"].as_str().unwrap_or("").to_owned();
    let input_id = response["inputId"].as_str().unwrap_or(&submission);
    let class = crate::server::projection::submissions::class_for_door(door);
    server.write(|db| -> Result<(), ApiError> {
        let tx = db.sqlite.transaction().map_err(anyhow::Error::from)?;
        let now = hrc_store::timestamp();
        db::update_run(
            &tx,
            o.run_id,
            &[
                ("broker_submission_id", db::text(submission.as_str())),
                ("dispatched_input_id", db::text(submission.as_str())),
                ("updated_at", db::text(now.as_str())),
            ],
        )?;
        // A reply that lands after the run completed from its own events
        // records its admission but never reopens or restates the run.
        let open = db::run(&tx, o.run_id)?.is_some_and(|r| r.completed_at.is_none());
        if response["admission"] == "rejected" {
            let reason = response["reason"]
                .as_str()
                .unwrap_or("broker rejected submission");
            crate::server::projection::submissions::settle(
                &tx,
                &crate::server::projection::submissions::Settle {
                    submission_id: &submission,
                    disposition: "rejected",
                    reason: Some(reason),
                    author: "broker",
                    at: &now,
                    now: &now,
                    only_if_open: true,
                    proven_not_written: true,
                    runtime_id: Some(&rt.runtime_id),
                    invocation_id: Some(&invocation),
                    run_id: Some(o.run_id),
                    landed_run_id: None,
                    turn_id: None,
                    door: Some(door),
                    admission_class: Some(class),
                    origin: Some(&origin),
                    envelope_id: origin["envelopeId"].as_str(),
                    admitted_at: Some(&now),
                    session_ctx: None,
                },
            )?;
            if open {
                db::mark_run_completed(
                    &tx,
                    o.run_id,
                    db::Completion {
                        status: "failed",
                        completed_at: &now,
                        updated_at: &now,
                        error_code: None,
                        error_message: Some(reason),
                    },
                )?;
            }
        } else {
            crate::server::projection::submissions::upsert_admission(
                &tx,
                &crate::server::projection::submissions::Admission {
                    submission_id: &submission,
                    run_id: Some(o.run_id),
                    runtime_id: Some(&rt.runtime_id),
                    invocation_id: Some(&invocation),
                    door: Some(door),
                    envelope_id: origin["envelopeId"].as_str(),
                    admitted_at: &now,
                    input_id: Some(input_id),
                    admission_class: Some(class),
                    origin: Some(&origin),
                },
            )?;
        }
        tx.commit().map_err(anyhow::Error::from)?;
        Ok(())
    })?;
    server.ledger_committed();
    let mut body = base("started");
    body["submissionId"] = submission.clone().into();
    body["admission"] = response["admission"].clone();
    if response["admission"] == "rejected" {
        if let Some(r) = response.get("reason") {
            body["reason"] = r.clone();
        }
        return Ok(body);
    }
    // A steer answers at admission on every transport: its run can be a long
    // turn it started on an idle seat, or a live turn it was absorbed into.
    // Callers that want the terminal outcome ask wait_stage for it (T-12243).
    if door == "steer" || !o.wait_for_completion {
        return Ok(body);
    }
    wait_run(server, o.run_id, &rt.runtime_id, label, interactive).await?;
    body["status"] = "completed".into();
    Ok(body)
}

/// waitForInteractive/HeadlessBrokerRunCompletion (10 min).
async fn wait_run(
    server: &Shared,
    run_id: &str,
    runtime_id: &str,
    label: &str,
    interactive: bool,
) -> Result<(), ApiError> {
    let mut wake = server.ledger.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        let run = {
            let db = server.read()?;
            db::run(&db.sqlite, run_id)?
        };
        if let Some(r) = run.filter(|r| !run_active(&r.status)) {
            if !interactive {
                let changed = server.write(|db| -> Result<bool, ApiError> {
                    let tx = db.sqlite.transaction().map_err(anyhow::Error::from)?;
                    if let Some(rt) = db::runtime(&tx, runtime_id)?
                        .filter(|x| x.active_run_id.as_deref() == Some(run_id))
                    {
                        let now = hrc_store::timestamp();
                        tx.execute("UPDATE runtimes SET active_run_id = NULL, updated_at = ? WHERE runtime_id = ?", params![now, runtime_id]).map_err(anyhow::Error::from)?;
                        db::update_runtime(
                            &tx,
                            runtime_id,
                            &[
                                ("status", db::text("ready")),
                                (
                                    "status_changed_at",
                                    db::text(r.completed_at.as_deref().unwrap_or(&now)),
                                ),
                                ("updated_at", db::text(now.as_str())),
                            ],
                        )?;
                        let ev = events::Ev {
                            ts: now,
                            host_session_id: rt.host_session_id,
                            scope_ref: rt.scope_ref,
                            lane_ref: rt.lane_ref,
                            generation: rt.generation,
                            runtime_id: Some(runtime_id.to_owned()),
                            run_id: Some(run_id.to_owned()),
                            ..Default::default()
                        };
                        events::append(
                            &tx,
                            "session.changed",
                            &ev,
                            &json!({"cause":"run_completed_cleanup","runId":run_id,"runtimeId":runtime_id}),
                        )?;
                        tx.commit().map_err(anyhow::Error::from)?;
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                if changed {
                    server.ledger_committed();
                }
            }
            if r.status != "completed" {
                let row = {
                    let db = server.read()?;
                    db.sqlite
                        .query_row(
                            "SELECT error_code, error_message FROM runs WHERE run_id=?",
                            [run_id],
                            |x| {
                                Ok((
                                    x.get::<_, Option<String>>(0)?,
                                    x.get::<_, Option<String>>(1)?,
                                ))
                            },
                        )
                        .map_err(anyhow::Error::from)?
                };
                return Err(unavailable(
                    format!("{label} broker turn failed"),
                    json!({"runtimeId":runtime_id,"runId":run_id,"status":r.status,"errorCode":row.0,"errorMessage":row.1}),
                ));
            }
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(unavailable(
                format!("{label} broker turn timed out"),
                json!({"runtimeId":runtime_id,"runId":run_id,"route":if interactive {"interactive-broker"} else {"broker"}}),
            ));
        }
        let _ = tokio::time::timeout(Duration::from_millis(100), wake.changed()).await;
    }
}

fn input_failure(
    server: &Shared,
    rt: &db::Rt,
    run_id: &str,
    invocation: &str,
    label: &str,
    route: &str,
    error: controller::submit::BrokerError,
) -> ApiError {
    let message = error.message.clone();
    let timeout = error.code.ends_with("_timeout");
    let binding_missing = error.code == controller::submit::NOT_ACTIVE;
    let result: anyhow::Result<bool> = server.write(|db| {
        let tx = db.sqlite.transaction()?;
        let now = hrc_store::timestamp();
        let inv_state = db::invocation(&tx, invocation)?.map(|i| i.invocation_state);
        let current = db::runtime(&tx, &rt.runtime_id)?;
        let reaped = current
            .as_ref()
            .is_some_and(|c| lease::unavailable(&c.status));
        // Typed evidence only: a reaped runtime or a dead invocation state
        // (`stopping` counts as dead). A starting seat holds its input.
        let reprovision = reaped
            || matches!(
                inv_state.as_deref(),
                Some("exited" | "failed" | "disposed" | "stopping")
            )
            || timeout;
        if timeout {
            tx.execute("UPDATE runs SET broker_input_fenced_at=?, broker_input_fence_reason=?, updated_at=? WHERE run_id=?", params![now, error.code, now, run_id])?;
        }
        hrc_store::turn_endings::reap_run_open_turns(
            &tx,
            run_id,
            &now,
            &error.code,
            "broker-input-failure",
            Some("runtime_unavailable"),
        )?;
        db::mark_run_completed(
            &tx,
            run_id,
            db::Completion {
                status: "failed",
                completed_at: &now,
                updated_at: &now,
                error_code: Some("runtime_unavailable"),
                error_message: Some(&message),
            },
        )?;
        if timeout {
            tx.execute(
                "UPDATE runtimes SET active_run_id = NULL, updated_at = ? WHERE runtime_id = ?",
                params![now, rt.runtime_id],
            )?;
        }
        let mut cols = vec![
            (
                "status",
                db::text(if reprovision { "stale" } else { "ready" }),
            ),
            ("status_changed_at", db::text(now.as_str())),
        ];
        cols.extend(db::activity_cols(&tx, &rt.runtime_id, &now, &now)?);
        if reprovision {
            let mut state = current.as_ref().unwrap_or(rt).state_object();
            state["status"] = "stale".into();
            state["updatedAt"] = now.as_str().into();
            let mut terminal = json!({"invocationId":invocation,"reason":message});
            if timeout {
                terminal["code"] = error.code.clone().into();
            }
            state["terminalInvocation"] = terminal;
            cols.push(("runtime_state_json", db::text(state.to_string())));
        }
        db::update_runtime(&tx, &rt.runtime_id, &cols)?;
        let ev = events::Ev {
            ts: now.clone(),
            host_session_id: rt.host_session_id.clone(),
            scope_ref: rt.scope_ref.clone(),
            lane_ref: rt.lane_ref.clone(),
            generation: rt.generation,
            runtime_id: Some(rt.runtime_id.clone()),
            run_id: Some(run_id.to_owned()),
            ..Default::default()
        };
        if reprovision {
            hrc_store::turn_endings::reap_runtime_open_turns(
                &tx,
                &rt.runtime_id,
                &now,
                &error.code,
                "broker-input-failure",
                Some("runtime_unavailable"),
            )?;
            events::append(
                &tx,
                "runtime.stale",
                &ev,
                &json!({"runtimeId":rt.runtime_id,"invocationId":invocation,"reason":error.code,"message":message}),
            )?;
        } else {
            events::append(
                &tx,
                "session.changed",
                &ev,
                &json!({"cause":"broker_input_failed","runtimeId":rt.runtime_id,"runId":run_id,"reason":error.code}),
            )?;
        }
        tx.commit()?;
        Ok(reprovision)
    });
    server.ledger_committed();
    let reprovision = result.unwrap_or(false);
    let (headline, recommendation) = if reprovision && binding_missing {
        (format!("{label} broker process is gone (likely host reboot or broker crash)"), "retry the turn; HRC marked the stale broker runtime unavailable and the retry provisions a fresh broker on the same session".to_owned())
    } else if reprovision {
        (
            format!("{label} broker input failed: {message}"),
            "retry the turn; HRC marked the stale broker runtime unavailable".to_owned(),
        )
    } else if binding_missing {
        (format!("{label} broker connection was not live"), "usually transient (commonly right after a daemon restart) — just retry; HRC reattaches to the existing runtime on the next turn".to_owned())
    } else {
        (
            format!("{label} broker input failed: {message}"),
            "inspect hrc server logs and retry after the broker is healthy".to_owned(),
        )
    };
    let mut detail = json!({"runtimeId":rt.runtime_id,"runId":run_id,"invocationId":invocation,"route":route,"cause":message,"error":message,"recommendation":recommendation});
    if !timeout {
        detail["reason"] = error.code.as_str().into();
    }
    if error.not_written() {
        detail["deliveryEvidence"] = super::admission::NOT_WRITTEN.into();
    }
    unavailable(headline, detail)
}

/// Every attempt of a submission into a seat whose broker still answers went
/// unanswered (T-12228, T-13704): this run fails, fenced so a late admission
/// is never attributed to it; the runtime, its active run and its binding are
/// left as they are. Fence and failure are one write on a still-open run:
/// `None` when the run already completed from its own events, whose outcome
/// the caller answers with instead.
fn submission_timeout(
    server: &Shared,
    rt: &db::Rt,
    run_id: &str,
    invocation: &str,
    route: &str,
    error: controller::submit::BrokerError,
) -> Option<ApiError> {
    let result: anyhow::Result<usize> = server.write(|db| {
        let tx = db.sqlite.transaction()?;
        let now = hrc_store::timestamp();
        let changed = tx.execute(
            "UPDATE runs SET broker_input_fenced_at=?1, broker_input_fence_reason=?2, status='failed', completed_at=?1, updated_at=?1, error_code='runtime_unavailable', error_message=?3 WHERE run_id=?4 AND completed_at IS NULL",
            params![now, error.code, error.message, run_id],
        )?;
        if changed > 0 {
            let ev = events::Ev {
                ts: now,
                host_session_id: rt.host_session_id.clone(),
                scope_ref: rt.scope_ref.clone(),
                lane_ref: rt.lane_ref.clone(),
                generation: rt.generation,
                runtime_id: Some(rt.runtime_id.clone()),
                run_id: Some(run_id.to_owned()),
                ..Default::default()
            };
            events::append(
                &tx,
                "session.changed",
                &ev,
                &json!({"cause":"submission_timeout","runId":run_id,"runtimeId":rt.runtime_id,"reason":error.code}),
            )?;
        }
        tx.commit()?;
        Ok(changed)
    });
    server.ledger_committed();
    match result {
        Ok(0) => return None,
        Ok(_) => {}
        Err(e) => controller::log(
            "warn",
            "broker submission timeout bookkeeping failed",
            json!({"runtimeId":rt.runtime_id,"runId":run_id,"error":e.to_string()}),
        ),
    }
    Some(unavailable(
        "broker submission timed out; the seat is live and keeps its binding",
        json!({"runtimeId":rt.runtime_id,"runId":run_id,"invocationId":invocation,"route":route,"reason":error.code,"bindingRetained":true,"timeoutMs":error.detail["timeoutMs"],"cause":error.message,"error":error.message,"recommendation":"the seat is busy, not gone: retry later on the same runtime"}),
    ))
}

/// The run completed from its own events while its submission reply was
/// lost (T-13704): answer with that committed outcome, not the timeout. Its
/// admission identity is the one the projection recorded from the broker's
/// own executed/absorbed event, never the id HRC minted.
fn committed(
    server: &Shared,
    run_id: &str,
    base: impl Fn(&str) -> Value,
    label: &str,
    route: &str,
) -> Result<Value, ApiError> {
    let (row, admitted) = {
        let db = server.read()?;
        let row = db
            .sqlite
            .query_row(
                "SELECT status, error_code, error_message FROM runs WHERE run_id=?",
                [run_id],
                |x| {
                    Ok((
                        x.get::<_, String>(0)?,
                        x.get::<_, Option<String>>(1)?,
                        x.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .map_err(anyhow::Error::from)?;
        let admitted: Option<String> = db
            .sqlite
            .query_row(
                "SELECT submission_id FROM submission_admissions WHERE run_id=? ORDER BY admitted_at ASC LIMIT 1",
                [run_id],
                |x| x.get(0),
            )
            .optional()
            .map_err(anyhow::Error::from)?;
        (row, admitted)
    };
    if row.0 == "completed" || row.0 == "coalesced" {
        let mut body = base(&row.0);
        if let Some(id) = admitted {
            body["submissionId"] = id.into();
            body["admission"] = "admitted".into();
        }
        return Ok(body);
    }
    Err(unavailable(
        format!("{label} broker turn failed"),
        json!({"runId":run_id,"route":route,"status":row.0,"errorCode":row.1,"errorMessage":row.2}),
    ))
}

/// The scope's latest broker runtime when it is out of service but its broker
/// still answers the liveness probe: its harness holds the continuation, so a
/// birth would resume the same thread a second time (T-12228).
async fn live_unbound(server: &Shared, host: &str) -> Result<Option<db::Rt>, ApiError> {
    let latest = {
        let db = server.read()?;
        let id: Option<String> = db
            .sqlite
            .query_row(
                "SELECT runtime_id FROM runtimes WHERE host_session_id=? AND controller_kind='harness-broker' ORDER BY created_at DESC, runtime_id DESC LIMIT 1",
                [host],
                |r| r.get(0),
            )
            .ok();
        match id {
            Some(id) => db::runtime(&db.sqlite, &id)?,
            None => None,
        }
    };
    let Some(rt) = latest.filter(|r| r.status != "terminated") else {
        return Ok(None);
    };
    if let Some((socket, pid)) = hrcpty::substrate(&rt)
        && lease::hrcpty_liveness(server, &rt, &socket, pid).await?
    {
        return Ok(None);
    }
    Ok(controller::runtime_broker_answers(server, &rt)
        .await
        .then_some(rt))
}

/// Check the actual target's applied provision before a new call reuses it.
async fn reuse_turn(
    server: &Shared,
    plan: &Plan,
    rt: &db::Rt,
    o: &Options<'_>,
    attach_pending: Option<bool>,
) -> Result<Value, ApiError> {
    crate::server::compile::require_runtime_tools(server, rt, plan.requested_tools.as_deref())?;
    if let Some(attach_pending) = attach_pending {
        publish_presentation(server, &rt.runtime_id, attach_pending)?;
    }
    input_turn(server, plan, rt, o).await
}

/// executeAdmittedTurn (format1): the live seat, else a birth. Returns the
/// enriched route receipt.
pub async fn execute(server: &Shared, plan: &Plan, o: &Options<'_>) -> Result<Value, ApiError> {
    // R7.6: a participant resolves BEFORE reuse or birth, at the route every
    // door shares, so no door births a substitute at a participant address.
    if let Some(target) = crate::server::participants::delivery::target(server, &plan.session).await
    {
        let rt = target?;
        // The doors wait at their own projection layer; the executor only mints
        // the submission identity (deliverIntoAttachedParticipant).
        let o = Options {
            wait_for_completion: false,
            ..*o
        };
        let body = reuse_turn(server, plan, &rt, &o, None).await?;
        return enrich(server, body, plan);
    }
    let host = plan.session["hostSessionId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    // T-12418: the reuse check and any birth are one decision per continuity;
    // a sibling birth in flight or a rotation finishes first, then we re-read.
    let gate_wait = super::startup_timing::phase("sessionGateWaitMs");
    let gate = broker::session_gate(server, &plan.session).await;
    drop(gate_wait);
    broker::require_active_host(server, &plan.session)?;
    let reuse = super::startup_timing::phase("runtimeLookupMs");
    let reusable = settled_reusable(server, &host).await?;
    drop(reuse);
    let body = match reusable {
        Some(rt) => {
            // Delivery into a live seat may wait for the turn; never under the gate.
            drop(gate);
            // attachedRunSelected: the attached door marks the seat operator-attach-pending.
            let attach_pending = (rt.transport == "tmux").then_some(o.attach.is_some());
            reuse_turn(server, plan, &rt, o, attach_pending).await?
        }
        None => {
            if let Some(held) = live_unbound(server, &host).await? {
                controller::log(
                    "warn",
                    "broker.birth_refused_live_broker",
                    json!({"runtimeId":held.runtime_id,"hostSessionId":host,"status":held.status,"runId":o.run_id}),
                );
                return Err(unavailable(
                    "the scope's broker is live but its runtime is out of service; refusing a second birth on its continuation",
                    json!({"runtimeId":held.runtime_id,"hostSessionId":host,"runtimeStatus":held.status,"runId":o.run_id,"reason":"continuation_held_by_live_broker","recommendation":"operator recovery: re-adopt or end the live broker seat before delivering again"}),
                ));
            }
            let mut intent = plan.intent.clone();
            if let (Some(a), Some(i)) = (o.repair, intent.as_object_mut()) {
                let _ = (a, i);
            }
            let born = broker::birth(
                server,
                broker::Birth {
                    session: plan.session.clone(),
                    intent: std::mem::take(&mut intent),
                    prompt: o.prompt,
                    run_id: o.run_id,
                    idempotency: o.idempotency_key.map(Value::from).as_ref(),
                    origin: o.origin,
                    submission_origin: o.submission_origin,
                    door: Some(plan.effective_door.as_str()),
                    response_format: o.response_format,
                    first_turn_timeout_ms: o.first_turn_timeout_ms,
                    attach: o.attach.and_then(|g| g.lock().unwrap().take()),
                    early_steer: o.early_steer,
                },
            )
            .await;
            drop(gate);
            born?
        }
    };
    enrich(server, body, plan)
}

/// executeInteractiveBrokerInputTurn into a chosen runtime, enriched.
pub async fn deliver(
    server: &Shared,
    plan: &Plan,
    rt: &db::Rt,
    o: &Options<'_>,
) -> Result<Value, ApiError> {
    let body = input_turn(server, plan, rt, o).await?;
    enrich(server, body, plan)
}

/// enrichDispatchTurnResponse: start identity and observation selectors.
fn enrich(server: &Shared, mut body: Value, plan: &Plan) -> Result<Value, ApiError> {
    let Some(run_id) = body["runId"].as_str().map(str::to_owned) else {
        return Ok(body);
    };
    let invocation = {
        let db = server.read()?;
        db::run(&db.sqlite, &run_id)?.and_then(|r| r.invocation_id)
    };
    let runtime_id = body["runtimeId"].clone();
    body["startIdentity"] = match &invocation {
        Some(i) => json!({"kind":"broker","invocationId":i}),
        None => json!({"kind":"sdk"}),
    };
    let mut observation = json!({"lifecycle":{"selector":{"runId":run_id,"runtimeId":runtime_id,"generation":body["generation"]},"fromSeq":plan.observation.lifecycle_from_seq}});
    if let Some(i) = &invocation {
        observation["broker"] = json!({"selector":{"invocationId":i,"runId":run_id,"runtimeId":runtime_id,"generation":body["generation"]},"afterSeq":plan.observation.broker_after.get(i).copied().unwrap_or(0)});
    }
    body["observation"] = observation;
    Ok(body)
}

#[cfg(test)]
mod tests {
    //! T-12228: a kept-binding submission timeout fails its own run only; the
    //! seat stays in service with its active run. A retiring timeout (the
    //! broker failed its probe) still marks the runtime stale.
    use super::*;
    use crate::server::turns::admission::tests::server;

    fn seat(server: &Shared) -> anyhow::Result<db::Rt> {
        server.write(|store| {
            let session = store
                .create_session("agent:test:project:fixture", "main")?
                .0;
            let (host, scope) = (
                session["hostSessionId"].as_str().unwrap_or(""),
                session["scopeRef"].as_str().unwrap_or(""),
            );
            store.sqlite.execute("INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,active_invocation_id,created_at,updated_at) VALUES('rt',?,?,'main',1,'hrcpty','busy',0,'harness-broker','inv','now','now')", params![host, scope])?;
            for run in ["run-held", "run-steer"] {
                store.sqlite.execute("INSERT INTO runs(run_id,host_session_id,runtime_id,scope_ref,lane_ref,generation,transport,status,accepted_at,updated_at,invocation_id) VALUES(?,?,'rt',?,'main',1,'headless','accepted','now','now','inv')", params![run, host, scope])?;
            }
            store.sqlite.execute(
                "UPDATE runtimes SET active_run_id='run-held' WHERE runtime_id='rt'",
                [],
            )?;
            Ok(db::runtime(&store.sqlite, "rt")?.expect("runtime"))
        })
    }

    fn error(code: &str) -> controller::submit::BrokerError {
        controller::submit::BrokerError {
            code: code.into(),
            message: format!("{code} in test"),
            detail: json!({"timeoutMs":20000}),
        }
    }

    fn row(server: &Shared, sql: &str) -> (String, Option<String>) {
        let store = server.read().unwrap();
        store
            .sqlite
            .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    }

    #[test]
    fn a_kept_binding_timeout_fails_only_its_run() -> anyhow::Result<()> {
        let (_scratch, server) = server("off", false)?;
        let rt = seat(&server)?;
        let api = submission_timeout(
            &server,
            &rt,
            "run-steer",
            "inv",
            "broker",
            error(controller::submit::SUBMISSION_TIMEOUT),
        )
        .expect("an open run is fenced");
        let detail = api.detail.clone().unwrap_or_default();
        assert_eq!(
            (api.status.as_u16(), api.code),
            (503, "runtime_unavailable")
        );
        assert_eq!(detail["reason"], "submission_timeout");
        assert_eq!(detail["bindingRetained"], true);
        assert_eq!(
            row(
                &server,
                "SELECT status, active_run_id FROM runtimes WHERE runtime_id='rt'"
            ),
            ("busy".into(), Some("run-held".into()))
        );
        assert_eq!(
            row(
                &server,
                "SELECT status, broker_input_fence_reason FROM runs WHERE run_id='run-steer'"
            ),
            ("failed".into(), Some("submission_timeout".into()))
        );
        assert_eq!(
            row(
                &server,
                "SELECT status, error_code FROM runs WHERE run_id='run-held'"
            ),
            ("accepted".into(), None)
        );
        Ok(())
    }

    #[test]
    fn a_retiring_timeout_still_stales_the_runtime() -> anyhow::Result<()> {
        let (_scratch, server) = server("off", false)?;
        let rt = seat(&server)?;
        input_failure(
            &server,
            &rt,
            "run-steer",
            "inv",
            "headless",
            "broker",
            error("broker_steer_timeout"),
        );
        assert_eq!(
            row(
                &server,
                "SELECT status, active_run_id FROM runtimes WHERE runtime_id='rt'"
            )
            .0,
            "stale"
        );
        Ok(())
    }
}
