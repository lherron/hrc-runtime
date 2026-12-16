//! Transcript index projection (transcript-index-repository.ts plus the
//! broker-ledger reads its follower makes). Every function takes the
//! connection or transaction the native follower holds; it owns all writes.
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value as Sql};
use serde_json::{Map, Value};
use std::collections::HashMap;

pub const TERMINALS: [&str; 3] = ["turn.completed", "turn.failed", "turn.interrupted"];
pub const PROSE: [&str; 2] = ["user.message", "assistant.message.completed"];
/// TRANSCRIPT_ALPHABET, in Bun's order.
pub const ALPHABET: [&str; 7] = [
    "turn.completed",
    "turn.failed",
    "turn.interrupted",
    "turn.started",
    "input.accepted",
    "user.message",
    "assistant.message.completed",
];
/// TRANSCRIPT_BM25_WEIGHTS: user prose, final assistant prose, mid-turn prose.
const BM25_WEIGHTS: &str = "1, 1, 0.6";

/// The turns a prune may delete (T-16753, Lance's 64K ruling): every other one
/// is kept for good. `idx_transcript_turns_prunable` covers exactly these rows.
pub const PRUNABLE_TURN: &str = "length(user_text) + length(final_text) >= 65536";
/// HRC no longer holds the broker events of turn `t`, so its row is the only copy.
const EVENTS_GONE: &str =
    "NOT EXISTS (SELECT 1 FROM broker_invocation_events e WHERE e.invocation_id = t.invocation_id)";

/// One broker ledger row in the transcript alphabet.
#[derive(Debug, Clone)]
pub struct LedgerEvent {
    pub id: i64,
    pub invocation_id: String,
    pub runtime_id: String,
    pub seq: i64,
    pub time: String,
    pub kind: String,
    pub json: String,
}

/// One terminated turn document plus the runtime facets it is filed under.
#[derive(Debug, Default)]
pub struct Turn {
    pub invocation_id: String,
    pub runtime_id: String,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub task: Option<String>,
    pub scope_ref: Option<String>,
    pub lane_ref: Option<String>,
    pub generation: Option<i64>,
    pub seq_from: i64,
    pub seq_to: i64,
    pub started_at: String,
    pub completed_at: String,
    pub terminal_status: &'static str,
    pub message_count: i64,
    pub truncated: bool,
    pub user_text: String,
    pub final_text: String,
    pub mid_text: String,
}

