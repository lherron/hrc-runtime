//! Single owner for `submission_admissions` writes and `submission.settled`
//! lifecycle events (T-18605).
//!
//! Every path that records a submission disposition goes through [`settle`],
//! which decides the semantic outcome (`landed`, `not_written`, `lost`) using
//! T-18577's proof rules and appends `submission.settled` exactly once, in the
//! transaction that first sets the submission's disposition.
use super::{db, events};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub struct Admission<'a> {
    pub submission_id: &'a str,
    pub run_id: Option<&'a str>,
    pub runtime_id: Option<&'a str>,
    pub invocation_id: Option<&'a str>,
    pub door: Option<&'a str>,
    pub envelope_id: Option<&'a str>,
    pub admitted_at: &'a str,
    pub input_id: Option<&'a str>,
    pub admission_class: Option<&'a str>,
    pub origin: Option<&'a Value>,
}

pub fn upsert_admission(db: &Connection, a: &Admission<'_>) -> Result<()> {
    let origin_json = a.origin.map(Value::to_string);
    db.execute(
        "INSERT INTO submission_admissions
            (submission_id, run_id, runtime_id, invocation_id, door, envelope_id, admitted_at, input_id, admission_class, origin_json)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(submission_id) DO UPDATE SET
            run_id = COALESCE(excluded.run_id, submission_admissions.run_id),
            runtime_id = COALESCE(excluded.runtime_id, submission_admissions.runtime_id),
            invocation_id = COALESCE(excluded.invocation_id, submission_admissions.invocation_id),
            door = COALESCE(excluded.door, submission_admissions.door),
            envelope_id = COALESCE(excluded.envelope_id, submission_admissions.envelope_id),
            admitted_at = COALESCE(submission_admissions.admitted_at, excluded.admitted_at),
            input_id = COALESCE(excluded.input_id, submission_admissions.input_id),
            admission_class = COALESCE(excluded.admission_class, submission_admissions.admission_class),
            origin_json = COALESCE(excluded.origin_json, submission_admissions.origin_json)",
        params![
            a.submission_id,
            a.run_id,
            a.runtime_id,
            a.invocation_id,
            a.door,
            a.envelope_id,
            a.admitted_at,
            a.input_id,
            a.admission_class,
            origin_json
        ],
    )?;
    Ok(())
}

pub struct SessionCtx<'a> {
    pub host_session_id: &'a str,
    pub scope_ref: &'a str,
    pub lane_ref: &'a str,
    pub generation: i64,
}

pub struct Settle<'a> {
    pub submission_id: &'a str,
    /// Value stored in `submission_admissions.disposition` (e.g. `"executed"`,
    /// `"lost"`, or `"submission.lost"` for HRC-authored loss records).
    pub disposition: &'a str,
    pub reason: Option<&'a str>,
    pub author: &'a str,
    pub at: &'a str,
    pub now: &'a str,
    pub only_if_open: bool,
    /// Typed proof that nothing was written: broker `deliveryEvidence:
    /// "not_written"`, a `queue.cancelled` event, or T-18577's failed-start /
    /// RPC-rejection proof.
    pub proven_not_written: bool,
    pub runtime_id: Option<&'a str>,
    pub invocation_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    /// For `landed` settlements, the owning run of the turn this submission
    /// landed in (may be `None` for an interactive turn).
    pub landed_run_id: Option<&'a str>,
    pub turn_id: Option<&'a str>,
    pub door: Option<&'a str>,
    pub admission_class: Option<&'a str>,
    pub origin: Option<&'a Value>,
    pub envelope_id: Option<&'a str>,
    pub admitted_at: Option<&'a str>,
    pub session_ctx: Option<SessionCtx<'a>>,
}

struct Existing {
    run_id: Option<String>,
    runtime_id: Option<String>,
    invocation_id: Option<String>,
    door: Option<String>,
    envelope_id: Option<String>,
    admission_class: Option<String>,
    origin_json: Option<String>,
    disposition: Option<String>,
}

fn read_existing(db: &Connection, submission_id: &str) -> Result<Option<Existing>> {
    Ok(db
        .query_row(
            "SELECT run_id, runtime_id, invocation_id, door, envelope_id, admission_class, origin_json, disposition
             FROM submission_admissions WHERE submission_id = ?",
            [submission_id],
            |r| {
                Ok(Existing {
                    run_id: r.get(0)?,
                    runtime_id: r.get(1)?,
                    invocation_id: r.get(2)?,
                    door: r.get(3)?,
                    envelope_id: r.get(4)?,
                    admission_class: r.get(5)?,
                    origin_json: r.get(6)?,
                    disposition: r.get(7)?,
                })
            },
        )
        .optional()?)
}

