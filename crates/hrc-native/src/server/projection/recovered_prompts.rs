//! POST /v1/recovered-prompts (T-16741): an operator adds user messages the
//! broker never reported, taken from the harness's own session file.
//!
//! Each becomes one retained `turn.user_prompt` carrying its provenance. The
//! broker's event sequence is the broker's, so nothing is written there: the
//! transcript index folds these rows into their turn by `anchorSeq`. A record
//! starts no turn and touches no run, runtime or session.
use super::{
    ApiError, Shared,
    projection::{db, events, lifecycle_transport},
    transcript,
};
use anyhow::Result;
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use hrc_store::transcript_index::{self as index, SLACK_MS};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const MAX_RECORDS: usize = 500;

struct Record {
    row_uuid: String,
    session_id: String,
    opened_turn: bool,
    submitted_at: String,
    delivered_at: String,
    delivered_ms: i64,
    text: String,
    image_count: i64,
    source_file: String,
}

fn stamp(value: &Value, key: &str) -> Result<(String, i64), String> {
    let ms = value[key]
        .as_str()
        .and_then(db::parse_ms)
        .ok_or_else(|| format!("{key} must be an RFC3339 time"))?;
    // Ledger times are compared as text, so every stored one has one shape.
    Ok((index::stamp(ms), ms))
}

impl Record {
    fn parse(value: &Value) -> Result<Self, String> {
        let field = |key: &str| {
            value[key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("{key} must be a non-empty string"))
        };
        let opened_turn = match value["kind"].as_str() {
            Some("opened_turn") => true,
            Some("mid_turn") => false,
            _ => return Err("kind must be opened_turn or mid_turn".into()),
        };
        let image_count = match &value["imageCount"] {
            Value::Null => 0,
            n => n
                .as_i64()
                .filter(|n| *n >= 0)
                .ok_or("imageCount must be a non-negative integer")?,
        };
        let text = value["text"]
            .as_str()
            .ok_or("text must be a string")?
            .to_owned();
        if text.trim().is_empty() && image_count == 0 {
            return Err("a record needs text or an image".into());
        }
        let (delivered_at, delivered_ms) = stamp(value, "deliveredAt")?;
        Ok(Self {
            row_uuid: field("rowUuid")?,
            session_id: field("sessionId")?,
            opened_turn,
            submitted_at: stamp(value, "submittedAt")?.0,
            delivered_at,
            delivered_ms,
            text,
            image_count,
            source_file: field("sourceFile")?,
        })
    }
    /// What the fixed broker records for a message that is only images.
    fn content(&self) -> &str {
        if self.text.trim().is_empty() {
            "[Image]"
        } else {
            &self.text
        }
    }
}

/// Message text as compared for "already recorded": Claude's paste wrapper and
/// whitespace differ between its session file and the broker's event.
fn comparable(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        plain.push_str(&rest[..at]);
        rest = &rest[at..];
        let name = rest[1..].strip_prefix('/').unwrap_or(&rest[1..]);
        match rest.find('>') {
            Some(end) if name.starts_with("pasted_content") => {
                plain.push(' ');
                rest = &rest[end + 1..];
            }
            _ => {
                plain.push('<');
                rest = &rest[1..];
            }
        }
    }
    plain.push_str(rest);
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Invocation {
    id: String,
    created_ms: i64,
}

/// Every invocation that reported one of these Claude sessions, oldest first.
fn invocations(
    conn: &Connection,
    sessions: &HashSet<&str>,
) -> Result<HashMap<String, Vec<Invocation>>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT json_extract(e.broker_event_json, '$.key'), i.invocation_id, i.created_at
         FROM broker_invocations i
         CROSS JOIN broker_invocation_events e INDEXED BY idx_broker_invocation_events_invocation_type_seq
           ON e.invocation_id = i.invocation_id AND e.type = 'continuation.updated'
         WHERE json_valid(e.broker_event_json)
         ORDER BY i.created_at ASC, i.invocation_id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut found: HashMap<String, Vec<Invocation>> = HashMap::new();
    for row in rows {
        let (key, id, created) = row?;
        if let (Some(key), Some(created_ms)) = (key, db::parse_ms(&created))
            && sessions.contains(key.as_str())
        {
            found
                .entry(key)
                .or_default()
                .push(Invocation { id, created_ms });
        }
    }
    Ok(found)
}

/// The turn a message belongs to, in broker sequence order.
struct Place {
    anchor: i64,
    /// Previous terminal, and this turn's own one when it has ended.
    after: i64,
    terminal: Option<i64>,
    run_id: Option<String>,
}