/// TranscriptSearchFilters as (column, operator, value), in Bun's order.
pub type Filters = Vec<(&'static str, &'static str, String)>;

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn ledger_events(conn: &Connection, sql: &str, values: Vec<Sql>) -> Result<Vec<LedgerEvent>> {
    let sql = format!(
        "SELECT id, invocation_id, runtime_id, seq, time, type, broker_event_json FROM broker_invocation_events {sql}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), |r| {
        Ok(LedgerEvent {
            id: r.get(0)?,
            invocation_id: r.get(1)?,
            runtime_id: r.get(2)?,
            seq: r.get(3)?,
            time: r.get(4)?,
            kind: r.get(5)?,
            json: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn texts(kinds: &[&str]) -> Vec<Sql> {
    kinds.iter().map(|k| Sql::Text((*k).into())).collect()
}

/// Global insertion high-water mark, including types the projection ignores.
pub fn max_event_id(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM broker_invocation_events",
        [],
        |r| r.get(0),
    )?)
}

/// Bounded global-id tail used only to detect boundaries and late prose.
pub fn tail(conn: &Connection, after: i64, through: i64, limit: i64) -> Result<Vec<LedgerEvent>> {
    let mut values = vec![Sql::Integer(after), Sql::Integer(through)];
    values.extend(texts(&ALPHABET));
    values.push(Sql::Integer(limit.max(1)));
    ledger_events(
        conn,
        &format!(
            "WHERE id > ? AND id <= ? AND type IN ({}) ORDER BY id ASC LIMIT ?",
            placeholders(ALPHABET.len())
        ),
        values,
    )
}

/// Invocation-seq source read for one derived segment.
pub fn range(
    conn: &Connection,
    invocation: &str,
    after: i64,
    through: i64,
) -> Result<Vec<LedgerEvent>> {
    let mut values = vec![
        Sql::Text(invocation.into()),
        Sql::Integer(after),
        Sql::Integer(through),
    ];
    values.extend(texts(&ALPHABET));
    ledger_events(
        conn,
        &format!(
            "WHERE invocation_id = ? AND seq > ? AND seq <= ? AND type IN ({}) ORDER BY seq ASC",
            placeholders(ALPHABET.len())
        ),
        values,
    )
}

/// How far Claude's clock for a message and the broker's for its turn may sit
/// apart.
pub const SLACK_MS: i64 = 5_000;

/// One ledger time as stored: UTC with milliseconds, comparable as text.
pub fn stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// (time, text) of the recovered user prompts anchored in one segment
/// (T-16741), oldest first. They live in `hrc_events`; the seat's time index
/// bounds the read to this turn's window.
pub fn recovered(
    conn: &Connection,
    terminal: &LedgerEvent,
    after: i64,
) -> Result<Vec<(String, String)>> {
    // The window opens at the previous terminal, or at the invocation's birth.
    let from: Option<String> = conn
        .query_row(
            "SELECT COALESCE((SELECT time FROM broker_invocation_events WHERE invocation_id = ?1 AND seq = ?2),
                             (SELECT created_at FROM broker_invocations WHERE invocation_id = ?1))",
            params![terminal.invocation_id, after],
            |r| r.get(0),
        )?;
    let shifted = |time: &str, by: i64| {
        chrono::DateTime::parse_from_rfc3339(time)
            .ok()
            .map(|t| stamp(t.timestamp_millis() + by))
    };
    let (Some(from), Some(to)) = (
        from.and_then(|t| shifted(&t, -SLACK_MS)),
        shifted(&terminal.time, SLACK_MS),
    ) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare_cached(
        "SELECT h.ts, json_extract(h.payload_json, '$.recovered.text')
         FROM runtimes r
         CROSS JOIN hrc_events h INDEXED BY idx_hrc_events_scope_lane_ts_seq
           ON h.scope_ref = r.scope_ref AND h.lane_ref = r.lane_ref
         WHERE r.runtime_id = ? AND h.ts >= ? AND h.ts <= ?
           AND h.evidence_origin = 'retained' AND h.event_kind = 'turn.user_prompt'
           AND json_extract(h.payload_json, '$.recovered.invocationId') = ?
           AND json_extract(h.payload_json, '$.recovered.anchorSeq') > ?
           AND json_extract(h.payload_json, '$.recovered.anchorSeq') <= ?
         ORDER BY h.ts ASC, h.hrc_seq ASC",
    )?;
    let rows = stmt.query_map(
        params![
            terminal.runtime_id,
            from,
            to,
            terminal.invocation_id,
            after,
            terminal.seq
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn terminal_seqs(conn: &Connection, invocation: &str) -> Result<Vec<i64>> {
    let mut values = vec![Sql::Text(invocation.into())];
    values.extend(texts(&TERMINALS));
    Ok(ledger_events(
        conn,
        &format!(
            "WHERE invocation_id = ? AND type IN ({}) ORDER BY seq ASC",
            placeholders(TERMINALS.len())
        ),
        values,
    )?
    .into_iter()
    .map(|e| e.seq)
    .collect())
}

/// (scopeRef, laneRef, generation, identity).
pub type Facets = (String, String, i64, Option<Value>);
/// The runtime facets a turn is filed under.
pub fn runtime_facets(conn: &Connection, runtime: &str) -> Result<Option<Facets>> {
    let Some((scope, lane, generation)) = conn
        .query_row(
            "SELECT scope_ref, lane_ref, generation FROM runtimes WHERE runtime_id = ?",
            [runtime],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let identity = conn
        .query_row(
            "SELECT scope_kind, agent_id, project_id, task_id, role_name FROM continuities WHERE scope_ref=? AND lane_ref=?",
            params![scope, lane],
            super::identity_row,
        )
        .optional()?;
    Ok(Some((scope, lane, generation, identity)))
}

/// File one turn under the event that ended it: a turn already there keeps its
/// row id, and a new one gets `rowid` or a fresh id.
fn write(conn: &Connection, t: &Turn, rowid: Option<i64>) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO transcript_turns (
           turn_rowid, invocation_id, runtime_id, agent, project, task, scope_ref, lane_ref, generation,
           seq_from, seq_to, started_at, completed_at, terminal_status, message_count,
           truncated, user_text, final_text, mid_text
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(invocation_id, seq_to) DO UPDATE SET
           runtime_id = excluded.runtime_id,
           agent = excluded.agent,
           project = excluded.project,
           task = excluded.task,
           scope_ref = excluded.scope_ref,
           lane_ref = excluded.lane_ref,
           generation = excluded.generation,
           seq_from = excluded.seq_from,
           started_at = excluded.started_at,
           completed_at = excluded.completed_at,
           terminal_status = excluded.terminal_status,
           message_count = excluded.message_count,
           truncated = excluded.truncated,
           user_text = excluded.user_text,
           final_text = excluded.final_text,
           mid_text = excluded.mid_text",
    )?
    .execute(params![
        rowid,
        t.invocation_id,
        t.runtime_id,
        t.agent,
        t.project,
        t.task,
        t.scope_ref,
        t.lane_ref,
        t.generation,
        t.seq_from,
        t.seq_to,
        t.started_at,
        t.completed_at,
        t.terminal_status,
        t.message_count,
        i64::from(t.truncated),
        t.user_text,
        t.final_text,
        t.mid_text
    ])?;
    Ok(())
}

pub fn upsert(conn: &Connection, t: &Turn) -> Result<()> {
    write(conn, t, None)
}

/// Drop the invocation's turns that end at none of `endings`.
pub fn delete_other_endings(conn: &Connection, invocation: &str, endings: &[i64]) -> Result<()> {
    conn.execute(
        "DELETE FROM transcript_turns WHERE invocation_id = ?
         AND seq_to NOT IN (SELECT value FROM json_each(?))",
        params![invocation, serde_json::to_string(endings)?],
    )?;
    Ok(())
}

/// HRC still holds broker events of this invocation.
pub fn has_events(conn: &Connection, invocation: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM broker_invocation_events WHERE invocation_id = ?)",
        )?
        .query_row([invocation], |r| r.get(0))?)
}

/// What loading one turn did, or would do without `write`.
pub enum Load {
    /// Stored under this row id; none yet on a preview of a turn without one.
    Loaded(Option<i64>),
    AlreadyThere(i64),
    /// The row id is another turn's: (invocation, last sequence).
    RowIdTaken(String, i64),
    InvocationPresent,
    OverLimit,
}

/// Bring back one turn HRC pruned before kept turns existed (T-16753).
pub fn load(conn: &Connection, t: &Turn, rowid: Option<i64>, write_it: bool) -> Result<Load> {
    let prunable: bool = conn
        .prepare_cached(&format!(
            "SELECT {PRUNABLE_TURN} FROM (SELECT ? AS user_text, ? AS final_text)"
        ))?
        .query_row([&t.user_text, &t.final_text], |r| r.get(0))?;
    if prunable {
        return Ok(Load::OverLimit);
    }
    let filed = |conn: &Connection| {
        conn.prepare_cached(
            "SELECT turn_rowid FROM transcript_turns WHERE invocation_id = ? AND seq_to = ?",
        )?
        .query_row(params![t.invocation_id, t.seq_to], |r| r.get::<_, i64>(0))
        .optional()
    };
    if let Some(there) = filed(conn)? {
        return Ok(Load::AlreadyThere(there));
    }
    if has_events(conn, &t.invocation_id)? {
        return Ok(Load::InvocationPresent);
    }
    if let Some((invocation, seq_to)) = conn
        .prepare_cached("SELECT invocation_id, seq_to FROM transcript_turns WHERE turn_rowid = ?")?
        .query_row([rowid], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
    {
        return Ok(Load::RowIdTaken(invocation, seq_to));
    }
    if !write_it {
        return Ok(Load::Loaded(rowid));
    }
    write(conn, t, rowid)?;
    Ok(Load::Loaded(filed(conn)?))
}

/// Where a page ended: (started_at, turn_rowid).
pub type Position = (String, i64);

/// One page of a seat and lane's kept turns whose events are gone, oldest
/// first, after `(started_at, turn_rowid)`. `from` is inclusive, `to` is not.
/// A page ends at `limit` turns or `max_bytes` of text, and holds at least one.
/// Returns the turns and the position to continue from, if any remain.
pub fn kept_turns(
    conn: &Connection,
    seat: (&str, &str),
    window: (&str, Option<&str>),
    after: Option<(&str, i64)>,
    limit: usize,
    max_bytes: usize,
) -> Result<(Vec<Value>, Option<Position>)> {
    let (since, rowid) = after.unwrap_or((window.0, 0));
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT t.* FROM transcript_turns t INDEXED BY idx_transcript_turns_seat_time
         WHERE t.scope_ref = ?1 AND t.lane_ref = ?2
           AND t.started_at >= ?3 AND (t.started_at, t.turn_rowid) > (?3, ?4)
           AND (?5 IS NULL OR t.started_at < ?5) AND {EVENTS_GONE}
         ORDER BY t.started_at, t.turn_rowid"
    ))?;
    let mut rows = stmt.query(params![seat.0, seat.1, since, rowid, window.1])?;
    let (mut turns, mut bytes, mut last) = (Vec::new(), 0, None);
    while let Some(row) = rows.next()? {
        if turns.len() >= limit || (bytes >= max_bytes && !turns.is_empty()) {
            return Ok((turns, last));
        }
        let turn = Value::Object(turn_fields(row)?);
        bytes += ["userText", "finalText", "midText"]
            .iter()
            .map(|key| turn[key].as_str().map_or(0, str::len))
            .sum::<usize>();
        last = Some((row.get("started_at")?, row.get("turn_rowid")?));
        turns.push(turn);
    }
    Ok((turns, None))
}

