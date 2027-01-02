//! Canonical HRC SQLite access. Only the owner at boot and `rusthrc store
//! migrate` migrate (see [`migrate`]); every other open fails closed.
pub mod migrate;
mod schema_state;
pub use schema_state::read_schema_state;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, path::Path, time::Duration};
use uuid::Uuid;

mod seat_work;
pub use seat_work::classify_seat;
mod annotations;
mod seat_handoffs;
pub use annotations::{
    ANNOTATION_BODY_MAX, ANNOTATION_QUOTA, Admission, AnnotationFilter, AnnotationKey,
    AnnotationPut, AnnotationRefusal,
};
pub use seat_handoffs::HandoffRefusal;
pub mod attention;
mod broker;
pub use broker::{HOST_SESSION_RETIRED, SteerAdmission};
mod broker_reads;
mod conversation;
pub use conversation::{UsableConversation, provider_family, usable_conversation};
mod events;
mod index;
mod invocation_payloads;
pub use index::retain_latest_generation;
mod lifecycle_owner;
pub use lifecycle_owner::{external_lifecycle, historical_participant, participant_served};
mod maintenance;
pub use maintenance::fail_unresolved_absorbed;
pub mod collective_history;
mod mail;
pub use mail::mail_hint_text;
mod messages;
mod metadata;
mod monitor_read;
mod participants;
pub mod presentation;
pub mod preview;
mod publication;
pub mod semantic;
mod statement_telemetry;
pub mod status;
mod surfaces;
pub use statement_telemetry::{SlowStatement, Sqlite};
mod targets;
mod turn_attention;
pub use turn_attention::TurnAttention;
pub mod transcript_index;
pub mod turn_endings;
pub use metadata::{MetadataWrite, validate_metadata};
pub use monitor_read::{MonitorFilters, escape_like, event_row, parse_task_id};
pub use participants::{
    ParticipantBookkeepingConflict, ParticipantJoin, ParticipantRelease, attempt_can_reattach,
};

pub fn canonical_lane(lane: &str) -> String {
    if lane == "main" || lane == "lane:main" {
        "main".into()
    } else if lane.starts_with("lane:") {
        lane.into()
    } else {
        format!("lane:{lane}")
    }
}
pub fn storage_lane(lane: &str) -> &str {
    lane.strip_prefix("lane:").unwrap_or(lane)
}

/// Whether HRC has started `(scope, lane)` at least once, evaluated on an open
/// connection or transaction (T-18575 §2.1–2.2).
pub fn seat_has_run_in(db: &Connection, scope: &str, lane: &str) -> Result<bool> {
    let lane = storage_lane(lane);
    Ok(db.query_row(
        "SELECT
           COALESCE((SELECT has_run != 0 FROM continuities WHERE scope_ref=?1 AND lane_ref=?2), 0)
           OR EXISTS(SELECT 1 FROM runtimes INDEXED BY idx_runtimes_scope_ref WHERE scope_ref=?1 AND lane_ref=?2)
           OR EXISTS(SELECT 1 FROM transcript_turns INDEXED BY idx_transcript_turns_seat_time WHERE scope_ref=?1 AND lane_ref=?2)
           OR EXISTS(SELECT 1 FROM sessions INDEXED BY idx_sessions_scope_lane_generation
                     WHERE scope_ref=?1 AND lane_ref=?2
                       AND continuation_json IS NOT NULL
                       AND json_valid(continuation_json)
                       AND json_type(continuation_json, '$.key') = 'text'
                       AND length(json_extract(continuation_json, '$.key')) > 0)",
        params![scope, lane],
        |r| r.get::<_, bool>(0),
    )?)
}
/// Bun's key order first; keys it does not name keep their relative order after.
pub fn ordered(value: Value, order: &[&str]) -> Value {
    let Value::Object(mut fields) = value else {
        return value;
    };
    let mut out = Map::new();
    for key in order {
        if let Some(v) = fields.shift_remove(*key) {
            out.insert((*key).into(), v);
        }
    }
    out.extend(fields);
    out.into()
}
/// hrc-server mapSessionRow(row, db) key order: identity follows scopeRef.
pub fn with_session_identity(session: Value, identity: Value) -> Value {
    let Value::Object(fields) = session else {
        return session;
    };
    let mut ordered = Map::new();
    for (key, value) in fields {
        let scope = key == "scopeRef";
        ordered.insert(key, value);
        if scope {
            ordered.insert("identity".into(), identity.clone());
        }
    }
    ordered.into()
}