fn place(
    conn: &Connection,
    record: &Record,
    invocation: &str,
    runtime: &str,
) -> Result<Option<Place>> {
    // The message reached HRC's broker only if the broker reported something after it.
    let next: Option<i64> = conn
        .query_row(
            "SELECT seq FROM broker_invocation_events INDEXED BY idx_broker_invocation_events_runtime_time_invocation_seq
             WHERE runtime_id = ? AND time >= ? AND invocation_id = ? ORDER BY time ASC, seq ASC LIMIT 1",
            params![runtime, record.delivered_at, invocation],
            |r| r.get(0),
        )
        .optional()?;
    let Some(next) = next else { return Ok(None) };
    let started: Vec<(i64, String, Option<String>)> = conn
        .prepare(
            "SELECT seq, time, run_id FROM broker_invocation_events INDEXED BY idx_broker_invocation_events_invocation_type_seq
             WHERE invocation_id = ? AND type = 'turn.started' ORDER BY seq ASC",
        )?
        .query_map([invocation], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // The broker can stamp the previous turn's end later than Claude stamps the
    // message that opens the next one, so the turn's own start beats the clock.
    let opened = started
        .iter()
        .filter(|_| record.opened_turn)
        .filter_map(|(seq, time, _)| {
            let apart = (db::parse_ms(time)? - record.delivered_ms).abs();
            (apart <= SLACK_MS).then_some((apart, *seq))
        })
        .min()
        .map(|(_, seq)| seq);
    let anchor = opened.unwrap_or(next);
    let terminals = index::terminal_seqs(conn, invocation)?;
    let after = terminals
        .iter()
        .rev()
        .find(|s| **s < anchor)
        .copied()
        .unwrap_or(0);
    Ok(Some(Place {
        anchor,
        after,
        terminal: terminals.into_iter().find(|s| *s >= anchor),
        run_id: started
            .into_iter()
            .rev()
            .find(|(seq, _, _)| *seq <= anchor && *seq > after)
            .and_then(|(_, _, run)| run),
    }))
}

fn already_recovered(conn: &Connection, rt: &db::Rt, record: &Record) -> Result<bool> {
    db::exists(
        conn,
        "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_scope_lane_ts_seq
         WHERE scope_ref = ? AND lane_ref = ? AND ts = ? AND event_kind = 'turn.user_prompt'
           AND evidence_origin = 'retained' AND json_extract(payload_json, '$.recovered.rowUuid') = ?",
        params![
            rt.scope_ref,
            rt.lane_ref,
            record.delivered_at,
            record.row_uuid
        ],
    )
}

/// One record's outcome; with `write`, the caller's transaction gains its row.
fn recover(
    conn: &Connection,
    record: &Record,
    candidates: &[Invocation],
    write: bool,
) -> Result<Value> {
    let not_found = |reason: &str| json!({"outcome":"runtime_not_found","reason":reason});
    let Some(invocation) = candidates
        .iter()
        .rev()
        .find(|i| i.created_ms <= record.delivered_ms)
    else {
        return Ok(not_found(if candidates.is_empty() {
            "no runtime on this node reported this session"
        } else {
            "the message is older than every runtime of this session"
        }));
    };
    let Some(inv) = db::invocation(conn, &invocation.id)? else {
        return Ok(not_found("the invocation is gone"));
    };
    let Some(rt) = db::runtime(conn, &inv.runtime_id)? else {
        return Ok(not_found("the runtime is gone"));
    };
    let Some(place) = place(conn, record, &inv.invocation_id, &rt.runtime_id)? else {
        return Ok(not_found("the runtime reported nothing after the message"));
    };
    let outcome = |outcome: &str| {
        json!({"outcome":outcome,"runtimeId":rt.runtime_id,"invocationId":inv.invocation_id,
            "scopeRef":rt.scope_ref,"laneRef":rt.lane_ref,"runId":place.run_id,"anchorSeq":place.anchor})
    };
    if already_recovered(conn, &rt, record)? {
        return Ok(outcome("already_recovered"));
    }
    // Its words are in this turn already. `[Image]` names no message, so an
    // image-only record is never taken for another one.
    let wanted = comparable(&record.text);
    if !wanted.is_empty() {
        let turn = index::range(
            conn,
            &inv.invocation_id,
            place.after,
            place.terminal.unwrap_or(i64::MAX),
        )?;
        if let Some(same) = turn
            .iter()
            .find(|e| e.kind == "user.message" && comparable(&transcript::prose(e).0) == wanted)
        {
            let mut found = outcome("already_recorded");
            found["recordedSeq"] = same.seq.into();
            found["recordedAt"] = same.time.as_str().into();
            return Ok(found);
        }
    }
    if !write {
        return Ok(outcome("recovered"));
    }
    let generation = match db::operation(conn, &inv.operation_id)? {
        Some(op) if op.runtime_id == inv.runtime_id => op.generation.unwrap_or(rt.generation),
        _ => rt.generation,
    };
    let mut payload = events::user_prompt_payload(record.content());
    payload["recovered"] = json!({
        "rowUuid": record.row_uuid,
        "sessionId": record.session_id,
        "kind": if record.opened_turn { "opened_turn" } else { "mid_turn" },
        "submittedAt": record.submitted_at,
        "imageCount": record.image_count,
        "sourceFile": record.source_file,
        "invocationId": inv.invocation_id,
        "anchorSeq": place.anchor,
        "text": record.content(),
    });
    let seq = events::append(
        conn,
        "turn.user_prompt",
        &events::Ev {
            ts: record.delivered_at.clone(),
            host_session_id: rt.host_session_id.clone(),
            scope_ref: rt.scope_ref.clone(),
            lane_ref: rt.lane_ref.clone(),
            generation,
            runtime_id: Some(rt.runtime_id.clone()),
            run_id: place.run_id.clone(),
            transport: Some(lifecycle_transport(&rt.transport).to_owned()),
            evidence_origin: Some("retained".into()),
            ..Default::default()
        },
        &payload,
    )?;
    // The follower folds the row in when it reaches the terminal; a turn it
    // has already passed is rewritten here.
    if let Some(terminal) = place.terminal
        && index::mark(conn, &inv.invocation_id)?.is_some_and(|mark| mark >= terminal)
    {
        transcript::emit_segment(conn, &inv.invocation_id, place.after, terminal)?;
    }
    let mut done = outcome("recovered");
    done["hrcSeq"] = seq.into();
    Ok(done)
}

pub async fn handle(server: &Shared, body: Value) -> Result<Response, ApiError> {
    let bad = |message: String| ApiError::bad(message, Some(json!({})));
    let write = match &body["yes"] {
        Value::Null => false,
        Value::Bool(yes) => *yes,
        _ => return Err(bad("yes must be a boolean".into())),
    };
    let records = body["records"]
        .as_array()
        .filter(|r| !r.is_empty() && r.len() <= MAX_RECORDS)
        .ok_or_else(|| bad(format!("records must hold 1 to {MAX_RECORDS} objects")))?
        .clone();
    let worker = server.clone();
    let results = tokio::task::spawn_blocking(move || run(&worker, &records, write))
        .await
        .map_err(anyhow::Error::from)??;
    Ok(Json(json!({"dryRun":!write,"results":results})).into_response())
}

fn run(server: &Shared, records: &[Value], write: bool) -> Result<Vec<Value>, ApiError> {
    let parsed: Vec<Result<Record, String>> = records.iter().map(Record::parse).collect();
    let sessions: HashSet<&str> = parsed
        .iter()
        .flatten()
        .map(|r| r.session_id.as_str())
        .collect();
    let known = {
        let db = server.read()?;
        invocations(&db.sqlite, &sessions)?
    };
    let mut seen = HashSet::new();
    let mut results = Vec::with_capacity(parsed.len());
    for (record, raw) in parsed.iter().zip(records) {
        let mut result = match record {
            Err(reason) => json!({"outcome":"invalid","reason":reason}),
            Ok(record) if !seen.insert(record.row_uuid.as_str()) => {
                json!({"outcome":"invalid","reason":"rowUuid repeats in this request"})
            }
            Ok(record) => {
                let candidates = known.get(&record.session_id).map_or(&[][..], Vec::as_slice);
                if write {
                    let Some(_owner) = server.owner_writes.enter() else {
                        return Err(anyhow::anyhow!("HRC is shutting down").into());
                    };
                    server.write(|db| -> Result<Value> {
                        let tx = db
                            .sqlite
                            .transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let result = recover(&tx, record, candidates, true)?;
                        tx.commit()?;
                        Ok(result)
                    })?
                } else {
                    let db = server.read()?;
                    recover(&db.sqlite, record, candidates, false)?
                }
            }
        };
        result["rowUuid"] = raw["rowUuid"].clone();
        results.push(result);
    }
    Ok(results)
}
