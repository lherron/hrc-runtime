//! POST /v1/interrupt and /v1/terminate (server-session-methods.ts
//! handleInterrupt/handleTerminate, runtime-control-handlers/interrupt-terminate.ts,
//! broker-dispose.ts, bc-rpc.ts dispose).
use super::{
    ApiError, Shared, controller,
    federation::{
        seat_op::Forwarded,
        seat_ops::INTERRUPT,
        sender::{self, Failure, Unknown},
    },
    hrcpty, lease,
    projection::{db, events},
    restart::{self, Seat},
    turns::admission::{active_turn_submissions, unavailable},
};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::time::Duration;

const DISPOSE_TIMEOUT: Duration = Duration::from_millis(15_000);
/// A proven stop: what the broker gets to answer, and then to exit in. The
/// supervisor KILLs a broker that outlives its TERM by 5 s.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const EXIT_WAIT: Duration = Duration::from_secs(8);

struct Action {
    runtime_id: String,
    owner_run_id: Option<String>,
    /// T-12177: the runtime's home node; another node forwards one hop.
    node: Option<String>,
    /// T-12177: interrupt only while the executing turn's manifest carries it.
    input_id: Option<String>,
}

const INPUT_NOT_EXECUTING: &str = "input is not in the executing turn; interrupt skipped";
#[derive(Default)]
struct Terminate {
    drop_continuation: Option<bool>,
    disposition: Option<String>,
    reason: Option<String>,
    source: Option<String>,
    actor: Option<String>,
    /// T-14633: skip the door's busy-seat guard.
    force: bool,
    forwarded: Option<Forwarded>,
}

fn bad(message: String, field: &str) -> ApiError {
    ApiError::bad(message, Some(json!({"field":field})))
}
/// isRecord: any non-null object, an array included (its fields read as absent).
fn object(body: &Value) -> Result<Map<String, Value>, ApiError> {
    match body {
        Value::Object(m) => Ok(m.clone()),
        Value::Array(_) => Ok(Map::new()),
        _ => Err(ApiError::bad(
            "request body must be an object",
            Some(json!({})),
        )),
    }
}
/// parseRuntimeActionBody
fn action(body: &Value) -> Result<Action, ApiError> {
    let input = object(body)?;
    let runtime_id = input
        .get("runtimeId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad("runtimeId is required".into(), "runtimeId"))?;
    let optional = |field: &str| -> Result<Option<String>, ApiError> {
        match input.get(field) {
            None => Ok(None),
            Some(v) => Ok(Some(
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| bad(format!("{field} must be a string"), field))?
                    .to_owned(),
            )),
        }
    };
    Ok(Action {
        runtime_id: runtime_id.to_owned(),
        owner_run_id: optional("ownerRunId")?,
        node: optional("node")?,
        input_id: optional("inputId")?,
    })
}
/// parseTerminateRuntimeRequest
fn terminate_options(body: &Value) -> Result<Terminate, ApiError> {
    let input = object(body)?;
    let raw = |field: &str| match input.get(field) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad(format!("{field} must be a string"), field)),
    };
    let drop_continuation = match input.get("dropContinuation") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(bad(
                "dropContinuation must be a boolean".into(),
                "dropContinuation",
            ));
        }
    };
    let force = match input.get("force") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad("force must be a boolean".into(), "force")),
    };
    let disposition = raw("disposition")?;
    if disposition.as_deref().is_some_and(|v| v != "parked") {
        return Err(bad("disposition must be parked".into(), "disposition"));
    }
    Ok(Terminate {
        drop_continuation,
        disposition,
        reason: raw("reason")?,
        source: raw("source")?,
        actor: raw("actor")?,
        force,
        forwarded: None,
    })
}

/// requireKnownRuntime
fn known(server: &Shared, runtime_id: &str) -> Result<db::Rt, ApiError> {
    let db = server.read()?;
    db::runtime(&db.sqlite, runtime_id)?.ok_or_else(|| {
        ApiError::domain(
            StatusCode::NOT_FOUND,
            "unknown_runtime",
            format!("unknown runtime \"{runtime_id}\""),
            Some(json!({"runtimeId":runtime_id})),
        )
    })
}
/// Shared admission check for `POST /v1/interrupt`: whether interrupting this
/// runtime would dispatch an interrupt now (matching `interrupt` / `interrupt_headless`).
pub fn can_interrupt_runtime(rt: &db::Rt) -> bool {
    if lease::unavailable(&rt.status) {
        return false;
    }
    if rt.controller_kind.as_deref() == Some("harness-broker") {
        return rt.active_run_id.is_some();
    }
    if hrcpty::substrate(rt).is_some() {
        return true;
    }
    if rt.transport == "tmux" {
        return tmux_pane(rt).is_ok();
    }
    rt.active_run_id.is_some()
}