/// Admission and diagnostics share the migrator's ordered Rust registry.
pub fn migration_ids() -> impl DoubleEndedIterator<Item = &'static str> {
    migrate::LEGACY_IDS
        .iter()
        .copied()
        .chain(migrate::FORWARD.iter().map(|m| m.id))
}

pub struct Store {
    // Must drop before sqlite: unregistration needs the live connection.
    telemetry: Option<statement_telemetry::Instrumentation>,
    pub sqlite: Sqlite,
}

pub fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A session's stored intent as JSON. A launch's own message and attachments
/// are never stored, or the next start would send them again.
pub fn stored_intent(intent: &Value) -> String {
    let mut intent = intent.clone();
    if let Some(fields) = intent.as_object_mut() {
        fields.shift_remove("initialPrompt");
        fields.shift_remove("attachments");
    }
    intent.to_string()
}

fn assert_schema(db: &Connection) -> Result<()> {
    let expected = migration_ids().map(str::to_owned).collect::<BTreeSet<_>>();
    assert_migration_set(db, &expected)
}

/// Admission: the store's applied set equals `expected`, in both directions.
pub fn assert_migration_set(db: &Connection, expected: &BTreeSet<String>) -> Result<()> {
    let mut stmt = db
        .prepare("SELECT id FROM hrc_migrations ORDER BY id")
        .context("schema: missing HRC migration ledger; create scratch stores with `rusthrc store migrate`")?;
    let actual = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let missing = expected.difference(&actual).collect::<Vec<_>>();
    let extra = actual.difference(expected).collect::<Vec<_>>();
    if !missing.is_empty() || !extra.is_empty() {
        bail!("schema: migration set mismatch; missing={missing:?}; unknown={extra:?}");
    }
    Ok(())
}

impl Store {
    /// Registration is explicit and connection-local; never driven by env in
    /// Store::open/open_readonly. Daemon boot is the sole production caller.
    #[track_caller]
    pub fn instrument_statements(
        &mut self,
        threshold_ms: f64,
        observe: impl Fn(SlowStatement) + Send + Sync + 'static,
    ) -> Result<()> {
        self.telemetry.take();
        let threshold_ms = if threshold_ms.is_finite() && threshold_ms >= 0.0 {
            threshold_ms
        } else {
            250.0
        };
        self.telemetry = Some(statement_telemetry::Instrumentation::install(
            &mut self.sqlite,
            threshold_ms,
            observe,
        )?);
        Ok(())
    }

    /// The migration set this build understands. A reader that holds its
    /// connection re-checks per read, since the file outlives one open.
    pub fn assert_schema(&self) -> Result<()> {
        assert_schema(&self.sqlite)
    }

    /// Direct-store clients must never take schema or journal ownership.
    pub fn open_readonly(path: &Path) -> Result<Self> {
        let sqlite = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("schema: cannot open existing Bun store")?;
        assert_schema(&sqlite)?;
        sqlite.busy_timeout(Duration::from_secs(5))?;
        Ok(Self {
            sqlite: Sqlite::new(sqlite),
            telemetry: None,
        })
    }

    pub fn open(path: &Path) -> Result<Self> {
        // In particular, no journal_mode, CREATE TABLE, auto_vacuum or parent
        // creation may precede admission. A missing path is never created.
        let ro = Self::open_readonly(path)?;
        drop(ro);
        let sqlite = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // Check the handle we will actually use too, before the first write.
        assert_schema(&sqlite)?;
        sqlite.busy_timeout(Duration::from_secs(5))?;
        sqlite.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;")?;
        Ok(Self {
            sqlite: Sqlite::new(sqlite),
            telemetry: None,
        })
    }

    pub fn count(&self, table: &str) -> Result<i64> {
        let sql = match table {
            "sessions" => "SELECT COUNT(*) FROM sessions",
            "runtimes" => "SELECT COUNT(*) FROM runtimes",
            _ => bail!("unsupported count table"),
        };
        Ok(self.sqlite.query_row(sql, [], |r| r.get(0))?)
    }