pub fn class_for_door(door: &str) -> &'static str {
    match door {
        "steer" => "steer",
        "enqueue" => "queue",
        "preempt" => "preempt",
        _ => "exclusive",
    }
}

pub fn door_for_class(class: &str) -> Option<&'static str> {
    match class {
        "steer" => Some("steer"),
        "queue" => Some("enqueue"),
        "preempt" => Some("preempt"),
        "exclusive" => Some("invoke"),
        _ => None,
    }
}

fn mirrored_admission(
    db: &Connection,
    invocation_id: &str,
    submission_id: &str,
) -> Result<(Option<String>, Option<Value>)> {
    let raw: Option<String> = db
        .query_row(
            "SELECT broker_event_json FROM broker_invocation_events
             INDEXED BY idx_broker_invocation_events_invocation_type_seq
             WHERE invocation_id = ?1 AND type = 'admission.requested'
               AND json_valid(broker_event_json)
               AND json_extract(broker_event_json, '$.submissionId') = ?2
             ORDER BY seq DESC LIMIT 1",
            params![invocation_id, submission_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok((None, None));
    };
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let class = parsed["class"].as_str().map(str::to_owned);
    let origin = parsed.get("origin").filter(|v| !v.is_null()).cloned();
    Ok((class, origin))
}

fn broker_has_not_written_proof(
    db: &Connection,
    invocation_id: &str,
    submission_id: &str,
    bare_disposition: &str,
) -> Result<bool> {
    let queue_cancelled = db::exists(
        db,
        "SELECT 1 FROM broker_invocation_events
         INDEXED BY idx_broker_invocation_events_invocation_type_seq
         WHERE invocation_id = ?1 AND type = 'queue.cancelled'
           AND json_valid(broker_event_json)
           AND json_extract(broker_event_json, '$.submissionId') = ?2
         LIMIT 1",
        params![invocation_id, submission_id],
    )?;
    if queue_cancelled {
        return Ok(true);
    }
    if bare_disposition == "rejected" {
        let admission_rejected = db::exists(
            db,
            "SELECT 1 FROM broker_invocation_events
             INDEXED BY idx_broker_invocation_events_invocation_type_seq
             WHERE invocation_id = ?1 AND type = 'admission.rejected'
               AND json_valid(broker_event_json)
               AND json_extract(broker_event_json, '$.submissionId') = ?2
             LIMIT 1",
            params![invocation_id, submission_id],
        )?;
        if admission_rejected {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Record a submission's disposition and, if this is the first disposition for
/// `submission_id`, append one `submission.settled` event in the same
/// transaction. Returns `true` when this call newly emitted `submission.settled`.
pub fn settle(db: &Connection, s: &Settle<'_>) -> Result<bool> {
    let existing = read_existing(db, s.submission_id)?;
    let had_disposition = existing
        .as_ref()
        .and_then(|e| e.disposition.as_deref())
        .is_some();
    if had_disposition && s.only_if_open {
        return Ok(false);
    }
    if s.author == "hrc"
        && let Some(e) = &existing
        && (e
            .runtime_id
            .as_deref()
            .zip(s.runtime_id)
            .is_some_and(|(a, b)| a != b)
            || e.invocation_id
                .as_deref()
                .zip(s.invocation_id)
                .is_some_and(|(a, b)| a != b))
    {
        return Ok(false);
    }
    let origin_json = s.origin.map(Value::to_string);
    let changed = db.execute(
        "INSERT INTO submission_admissions
            (submission_id, run_id, runtime_id, invocation_id, door, envelope_id, admitted_at,
             admission_class, origin_json, disposition, disposition_reason, disposition_author, disposed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(submission_id) DO UPDATE SET
            run_id = COALESCE(submission_admissions.run_id, excluded.run_id),
            runtime_id = COALESCE(submission_admissions.runtime_id, excluded.runtime_id),
            invocation_id = COALESCE(submission_admissions.invocation_id, excluded.invocation_id),
            door = COALESCE(submission_admissions.door, excluded.door),
            envelope_id = COALESCE(submission_admissions.envelope_id, excluded.envelope_id),
            admitted_at = COALESCE(submission_admissions.admitted_at, excluded.admitted_at),
            admission_class = COALESCE(submission_admissions.admission_class, excluded.admission_class),
            origin_json = COALESCE(submission_admissions.origin_json, excluded.origin_json),
            disposition = excluded.disposition,
            disposition_reason = excluded.disposition_reason,
            disposition_author = excluded.disposition_author,
            disposed_at = excluded.disposed_at
         WHERE NOT ?14 OR submission_admissions.disposition IS NULL",
        params![
            s.submission_id,
            s.run_id,
            s.runtime_id,
            s.invocation_id,
            s.door,
            s.envelope_id,
            s.admitted_at,
            s.admission_class,
            origin_json,
            s.disposition,
            s.reason,
            s.author,
            s.at,
            s.only_if_open,
        ],
    )?;
    if changed == 0 || had_disposition {
        return Ok(false);
    }

    let bare_disp = s
        .disposition
        .strip_prefix("submission.")
        .unwrap_or(s.disposition);
    let runtime_id = s
        .runtime_id
        .map(str::to_owned)
        .or_else(|| existing.as_ref().and_then(|e| e.runtime_id.clone()));
    let invocation_id = s
        .invocation_id
        .map(str::to_owned)
        .or_else(|| existing.as_ref().and_then(|e| e.invocation_id.clone()));
    let mut run_id = s
        .run_id
        .map(str::to_owned)
        .or_else(|| existing.as_ref().and_then(|e| e.run_id.clone()));
    if run_id.is_none()
        && let Some(r) = db::run_by_submission(db, s.submission_id)?
    {
        run_id = Some(r.run_id);
    }

    let outcome = match bare_disp {
        "executed" | "absorbed" => "landed",
        "withdrawn" | "expired" => "not_written",
        "rejected" | "cancelled" => {
            let proven = s.proven_not_written
                || invocation_id
                    .as_deref()
                    .map(|inv| broker_has_not_written_proof(db, inv, s.submission_id, bare_disp))
                    .transpose()?
                    .unwrap_or(false);
            if proven { "not_written" } else { "lost" }
        }
        _ => "lost",
    };

    let mut door = s
        .door
        .map(str::to_owned)
        .or_else(|| existing.as_ref().and_then(|e| e.door.clone()));
    let mut class = s
        .admission_class
        .map(str::to_owned)
        .or_else(|| existing.as_ref().and_then(|e| e.admission_class.clone()));
    let mut origin = s.origin.cloned().or_else(|| {
        existing
            .as_ref()
            .and_then(|e| e.origin_json.as_deref())
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    });
    if (class.is_none() || origin.is_none())
        && let Some(inv) = invocation_id.as_deref()
    {
        let (m_class, m_origin) = mirrored_admission(db, inv, s.submission_id)?;
        if class.is_none() {
            class = m_class;
        }
        if origin.is_none() {
            origin = m_origin;
        }
    }
    if door.is_none()
        && let Some(c) = class.as_deref()
    {
        door = door_for_class(c).map(str::to_owned);
    }
    if class.is_none()
        && let Some(d) = door.as_deref()
    {
        class = Some(class_for_door(d).to_owned());
    }
    if origin.is_none()
        && let Some(env) = s
            .envelope_id
            .or_else(|| existing.as_ref().and_then(|e| e.envelope_id.as_deref()))
    {
        origin = Some(json!({"envelopeId": env}));
    }

    let ev_session = if let Some(rt_id) = runtime_id.as_deref()
        && let Some(rt) = db::runtime(db, rt_id)?
    {
        Some((rt.host_session_id, rt.scope_ref, rt.lane_ref, rt.generation))
    } else if let Some(ctx) = &s.session_ctx {
        Some((
            ctx.host_session_id.to_owned(),
            ctx.scope_ref.to_owned(),
            ctx.lane_ref.to_owned(),
            ctx.generation,
        ))
    } else if let Some(rid) = run_id.as_deref()
        && let Some(r) = db::run(db, rid)?
    {
        Some((r.host_session_id, r.scope_ref, r.lane_ref, r.generation))
    } else {
        None
    };

    if let Some((host_session_id, scope_ref, lane_ref, generation)) = ev_session {
        let ev_run_id = if outcome == "landed" {
            s.landed_run_id.map(str::to_owned)
        } else {
            run_id.clone()
        };
        let mut payload = json!({
            "submissionId": s.submission_id,
            "door": door,
            "class": class,
            "origin": origin.unwrap_or(Value::Null),
            "outcome": outcome,
            "reason": s.reason,
            "disposition": bare_disp,
        });
        if let Some(inv) = &invocation_id {
            payload["invocationId"] = inv.as_str().into();
        }
        if outcome == "landed"
            && let Some(tid) = s.turn_id.filter(|t| !t.is_empty())
        {
            payload["turnId"] = tid.into();
        }
        let ev = events::Ev {
            ts: s.now.to_owned(),
            host_session_id,
            scope_ref,
            lane_ref,
            generation,
            runtime_id,
            run_id: ev_run_id,
            ..Default::default()
        };
        events::append(db, "submission.settled", &ev, &payload)?;
        return Ok(true);
    }

    Ok(false)
}
