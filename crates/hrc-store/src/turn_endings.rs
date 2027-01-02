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
use std::collections::{HashMap, HashSet};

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
const BRACKET_KINDS: &str = "'turn.started', 'turn.completed', 'turn.failed', 'turn.interrupted', 'turn.zombied', 'turn.reaped'";
const RUNTIME_TAIL_SCAN_LIMIT: i64 = 256;

/// Whether a live ending row already exists for this started turn.
///
/// Uses `idx_hrc_events_turn_id_seq` to look up `turn.started` and normal
/// broker endings (`turn.completed` / `turn.failed` / `turn.interrupted`) in
/// O(log N) and to bound any fallback check for `turn.reaped` / `turn.zombied`
/// strictly after the turn's own start sequence.
pub fn turn_has_ending(
    db: &Connection,
    runtime_id: Option<&str>,
    run_id: Option<&str>,
    turn_id: Option<&str>,
    after_seq: i64,
) -> Result<bool> {
    if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
        // 1. O(log N) lookup on idx_hrc_events_turn_id_seq for both any existing
        //    live normal ending and the turn's own turn.started sequence.
        let mut stmt = db.prepare_cached(
            "SELECT hrc_seq, event_kind, runtime_id, evidence_origin
             FROM hrc_events INDEXED BY idx_hrc_events_turn_id_seq
             WHERE CASE WHEN json_valid(payload_json)
                        THEN json_extract(payload_json, '$.turnId') END = ?1
               AND event_kind IN ('turn.started', 'turn.completed', 'turn.failed', 'turn.interrupted')
             ORDER BY hrc_seq ASC",
        )?;
        let mut rows = stmt.query([tid])?;
        let mut floor = after_seq;
        while let Some(r) = rows.next()? {
            let seq: i64 = r.get(0)?;
            let kind: String = r.get(1)?;
            let row_rt: Option<String> = r.get(2)?;
            let ev_orig: Option<String> = r.get(3)?;
            if ev_orig.is_some() {
                continue;
            }
            if let Some(rt) = runtime_id
                && row_rt.as_deref() != Some(rt)
            {
                continue;
            }
            if kind != "turn.started" {
                return Ok(true);
            }
            if seq > floor {
                floor = seq;
            }
        }
        drop(rows);

        // If no turn.started with turnId was found (e.g. a pre-T-18605 start)
        // and caller passed after_seq == 0, bound at the runtime's first row.
        if floor == 0
            && let Some(rt) = runtime_id
        {
            let first: Option<i64> = db
                .query_row(
                    "SELECT hrc_seq FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
                     WHERE runtime_id = ?1 ORDER BY hrc_seq ASC LIMIT 1",
                    [rt],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(first_seq) = first else {
                return Ok(false);
            };
            floor = first_seq.saturating_sub(1);
        }

        // 2. Check rare turn.reaped / turn.zombied strictly after `floor`.
        //    When the runtime has <= 256 rows after `floor` (the normal turn-end
        //    case), scanning the runtime's tail avoids scanning older global
        //    reaps; for huge turns or wide windows, `idx_hrc_events_kind_seq`
        //    touches only the rare global reaped/zombied rows after `floor`.
        let use_runtime_tail = if let Some(rt) = runtime_id {
            db.query_row(
                "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
                 WHERE runtime_id = ?1 AND hrc_seq > ?2
                 ORDER BY hrc_seq ASC LIMIT 1 OFFSET ?3",
                params![rt, floor, RUNTIME_TAIL_SCAN_LIMIT],
                |_| Ok(()),
            )
            .optional()?
            .is_none()
        } else {
            false
        };

        if use_runtime_tail {
            let rt = runtime_id.expect("checked above");
            let found = db
                .query_row(
                    "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
                     WHERE runtime_id = ?1
                       AND hrc_seq > ?2
                       AND evidence_origin IS NULL
                       AND event_kind IN ('turn.reaped', 'turn.zombied')
                       AND json_valid(payload_json)
                       AND json_extract(payload_json, '$.turnId') = ?3
                     LIMIT 1",
                    params![rt, floor, tid],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if found {
                return Ok(true);
            }
        } else {
            for kind in ["turn.reaped", "turn.zombied"] {
                let found = db
                    .query_row(
                        "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_kind_seq
                         WHERE event_kind = ?1
                           AND hrc_seq > ?2
                           AND (?3 IS NULL OR runtime_id = ?3)
                           AND (?4 IS NULL OR ?3 IS NOT NULL OR run_id = ?4)
                           AND evidence_origin IS NULL
                           AND json_valid(payload_json)
                           AND json_extract(payload_json, '$.turnId') = ?5
                         LIMIT 1",
                        params![kind, floor, runtime_id, run_id, tid],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if found {
                    return Ok(true);
                }
            }
        }

        // 3. Legacy ending on the same run without a turnId (O(log N) via run_kind_seq).
        if let Some(rid) = run_id {
            let found = db
                .query_row(
                    &format!(
                        "SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
                         WHERE run_id = ?1
                           AND event_kind IN ({ENDING_KINDS})
                           AND hrc_seq > ?2
                           AND evidence_origin IS NULL
                           AND (NOT json_valid(payload_json) OR json_extract(payload_json, '$.turnId') IS NULL)
                         LIMIT 1"
                    ),
                    params![rid, floor],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if found {
                return Ok(true);
            }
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

struct BracketRow {
    event_kind: String,
    turn: OpenTurn,
}

fn parse_bracket_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BracketRow> {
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
    Ok(BracketRow {
        event_kind: row.get("event_kind")?,
        turn: OpenTurn {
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
        },
    })
}

/// Match starts against endings in a single in-memory pass (O(T) with zero
/// per-turn SQL queries).
fn open_turns_from_brackets(rows: Vec<BracketRow>) -> Vec<OpenTurn> {
    let mut starts: Vec<OpenTurn> = Vec::new();
    let mut ended_turn_ids: HashSet<(Option<String>, String)> = HashSet::new();
    let mut max_unkeyed_ending_by_run: HashMap<String, i64> = HashMap::new();
    let mut max_any_ending_by_run: HashMap<String, i64> = HashMap::new();
    let mut max_any_ending_by_runtime: HashMap<String, i64> = HashMap::new();

    for row in rows {
        if row.event_kind == "turn.started" {
            starts.push(row.turn);
            continue;
        }
        let seq = row.turn.hrc_seq;
        if let Some(tid) = row.turn.turn_id {
            ended_turn_ids.insert((row.turn.runtime_id.clone(), tid));
        } else if let Some(rid) = &row.turn.run_id {
            let entry = max_unkeyed_ending_by_run.entry(rid.clone()).or_insert(seq);
            if seq > *entry {
                *entry = seq;
            }
        }
        if let Some(rid) = row.turn.run_id {
            let entry = max_any_ending_by_run.entry(rid).or_insert(seq);
            if seq > *entry {
                *entry = seq;
            }
        }
        if let Some(rt) = row.turn.runtime_id {
            let entry = max_any_ending_by_runtime.entry(rt).or_insert(seq);
            if seq > *entry {
                *entry = seq;
            }
        }
    }

    let mut open = Vec::new();
    let mut seen_turns: HashSet<(Option<String>, String)> = HashSet::new();
    for turn in starts {
        if let Some(tid) = &turn.turn_id {
            let key = (turn.runtime_id.clone(), tid.clone());
            if !seen_turns.insert(key.clone()) {
                continue;
            }
            if ended_turn_ids.contains(&key) {
                continue;
            }
            if let Some(rid) = &turn.run_id
                && max_unkeyed_ending_by_run
                    .get(rid)
                    .is_some_and(|&s| s > turn.hrc_seq)
            {
                continue;
            }
        } else if let Some(rid) = &turn.run_id {
            if max_any_ending_by_run
                .get(rid)
                .is_some_and(|&s| s > turn.hrc_seq)
            {
                continue;
            }
        } else if let Some(rt) = &turn.runtime_id
            && max_any_ending_by_runtime
                .get(rt)
                .is_some_and(|&s| s > turn.hrc_seq)
        {
            continue;
        }
        open.push(turn);
    }
    open
}

/// Every live `turn.started` on `runtime_id` that has no live ending row yet.
/// Computed in a single scan over `idx_hrc_events_runtime_seq`.
pub fn open_turns_for_runtime(db: &Connection, runtime_id: &str) -> Result<Vec<OpenTurn>> {
    let mut stmt = db.prepare(&format!(
        "SELECT hrc_seq, event_kind, host_session_id, scope_ref, lane_ref, generation, runtime_id, run_id, transport, payload_json
         FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq
         WHERE runtime_id = ?1
           AND event_kind IN ({BRACKET_KINDS})
           AND evidence_origin IS NULL
         ORDER BY hrc_seq ASC"
    ))?;
    let rows = stmt
        .query_map([runtime_id], parse_bracket_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(open_turns_from_brackets(rows))
}

/// Every live `turn.started` on `run_id` that has no live ending row yet.
/// Computed in a single index seek over `idx_hrc_events_run_kind_seq`.
pub fn open_turns_for_run(db: &Connection, run_id: &str) -> Result<Vec<OpenTurn>> {
    let mut stmt = db.prepare(&format!(
        "SELECT hrc_seq, event_kind, host_session_id, scope_ref, lane_ref, generation, runtime_id, run_id, transport, payload_json
         FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
         WHERE run_id = ?1
           AND event_kind IN ({BRACKET_KINDS})
           AND evidence_origin IS NULL
         ORDER BY hrc_seq ASC"
    ))?;
    let rows = stmt
        .query_map([run_id], parse_bracket_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(open_turns_from_brackets(rows))
}

/// Every live `turn.started` on `host_session_id` that has no live ending row yet.
/// Computed in a single scan over `idx_hrc_events_host_session_seq`.
pub fn open_turns_for_host_session(
    db: &Connection,
    host_session_id: &str,
) -> Result<Vec<OpenTurn>> {
    let mut stmt = db.prepare(&format!(
        "SELECT hrc_seq, event_kind, host_session_id, scope_ref, lane_ref, generation, runtime_id, run_id, transport, payload_json
         FROM hrc_events INDEXED BY idx_hrc_events_host_session_seq
         WHERE host_session_id = ?1
           AND event_kind IN ({BRACKET_KINDS})
           AND evidence_origin IS NULL
         ORDER BY hrc_seq ASC"
    ))?;
    let rows = stmt
        .query_map([host_session_id], parse_bracket_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(open_turns_from_brackets(rows))
}

fn append_reaped_turn(
    db: &Connection,
    turn: &OpenTurn,
    now: &str,
    reason: &str,
    source: &str,
    error_code: Option<&str>,
    extra: Option<&Value>,
) -> Result<()> {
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
    Ok(())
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
    append_reaped_turn(db, turn, now, reason, source, error_code, extra)?;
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
    let open = open_turns_for_runtime(db, runtime_id)?;
    for turn in &open {
        append_reaped_turn(db, turn, now, reason, source, error_code, None)?;
    }
    Ok(open.len())
}

pub fn reap_run_open_turns(
    db: &Connection,
    run_id: &str,
    now: &str,
    reason: &str,
    source: &str,
    error_code: Option<&str>,
) -> Result<usize> {
    let open = open_turns_for_run(db, run_id)?;
    for turn in &open {
        append_reaped_turn(db, turn, now, reason, source, error_code, None)?;
    }
    Ok(open.len())
}

pub fn reap_host_session_open_turns(
    db: &Connection,
    host_session_id: &str,
    now: &str,
    reason: &str,
    source: &str,
    error_code: Option<&str>,
) -> Result<usize> {
    let open = open_turns_for_host_session(db, host_session_id)?;
    for turn in &open {
        append_reaped_turn(db, turn, now, reason, source, error_code, None)?;
    }
    Ok(open.len())
}