    pub fn sessions(&self) -> Result<Vec<Value>> {
        let mut stmt = self
            .sqlite
            .prepare("SELECT * FROM sessions ORDER BY updated_at DESC, host_session_id DESC")?;
        Ok(stmt
            .query_map([], session_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// `sessions()` narrowed to one scope, in the same order.
    pub fn sessions_in_scope(&self, scope: &str) -> Result<Vec<Value>> {
        let mut stmt = self.sqlite.prepare(
            "SELECT * FROM sessions WHERE scope_ref=? ORDER BY updated_at DESC, host_session_id DESC",
        )?;
        Ok(stmt
            .query_map([scope], session_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn session(&self, host: &str) -> Result<Option<Value>> {
        Ok(self
            .sqlite
            .query_row(
                "SELECT * FROM sessions WHERE host_session_id=?",
                [host],
                session_row,
            )
            .optional()?)
    }

    pub fn continuity_session(&self, scope: &str, lane: &str) -> Result<Option<Value>> {
        let mut session = self.sqlite.query_row(
            "SELECT s.* FROM continuities c JOIN sessions s ON s.host_session_id=c.active_host_session_id WHERE c.scope_ref=? AND c.lane_ref=?",
            params![scope, lane], session_row).optional()?;
        if let Some(s) = session.as_mut() {
            let identity = self.identity(scope, lane)?;
            s["identity"] = identity;
        }
        Ok(session)
    }

    /// Whether HRC has started this seat at least once (T-18575 §2.1–2.2).
    /// True if any of these exists for the seat: `continuities.has_run`, a
    /// runtime row, a kept turn, or a saved conversation in any generation.
    /// Recovered history counts as proof.
    pub fn seat_has_run(&self, scope: &str, lane: &str) -> Result<bool> {
        seat_has_run_in(&self.sqlite, scope, lane)
    }

    pub fn identity(&self, scope: &str, lane: &str) -> Result<Value> {
        self.optional_identity(scope, lane)?
            .context("Query returned no rows")
    }
    /// System summary sessions may have no continuity or identity. Continuities
    /// hold both lane spellings (`x` and TS-era or double-prefixed `lane:x`), so
    /// the exact spelling is read first and the normalized one second.
    pub fn optional_identity(&self, scope: &str, lane: &str) -> Result<Option<Value>> {
        match self.stored_identity(scope, lane)? {
            Some(identity) => Ok(Some(identity)),
            None if storage_lane(lane) != lane => self.stored_identity(scope, storage_lane(lane)),
            None => Ok(None),
        }
    }
    /// Exact stored lane spelling for ledger readers (no normalization).
    pub fn stored_identity(&self, scope: &str, lane: &str) -> Result<Option<Value>> {
        Ok(self.sqlite.query_row("SELECT scope_kind,agent_id,project_id,task_id,role_name FROM continuities WHERE scope_ref=? AND lane_ref=?", params![scope,lane], identity_row).optional()?)
    }

    pub fn create_session(&mut self, scope: &str, lane: &str) -> Result<(Value, bool)> {
        self.create_session_with_event(scope, lane, None, &json!({"created":true}))
    }
    pub fn create_target_session(
        &mut self,
        scope: &str,
        lane: &str,
        intent: Option<&Value>,
        birth_cause: Option<&str>,
    ) -> Result<(Value, bool)> {
        let mut payload = json!({"created":true,"summon":true});
        if let Some(cause) = birth_cause {
            payload["birthCause"] = cause.into();
        }
        self.create_session_with_event(scope, lane, intent, &payload)
    }
    fn create_session_with_event(
        &mut self,
        scope: &str,
        lane: &str,
        intent: Option<&Value>,
        payload: &Value,
    ) -> Result<(Value, bool)> {
        self.create_session_then(scope, lane, intent, payload, |_, _, _| Ok(()))
    }
    /// Create a session, running `then(tx, hostSessionId, now)` inside the
    /// creating transaction (a claim row commits with the session it names).
    pub fn create_session_then(
        &mut self,
        scope: &str,
        lane: &str,
        intent: Option<&Value>,
        payload: &Value,
        then: impl FnOnce(&Connection, &str, &str) -> rusqlite::Result<()>,
    ) -> Result<(Value, bool)> {
        let tx = self
            .sqlite
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT active_host_session_id FROM continuities WHERE scope_ref=? AND lane_ref=?",
                params![scope, lane],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(host) = existing {
            tx.commit()?;
            return Ok((
                self.session(&host)?.context("continuity has no session")?,
                false,
            ));
        }
        let host = format!("hsid-{}", Uuid::new_v4());
        let now = timestamp();
        let identity = derive_identity(scope);
        tx.execute("INSERT INTO sessions(host_session_id,scope_ref,lane_ref,generation,status,created_at,updated_at,last_applied_intent_json) VALUES (?,?,?,1,'active',?,?,?)", params![host,scope,lane,now,now,intent.map(stored_intent)])?;
        tx.execute("INSERT INTO continuities(scope_ref,lane_ref,active_host_session_id,updated_at,scope_kind,agent_id,project_id,task_id,role_name) VALUES (?,?,?,?,?,?,?,?,?)", params![scope,lane,host,now,identity["kind"].as_str(),identity["agentId"].as_str(),identity["projectId"].as_str(),identity["taskId"].as_str(),identity["roleName"].as_str()])?;
        seat_work::initialize_seat(&tx, scope, lane)?;
        append_session_event(
            &tx,
            &json!({"hostSessionId":host,"scopeRef":scope,"laneRef":lane,"generation":1}),
            "session.created",
            payload,
        )?;
        then(&tx, &host, &now)?;
        tx.commit()?;
        Ok((
            self.session(&host)?
                .context("created session disappeared")?,
            true,
        ))
    }

    pub fn live_refs(&self) -> Result<Vec<Value>> {
        let mut stmt=self.sqlite.prepare("SELECT scope_ref,lane_ref,runtime_id,host_session_id FROM runtimes WHERE status IN ('starting','ready','busy','awaiting_input','stopping') AND scope_ref LIKE 'agent:%' ORDER BY scope_ref,lane_ref,runtime_id")?;
        Ok(stmt.query_map([],|r|Ok(json!({"scopeRef":r.get::<_,String>(0)?,"laneRef":r.get::<_,String>(1)?,"runtimeId":r.get::<_,String>(2)?,"hostSessionId":r.get::<_,String>(3)?})))?.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn runtimes(&self) -> Result<Vec<Value>> {
        let mut stmt = self
            .sqlite
            .prepare("SELECT * FROM runtimes ORDER BY created_at, runtime_id")?;
        Ok(stmt
            .query_map([], runtime_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// `runtimes()` narrowed in SQL, in the same order. Hot routes read the
    /// rows they need instead of hydrating every runtime's JSON (T-11919).
    /// Prepared through the instrumented handle so slow-statement telemetry
    /// names this caller (T-12413).
    #[track_caller]
    pub fn runtimes_where(
        &self,
        clause: &str,
        values: impl rusqlite::Params,
    ) -> Result<Vec<Value>> {
        let mut stmt = self.sqlite.prepare(&runtime_records_sql(clause))?;
        Ok(stmt
            .query_map(values, runtime_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// `runtimes_where` without runtime_state_json: the column is never read,
    /// so inventory listings skip the largest field and its JSON parse.
    #[track_caller]
    pub fn runtime_inventory_where(
        &self,
        clause: &str,
        values: impl rusqlite::Params,
    ) -> Result<Vec<Value>> {
        let columns = RUNTIME_COLUMNS
            .iter()
            .map(|(column, _)| match *column {
                "runtime_state_json" => "NULL AS runtime_state_json".to_owned(),
                c => c.to_owned(),
            })
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = self.sqlite.prepare(&format!(
            "SELECT {columns} FROM runtimes WHERE {clause} ORDER BY created_at, runtime_id"
        ))?;
        Ok(stmt
            .query_map(values, runtime_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    #[track_caller]
    pub fn runtime(&self, id: &str) -> Result<Option<Value>> {
        Ok(self.runtimes_where("runtime_id=?", [id])?.pop())
    }
}

fn runtime_records_sql(clause: &str) -> String {
    format!("SELECT * FROM runtimes WHERE {clause} ORDER BY created_at, runtime_id")
}

/// Connection-level runtime reads for projections already inside a transaction.
pub fn runtime_records_where(
    db: &Connection,
    clause: &str,
    values: impl rusqlite::Params,
) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(&runtime_records_sql(clause))?;
    Ok(stmt
        .query_map(values, runtime_row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn append_session_event(
    db: &Connection,
    session: &Value,
    kind: &str,
    payload: &Value,
) -> Result<i64> {
    append_event_at(db, session, kind, payload, &timestamp())
}

fn append_event_at(
    db: &Connection,
    session: &Value,
    kind: &str,
    payload: &Value,
    at: &str,
) -> Result<i64> {
    append_event(
        db,
        &EventWrite {
            ts: at,
            host_session_id: session["hostSessionId"].as_str(),
            scope_ref: session["scopeRef"].as_str(),
            lane_ref: session["laneRef"].as_str(),
            generation: session["generation"].as_i64(),
            category: "session",
            event_kind: kind,
            payload_json: &payload.to_string(),
            ..Default::default()
        },
    )
}

/// Full lifecycle write contract. Absent optional columns retain SQLite's
/// historical NULL/0 defaults. The caller owns the enclosing transaction.
#[derive(Default)]
pub struct EventWrite<'a> {
    pub ts: &'a str,
    pub host_session_id: Option<&'a str>,
    pub scope_ref: Option<&'a str>,
    pub lane_ref: Option<&'a str>,
    pub generation: Option<i64>,
    pub runtime_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub launch_id: Option<&'a str>,
    pub app_id: Option<&'a str>,
    pub app_session_key: Option<&'a str>,
    pub category: &'a str,
    pub event_kind: &'a str,
    pub transport: Option<&'a str>,
    pub error_code: Option<&'a str>,
    pub replayed: bool,
    pub evidence_origin: Option<&'a str>,
    pub source_ref: Option<&'a str>,
    pub origin_seq: Option<i64>,
    pub payload_json: &'a str,
}

/// Payload input for [`counts_as_activity`], so `append_event` avoids JSON
/// parsing for event kinds whose activity depends only on the kind.
pub enum EventPayload<'a> {
    Value(&'a Value),
    Raw(&'a str),
}

impl<'a> From<&'a Value> for EventPayload<'a> {
    fn from(value: &'a Value) -> Self {
        Self::Value(value)
    }
}

impl<'a> From<&'a str> for EventPayload<'a> {
    fn from(raw: &'a str) -> Self {
        Self::Raw(raw)
    }
}

impl<'a> EventPayload<'a> {
    fn parse(self) -> Option<std::borrow::Cow<'a, Value>> {
        match self {
            Self::Value(v) => Some(std::borrow::Cow::Borrowed(v)),
            Self::Raw(s) => serde_json::from_str(s).ok().map(std::borrow::Cow::Owned),
        }
    }
}

/// Does a lifecycle event count as seat activity?
///
/// Recovered history (`evidence_origin.is_some()`) never counts. Otherwise
/// every event counts except `session.continuation_changed`, attach/detach,
/// address release, seat-monitor events, annotation deletes, refused
/// admissions, and repeated milestones.
pub fn counts_as_activity<'a>(
    event_kind: &str,
    evidence_origin: Option<&str>,
    payload: impl Into<EventPayload<'a>>,
) -> bool {
    if evidence_origin.is_some() {
        return false;
    }
    match event_kind {
        "session.continuation_changed"
        | "session.changed"
        | "session.archived"
        | "runtime.detached"
        | "runtime.attached"
        | "participant.address_released"
        | "broker.seat.transition"
        | "broker.seat.stalled" => false,
        "session.annotation.changed" => {
            payload
                .into()
                .parse()
                .as_deref()
                .and_then(|v| v.get("op"))
                .and_then(Value::as_str)
                != Some("delete")
        }
        "submission.admission" => {
            payload
                .into()
                .parse()
                .as_deref()
                .and_then(|v| v.get("outcome"))
                .and_then(Value::as_str)
                != Some("refused")
        }
        "broker.submission.milestone" => payload
            .into()
            .parse()
            .as_deref()
            .and_then(|v| v.get("repeated"))
            .is_none_or(Value::is_null),
        _ => true,
    }
}

/// Does a lifecycle event count as a turn event?
///
/// Recovered history never counts. Otherwise every `turn.*` event except
/// `turn.zombied` counts.
pub fn counts_as_turn(event_kind: &str, evidence_origin: Option<&str>) -> bool {
    evidence_origin.is_none() && event_kind.starts_with("turn.") && event_kind != "turn.zombied"
}

pub fn append_event(db: &Connection, e: &EventWrite<'_>) -> Result<i64> {
    let seq: i64 = db
        .prepare_cached(
            "UPDATE event_stream_cursor SET next_seq=next_seq+1 WHERE id=1 RETURNING next_seq-1",
        )?
        .query_row([], |r| r.get(0))?;
    db.prepare_cached("INSERT INTO hrc_events(stream_seq,ts,host_session_id,scope_ref,lane_ref,generation,runtime_id,run_id,launch_id,app_id,app_session_key,category,event_kind,transport,error_code,replayed,evidence_origin,source_ref,origin_seq,payload_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?
        .execute(params![seq,e.ts,e.host_session_id,e.scope_ref,e.lane_ref,e.generation,e.runtime_id,e.run_id,e.launch_id,e.app_id,e.app_session_key,e.category,e.event_kind,e.transport,e.error_code,e.replayed,e.evidence_origin,e.source_ref,e.origin_seq,e.payload_json])?;
    let rowid = db.last_insert_rowid();
    if let (Some(host), Some(generation)) = (e.host_session_id, e.generation)
        && counts_as_activity(e.event_kind, e.evidence_origin, e.payload_json)
    {
        db.prepare_cached(
            "UPDATE session_index SET last_activity_at = ?1 WHERE host_session_id = ?2 AND generation = ?3 AND last_activity_at < ?1",
        )?
        .execute(params![e.ts, host, generation])?;
    }
    Ok(rowid)
}

pub fn identity_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut result = json!({"kind":row.get::<_,String>("scope_kind")?,"agentId":row.get::<_,String>("agent_id")?});
    for (col, key) in [
        ("project_id", "projectId"),
        ("task_id", "taskId"),
        ("role_name", "roleName"),
    ] {
        if let Some(v) = row.get::<_, Option<String>>(col)? {
            result[key] = v.into();
        }
    }
    Ok(result)
}
/// Select a consumer's keys in its wire order without re-reading the row.
pub fn select_keys(value: &Value, keys: &[&str]) -> Value {
    keys.iter()
        .filter_map(|key| value.get(*key).map(|v| ((*key).into(), v.clone())))
        .collect::<Map<_, _>>()
        .into()
}

fn fields(
    row: &rusqlite::Row<'_>,
    required: &[(&str, &str)],
    optional: &[(&str, &str)],
    json_fields: &[(&str, &str)],
) -> rusqlite::Result<Value> {
    let columns = required
        .iter()
        .chain(optional)
        .chain(json_fields)
        .copied()
        .chain(std::iter::once(("generation", "generation")))
        .collect::<Vec<_>>();
    record_row(row, &columns)
}

/// Ordered ledger records. Schema-required text columns are non-NULL; optional
/// columns are omitted. JSON decoding and scalar exceptions are shared here.
pub(crate) fn record_row(
    row: &rusqlite::Row<'_>,
    columns: &[(&str, &str)],
) -> rusqlite::Result<Value> {
    let mut out = Map::new();
    for &(column, key) in columns {
        let value = match key {
            "generation" | "hrcSeq" | "streamSeq" | "id" | "seq" => {
                row.get::<_, i64>(column)?.into()
            }
            "originSeq" | "harnessGeneration" | "turnAttempt" | "hrcEventSeq" => {
                let Some(value) = row.get::<_, Option<i64>>(column)? else {
                    continue;
                };
                value.into()
            }
            "supportsInflightInput" | "replayed" => (row.get::<_, i64>(column)? != 0).into(),
            "statusChangedAt" => row
                .get::<_, Option<String>>(column)?
                .unwrap_or_else(|| "unknown".into())
                .into(),
            _ => {
                let Some(text) = row.get::<_, Option<String>>(column)? else {
                    continue;
                };
                if column == "evidence_origin" && text != "retained" {
                    continue;
                }
                if matches!(
                    key,
                    "tmuxJson"
                        | "runtimeStateJson"
                        | "execution"
                        | "presentation"
                        | "continuation"
                        | "lastAppliedIntentJson"
                ) {
                    serde_json::from_str(&text).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            row.as_ref().column_index(column).unwrap_or(0),
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?
                } else {
                    text.into()
                }
            }
        };
        out.insert(key.into(), value);
    }
    Ok(out.into())
}

pub fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut result = record_row(
        row,
        &[
            ("host_session_id", "hostSessionId"),
            ("scope_ref", "scopeRef"),
            ("lane_ref", "laneRef"),
            ("generation", "generation"),
            ("status", "status"),
            ("prior_host_session_id", "priorHostSessionId"),
            ("created_at", "createdAt"),
            ("updated_at", "updatedAt"),
            ("last_applied_intent_json", "lastAppliedIntentJson"),
            ("continuation_json", "continuation"),
        ],
    )?;
    result["laneRef"] = canonical_lane(result["laneRef"].as_str().unwrap_or_default()).into();
    Ok(result)
}

/// Runtime row wire mapping, column order of the runtimes table.
pub const RUNTIME_COLUMNS: &[(&str, &str)] = &[
    ("runtime_id", "runtimeId"),
    ("host_session_id", "hostSessionId"),
    ("scope_ref", "scopeRef"),
    ("lane_ref", "laneRef"),
    ("generation", "generation"),
    ("transport", "transport"),
    ("harness", "harness"),
    ("provider", "provider"),
    ("status", "status"),
    ("status_changed_at", "statusChangedAt"),
    ("tmux_json", "tmuxJson"),
    ("supports_inflight_input", "supportsInflightInput"),
    ("active_run_id", "activeRunId"),
    ("last_activity_at", "lastActivityAt"),
    ("controller_kind", "controllerKind"),
    ("active_operation_id", "activeOperationId"),
    ("active_invocation_id", "activeInvocationId"),
    ("plan_hash", "planHash"),
    ("selected_profile_hash", "selectedProfileHash"),
    ("runtime_state_json", "runtimeStateJson"),
    ("lifecycle_terminal_reason", "lifecycleTerminalReason"),
    ("presentation_json", "presentation"),
    ("created_at", "createdAt"),
    ("updated_at", "updatedAt"),
    ("execution_json", "execution"),
];

pub fn runtime_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    record_row(row, RUNTIME_COLUMNS)
}

pub fn derive_identity(scope: &str) -> Value {
    hrc_common::scope::legacy_derive_identity(scope)
}

#[cfg(test)]
mod scope_compatibility {
    #[test]
    fn identity_retains_legacy_token_acceptance() {
        assert_eq!(
            super::derive_identity("agent:a:project:"),
            serde_json::json!({"kind":"project","agentId":"a","projectId":""})
        );
        assert_eq!(
            super::derive_identity("agent:a:project:p:task:bad token"),
            serde_json::json!({"kind":"project-task","agentId":"a","projectId":"p","taskId":"bad token"})
        );
        assert_eq!(
            super::derive_identity("agent:a:extra"),
            serde_json::json!({"kind":"unparsed","agentId":"agent:a:extra"})
        );
    }
}

#[cfg(test)]
mod event_classification_tests {
    use super::*;

    mod fixture {
        use crate as hrc_store;
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/test_support.rs"));
    }

    #[test]
    fn activity_and_turn_rules_match_contract() {
        for kind in [
            "session.continuation_changed",
            "runtime.detached",
            "runtime.attached",
            "participant.address_released",
            "broker.seat.transition",
            "broker.seat.stalled",
        ] {
            assert!(!counts_as_activity(kind, None, "{}"), "{kind}");
            assert!(!counts_as_turn(kind, None), "{kind}");
        }
        assert!(!counts_as_activity(
            "session.annotation.changed",
            None,
            r#"{"op":"delete"}"#
        ));
        assert!(counts_as_activity(
            "session.annotation.changed",
            None,
            r#"{"op":"put"}"#
        ));
        assert!(!counts_as_activity(
            "submission.admission",
            None,
            r#"{"outcome":"refused"}"#
        ));
        assert!(counts_as_activity(
            "submission.admission",
            None,
            r#"{"outcome":"routed"}"#
        ));
        assert!(!counts_as_activity(
            "broker.submission.milestone",
            None,
            r#"{"repeated":true}"#
        ));
        assert!(!counts_as_activity(
            "broker.submission.milestone",
            None,
            r#"{"repeated":false}"#
        ));
        assert!(counts_as_activity(
            "broker.submission.milestone",
            None,
            r#"{"repeated":null}"#
        ));
        assert!(counts_as_activity(
            "broker.submission.milestone",
            None,
            "{}"
        ));

        assert!(counts_as_activity("turn.completed", None, "{}"));
        assert!(counts_as_turn("turn.completed", None));
        assert!(counts_as_activity("turn.reaped", None, "{}"));
        assert!(counts_as_turn("turn.reaped", None));
        assert!(counts_as_activity("turn.zombied", None, "{}"));
        assert!(!counts_as_turn("turn.zombied", None));
        assert!(counts_as_activity("submission.settled", None, "{}"));
        assert!(!counts_as_turn("submission.settled", None));
        assert!(!counts_as_activity(
            "session.changed",
            None,
            r#"{"cause":"runtime_stopping"}"#
        ));
        assert!(!counts_as_activity(
            "session.archived",
            None,
            r#"{"reason":"idle_retention_sweep"}"#
        ));

        // Recovered history counts as neither activity nor turn.
        assert!(!counts_as_activity(
            "turn.completed",
            Some("retained"),
            "{}"
        ));
        assert!(!counts_as_turn("turn.completed", Some("retained")));
        assert!(!counts_as_activity(
            "session.created",
            Some("retained"),
            "{}"
        ));
    }

    #[test]
    fn trigger_is_dropped_and_append_event_updates_last_activity_and_event_row_carries_flags() {
        let (_scratch, mut db) = fixture::ScratchStore::new().unwrap();
        let trigger_count: i64 = db
            .sqlite
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name='session_index_hrc_event_insert'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trigger_count, 0, "migration 0151 must drop the trigger");

        let (session, created) = db
            .create_session("agent:neon:project:hrc-runtime:task:T-18579", "main")
            .unwrap();
        assert!(created);
        let host = session["hostSessionId"].as_str().unwrap().to_owned();
        let read_activity = |store: &Store| -> String {
            store
                .sqlite
                .query_row(
                    "SELECT last_activity_at FROM session_index WHERE host_session_id=?",
                    [&host],
                    |r| r.get(0),
                )
                .unwrap()
        };

        let push =
            |store: &mut Store, ts: &str, kind: &str, payload: &str, origin: Option<&str>| {
                let tx = store.sqlite.transaction().unwrap();
                let seq = append_event(
                    &tx,
                    &EventWrite {
                        ts,
                        host_session_id: Some(&host),
                        scope_ref: Some("agent:neon:project:hrc-runtime:task:T-18579"),
                        lane_ref: Some("main"),
                        generation: Some(1),
                        category: "turn",
                        event_kind: kind,
                        evidence_origin: origin,
                        payload_json: payload,
                        ..Default::default()
                    },
                )
                .unwrap();
                tx.commit().unwrap();
                seq
            };

        let s1 = push(
            &mut db,
            "2099-01-01T00:00:01.000Z",
            "turn.completed",
            "{}",
            None,
        );
        assert_eq!(read_activity(&db), "2099-01-01T00:00:01.000Z");

        // Non-activity and recovered events must not advance last_activity_at.
        let s2 = push(
            &mut db,
            "2099-01-01T00:00:02.000Z",
            "runtime.detached",
            "{}",
            None,
        );
        let s3 = push(
            &mut db,
            "2099-01-01T00:00:03.000Z",
            "session.annotation.changed",
            r#"{"op":"delete"}"#,
            None,
        );
        let s4 = push(
            &mut db,
            "2099-01-01T00:00:04.000Z",
            "submission.admission",
            r#"{"outcome":"refused"}"#,
            None,
        );
        let s5 = push(
            &mut db,
            "2099-01-01T00:00:05.000Z",
            "broker.submission.milestone",
            r#"{"repeated":true}"#,
            None,
        );
        let s6 = push(
            &mut db,
            "2099-01-01T00:00:06.000Z",
            "turn.completed",
            "{}",
            Some("retained"),
        );
        let s_cont = push(
            &mut db,
            "2099-01-01T00:00:06.500Z",
            "session.continuation_changed",
            r#"{"hasResumableContinuation":false}"#,
            None,
        );
        assert_eq!(read_activity(&db), "2099-01-01T00:00:01.000Z");

        // Older activity event must not move last_activity_at backward.
        let _ = push(
            &mut db,
            "2098-01-01T00:00:00.000Z",
            "turn.started",
            "{}",
            None,
        );
        assert_eq!(read_activity(&db), "2099-01-01T00:00:01.000Z");

        // Newer activity event advances it.
        let s7 = push(
            &mut db,
            "2099-01-01T00:00:07.000Z",
            "turn.zombied",
            "{}",
            None,
        );
        assert_eq!(read_activity(&db), "2099-01-01T00:00:07.000Z");

        let rows = db
            .event_history(
                &std::collections::HashMap::new(),
                s1,
                None,
                None,
                false,
                false,
            )
            .unwrap();
        let by_seq = |seq: i64| rows.iter().find(|r| r["hrcSeq"] == seq).unwrap();
        assert_eq!(
            (
                by_seq(s1)["countsAsActivity"].as_bool(),
                by_seq(s1)["countsAsTurn"].as_bool()
            ),
            (Some(true), Some(true))
        );
        for seq in [s2, s3, s4, s5, s6, s_cont] {
            assert_eq!(
                (
                    by_seq(seq)["countsAsActivity"].as_bool(),
                    by_seq(seq)["countsAsTurn"].as_bool()
                ),
                (Some(false), Some(false)),
                "seq {seq}: {}",
                by_seq(seq)
            );
        }
        assert_eq!(
            (
                by_seq(s7)["countsAsActivity"].as_bool(),
                by_seq(s7)["countsAsTurn"].as_bool()
            ),
            (Some(true), Some(false))
        );
    }
}