pub fn cursor(conn: &Connection) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT last_event_id FROM transcript_index_cursor WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

pub fn set_cursor(conn: &Connection, last_event_id: i64, at: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO transcript_index_cursor (id, last_event_id, updated_at) VALUES (1, ?, ?)
         ON CONFLICT(id) DO UPDATE SET last_event_id = excluded.last_event_id, updated_at = excluded.updated_at",
        params![last_event_id, at],
    )?;
    Ok(())
}

/// The invocation's last indexed terminal seq.
pub fn mark(conn: &Connection, invocation: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT last_terminal_seq FROM transcript_index_invocations WHERE invocation_id = ?",
            [invocation],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn set_mark(
    conn: &Connection,
    invocation: &str,
    runtime: &str,
    seq: i64,
    at: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO transcript_index_invocations (invocation_id, runtime_id, last_terminal_seq, updated_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(invocation_id) DO UPDATE SET
           runtime_id = excluded.runtime_id,
           last_terminal_seq = excluded.last_terminal_seq,
           updated_at = excluded.updated_at",
        params![invocation, runtime, seq, at],
    )?;
    Ok(())
}

/// (turnsIndexed, lastEventId).
pub fn stats(conn: &Connection) -> Result<(i64, i64)> {
    let turns = conn.query_row("SELECT COUNT(*) FROM transcript_turns", [], |r| r.get(0))?;
    Ok((turns, cursor(conn)?))
}

/// BM25 search over the projection. `per_runtime_cap` selects discovery
/// ranking (score order, capped per runtime); otherwise hits come in seq order.
/// Hits are serialized in TranscriptSearchHit key order.
///
/// T-12457: only the score is computed per FTS match. The full row, snippet()
/// and scopeGenerationCount are fetched for the hits that survive the limit,
/// so a broad term costs one ranking pass instead of matches × rows.
pub fn search(
    conn: &Connection,
    query: &str,
    filters: &Filters,
    limit: i64,
    per_runtime_cap: Option<i64>,
) -> rusqlite::Result<Vec<Value>> {
    let mut predicates = vec!["transcript_turns_fts MATCH ?".to_owned()];
    let mut values = vec![Sql::Text(query.into())];
    for (column, operator, value) in filters {
        predicates.push(format!("t.{column} {operator} ?"));
        values.push(Sql::Text(value.clone()));
    }
    let ranked = if let Some(cap) = per_runtime_cap {
        values.push(Sql::Integer(cap));
        ", ranked AS (
           SELECT *, ROW_NUMBER() OVER (PARTITION BY runtime_id ORDER BY score DESC) AS rank_in_runtime
           FROM scored
         )
         SELECT turn_rowid, score FROM ranked WHERE rank_in_runtime <= ? ORDER BY score DESC LIMIT ?"
    } else {
        " SELECT turn_rowid, score FROM scored ORDER BY seq_from ASC LIMIT ?"
    };
    values.push(Sql::Integer(limit));
    let sql = format!(
        "WITH scored AS (
           SELECT t.turn_rowid, t.runtime_id, t.seq_from,
                  -bm25(transcript_turns_fts, {BM25_WEIGHTS}) AS score
           FROM transcript_turns_fts
           JOIN transcript_turns t ON t.turn_rowid = transcript_turns_fts.rowid
           WHERE {}
         ){ranked}",
        predicates.join(" AND ")
    );
    let survivors = conn
        .prepare(&sql)?
        .query_map(params_from_iter(values), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if survivors.is_empty() {
        return Ok(Vec::new());
    }
    // snippet() needs the MATCH context; a rowid-pinned match is one lookup.
    let mut document = conn.prepare(&format!(
        "SELECT t.*, snippet(transcript_turns_fts, -1, '[', ']', '…', 12) AS snippet,
                {EVENTS_GONE} AS events_gone
         FROM transcript_turns_fts
         JOIN transcript_turns t ON t.turn_rowid = transcript_turns_fts.rowid
         WHERE transcript_turns_fts MATCH ?1 AND transcript_turns_fts.rowid = ?2"
    ))?;
    let mut hits = Vec::with_capacity(survivors.len());
    for (rowid, score) in survivors {
        if let Some(found) = document
            .query_row(params![query, rowid], |r| hit(r, score))
            .optional()?
        {
            hits.push(found);
        }
    }
    // scopeGenerationCount: one grouped count over the survivors' scopes.
    let scopes: Vec<&str> = hits.iter().filter_map(|h| h["scopeRef"].as_str()).collect();
    let mut counts: HashMap<String, i64> = HashMap::new();
    if !scopes.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT scope_ref, COUNT(DISTINCT generation) FROM transcript_turns
             WHERE scope_ref IN (SELECT CAST(value AS TEXT) FROM json_each(?))
             GROUP BY scope_ref",
        )?;
        let selected = Value::from(scopes).to_string();
        for row in stmt.query_map([selected], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (scope, count) = row?;
            counts.insert(scope, count);
        }
    }
    for h in &mut hits {
        let count = h["scopeRef"]
            .as_str()
            .and_then(|s| counts.get(s))
            .copied()
            .unwrap_or(0);
        if let Value::Object(m) = h {
            m.insert("scopeGenerationCount".into(), count.into());
        }
    }
    Ok(hits)
}

