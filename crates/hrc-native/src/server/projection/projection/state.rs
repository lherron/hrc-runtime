//! projectState families other than turns (state-projection.ts,
//! message-projection.ts).
use super::{
    Ctx, Derived, Memory,
    db::{self, int, text},
    owners, turns,
};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub fn retryable_failure(envelope: &Value) -> bool {
    envelope["type"] == "invocation.failed" && envelope["payload"]["retryable"] == true
}

fn terminal_reason_cols(
    reason: String,
    now: &str,
    state: &str,
) -> Vec<(&'static str, rusqlite::types::Value)> {
    vec![
        ("invocation_state", text(state)),
        ("lifecycle_terminal_reason", text(reason)),
        ("updated_at", text(now)),
    ]
}
fn disposed(db: &Connection, invocation: &str, now: &str) -> Result<()> {
    let inv = db::invocation(db, invocation)?;
    let mut cols = vec![("invocation_state", text("disposed"))];
    if inv.is_some_and(|i| i.lifecycle_terminal_reason.is_none()) {
        cols.push(("lifecycle_terminal_reason", text("disposed")));
    }
    cols.push(("updated_at", text(now)));
    db::update_invocation(db, invocation, &cols)
}
fn exited_reason(p: &Value) -> String {
    p["reason"].as_str().unwrap_or("process-exit").to_owned()
}
fn failed_reason(p: &Value) -> String {
    p["reason"]
        .as_str()
        .or_else(|| p["code"].as_str())
        .unwrap_or("failed")
        .to_owned()
}