/// requireRuntime: a known runtime in an available status.
fn available(rt: db::Rt) -> Result<db::Rt, ApiError> {
    if lease::unavailable(&rt.status) {
        return Err(unavailable(
            format!("runtime \"{}\" is {}", rt.runtime_id, rt.status),
            json!({"runtimeId":rt.runtime_id,"status":rt.status}),
        ));
    }
    Ok(rt)
}
/// sessionEventBase over requireSession.
pub(super) fn session_event(
    db: &Connection,
    rt: &db::Rt,
    now: &str,
) -> Result<events::Ev, ApiError> {
    let row = db
        .query_row(
            "SELECT scope_ref, lane_ref, generation FROM sessions WHERE host_session_id=?",
            [&rt.host_session_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    let Some((scope_ref, lane_ref, generation)) = row else {
        return Err(ApiError::missing_host(&rt.host_session_id));
    };
    Ok(events::Ev {
        ts: now.to_owned(),
        host_session_id: rt.host_session_id.clone(),
        scope_ref,
        lane_ref,
        generation,
        runtime_id: Some(rt.runtime_id.clone()),
        ..Default::default()
    })
}
/// requireTmuxPane: (socketPath, sessionName, paneId).
fn tmux_pane(rt: &db::Rt) -> Result<(String, String, String), ApiError> {
    let field = |k: &str| {
        rt.tmux
            .as_ref()
            .and_then(|t| t[k].as_str())
            .map(str::to_owned)
    };
    match (
        field("sessionName"),
        field("sessionId"),
        field("windowId"),
        field("paneId"),
        field("socketPath"),
    ) {
        (Some(session), Some(_), Some(_), Some(pane), Some(socket)) => Ok((socket, session, pane)),
        _ => Err(unavailable(
            format!("runtime \"{}\" is missing tmux state", rt.runtime_id),
            json!({"runtimeId":rt.runtime_id}),
        )),
    }
}
fn action_response(rt: &db::Rt) -> Value {
    json!({"ok":true,"hostSessionId":rt.host_session_id,"runtimeId":rt.runtime_id})
}
fn commit(
    server: &Shared,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<()>,
) -> Result<(), ApiError> {
    server.write(|db| -> Result<(), ApiError> {
        let tx = db
            .sqlite
            .unchecked_transaction()
            .map_err(anyhow::Error::from)?;
        f(&tx)?;
        tx.commit().map_err(anyhow::Error::from)?;
        Ok(())
    })?;
    server.ledger_committed();
    Ok(())
}
fn touch(db: &Connection, runtime_id: &str, now: &str) -> anyhow::Result<()> {
    db::update_runtime(
        db,
        runtime_id,
        &db::activity_cols(db, runtime_id, now, now)?,
    )
}

/// An interrupt on the runtime's home node, which the caller named. The home
/// runs it and its answer returns unchanged.
async fn interrupt_on_home(
    server: &Shared,
    node: &str,
    body: &Value,
) -> Result<Response, ApiError> {
    let mut forwarded = object(body)?;
    forwarded.remove("node");
    let unreachable = |message: String| {
        ApiError::domain(
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime_unavailable",
            message,
            Some(json!({"targetNode":node,"retryable":true})),
        )
    };
    let body = Value::Object(forwarded).to_string();
    sender::send(server, &INTERRUPT, node, body, |_, _| true)
        .await
        .map(sender::Answer::relay)
        .map_err(|failure| match failure {
            Failure::NoPeer => ApiError::domain(
                StatusCode::NOT_FOUND,
                "unknown_node",
                format!("{node} is not a configured federation peer"),
                Some(json!({"targetNode":node})),
            ),
            Failure::Unknown(Unknown::Unreadable(cause)) => {
                unreachable(format!("{node} interrupt response was cut off: {cause}"))
            }
            Failure::NotConnected(cause) | Failure::Unknown(Unknown::NoAnswer(cause)) => {
                unreachable(format!("could not reach {node} over federation: {cause}"))
            }
            other => unreachable(format!("could not reach {node} over federation: {other:?}")),
        })
}

pub async fn interrupt(server: &Shared, raw: Value) -> Result<Response, ApiError> {
    let body = action(&raw)?;
    if let Some(node) = body.node.as_deref()
        && node != server.federation.node_id()
    {
        return interrupt_on_home(server, node, &raw).await;
    }
    let rt = available(known(server, &body.runtime_id)?)?;
    if let Some(input) = &body.input_id {
        // Execution ownership: only the broker's manifest for the executing
        // turn says whether this input is what is running (T-12177).
        let carried = active_turn_submissions(server, &rt.runtime_id)
            .await
            .is_some_and(|ids| ids.iter().any(|id| id == input));
        if !carried {
            let mut out = action_response(&rt);
            out["warning"] = INPUT_NOT_EXECUTING.into();
            return Ok(Json(out).into_response());
        }
    } else if let Some(owner) = &body.owner_run_id
        && rt.active_run_id.as_ref() != Some(owner)
    {
        let mut out = action_response(&rt);
        out["warning"] = if rt.active_run_id.is_none() {
            "owned run is no longer active; interrupt skipped"
        } else {
            "another run is active; interrupt skipped"
        }
        .into();
        return Ok(Json(out).into_response());
    }
    // A harness-broker seat is interrupted through its driver (codex
    // `turn/interrupt`, claude's own pane handling), never by ^C into the
    // lease: a codex seat's pty has no child, so the pty write fails
    // `no_child: no pty` and the turn runs on (T-12177).
    if rt.controller_kind.as_deref() == Some("harness-broker") {
        return interrupt_headless(server, &rt).await;
    }
    if let Some((socket, _)) = hrcpty::substrate(&rt) {
        server.write(|db| -> Result<(), ApiError> {
            session_event(&db.sqlite, &rt, "")?;
            Ok(())
        })?;
        hrcpty::interrupt(&socket).await?;
        let now = hrc_store::timestamp();
        commit(server, |db| {
            touch(db, &rt.runtime_id, &now)?;
            let ev = session_event(db, &rt, &now).map_err(|e| anyhow::anyhow!(e.message))?;
            events::append(
                db,
                "runtime.interrupted",
                &ev,
                &json!({"transport":"hrcpty","socketPath":socket}),
            )?;
            Ok(())
        })?;
        return Ok(Json(action_response(&rt)).into_response());
    }
    if rt.transport == "tmux" {
        let (socket, _, pane) = tmux_pane(&rt)?;
        server.write(|db| -> Result<(), ApiError> {
            session_event(&db.sqlite, &rt, "")?;
            Ok(())
        })?;
        let (ok, _, stderr) = lease::tmux(&socket, &["send-keys", "-t", &pane, "C-c"]).await?;
        if !ok {
            return Err(anyhow::anyhow!("tmux send-keys failed: {}", stderr.trim()).into());
        }
        let now = hrc_store::timestamp();
        commit(server, |db| {
            touch(db, &rt.runtime_id, &now)?;
            let mut ev = session_event(db, &rt, &now).map_err(|e| anyhow::anyhow!(e.message))?;
            ev.transport = Some("tmux".into());
            events::append(
                db,
                "runtime.interrupted",
                &ev,
                &json!({"transport":"tmux","paneId":pane}),
            )?;
            Ok(())
        })?;
        return Ok(Json(action_response(&rt)).into_response());
    }
    interrupt_headless(server, &rt).await
}

fn audit_transport(rt: &db::Rt) -> &str {
    &rt.transport
}

async fn interrupt_headless(server: &Shared, rt: &db::Rt) -> Result<Response, ApiError> {
    server.write(|db| -> Result<(), ApiError> {
        session_event(&db.sqlite, rt, "")?;
        Ok(())
    })?;
    let Some(run_id) = rt.active_run_id.clone() else {
        let mut out = action_response(rt);
        out["warning"] = "no active run to interrupt".into();
        return Ok(Json(out).into_response());
    };
    let transport = audit_transport(rt);
    let broker = rt.controller_kind.as_deref() == Some("harness-broker");
    if broker {
        let generation = rt.generation;
        if let Err(error) = controller::submit::with_active(
            server,
            &rt.runtime_id,
            "invocation.interrupt",
            |invocation| json!({"invocationId":invocation,"scope":"turn","runId":run_id,"generation":generation}),
            ("broker_interrupt_failed", "broker_interrupt_timeout"),
            false,
        )
        .await
        {
            return Err(unavailable(
                error.message,
                json!({"runtimeId":rt.runtime_id,"runId":run_id,"generation":rt.generation,"brokerErrorCode":error.code}),
            ));
        }
    }
    let now = hrc_store::timestamp();
    commit(server, |db| {
        if !broker {
            hrc_store::turn_endings::reap_run_open_turns(
                db,
                &run_id,
                &now,
                "runtime_interrupted",
                "operator-interrupt",
                None,
            )?;
            db::mark_run_completed(
                db,
                &run_id,
                db::Completion {
                    status: "cancelled",
                    completed_at: &now,
                    updated_at: &now,
                    error_code: None,
                    error_message: None,
                },
            )?;
            db.execute(
                "UPDATE runtimes SET active_run_id=NULL, updated_at=? WHERE runtime_id=?",
                params![now, rt.runtime_id],
            )?;
            let mut cols = vec![
                ("status", db::text("ready")),
                ("status_changed_at", db::text(now.as_str())),
            ];
            cols.extend(db::activity_cols(db, &rt.runtime_id, &now, &now)?);
            db::update_runtime(db, &rt.runtime_id, &cols)?;
        } else {
            touch(db, &rt.runtime_id, &now)?;
        }
        let mut ev = session_event(db, rt, &now).map_err(|e| anyhow::anyhow!(e.message))?;
        ev.run_id = Some(run_id.clone());
        ev.transport = Some(transport.into());
        let mut payload = json!({"transport":transport,"runId":run_id});
        if broker {
            payload["controllerKind"] = "harness-broker".into();
        }
        events::append(db, "runtime.interrupted", &ev, &payload)?;
        Ok(())
    })?;
    Ok(Json(action_response(rt)).into_response())
}

pub async fn terminate(server: &Shared, body: Value) -> Result<Response, ApiError> {
    terminate_for(server, body, None).await
}

/// `forwarded` names the node and the caller of a terminate that came from
/// another node, for the ledger.
pub async fn terminate_for(
    server: &Shared,
    body: Value,
    forwarded: Option<Forwarded>,
) -> Result<Response, ApiError> {
    let action = action(&body)?;
    let options = Terminate {
        forwarded,
        ..terminate_options(&body)?
    };
    let known = known(server, &action.runtime_id)?;
    let external = controller::external_lifecycle(&known);
    if options.disposition.is_some() && !external {
        return Err(bad(
            "disposition is only accepted for an external lifecycle owner".into(),
            "disposition",
        ));
    }
    let rt = known;
    // T-14633: the HTTP door alone refuses a positively busy seat; an idle,
    // unobservable or already-unavailable runtime terminates as before.
    if !options.force
        && !lease::unavailable(&rt.status)
        && let Seat::Busy(state, detail) = restart::observe(server, &rt).await
    {
        return Err(restart::busy(&state, "terminated", detail));
    }
    if let Some(owner) = action.owner_run_id.as_deref().filter(|_| !external) {
        let protected = {
            let db = server.read()?;
            protected_owners(&db.sqlite, &rt.runtime_id, owner)?
        };
        if !protected.is_empty() {
            let mut out = action_response(&rt);
            out["droppedContinuation"] = false.into();
            out["warning"] = format!(
                "runtime preserved for other protected work: {}",
                protected.join(", ")
            )
            .into();
            return Ok(Json(out).into_response());
        }
        // A repeated terminate still checks protected owners, but never reopens
        // the terminal runtime while applying its continuation disposition.
        if rt.status == "terminated" {
            return terminate_runtime(server, &rt, options).await;
        }
        // Close the runtime to later admission before disposal awaits.
        let now = hrc_store::timestamp();
        commit(server, |db| {
            if let Some(invocation) = &rt.active_invocation_id {
                db::update_invocation(
                    db,
                    invocation,
                    &[
                        ("invocation_state", db::text("stopping")),
                        ("updated_at", db::text(now.as_str())),
                    ],
                )?;
            }
            db::update_runtime(
                db,
                &rt.runtime_id,
                &[
                    ("status", db::text("stopping")),
                    ("status_changed_at", db::text(now.as_str())),
                    ("updated_at", db::text(now.as_str())),
                ],
            )?;
            let ev = session_event(db, &rt, &now).map_err(|e| anyhow::anyhow!(e.message))?;
            events::append(
                db,
                "session.changed",
                &ev,
                &json!({"cause":"runtime_stopping","runtimeId":rt.runtime_id,"status":"stopping"}),
            )?;
            Ok(())
        })?;
    }
    terminate_runtime(server, &rt, options).await
}

/// Terminate with continuation kept after the retire door closes admission.
/// Returns the continuation disposition for the retire response and log.
pub(crate) async fn retire(
    server: &Shared,
    rt: &db::Rt,
    reason: &str,
    source: &str,
) -> Result<bool, ApiError> {
    let options = Terminate {
        drop_continuation: Some(false),
        disposition: None,
        reason: Some(reason.into()),
        source: Some(source.into()),
        actor: None,
        force: false,
        forwarded: None,
    };
    terminate_runtime(server, rt, options).await?;
    Ok(false)
}

/// Other durable active runs, then protected format-2 inputs, deduplicated.
fn protected_owners(db: &Connection, runtime_id: &str, owner: &str) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut runs = db.prepare(
        "SELECT run_id FROM runs WHERE runtime_id=? AND status IN ('accepted','started','running') ORDER BY accepted_at ASC, run_id ASC",
    )?;
    let mut inputs = db.prepare(
        "SELECT input_id FROM inputs WHERE runtime_id=? AND cleanup_protection='protected' ORDER BY created_at ASC, input_id ASC",
    )?;
    let ids = runs
        .query_map([runtime_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|id| id != owner)
        .chain(
            inputs
                .query_map([runtime_id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// terminateRuntime: external owners, tmux, then headless.
async fn terminate_runtime(
    server: &Shared,
    rt: &db::Rt,
    o: Terminate,
) -> Result<Response, ApiError> {
    if controller::external_lifecycle(rt) {
        evict_external(server, rt, o.disposition.as_deref(), o.forwarded.as_ref())?;
        let mut response = action_response(rt);
        response["droppedContinuation"] = false.into();
        return Ok(Json(response).into_response());
    }
    let tmux = rt.transport == "tmux";
    let broker = rt.controller_kind.as_deref() == Some("harness-broker");
    let now = hrc_store::timestamp();
    server.write(|db| -> Result<(), ApiError> {
        session_event(&db.sqlite, rt, &now)?;
        Ok(())
    })?;
    let pane = if tmux { Some(tmux_pane(rt)?) } else { None };
    let mut dropped = if tmux {
        o.drop_continuation == Some(true)
    } else {
        o.drop_continuation
            .unwrap_or_else(|| rt.active_run_id.is_some() && launched(server, rt))
    };
    let mut response = action_response(rt);
    if dropped {
        // Preserve a live or turned successor's conversation. A refused birth
        // or an archived Codex or Claude birth with only a pending key cannot own it.
        let mut superseded = false;
        commit(server, |db| {
            superseded = db.query_row(
                &format!(
                    "SELECT EXISTS(
                        SELECT 1 FROM runtimes r WHERE host_session_id=?1 AND runtime_id<>?2
                        AND created_at > (SELECT created_at FROM runtimes WHERE runtime_id=?2)
                        AND lifecycle_terminal_reason IS NOT 'broker_start_refused'
                        AND ({} OR EXISTS(
                            SELECT 1 FROM hrc_events e WHERE e.runtime_id=r.runtime_id
                            AND e.generation=r.generation AND e.event_kind='turn.started'
                            AND e.evidence_origin IS NULL
                        ) OR EXISTS(
                            SELECT 1 FROM broker_invocations i
                            JOIN broker_invocation_events e ON e.invocation_id=i.invocation_id
                            WHERE i.runtime_id=r.runtime_id AND e.type='continuation.updated'
                            AND e.projection_status='applied' AND e.evidence_origin IS NULL
                            AND json_extract(e.broker_event_json, '$.provider') NOT IN ('codex','anthropic')
                        )))",
                    hrc_store::status::available_sql()
                ),
                params![rt.host_session_id, rt.runtime_id],
                |r| r.get(0),
            )?;
            if !superseded {
                disable_continuation_reuse(db, &rt.host_session_id, &now, true)?;
            }
            Ok(())
        })?;
        if superseded {
            dropped = false;
            response["warning"] =
                "continuation kept: a later runtime on this host session owns it".into();
        }
    }
    response["droppedContinuation"] = dropped.into();
    // Repeated terminate applies the continuation disposition above without
    // re-running teardown or appending a second termination audit.
    if rt.status == "terminated" {
        return Ok(Json(response).into_response());
    }
    let _terminating = controller::begin_terminating(server, &rt.runtime_id);
    let leased = broker && lease::has_leased_tmux(rt);
    if broker && (tmux || leased || rt.active_invocation_id.is_some()) {
        dispose_logged(
            server,
            &rt.runtime_id,
            o.reason.as_deref(),
            if tmux {
                "broker runtime dispose failed during tmux terminate"
            } else if leased {
                "broker runtime dispose failed during tmux-tui terminate"
            } else {
                "broker runtime dispose failed during headless terminate"
            },
        )
        .await;
    }
    if broker && (tmux || leased) {
        lease::teardown(
            server,
            rt,
            if tmux {
                "broker leased tmux teardown failed during tmux terminate"
            } else {
                "broker leased tmux teardown failed during terminate"
            },
        )
        .await;
    } else if let Some((socket, session, _)) = &pane {
        let (exists, _, _) = lease::tmux(socket, &["has-session", "-t", session]).await?;
        if exists {
            lease::tmux(socket, &["kill-session", "-t", session]).await?;
        }
    }
    let transport = audit_transport(rt);
    commit(server, |db| {
        finalize(db, rt, &now)?;
        if let Some(reason) = &o.reason {
            // Disposal awaits broker events which can update the state. Merge
            // into the current row so those observations survive termination.
            let current = db::runtime(db, &rt.runtime_id)?.unwrap_or_else(|| rt.clone());
            let mut state = current.state_object();
            state["status"] = "terminated".into();
            state["updatedAt"] = now.as_str().into();
            state["terminationReason"] = reason.as_str().into();
            db::update_runtime(
                db,
                &rt.runtime_id,
                &[("runtime_state_json", db::text(state.to_string()))],
            )?;
        }
        if !tmux {
            settle_disposed(db, rt, &now)?;
        }
        let mut ev = session_event(db, rt, &now).map_err(|e| anyhow::anyhow!(e.message))?;
        ev.transport = Some(transport.into());
        let mut payload = json!({"transport":transport});
        if let Some((_, session, _)) = &pane {
            payload["sessionName"] = session.as_str().into();
        }
        payload["droppedContinuation"] = dropped.into();
        for (key, value) in [
            ("reason", &o.reason),
            ("source", &o.source),
            ("actor", &o.actor),
        ] {
            if let Some(v) = value {
                payload[key] = v.as_str().into();
            }
        }
        Forwarded::record(o.forwarded.as_ref(), &mut payload);
        events::append(db, "runtime.terminated", &ev, &payload)?;
        Ok(())
    })?;
    Ok(Json(response).into_response())
}

pub(super) fn disable_continuation_reuse(
    db: &rusqlite::Transaction<'_>,
    host: &str,
    now: &str,
    announce: bool,
) -> anyhow::Result<()> {
    crate::server::sessions::write_continuation(
        db,
        host,
        crate::server::sessions::ContinuationWrite::DisableReuse,
        now,
        announce,
    )?;
    db.execute(
        "UPDATE broker_invocations SET broker_continuation_json=NULL
         WHERE runtime_id IN (SELECT runtime_id FROM runtimes WHERE host_session_id=?)
         AND broker_continuation_json IS NOT NULL",
        [host],
    )?;
    Ok(())
}

/// Contract §8.5: detach only HRC's observation. The participant retains its
/// process, presentation, continuation and held address. Repeated calls finish
/// token cleanup after a crash without appending a second audit.
pub(super) fn evict_external(
    server: &Shared,
    snapshot: &db::Rt,
    disposition: Option<&str>,
    forwarded: Option<&Forwarded>,
) -> Result<(), ApiError> {
    let now = hrc_store::timestamp();
    commit(server, |db| {
        let rt = db::runtime(db, &snapshot.runtime_id)?.unwrap_or_else(|| snapshot.clone());
        if rt.status == "terminated" && rt.state_object()["terminalReason"] == "operator_evict" {
            return Ok(());
        }
        // A replay must not re-park an address a successor attempt cleared.
        if let Some(disposition) = disposition {
            let reservations = db.prepare("SELECT DISTINCT reservation_id FROM participant_host_bindings WHERE runtime_id=?")?
                .query_map([&rt.runtime_id], |r| r.get::<_,String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for id in reservations {
                hrc_store::Store::set_participant_disposition(db, &id, Some(disposition), &now)?;
            }
        }
        if let Some(invocation) = &rt.active_invocation_id {
            db::update_invocation(
                db,
                invocation,
                &[
                    ("invocation_state", db::text("disposed")),
                    ("lifecycle_terminal_reason", db::text("operator_evict")),
                    ("updated_at", db::text(now.as_str())),
                ],
            )?;
        }
        // An absorbing attempt is the durable reconnect fence, including on a
        // later owner. Eviction never retires/releases the address reservation.
        db.execute("UPDATE participant_registration_attempts SET state='ABANDONED',disposition_reason='operator_evict',establishment_work_state='exhausted',establishment_next_attempt_at=NULL,updated_at=? WHERE runtime_id=? AND state NOT IN ('ABANDONED','TERMINAL','SUPERSEDED') AND registration_id IN (SELECT registration_id FROM participant_registrations WHERE lifecycle_owner='externally-owned')", params![now, rt.runtime_id])?;
        db::settle_terminal_runtime_runs(
            db,
            &rt.runtime_id,
            &now,
            &format!(
                "runtime {} was evicted by operator: operator_evict",
                rt.runtime_id
            ),
        )?;
        let mut state = rt.state_object();
        state["status"] = "terminated".into();
        state["updatedAt"] = now.as_str().into();
        state["terminalReason"] = "operator_evict".into();
        state["control"] = json!({"mode":"broker-ipc","brokerAttached":false});
        let mut cols = vec![
            ("status", db::text("terminated")),
            ("status_changed_at", db::text(now.as_str())),
            ("lifecycle_terminal_reason", db::text("operator_evict")),
            ("runtime_state_json", db::text(state.to_string())),
        ];
        cols.extend(db::activity_cols(db, &rt.runtime_id, &now, &now)?);
        db::update_runtime(db, &rt.runtime_id, &cols)?;
        let mut ev = session_event(db, &rt, &now).map_err(|e| anyhow::anyhow!(e.message))?;
        ev.transport = Some("headless".into());
        let mut payload = json!({"reason":"operator_evict","droppedContinuation":false});
        if let Some(invocation) = &rt.active_invocation_id {
            payload["invocationId"] = invocation.as_str().into();
        }
        Forwarded::record(forwarded, &mut payload);
        events::append(db, "runtime.terminated", &ev, &payload)?;
        Ok(())
    })?;
    controller::mark_closing(server, &snapshot.runtime_id, "operator_evict");
    if let Some((_, client)) = controller::active(server, &snapshot.runtime_id) {
        controller::delete_active(server, &snapshot.runtime_id);
        client.close(); // Local transport close, never a broker lifecycle RPC.
    }
    if let Some(hosting) = super::startup::hosting(&snapshot.state_object(), snapshot.generation)
        && let Some(path) = hosting.endpoint["attachTokenRef"]["path"].as_str()
    {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow::Error::from(e).into()),
        }
    }
    Ok(())
}

/// Whether the runtime ever ran: its active run started or its invocation
/// projected a broker event. One that never launched owns no continuation, so
/// a default terminate leaves the scope's continuation alone (T-12228).
fn launched(server: &Shared, rt: &db::Rt) -> bool {
    server.read().and_then(|db| {
        Ok(db.sqlite.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE run_id=?1 AND started_at IS NOT NULL) OR EXISTS(SELECT 1 FROM broker_invocations WHERE invocation_id=?2 AND last_projected_seq > 0)",
            params![rt.active_run_id, rt.active_invocation_id],
            |r| r.get::<_, bool>(0),
        )?)
    }).unwrap_or(true)
}

/// finalizeRuntimeTermination
pub(super) fn finalize(
    db: &rusqlite::Transaction<'_>,
    rt: &db::Rt,
    now: &str,
) -> anyhow::Result<()> {
    if let Some(current) = db::runtime(db, &rt.runtime_id)? {
        super::submission_loss::settle_runtime(db, &current, now, "operator_termination")?;
    }
    // Every open run, not only the active one: a run admitted while the seat was
    // being ended has nothing else left to end it.
    db::settle_terminal_runtime_runs(
        db,
        &rt.runtime_id,
        now,
        &format!("runtime {} was terminated", rt.runtime_id),
    )?;
    db::update_runtime(
        db,
        &rt.runtime_id,
        &[
            ("status", db::text("terminated")),
            ("status_changed_at", db::text(now)),
            ("updated_at", db::text(now)),
        ],
    )
}
/// settleBrokerRuntimeDisposed
fn settle_disposed(db: &Connection, rt: &db::Rt, now: &str) -> anyhow::Result<()> {
    if rt.controller_kind.as_deref() != Some("harness-broker") {
        return Ok(());
    }
    if let Some(id) = &rt.active_invocation_id
        && let Some(inv) = db::invocation(db, id)?
        && !matches!(
            inv.invocation_state.as_str(),
            "exited" | "failed" | "disposed"
        )
    {
        db::update_invocation(
            db,
            id,
            &[
                ("invocation_state", db::text("disposed")),
                ("updated_at", db::text(now)),
            ],
        )?;
    }
    db.execute(
        "UPDATE runtimes SET active_invocation_id=NULL, updated_at=? WHERE runtime_id=?",
        params![now, rt.runtime_id],
    )?;
    Ok(())
}

/// disposeBrokerRuntime: a failure other than not-active is logged, never thrown.
pub(super) async fn dispose_logged(
    server: &Shared,
    runtime_id: &str,
    reason: Option<&str>,
    message: &str,
) {
    if let Err(error) = dispose(server, runtime_id, reason).await
        && error.code != "broker_runtime_not_active"
    {
        controller::log(
            "warn",
            message,
            json!({"runtimeId":runtime_id,"error":error.message,"code":error.code}),
        );
    }
}

/// Stop and dispose the invocation, then close the connection.
async fn stop_invocation(
    client: &super::rpc::JsonRpc,
    invocation: &str,
    reason: &str,
) -> anyhow::Result<()> {
    client
        .request(
            "invocation.stop",
            json!({"invocationId":invocation,"reason":reason}),
        )
        .await?;
    if let Err(error) = client
        .request("invocation.dispose", json!({"invocationId":invocation}))
        .await
    {
        // The broker may exit on stop before answering dispose.
        let text = error.to_string();
        if !text.contains("RPC connection closed") && !text.contains("RPC peer closed") {
            return Err(error);
        }
    }
    client.close();
    Ok(())
}

/// Tell a runtime's broker and supervisor to end, and wait for the recorded
/// broker process. Writes nothing and kills nothing: [`dispose`] records an
/// end that it has not seen. False when the process still runs, or when none
/// is recorded.
pub(super) async fn stop_and_watch(
    server: &Shared,
    rt: &db::Rt,
    reason: &str,
) -> anyhow::Result<bool> {
    controller::mark_closing(server, &rt.runtime_id, reason);
    if let Some((invocation, client)) = controller::active(server, &rt.runtime_id) {
        let told =
            tokio::time::timeout(STOP_TIMEOUT, stop_invocation(&client, &invocation, reason)).await;
        if matches!(told, Ok(Ok(()))) {
            controller::delete_active(server, &rt.runtime_id);
        } else {
            controller::log(
                "warn",
                "broker.stop_unanswered",
                json!({"runtimeId":rt.runtime_id,"answer":format!("{told:?}")}),
            );
        }
    }
    if let Some((socket, _)) = hrcpty::substrate(rt).filter(|(s, _)| s.starts_with(&server.runtime))
    {
        hrcpty::ask_shutdown(&socket).await;
    }
    let pid = broker_pid(server, rt)?;
    if let Some(pid) = pid {
        hrcpty::wait_gone(pid, EXIT_WAIT).await;
    }
    Ok(pid.is_some_and(gone))
}

/// The broker process HRC recorded for the runtime.
pub(super) fn broker_pid(server: &Shared, rt: &db::Rt) -> anyhow::Result<Option<i64>> {
    let recorded: Option<i64> = server
        .read()?
        .sqlite
        .query_row(
            "SELECT broker_pid FROM broker_invocations INDEXED BY idx_broker_invocations_runtime_id
             WHERE runtime_id=? AND broker_pid IS NOT NULL ORDER BY created_at DESC LIMIT 1",
            [&rt.runtime_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(recorded.or_else(|| rt.state_object()["broker"]["brokerPid"].as_i64()))
}

/// Positive proof only: a process that can't be judged is not gone.
pub(super) fn gone(pid: i64) -> bool {
    i32::try_from(pid).is_ok_and(|pid| pid > 0 && matches!(hrc_platform::pid_alive(pid), Ok(false)))
}

/// controller.dispose: stop, dispose, close within the dispose bound.
pub async fn dispose(
    server: &Shared,
    runtime_id: &str,
    reason: Option<&str>,
) -> Result<(), controller::submit::BrokerError> {
    use controller::submit::BrokerError;
    let Some((invocation, client)) = controller::active(server, runtime_id) else {
        return Err(BrokerError::not_active(runtime_id));
    };
    let reason = reason.unwrap_or("dispose");
    controller::mark_closing(server, runtime_id, reason);
    let sequence = stop_invocation(&client, &invocation, reason);
    let result = tokio::time::timeout(DISPOSE_TIMEOUT, sequence).await;
    controller::delete_active(server, runtime_id);
    match result {
        Ok(Ok(())) => {
            let now = hrc_store::timestamp();
            server
                .write(|db| -> anyhow::Result<()> {
                    let tx = db.sqlite.transaction()?;
                    let rt = db::runtime(&tx, runtime_id)?;
                    db::update_runtime(
                        &tx,
                        runtime_id,
                        &[
                            ("status", db::text("disposed")),
                            ("status_changed_at", db::text(now.as_str())),
                            ("updated_at", db::text(now.as_str())),
                        ],
                    )?;
                    if let Some(rt) = rt {
                        let ev = events::Ev {
                            ts: now.clone(),
                            host_session_id: rt.host_session_id,
                            scope_ref: rt.scope_ref,
                            lane_ref: rt.lane_ref,
                            generation: rt.generation,
                            runtime_id: Some(rt.runtime_id.clone()),
                            transport: Some(rt.transport),
                            ..Default::default()
                        };
                        events::append(
                            &tx,
                            "session.changed",
                            &ev,
                            &json!({"cause":"runtime_disposed","runtimeId":rt.runtime_id,"reason":reason}),
                        )?;
                    }
                    tx.commit()?;
                    Ok(())
                })
                .map_err(|e| BrokerError {
                    code: "broker_dispose_failed".into(),
                    message: e.to_string(),
                    detail: json!({}),
                })?;
            server.ledger_committed();
            Ok(())
        }
        Ok(Err(error)) => {
            client.close();
            Err(BrokerError {
                code: "broker_dispose_failed".into(),
                message: error.to_string(),
                detail: json!({}),
            })
        }
        Err(_) => {
            client.close();
            Err(BrokerError {
                code: "broker_dispose_timeout".into(),
                message: format!(
                    "broker dispose timed out after {}ms for {runtime_id}",
                    DISPOSE_TIMEOUT.as_millis()
                ),
                detail: json!({"runtimeId":runtime_id,"timeoutMs":DISPOSE_TIMEOUT.as_millis() as u64}),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::turns::admission::tests::server;
    use axum::{Router, routing::post};

    // HTTP -> migrated store -> public runtime projection and lifecycle event.
    // Discriminate omitted reasons, verbatim whitespace/Unicode, and preserve
    // unrelated runtime state rather than replacing it during finalization.
    #[tokio::test]
    async fn terminate_reason_http() -> anyhow::Result<()> {
        for reason in [Some("  operator: rotate → next\nkeep verbatim  "), None] {
            let (_scratch, server) = server("off", false)?;
            server.write(|store| -> anyhow::Result<()> {
                let session = store
                    .create_session("agent:test:project:fixture", "main")?
                    .0;
                store.sqlite.execute("INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,runtime_state_json,created_at,updated_at) VALUES('rt',?,'agent:test:project:fixture','main',1,'headless','ready',0,'harness-broker',?,'now','now')", params![session["hostSessionId"].as_str(), json!({"status":"ready","retained":"value"}).to_string()])?;
                Ok(())
            })?;
            let subject = server.clone();
            let app = Router::new().route(
                "/v1/terminate",
                post(move |Json(body): Json<Value>| {
                    let subject = subject.clone();
                    async move { terminate(&subject, body).await }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/v1/terminate", listener.local_addr()?);
            let task = tokio::spawn(async move { axum::serve(listener, app).await });
            let mut body = json!({"runtimeId":"rt","dropContinuation":false});
            if let Some(reason) = reason {
                body["reason"] = reason.into();
            }
            reqwest::Client::new()
                .post(url)
                .json(&body)
                .send()
                .await?
                .error_for_status()?;
            task.abort();
            let store = server.read()?;
            let runtime = db::runtime(&store.sqlite, "rt")?.unwrap();
            let event: String = store.sqlite.query_row("SELECT payload_json FROM hrc_events WHERE runtime_id='rt' AND event_kind='runtime.terminated'", [], |r| r.get(0))?;
            let event: Value = serde_json::from_str(&event)?;
            assert_eq!(event["reason"].as_str(), reason);
            assert_eq!(runtime.status, "terminated");
            let state = runtime.state_object();
            assert_eq!(state["terminationReason"].as_str(), reason);
            assert_eq!(state["retained"], "value");
            if reason.is_some() {
                assert_eq!(state["status"], "terminated");
            }
        }
        Ok(())
    }
}