/// One stored turn, in TranscriptSearchHit key order.
fn turn_fields(r: &rusqlite::Row<'_>) -> rusqlite::Result<Map<String, Value>> {
    let mut m = Map::new();
    m.insert("turnRowid".into(), r.get::<_, i64>("turn_rowid")?.into());
    m.insert(
        "invocationId".into(),
        r.get::<_, String>("invocation_id")?.into(),
    );
    m.insert("runtimeId".into(), r.get::<_, String>("runtime_id")?.into());
    for (column, key) in [
        ("agent", "agent"),
        ("project", "project"),
        ("task", "task"),
        ("scope_ref", "scopeRef"),
        ("lane_ref", "laneRef"),
    ] {
        if let Some(v) = r.get::<_, Option<String>>(column)? {
            m.insert(key.into(), v.into());
        }
    }
    if let Some(g) = r.get::<_, Option<i64>>("generation")? {
        m.insert("generation".into(), g.into());
    }
    m.insert("seqFrom".into(), r.get::<_, i64>("seq_from")?.into());
    m.insert("seqTo".into(), r.get::<_, i64>("seq_to")?.into());
    for (column, key) in [
        ("started_at", "startedAt"),
        ("completed_at", "completedAt"),
        ("terminal_status", "terminalStatus"),
    ] {
        m.insert(key.into(), r.get::<_, String>(column)?.into());
    }
    m.insert(
        "messageCount".into(),
        r.get::<_, i64>("message_count")?.into(),
    );
    m.insert(
        "truncated".into(),
        (r.get::<_, i64>("truncated")? != 0).into(),
    );
    for (column, key) in [
        ("user_text", "userText"),
        ("final_text", "finalText"),
        ("mid_text", "midText"),
    ] {
        m.insert(key.into(), r.get::<_, String>(column)?.into());
    }
    Ok(m)
}

fn hit(r: &rusqlite::Row<'_>, score: f64) -> rusqlite::Result<Value> {
    let mut m = turn_fields(r)?;
    // The transcript behind this turn is in the lake, not in HRC.
    if r.get::<_, bool>("events_gone")? {
        m.insert("eventsGone".into(), true.into());
    }
    m.insert("score".into(), score.into());
    m.insert("snippet".into(), r.get::<_, String>("snippet")?.into());
    // Filled in by search() once the survivors' scopes are known.
    m.insert("scopeGenerationCount".into(), 0.into());
    Ok(Value::Object(m))
}