/// projectRetainedState: the retained-evidence allowlist. Invocation terminal
/// state, absorbed-auxiliary settlement against exact historical owners,
/// submission dispositions only where none exists, run terminals only where the
/// run has none, and the historical run's buffer. Nothing else: no runtime
/// status, active run, continuation, activity or awaiting-input write.
pub fn project_retained(
    db: &Connection,
    mem: &mut Memory,
    envelope: &Value,
    ctx: &Ctx,
    now: &str,
    stale: bool,
) -> Result<()> {
    let invocation = envelope["invocationId"].as_str().unwrap_or("");
    let kind = envelope["type"].as_str().unwrap_or("");
    let p = &envelope["payload"];
    match kind {
        "invocation.exited" => {
            hrc_store::fail_unresolved_absorbed(db, &ctx.runtime_id, Some(invocation), now)?;
            return db::update_invocation(
                db,
                invocation,
                &terminal_reason_cols(exited_reason(p), now, "exited"),
            );
        }
        "invocation.failed" => {
            if retryable_failure(envelope) {
                return Ok(());
            }
            hrc_store::fail_unresolved_absorbed(db, &ctx.runtime_id, Some(invocation), now)?;
            return db::update_invocation(
                db,
                invocation,
                &terminal_reason_cols(failed_reason(p), now, "failed"),
            );
        }
        "invocation.disposed" => {
            hrc_store::fail_unresolved_absorbed(db, &ctx.runtime_id, Some(invocation), now)?;
            return disposed(db, invocation, now);
        }
        "permission.resolved" | "permission.cancelled" => return Ok(()),
        _ => {}
    }
    if stale {
        return Ok(());
    }
    let at = envelope["time"].as_str().unwrap_or(now);
    let dispose = |disposition: &str, landed_run_id: Option<&str>| -> Result<()> {
        if let Some(sub) = owners::payload_submission_id(p) {
            let _ = turns::record_disposition(
                db,
                ctx,
                envelope,
                &sub,
                disposition,
                p["reason"].as_str(),
                at,
                now,
                true,
                false,
                landed_run_id,
            )?;
        }
        Ok(())
    };
    match kind {
        "submission.executed" | "turn.attributed" => {
            let owner = owners::exact_turn_owner(db, envelope)?;
            if kind == "submission.executed" {
                dispose("executed", owner.as_deref().or(ctx.run_id.as_deref()))?;
            }
            if let Some(owner) = owner {
                owners::settle_prior_absorbed(db, envelope, &owner, now)?;
            }
        }
        "submission.absorbed" => {
            let owner = owners::exact_turn_owner(db, envelope)?;
            dispose("absorbed", owner.as_deref())?;
            if let Some(owner) = owner {
                owners::settle_absorbed(db, envelope, &owner, now)?;
            }
        }
        "submission.rejected"
        | "submission.withdrawn"
        | "submission.expired"
        | "submission.cancelled"
        | "submission.lost" => {
            turns::project_submission_terminal(db, envelope, ctx, now)?;
        }
        "queue.withdrawn" | "queue.expired" | "queue.cancelled" => {
            turns::project_queue_disposition(db, ctx, envelope, now)?;
        }
        "turn.completed" | "turn.failed" | "turn.interrupted" => {
            retained_run_terminal(db, mem, envelope, ctx, now)?;
        }
        "assistant.message.completed" => {
            let text_value = super::events::assistant_text(p);
            completed_message_buffer(db, mem, ctx, &text_value, now)?;
        }
        "assistant.message.delta" => {
            append_buffer(db, mem, ctx, p["text"].as_str().unwrap_or(""), now)?
        }
        "assistant.message.started" => {
            if let Some(run) = ctx.run_id.as_deref() {
                let tail: Option<String> = db.query_row("SELECT text FROM runtime_buffers WHERE run_id = ? ORDER BY chunk_seq DESC LIMIT 1", [run], |r| r.get(0)).optional()?;
                if tail.is_some_and(|t| t != "\n\n") {
                    append_buffer(db, mem, ctx, "\n\n", now)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}
/// projectRetainedRunTerminal: settles only a run with no recorded terminal.
fn retained_run_terminal(
    db: &Connection,
    mem: &mut Memory,
    envelope: &Value,
    ctx: &Ctx,
    now: &str,
) -> Result<()> {
    let Some(run_id) = ctx.run_id.as_deref() else {
        return Ok(());
    };
    let kind = envelope["type"].as_str().unwrap_or("");
    let p = &envelope["payload"];
    let occurred = envelope["time"].as_str().unwrap_or(now);
    if db::run(db, run_id)?.is_some_and(|r| r.completed_at.is_none()) {
        let (status, message) = match kind {
            "turn.completed" => ("completed", None),
            "turn.failed" => ("failed", p["message"].as_str()),
            _ => ("cancelled", None),
        };
        db::mark_run_completed(
            db,
            run_id,
            db::Completion {
                status,
                completed_at: occurred,
                updated_at: now,
                error_code: None,
                error_message: message,
            },
        )?;
    }
    mem.next_chunk.remove(run_id);
    Ok(())
}

/// projectState dispatch; `stale`/`fenced` gate as in Bun.
#[allow(clippy::too_many_arguments)]
// Keep the envelope-kind dispatch table together for auditing projection coverage.
#[allow(clippy::too_many_lines)]
pub fn project(
    db: &Connection,
    mem: &mut Memory,
    envelope: &Value,
    ctx: &Ctx,
    now: &str,
    stale: bool,
    fenced: bool,
    derived: &mut Vec<Derived>,
) -> Result<()> {
    let invocation = envelope["invocationId"].as_str().unwrap_or("");
    let kind = envelope["type"].as_str().unwrap_or("");
    let p = &envelope["payload"];
    if fenced {
        match kind {
            "invocation.exited" => db::update_invocation(
                db,
                invocation,
                &terminal_reason_cols(exited_reason(p), now, "exited"),
            )?,
            "invocation.failed" => db::update_invocation(
                db,
                invocation,
                &terminal_reason_cols(failed_reason(p), now, "failed"),
            )?,
            "invocation.disposed" => disposed(db, invocation, now)?,
            _ => {}
        }
        return Ok(());
    }
    if stale {
        return Ok(());
    }
    let time = envelope["time"].as_str().unwrap_or(now);
    match kind {
        "invocation.started" => {
            let Some(rt) = db::runtime(db, &ctx.runtime_id)? else {
                return Ok(());
            };
            if hrc_store::status::LISTED_TERMINAL.contains(&rt.status.as_str()) {
                return Ok(());
            }
            let inv_changed = rt.active_invocation_id.as_deref() != Some(invocation);
            let mut cols = vec![
                ("active_invocation_id", text(invocation)),
                ("active_operation_id", text(ctx.operation_id.as_str())),
            ];
            cols.extend(db::activity_cols(db, &ctx.runtime_id, time, now)?);
            db::update_runtime(db, &ctx.runtime_id, &cols)?;
            db::update_invocation(
                db,
                invocation,
                &[
                    ("invocation_state", text("starting")),
                    ("updated_at", text(now)),
                ],
            )?;
            if inv_changed {
                super::events::append(
                    db,
                    "session.changed",
                    &ctx.ev(now),
                    &json!({"cause":"invocation_started","invocationId":invocation}),
                )?;
            }
        }
        "invocation.ready" | "invocation.stopping" => {
            let state = if kind == "invocation.ready" {
                "ready"
            } else {
                "stopping"
            };
            db::update_invocation(
                db,
                invocation,
                &[("invocation_state", text(state)), ("updated_at", text(now))],
            )?;
        }
        "invocation.exited" => {
            hrc_store::fail_unresolved_absorbed(db, &ctx.runtime_id, Some(invocation), now)?;
            let reason = exited_reason(p);
            db::update_invocation(
                db,
                invocation,
                &terminal_reason_cols(reason.clone(), now, "exited"),
            )?;
            participant_terminal(db, invocation, &reason, now)?;
            turns::disarm_first_turn(
                db,
                &ctx.runtime_id,
                ctx.generation,
                &format!("invocation_exited:{reason}"),
                time,
            );
        }
        "invocation.failed" => {
            if !retryable_failure(envelope) {
                hrc_store::fail_unresolved_absorbed(db, &ctx.runtime_id, Some(invocation), now)?;
                db::update_invocation(
                    db,
                    invocation,
                    &terminal_reason_cols(failed_reason(p), now, "failed"),
                )?;
            }
        }
        "invocation.disposed" => {
            hrc_store::fail_unresolved_absorbed(db, &ctx.runtime_id, Some(invocation), now)?;
            disposed(db, invocation, now)?;
        }
        "lifecycle.policy.accepted" => {
            let hash = p["policyHash"].as_str();
            if let Some(inv) = db::invocation(db, invocation)?
                && let Some(expected) = inv.lifecycle_policy_hash
                && Some(expected.as_str()) != hash
            {
                bail!(
                    "accepted lifecycle policy hash mismatch for {invocation}: expected {expected}, got {}",
                    hash.unwrap_or("undefined")
                );
            }
            db::update_runtime(
                db,
                &ctx.runtime_id,
                &db::activity_cols(db, &ctx.runtime_id, time, now)?,
            )?;
            db::update_invocation(
                db,
                invocation,
                &[
                    ("lifecycle_policy_hash", db::opt_text(hash)),
                    ("updated_at", text(now)),
                ],
            )?;
        }
        "lifecycle.escalation" => {
            let mut v = json!({"reason":p["reason"],"requestedAction":p["requestedAction"]});
            for key in [
                "harnessGeneration",
                "inputId",
                "turnId",
                "turnAttempt",
                "policyHash",
            ] {
                if let Some(x) = p.get(key) {
                    v[key] = x.clone();
                }
            }
            db::update_invocation(
                db,
                invocation,
                &[
                    ("last_lifecycle_escalation_json", text(v.to_string())),
                    ("updated_at", text(now)),
                ],
            )?;
        }
        "harness.started" | "harness.recovery.completed" => {
            let field = if kind == "harness.started" {
                "generation"
            } else {
                "toGeneration"
            };
            let cols = p[field]
                .as_i64()
                .map(|g| vec![("current_harness_generation", int(g))])
                .unwrap_or_default();
            turns::lifecycle_position(db, invocation, &ctx.runtime_id, time, now, &cols)?;
        }
        "harness.exited" => {
            db::update_invocation(
                db,
                invocation,
                &[
                    (
                        "lifecycle_terminal_reason",
                        db::opt_text(p["reason"].as_str()),
                    ),
                    ("updated_at", text(now)),
                ],
            )?;
        }
        "harness.recovery.failed" => {
            let mut v = json!({"reason":p["reason"]});
            if let Some(x) = p.get("requestedAction") {
                v["requestedAction"] = x.clone();
            }
            v["fromGeneration"] = p["fromGeneration"].clone();
            db::update_invocation(
                db,
                invocation,
                &[
                    ("last_lifecycle_escalation_json", text(v.to_string())),
                    ("updated_at", text(now)),
                ],
            )?;
        }
        "admission.admitted" => {
            if let (Some(sub), Some(r)) = (owners::payload_submission_id(p), ctx.run_id.as_deref())
                && let Some(row) = db::run(db, r)?
                && row.launch_carried_invoke()
            {
                if row.broker_submission_id.is_none() {
                    db::update_run(
                        db,
                        r,
                        &[
                            ("broker_submission_id", text(sub.as_str())),
                            ("updated_at", text(now)),
                        ],
                    )?;
                }
                let origin = db
                    .query_row(
                        "SELECT json_extract(broker_event_json, '$.origin')
                         FROM broker_invocation_events
                         INDEXED BY idx_broker_invocation_events_invocation_type_seq
                         WHERE invocation_id = ?1 AND type = 'admission.requested'
                           AND json_valid(broker_event_json)
                           AND json_extract(broker_event_json, '$.submissionId') = ?2
                         ORDER BY seq ASC LIMIT 1",
                        params![invocation, sub],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok());
                turns::ensure_launch_submission_admitted(
                    db,
                    ctx,
                    invocation,
                    r,
                    &sub,
                    origin.as_ref(),
                    now,
                )?;
            }
        }
        "queue.withdrawn" | "queue.expired" | "queue.cancelled" => {
            turns::project_queue_disposition(db, ctx, envelope, now)?;
        }
        "input.accepted"
        | "input.rejected"
        | "input.queued"
        | "submission.executed"
        | "submission.absorbed"
        | "submission.rejected"
        | "submission.expired"
        | "submission.withdrawn"
        | "submission.cancelled"
        | "submission.lost"
        | "turn.started"
        | "turn.attributed"
        | "turn.completed"
        | "turn.failed"
        | "turn.interrupted"
        | "turn.stalled"
        | "turn.retry" => {
            if kind == "turn.started" {
                let pending: Option<String> = db
                    .query_row(
                        &format!(
                            "SELECT i.broker_continuation_json FROM broker_invocations i
                             JOIN runtimes r ON r.active_invocation_id=i.invocation_id
                             WHERE i.invocation_id=? AND r.runtime_id=? AND r.generation=?
                               AND {} AND r.status<>'stopping'
                               AND i.broker_continuation_json IS NOT NULL",
                            hrc_store::status::available_sql()
                        ),
                        params![invocation, ctx.runtime_id, ctx.generation],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(key) = pending {
                    publish_continuation(db, ctx, &key, now)?;
                    db::update_invocation(
                        db,
                        invocation,
                        &[("broker_continuation_json", db::opt_text(None))],
                    )?;
                }
            }
            turns::project(db, mem, envelope, ctx, now)?;
        }
        "assistant.message.completed" => {
            let text_value = super::events::assistant_text(p);
            completed_message_buffer(db, mem, ctx, &text_value, now)?;
        }
        "assistant.message.delta" => {
            append_buffer(db, mem, ctx, p["text"].as_str().unwrap_or(""), now)?;
        }
        "assistant.message.started" => {
            if let Some(run) = ctx.run_id.as_deref() {
                let tail: Option<String> = db.query_row("SELECT text FROM runtime_buffers WHERE run_id = ? ORDER BY chunk_seq DESC LIMIT 1", [run], |r| r.get(0)).optional()?;
                if let Some(tail) = tail
                    && tail != "\n\n"
                {
                    append_buffer(db, mem, ctx, "\n\n", now)?;
                }
            }
        }
        "tool.call.started" => {
            if let Some(run) = ctx.run_id.as_deref()
                && turns::is_ask_tool(p["name"].as_str())
            {
                db::update_invocation(
                    db,
                    invocation,
                    &[
                        ("invocation_state", text("awaiting_input")),
                        ("updated_at", text(now)),
                    ],
                )?;
                turns::set_status(db, &ctx.runtime_id, "awaiting_input", time, now)?;
                let _ = run;
                derived.push(Derived {
                    kind: "turn.awaiting_input",
                    tool_use_id: p["toolCallId"].clone(),
                    tool_name: p["name"].clone(),
                });
            }
        }
        "tool.call.completed" | "tool.call.failed" => {
            if let Some(run) = ctx.run_id.as_deref()
                && turns::is_ask_tool(p["name"].as_str())
                && db::runtime(db, &ctx.runtime_id)?.is_some_and(|r| r.status == "awaiting_input")
                && !turns::open_ask(db, invocation, run)?
            {
                db::update_invocation(
                    db,
                    invocation,
                    &[
                        ("invocation_state", text("turn_active")),
                        ("updated_at", text(now)),
                    ],
                )?;
                turns::set_status(db, &ctx.runtime_id, "busy", time, now)?;
                derived.push(Derived {
                    kind: "turn.input_resumed",
                    tool_use_id: p["toolCallId"].clone(),
                    tool_name: p["name"].clone(),
                });
            }
        }
        "continuation.updated" => {
            let mut continuation = json!({"provider":p["provider"]});
            if let Some(k) = p.get("kind") {
                continuation["kind"] = k.clone();
            }
            continuation["key"] = p["key"].clone();
            db::update_runtime(
                db,
                &ctx.runtime_id,
                &db::activity_cols(db, &ctx.runtime_id, time, now)?,
            )?;
            let continuation_json = continuation.to_string();
            // Codex and Claude report an ID at launch, before a first turn
            // saves a conversation under it. Resuming such an ID fails the
            // birth, so the session takes it when a turn starts.
            // Generation spans many runtimes. On stores without planner
            // statistics, SQLite otherwise scans that generation under the writer.
            if matches!(p["provider"].as_str(), Some("codex" | "anthropic"))
                && !db::exists(
                    db,
                    "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
                     WHERE runtime_id=? AND generation=?
                     AND event_kind='turn.started' AND evidence_origin IS NULL",
                    params![ctx.runtime_id, ctx.generation],
                )?
            {
                db::update_invocation(
                    db,
                    invocation,
                    &[("broker_continuation_json", text(continuation_json))],
                )?;
            } else {
                publish_continuation(db, ctx, &continuation_json, now)?;
            }
        }
        "continuation.cleared" => {
            db::update_invocation(
                db,
                invocation,
                &[("broker_continuation_json", db::opt_text(None))],
            )?;
            crate::server::sessions::write_continuation(
                db,
                &ctx.host_session_id,
                crate::server::sessions::ContinuationWrite::DisableReuse,
                now,
                true,
            )?;
            if let Some(inv) = db::invocation(db, invocation)?
                && ![
                    "starting",
                    "ready",
                    "turn_active",
                    "awaiting_input",
                    "stopping",
                ]
                .contains(&inv.invocation_state.as_str())
            {
                turns::disarm_first_turn(
                    db,
                    &ctx.runtime_id,
                    ctx.generation,
                    &format!("continuation_cleared:{}", inv.invocation_state),
                    time,
                );
            }
        }
        "terminal.surface.reported" => {
            let surface_id = if p["kind"] == "tmux-pane" {
                p["paneId"].as_str().unwrap_or("").to_owned()
            } else {
                format!(
                    "{}#{}",
                    p["socketPath"].as_str().unwrap_or("undefined"),
                    p["sessionName"].as_str().unwrap_or("undefined")
                )
            };
            db.execute("INSERT INTO surface_bindings (surface_kind, surface_id, client_tty, host_session_id, runtime_id, generation, window_id, pane_id, bound_at, unbound_at, reason) VALUES (?, ?, NULL, ?, ?, ?, NULL, ?, ?, NULL, NULL) ON CONFLICT(surface_kind, surface_id) DO UPDATE SET client_tty = excluded.client_tty, host_session_id = excluded.host_session_id, runtime_id = excluded.runtime_id, generation = excluded.generation, window_id = excluded.window_id, pane_id = excluded.pane_id, bound_at = excluded.bound_at, unbound_at = NULL, reason = NULL",
                params![p["kind"].as_str(), surface_id, ctx.host_session_id, ctx.runtime_id, ctx.generation, p["paneId"].as_str(), now])?;
        }
        "usage.updated" => usage_model(db, ctx, p, now)?,
        _ => {}
    }
    let _ = owners::str_field;
    Ok(())
}

fn publish_continuation(db: &Connection, ctx: &Ctx, continuation: &str, now: &str) -> Result<()> {
    crate::server::sessions::write_continuation(
        db,
        &ctx.host_session_id,
        crate::server::sessions::ContinuationWrite::Set(continuation),
        now,
        true,
    )?;
    Ok(())
}

fn participant_terminal(db: &Connection, invocation: &str, reason: &str, now: &str) -> Result<()> {
    let attempt: Option<(String, String)> = db
        .query_row("SELECT attempt_id,state FROM participant_registration_attempts WHERE invocation_id = ? AND registration_id IN (SELECT registration_id FROM participant_registrations WHERE lifecycle_owner='externally-owned')", [invocation], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    // transitionAttempt refuses a state whose transition table lacks TERMINAL.
    if let Some((id, state)) = attempt
        && ["INVOCATION_READY", "ATTACH_CONFIRMED", "ACTIVE", "DETACHED"].contains(&state.as_str())
    {
        db.execute(
            "UPDATE participant_registration_attempts SET state = 'TERMINAL', disposition_reason = ?, updated_at = ? WHERE attempt_id = ? AND state IN (?)",
            params![format!("producer-terminal:{reason}"), now, id, state],
        )?;
    }
    Ok(())
}

pub fn reported_model(v: &Value) -> bool {
    v["id"].as_str().is_some_and(|s| !s.trim().is_empty())
        && (v["source"] == "provider-response" || v["source"] == "harness-config")
}
fn usage_model(db: &Connection, ctx: &Ctx, p: &Value, now: &str) -> Result<()> {
    let model = &p["model"];
    if !reported_model(model) {
        return Ok(());
    }
    let Some(rt) = db::runtime(db, &ctx.runtime_id)? else {
        return Ok(());
    };
    if rt.generation != ctx.generation {
        return Ok(());
    }
    let mut state = rt.state_object();
    let previous = &state["reportedModel"];
    if reported_model(previous)
        && previous["id"] == model["id"]
        && previous["source"] == model["source"]
    {
        return Ok(());
    }
    state["reportedModel"] = json!({"id":model["id"],"source":model["source"],"updatedAt":now});
    db::update_runtime_state(db, &ctx.runtime_id, &state, now)?;
    super::events::append(
        db,
        "session.changed",
        &ctx.ev(now),
        &json!({"cause":"usage_model_updated","model":state["reportedModel"]}),
    )?;
    Ok(())
}

fn append_buffer(
    db: &Connection,
    mem: &mut Memory,
    ctx: &Ctx,
    value: &str,
    now: &str,
) -> Result<()> {
    let Some(run) = ctx.run_id.as_deref() else {
        return Ok(());
    };
    if value.is_empty() {
        return Ok(());
    }
    let seq = match mem.next_chunk.get(run) {
        Some(s) => *s,
        None => {
            db.query_row(
                "SELECT MAX(chunk_seq) FROM runtime_buffers WHERE run_id = ?",
                [run],
                |r| r.get::<_, Option<i64>>(0),
            )?
            .unwrap_or(-1)
                + 1
        }
    };
    db.execute("INSERT INTO runtime_buffers (runtime_id, run_id, chunk_seq, text, created_at) VALUES (?, ?, ?, ?, ?)", params![ctx.runtime_id, run, seq, value, now])?;
    mem.next_chunk.insert(run.to_owned(), seq + 1);
    Ok(())
}
fn completed_message_buffer(
    db: &Connection,
    mem: &mut Memory,
    ctx: &Ctx,
    value: &str,
    now: &str,
) -> Result<()> {
    let Some(run) = ctx.run_id.as_deref() else {
        return Ok(());
    };
    if value.is_empty() {
        return Ok(());
    }
    // listTailByRunId(run, text.length): the last N chunks, oldest first.
    let n = value.encode_utf16().count() as i64;
    let mut stmt = db.prepare(
        "SELECT text FROM runtime_buffers WHERE run_id = ? ORDER BY chunk_seq DESC LIMIT ?",
    )?;
    let mut chunks = stmt
        .query_map(params![run, n], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    chunks.reverse();
    if chunks.concat().ends_with(value) {
        return Ok(());
    }
    append_buffer(db, mem, ctx, value, now)
}
