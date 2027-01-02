//! Shared open-turn lookup and `turn.reaped` emission (T-18605).
//!
//! Every started turn (`turn.started` with `evidence_origin IS NULL`) must end
//! exactly once with its own `turnId`. Any path in HRC that closes a run, ends
//! a runtime, supersedes an earlier turn, or replaces a generation reaps any
//! open started turns in the same transaction through this module.
use crate::{EventWrite, append_event};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Debug)]
pub struct OpenTurn {
    pub hrc_seq: i64,
    pub host_session_id: String,
    pub scope_ref: String,
    pub lane_ref: String,
    pub generation: i64,
    pub runtime_id: Option<String>,
    pub run_id: Option<String>,
    pub transport: Option<String>,
    pub turn_id: Option<String>,
    pub invocation_id: Option<String>,
}

const ENDING_KINDS: &str =
    "'turn.completed', 'turn.failed', 'turn.interrupted', 'turn.zombied', 'turn.reaped'";

/// Whether a live ending row already exists for this started turn.
pub fn turn_has_ending(
    db: &Connection,
    runtime_id: Option<&str>,
    run_id: Option<&str>,
    turn_id: Option<&str>,
    after_seq: i64,
) -> Result<bool> {
    if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
        if let Some(rt) = runtime_id {
            let found = db
                .query_row(
                    &format!(
                        "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
                         WHERE runtime_id = ?1
                           AND evidence_origin IS NULL
                           AND event_kind IN ({ENDING_KINDS})
                           AND (
                             (json_valid(payload_json) AND json_extract(payload_json, '$.turnId') = ?2)
                             OR (?3 IS NOT NULL AND run_id = ?3 AND hrc_seq > ?4
                                 AND (NOT json_valid(payload_json) OR json_extract(payload_json, '$.turnId') IS NULL))
                           )
                         LIMIT 1"
                    ),
                    params![rt, tid, run_id, after_seq],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            return Ok(found);
        }
        if let Some(rid) = run_id {
            let found = db
                .query_row(
                    &format!(
                        "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
                         WHERE run_id = ?1
                           AND evidence_origin IS NULL
                           AND event_kind IN ({ENDING_KINDS})
                           AND (
                             (json_valid(payload_json) AND json_extract(payload_json, '$.turnId') = ?2)
                             OR (hrc_seq > ?3
                                 AND (NOT json_valid(payload_json) OR json_extract(payload_json, '$.turnId') IS NULL))
                           )
                         LIMIT 1"
                    ),
                    params![rid, tid, after_seq],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            return Ok(found);
        }
        return Ok(false);
    }
    if let Some(rid) = run_id {
        let found = db
            .query_row(
                &format!(
                    "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
                     WHERE run_id = ?1
                       AND evidence_origin IS NULL
                       AND event_kind IN ({ENDING_KINDS})
                       AND hrc_seq > ?2
                     LIMIT 1"
                ),
                params![rid, after_seq],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        return Ok(found);
    }
    if let Some(rt) = runtime_id {
        let found = db
            .query_row(
                &format!(
                    "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
                     WHERE runtime_id = ?1
                       AND evidence_origin IS NULL
                       AND event_kind IN ({ENDING_KINDS})
                       AND hrc_seq > ?2
                     LIMIT 1"
                ),
                params![rt, after_seq],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        return Ok(found);
    }
    Ok(false)
}

fn parse_started_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenTurn> {
    let payload_raw: String = row.get("payload_json")?;
    let payload: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
    let turn_id = payload["turnId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let invocation_id = payload["invocationId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(OpenTurn {
        hrc_seq: row.get("hrc_seq")?,
        host_session_id: row.get("host_session_id")?,
        scope_ref: row.get("scope_ref")?,
        lane_ref: row.get("lane_ref")?,
        generation: row.get("generation")?,
        runtime_id: row.get("runtime_id")?,
        run_id: row.get("run_id")?,
        transport: row.get("transport")?,
        turn_id,
        invocation_id,
    })
}

fn filter_open(db: &Connection, started: Vec<OpenTurn>) -> Result<Vec<OpenTurn>> {
    let mut open = Vec::new();
    let mut seen_turns: HashSet<String> = HashSet::new();
    for turn in started {
        if let Some(tid) = &turn.turn_id
            && !seen_turns.insert(tid.clone())
        {
            continue;
        }
        if !turn_has_ending(
            db,
            turn.runtime_id.as_deref(),
            turn.run_id.as_deref(),
            turn.turn_id.as_deref(),
            turn.hrc_seq,
        )? {
            open.push(turn);
        }
    }
    Ok(open)
}

/// Every live `turn.started` on `runtime_id` that has no live ending row yet.
pub fn open_turns_for_runtime(db: &Connection, runtime_id: &str) -> Result<Vec<OpenTurn>> {
    let mut stmt = db.prepare(
        "SELECT hrc_seq, host_session_id, scope_ref, lane_ref, generation, runtime_id, run_id, transport, payload_json
         FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
         WHERE runtime_id = ?1
           AND event_kind = 'turn.started'
           AND evidence_origin IS NULL
         ORDER BY hrc_seq ASC",
    )?;
    let rows = stmt
        .query_map([runtime_id], parse_started_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    filter_open(db, rows)
}

/// Every live `turn.started` on `run_id` that has no live ending row yet.
pub fn open_turns_for_run(db: &Connection, run_id: &str) -> Result<Vec<OpenTurn>> {
    let mut stmt = db.prepare(
        "SELECT hrc_seq, host_session_id, scope_ref, lane_ref, generation, runtime_id, run_id, transport, payload_json
         FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
         WHERE run_id = ?1
           AND event_kind = 'turn.started'
           AND evidence_origin IS NULL
         ORDER BY hrc_seq ASC",
    )?;
    let rows = stmt
        .query_map([run_id], parse_started_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    filter_open(db, rows)
}

/// Every live `turn.started` on `host_session_id` that has no live ending row yet.
pub fn open_turns_for_host_session(
    db: &Connection,
    host_session_id: &str,
) -> Result<Vec<OpenTurn>> {
    let mut stmt = db.prepare(
        "SELECT hrc_seq, host_session_id, scope_ref, lane_ref, generation, runtime_id, run_id, transport, payload_json
         FROM hrc_events
         WHERE host_session_id = ?1
           AND event_kind = 'turn.started'
           AND evidence_origin IS NULL
         ORDER BY hrc_seq ASC",
    )?;
    let rows = stmt
        .query_map([host_session_id], parse_started_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    filter_open(db, rows)
}

/// Append one `turn.reaped` row for an open started turn, if it still has no
/// live ending row. Returns `true` if a row was written.
pub fn reap_open_turn(
    db: &Connection,
    turn: &OpenTurn,
    now: &str,
    reason: &str,
    source: &str,
    error_code: Option<&str>,
    extra: Option<&Value>,
) -> Result<bool> {
    if turn_has_ending(
        db,
        turn.runtime_id.as_deref(),
        turn.run_id.as_deref(),
        turn.turn_id.as_deref(),
        turn.hrc_seq,
    )? {
        return Ok(false);
    }
    let mut payload = json!({
        "reason": reason,
        "source": source,
    });
    if let Some(tid) = &turn.turn_id {
        payload["turnId"] = tid.as_str().into();
    }
    if let Some(inv) = &turn.invocation_id {
        payload["invocationId"] = inv.as_str().into();
    }
    if let Some(rid) = &turn.run_id {
        payload["runId"] = rid.as_str().into();
    }
    if let Some(rt) = &turn.runtime_id {
        payload["runtimeId"] = rt.as_str().into();
    }
    if let Some(Value::Object(map)) = extra {
        for (k, v) in map {
            payload[k] = v.clone();
        }
    }
    append_event(
        db,
        &EventWrite {
            ts: now,
            host_session_id: Some(&turn.host_session_id),
            scope_ref: Some(&turn.scope_ref),
            lane_ref: Some(&turn.lane_ref),
            generation: Some(turn.generation),
            runtime_id: turn.runtime_id.as_deref(),
            run_id: turn.run_id.as_deref(),
            category: "turn",
            event_kind: "turn.reaped",
            transport: turn.transport.as_deref(),
            error_code,
            payload_json: &payload.to_string(),
            ..Default::default()
        },
    )?;
    Ok(true)
}

pub fn reap_runtime_open_turns(
    db: &Connection,
    runtime_id: &str,
    now: &str,
    reason: &str,
    source: &str,
    error_code: Option<&str>,
) -> Result<usize> {
    let mut reaped = 0;
    for turn in open_turns_for_runtime(db, runtime_id)? {
        if reap_open_turn(db, &turn, now, reason, source, error_code, None)? {
            reaped += 1;
        }
    }
    Ok(reaped)
}

pub fn reap_run_open_turns(
    db: &Connection,
    run_id: &str,
    now: &str,
    reason: &str,
    source: &str,
    error_code: Option<&str>,
) -> Result<usize> {
    let mut reaped = 0;
    for turn in open_turns_for_run(db, run_id)? {
        if reap_open_turn(db, &turn, now, reason, source, error_code, None)? {
            reaped += 1;
        }
    }
    Ok(reaped)
}

pub fn reap_host_session_open_turns(
    db: &Connection,
    host_session_id: &str,
    now: &str,
    reason: &str,
    source: &str,
    error_code: Option<&str>,
) -> Result<usize> {
    let mut reaped = 0;
    for turn in open_turns_for_host_session(db, host_session_id)? {
        if reap_open_turn(db, &turn, now, reason, source, error_code, None)? {
            reaped += 1;
        }
    }
    Ok(reaped)
}
