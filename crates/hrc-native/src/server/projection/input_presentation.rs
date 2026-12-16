//! Read-only input presentation for a bounded exact-session lifecycle snapshot.
use super::{ApiError, events};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) const GAP_REASON: &str = "input_presentation_incomplete";

pub(super) fn requested(query: &HashMap<String, String>) -> Result<bool, ApiError> {
    let Some(version) = query.get("inputPresentation") else {
        return Ok(false);
    };
    if version != "v1" {
        return Err(invalid("inputPresentation"));
    }
    let scope = events::required(query, "scopeRef")?;
    if hrc_common::scope::canonical_scope_ref(scope).as_deref() != Some(scope)
        || query["scopeRef"] != scope
    {
        return Err(invalid("scopeRef"));
    }
    let lane = events::required(query, "laneRef")?;
    let lane_ref = hrc_common::scope::lane_ref_from_id(hrc_store::storage_lane(lane));
    if hrc_common::scope::normalize_lane_ref(Some(&lane_ref)).is_err() || query["laneRef"] != lane {
        return Err(invalid("laneRef"));
    }
    let host = events::required(query, "hostSessionId")?;
    if query["hostSessionId"] != host {
        return Err(invalid("hostSessionId"));
    }
    events::integer(query, "generation", 1)?;
    Ok(true)
}

pub(super) fn storage_selector(query: &mut HashMap<String, String>) {
    if let Some(lane) = query.get_mut("laneRef") {
        *lane = hrc_store::storage_lane(lane).to_owned();
    }
}

fn invalid(field: &str) -> ApiError {
    ApiError::bad(
        format!("invalid {field} for the exact input presentation view"),
        Some(json!({"field":field})),
    )
}

pub(super) fn coverage(complete: bool) -> Value {
    json!({"version":"v1","coverage":if complete { "complete" } else { "partial" }})
}

struct Run {
    runtime: String,
    invocation: String,
    driver: String,
    transport: String,
    input: Option<String>,
    launch: bool,
    origin_actor: Option<String>,
    origin_kind: Option<String>,
    key: Option<String>,
}

impl Run {
    fn for_event(db: &Connection, event: &Value, run: &str) -> Result<Option<Self>> {
        let Some(runtime) = event["runtimeId"].as_str() else {
            return Ok(None);
        };
        Ok(db.query_row(
            "SELECT r.runtime_id,r.invocation_id,b.broker_driver,r.minted_submission_id,
                    r.origin_actor,r.origin_kind,r.dispatch_idempotency_key,r.transport,
                    COALESCE(json_extract(r.correlation_json,'$.kind')='launch_carried_invoke_turn',0)
             FROM runs r JOIN broker_invocations b USING(invocation_id)
             JOIN runtime_operations o ON o.operation_id=b.operation_id
             WHERE r.run_id=? AND r.runtime_id=? AND r.host_session_id=? AND r.generation=?
               AND r.scope_ref=? AND r.lane_ref=? AND r.operation_id=b.operation_id
               AND o.runtime_id=r.runtime_id AND b.runtime_id=r.runtime_id
               AND o.host_session_id=r.host_session_id AND o.generation=r.generation
               AND r.execution_format='format1' AND b.execution_format='format1'",
            params![run,runtime,event["hostSessionId"].as_str(),event["generation"].as_i64(),
                event["scopeRef"].as_str(),hrc_store::storage_lane(event["laneRef"].as_str().unwrap_or(""))],
            |row| Ok(Self {
                runtime: row.get(0)?, invocation: row.get(1)?, driver: row.get(2)?,
                input: row.get(3)?, origin_actor: row.get(4)?, origin_kind: row.get(5)?,
                key: row.get(6)?, transport: row.get(7)?, launch: row.get(8)?,
            }),
        ).optional()?)
    }

    fn claude(&self) -> bool {
        matches!(
            self.driver.as_str(),
            "claude-code-hrcpty" | "claude-code-tmux"
        )
    }

    fn key_class(&self) -> Option<&'static str> {
        self.key.as_deref().map(|key| {
            if key.starts_with("mobile-input:") {
                "mobile-input"
            } else if key.len() == 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                "hex64"
            } else {
                "other"
            }
        })
    }

    fn context(&self, sidecar: &mut Value) {
        for (key, value) in [
            ("originActor", self.origin_actor.as_deref()),
            ("originKind", self.origin_kind.as_deref()),
            ("dispatchKeyClass", self.key_class()),
        ] {
            if let Some(value) = value {
                sidecar[key] = value.into();
            }
        }
    }

    fn input(&self) -> Option<&str> {
        self.input
            .as_deref()
            .filter(|_| self.transport != "tmux" && self.key_class() != Some("mobile-input"))
    }

    fn startup_text(
        &self,
        store: &hrc_store::Store,
        run_id: &str,
        before_raw: i64,
    ) -> Result<Option<String>> {
        let db = &store.sqlite;
        if !self.launch {
            return Ok(None);
        }
        let args: Option<String> = db
            .query_row(
                "SELECT json_extract(b.spec_projection_json,'$.process.args')
             FROM broker_invocations b JOIN runtime_operations o USING(operation_id)
             WHERE b.invocation_id=? AND b.runtime_id=?
               AND json_extract(o.route_decision_json,'$.launchCarriedPrompt.mode')='append-to-priming'
               AND json_extract(b.spec_projection_json,'$.harness.frontend')='claude-code'
               AND json_extract(b.spec_projection_json,'$.harness.provider')='anthropic'
               AND json_extract(b.spec_projection_json,'$.driver.kind')=b.broker_driver
               AND json_type(b.start_request_projection_json,'$.initialInput') IS NULL",
                params![self.invocation, self.runtime],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(mut frozen_slot) = args.as_deref().and_then(positional_slot) else {
            return Ok(None);
        };
        if !frozen_slot.is_string()
            && (!frozen_slot["bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes <= 64 * 1024)
                || store.resolve_payloads(&mut frozen_slot).is_err())
        {
            return Ok(None);
        }
        let frozen = frozen_slot.as_str().map(str::to_owned);
        let observed: Option<String> = db.query_row(
            "SELECT json_extract(broker_event_json,'$.args') FROM broker_invocation_events
             INDEXED BY idx_broker_invocation_events_invocation_type_seq
             WHERE invocation_id=? AND runtime_id=? AND run_id=? AND type='invocation.started'
               AND id<? AND projection_status='applied' AND evidence_origin IS NULL AND source_ref IS NULL
             ORDER BY id LIMIT 1",
            params![self.invocation,self.runtime,run_id,before_raw], |row| row.get(0),
        ).optional()?.flatten();
        let observed_slot = observed.as_deref().and_then(positional_slot);
        Ok(frozen.filter(|text| {
            !text.is_empty()
                && observed_slot.as_ref().and_then(Value::as_str) == Some(text)
                && crate::server::projection::events::user_prompt_payload(text)
                    .get("truncated")
                    .is_none()
        }))
    }
}

fn positional_slot(encoded: &str) -> Option<Value> {
    let mut args = serde_json::from_str::<Vec<Value>>(encoded).ok()?;
    let [prefix @ .., sep, _] = args.as_slice() else {
        return None;
    };
    if sep != "--" || prefix.iter().any(|arg| arg == "--") {
        return None;
    }
    args.pop()
}

struct Raw {
    id: i64,
    seq: i64,
    kind: String,
    run: Option<String>,
    payload: Value,
    envelope: Value,
    applied: bool,
    generation: Option<i64>,
    attempt: Option<i64>,
}

impl Raw {
    fn turn(&self) -> Option<&str> {
        self.envelope["turnId"]
            .as_str()
            .or_else(|| self.payload["turnId"].as_str())
    }

    fn input(&self) -> Option<&str> {
        self.envelope["inputId"]
            .as_str()
            .or_else(|| self.payload["inputId"].as_str())
    }

    fn submission(&self) -> Option<&str> {
        self.payload["submissionId"].as_str()
    }

    fn same_turn(&self, other: &Self) -> bool {
        self.turn().is_some()
            && self.turn() == other.turn()
            && self.generation == other.generation
            && self.attempt == other.attempt
    }

    fn proof(&self) -> Value {
        json!({"eventKind":self.kind,"seq":self.seq})
    }
}

// These expressions agree with the typed raw-ledger indexes. Exact lookups
// return only the candidate input or carrier turn, not the invocation transcript.
const TURN_COORD: &str = "COALESCE(
  CASE WHEN json_valid(broker_envelope_json) THEN
    CASE WHEN json_type(broker_envelope_json, '$.turnId') = 'text'
      THEN json_extract(broker_envelope_json, '$.turnId') END END,
  CASE WHEN json_valid(broker_event_json) THEN
    CASE WHEN json_type(broker_event_json, '$.turnId') = 'text'
      THEN json_extract(broker_event_json, '$.turnId') END END)";
const RAW_INPUT: &str =
    "CASE WHEN json_valid(broker_event_json) THEN json_extract(broker_event_json,'$.inputId') END";
const RAW_SUBMISSION: &str = "CASE WHEN json_valid(broker_event_json) THEN json_extract(broker_event_json,'$.submissionId') END";

enum Coordinate<'a> {
    First,
    FirstForRun(&'a str),
    Turn(&'a str),
    Input(&'a str),
    Submission(&'a str),
}

fn raw(db: &Connection, run: &Run, kinds: &str, coordinate: Coordinate<'_>) -> Result<Vec<Raw>> {
    let (predicate, key, limit) = match coordinate {
        Coordinate::First => ("?3 IS NULL".to_owned(), None, " LIMIT 1"),
        Coordinate::FirstForRun(run) => ("run_id=?3".to_owned(), Some(run), " LIMIT 1"),
        Coordinate::Turn(turn) => (format!("{TURN_COORD}=?3"), Some(turn), ""),
        Coordinate::Input(input) => (
            format!(
                "{RAW_INPUT}=?3 OR {RAW_SUBMISSION}=?3 OR json_extract(broker_envelope_json,'$.inputId')=?3"
            ),
            Some(input),
            "",
        ),
        Coordinate::Submission(submission) => {
            (format!("{RAW_SUBMISSION}=?3"), Some(submission), " LIMIT 1")
        }
    };
    // Left to choose, SQLite avoids the sort by walking the type index in id
    // order: every older session's events of that type, seconds when cold. A
    // turn lookup already seeks idx_broker_invocation_events_turn_id.
    let index = match coordinate {
        Coordinate::Turn(_) => "",
        _ => "INDEXED BY idx_broker_invocation_events_invocation_type_seq",
    };
    let mut stmt = db.prepare_cached(&format!(
        "SELECT id,seq,type,run_id,broker_event_json,broker_envelope_json,
                projection_status='applied' AND evidence_origin IS NULL AND source_ref IS NULL,
                harness_generation,turn_attempt
         FROM broker_invocation_events {index}
         WHERE invocation_id=?1 AND runtime_id=?2 AND type IN ({kinds}) AND ({predicate})
         ORDER BY id{limit}"
    ))?;
    let rows = stmt.query_map(params![run.invocation, run.runtime, key], |row| {
        let parse = |index| -> rusqlite::Result<Value> {
            let value: Option<String> = row.get(index)?;
            Ok(value
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default())
        };
        Ok(Raw {
            id: row.get(0)?,
            seq: row.get(1)?,
            kind: row.get(2)?,
            run: row.get(3)?,
            payload: parse(4)?,
            envelope: parse(5)?,
            applied: row.get(6)?,
            generation: row.get(7)?,
            attempt: row.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn seq(event: &Value) -> i64 {
    event["hrcSeq"].as_i64().unwrap_or_default()
}

fn first_prompt(db: &Connection, event: &Value, run_id: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT hrc_seq,payload_json FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
         WHERE run_id=? AND event_kind='turn.user_prompt' AND hrc_seq<=?
           AND runtime_id=? AND host_session_id=? AND generation=?
           AND source_ref IS NULL AND evidence_origin IS NULL
         ORDER BY hrc_seq LIMIT 1",
            params![
                run_id,
                seq(event),
                event["runtimeId"].as_str(),
                event["hostSessionId"].as_str(),
                event["generation"].as_i64()
            ],
            |row| {
                let payload: String = row.get(1)?;
                Ok(json!({"hrcSeq":row.get::<_, i64>(0)?,"runId":run_id,
                "payload":serde_json::from_str::<Value>(&payload).unwrap_or_default()}))
            },
        )
        .optional()?)
}

fn first_prompt_is_current(db: &Connection, event: &Value, run: &str) -> Result<bool> {
    Ok(first_prompt(db, event, run)?.is_some_and(|source| source["hrcSeq"] == seq(event)))
}

fn text_prompt(payload: &Value) -> bool {
    payload["message"]["role"] == "user"
        && payload["message"]["content"].is_string()
        && payload.get("truncated").is_none()
}

fn started_before(db: &Connection, event: &Value, run: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
         WHERE run_id=? AND event_kind='turn.started' AND hrc_seq<?
           AND runtime_id=? AND host_session_id=? AND generation=?
           AND source_ref IS NULL AND evidence_origin IS NULL)",
        params![
            run,
            seq(event),
            event["runtimeId"].as_str(),
            event["hostSessionId"].as_str(),
            event["generation"].as_i64()
        ],
        |row| row.get(0),
    )?)
}

fn terminal_before(db: &Connection, event: &Value, run: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq WHERE run_id=?
         AND event_kind IN ('turn.completed','turn.failed','turn.interrupted') AND hrc_seq<?)",
        params![run,seq(event)], |row| row.get(0),
    )?)
}

fn startup_echo(
    store: &hrc_store::Store,
    event: &Value,
    run_id: &str,
    run: &Run,
) -> Result<Option<Value>> {
    let db = &store.sqlite;
    if !started_before(db, event, run_id)? {
        return Ok(None);
    }
    // Launch admission writes no user prompt. Its first native conversation
    // row and raw event commit together. An earlier competing source blocks
    // the association even if a later raw row happens to have matching text.
    let starts = raw(db, run, "'turn.started'", Coordinate::First)?;
    let echoes = raw(db, run, "'user.message'", Coordinate::FirstForRun(run_id))?;
    let Some((first, echo)) = starts.first().zip(echoes.first()) else {
        return Ok(None);
    };
    let Some(text) = run.startup_text(store, run_id, echo.id)? else {
        return Ok(None);
    };
    Ok((first.applied
        && first.run.as_deref() == Some(run_id)
        && first.input().is_none()
        && echo.applied
        && echo.input().is_none()
        && first.id < echo.id
        && first.same_turn(echo)
        && echo.payload["content"] == text
        && event["payload"] == crate::server::projection::events::user_prompt_payload(&text))
    .then(|| json!({"kind":"startup_echo","runId":run_id,"invocationId":run.invocation})))
}

fn milestone_count(
    db: &Connection,
    event: &Value,
    run_id: &str,
    run: &Run,
    submission: &str,
    label: &str,
) -> Result<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
         WHERE run_id=? AND event_kind='broker.submission.milestone' AND hrc_seq<=?
           AND runtime_id=? AND host_session_id=? AND generation=?
           AND source_ref IS NULL AND evidence_origin IS NULL
           AND json_extract(payload_json,'$.invocationId')=?
           AND json_extract(payload_json,'$.submissionId')=? AND json_extract(payload_json,'$.milestone')=?",
        params![run_id,seq(event),run.runtime,event["hostSessionId"].as_str(),
            event["generation"].as_i64(),run.invocation,submission,label],
        |row| row.get(0),
    )?)
}

fn startup(
    store: &hrc_store::Store,
    event: &Value,
    run_id: &str,
    run: &Run,
    submission: &str,
) -> Result<Decoration> {
    let db = &store.sqlite;
    if !started_before(db, event, run_id)?
        || milestone_count(db, event, run_id, run, submission, "turn_started")? != 1
    {
        return Ok(Decoration::Incomplete);
    }
    let starts = raw(db, run, "'turn.started'", Coordinate::First)?;
    let executions = raw(
        db,
        run,
        "'submission.executed'",
        Coordinate::Submission(submission),
    )?;
    let Some((first, proof)) = starts.first().zip(executions.first()) else {
        return Ok(Decoration::Incomplete);
    };
    if !proof.applied || proof.input().is_some() || proof.run.as_deref() != Some(run_id) {
        return Ok(Decoration::Incomplete);
    }
    if !first.same_turn(proof) {
        let Some(turn) = proof.turn() else {
            return Ok(Decoration::Incomplete);
        };
        let history = raw(db, run, TURN_BOUNDARIES, Coordinate::Turn(turn))?;
        if let Some(start) = open_start(&history, proof)
            && native_execution(start, proof)
            && launch_ended_before(db, run, run_id, first, start)?
        {
            return Ok(Decoration::Plain);
        }
        return Ok(Decoration::Incomplete);
    }
    let Some(text) = run.startup_text(store, run_id, first.id)? else {
        return Ok(Decoration::Incomplete);
    };
    Ok((first.applied && first.input().is_none() && first.run.as_deref() == Some(run_id)
        && first.id < proof.id)
        .then(|| json!({"kind":"startup","invocationId":run.invocation,"runId":run_id,
            "carrierRunId":run_id,"submissionId":submission,"turnId":proof.turn(),"text":text,"proof":proof.proof()}))
        .into())
}

fn execution_sidecar(
    event_kind: &str,
    run_id: &str,
    run: &Run,
    input: &str,
    carrier: &str,
    source: Value,
    proof: &Raw,
) -> Value {
    let mut result = json!({"kind":event_kind,"invocationId":run.invocation,"runId":run_id,
        "inputId":input,"turnId":proof.turn(),"carrierRunId":carrier,"source":source,"proof":proof.proof()});
    run.context(&mut result);
    result
}

fn duplicate_origin(
    db: &Connection,
    event: &Value,
    run_id: &str,
    run: &Run,
    input: &str,
) -> Result<bool> {
    let turn = event["payload"]["turnId"].as_str();
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM hrc_events INDEXED BY idx_hrc_events_run_kind_seq
         WHERE run_id=? AND event_kind='broker.turn.origin' AND hrc_seq<?
           AND runtime_id=? AND host_session_id=? AND generation=?
           AND source_ref IS NULL AND evidence_origin IS NULL
           AND json_extract(payload_json,'$.inputId')=? AND json_extract(payload_json,'$.turnId')=?)",
        params![run_id,seq(event),run.runtime,event["hostSessionId"].as_str(),event["generation"].as_i64(),input,turn],
        |row| row.get(0),
    )?)
}

fn executed(
    db: &Connection,
    event: &Value,
    run_id: &str,
    run: &Run,
    input: &str,
) -> Result<Option<Value>> {
    let Some(turn) = event["payload"]["turnId"].as_str() else {
        return Ok(None);
    };
    if !started_before(db, event, run_id)? {
        return Ok(None);
    }
    let rows = raw(db, run, "'turn.started'", Coordinate::Turn(turn))?;
    let Some(proof) = rows
        .iter()
        .find(|row| row.run.as_deref() == Some(run_id) && row.input() == Some(input))
    else {
        return Ok(None);
    };
    let Some(source) =
        first_prompt(db, event, run_id)?.filter(|source| text_prompt(&source["payload"]))
    else {
        return Ok(None);
    };
    Ok((proof.applied && proof.turn().is_some())
        .then(|| execution_sidecar("executed", run_id, run, input, run_id, source, proof)))
}

fn absorption_index<'a>(rows: &'a [Raw], input: &str) -> Option<(i64, &'a Raw)> {
    let matching = rows.iter().filter(|row| match row.kind.as_str() {
        "input.accepted" => row.input() == Some(input),
        "submission.absorbed" => row.submission() == Some(input),
        _ => false,
    });
    for (index, row) in matching.enumerate() {
        if row.kind == "submission.absorbed" {
            return Some(((index + 1) as i64, row));
        }
    }
    None
}

const TURN_BOUNDARIES: &str = "'turn.started','turn.completed','turn.failed','turn.interrupted'";

fn open_start<'a>(history: &'a [Raw], proof: &Raw) -> Option<&'a Raw> {
    history
        .iter()
        .rev()
        .find(|row| {
            row.id < proof.id
                && row.same_turn(proof)
                && matches!(
                    row.kind.as_str(),
                    "turn.started" | "turn.completed" | "turn.failed" | "turn.interrupted"
                )
        })
        .filter(|row| row.kind == "turn.started" && row.applied && row.seq < proof.seq)
}

fn native_execution(start: &Raw, execution: &Raw) -> bool {
    let provenance = &start.envelope["provenance"];
    start.run.is_none()
        && start.input().is_none()
        && start.payload["source"] == "hook-observed"
        && provenance["rawRecordId"].as_str().is_some()
        && execution.kind == "submission.executed"
        && execution.applied
        && execution.input().is_none()
        && execution.submission().is_some()
        && start.id < execution.id
        && start.seq < execution.seq
        && execution.same_turn(start)
        && execution.envelope["provenance"] == *provenance
}

fn launch_ended_before(
    db: &Connection,
    launch: &Run,
    launch_id: &str,
    first: &Raw,
    native: &Raw,
) -> Result<bool> {
    let Some(turn) = first.turn() else {
        return Ok(false);
    };
    if !first.applied
        || first.input().is_some()
        || first.run.as_deref() != Some(launch_id)
        || native.turn() == Some(turn)
    {
        return Ok(false);
    }
    let ends = raw(
        db,
        launch,
        "'turn.completed','turn.failed','turn.interrupted'",
        Coordinate::Turn(turn),
    )?;
    Ok(ends.iter().any(|end| {
        end.applied
            && end.run.as_deref() == Some(launch_id)
            && first.same_turn(end)
            && first.id < end.id
            && end.id < native.id
            && first.seq < end.seq
            && end.seq < native.seq
    }))
}

fn native_carrier(
    db: &Connection,
    event: &Value,
    run: &Run,
    start: &Raw,
    absorption: &Raw,
    history: &[Raw],
) -> Result<bool> {
    let Some(execution) = history.iter().find(|row| {
        row.id < absorption.id && row.seq < absorption.seq && native_execution(start, row)
    }) else {
        return Ok(false);
    };
    let Some(launch_id) = execution.run.as_deref() else {
        return Ok(true);
    };
    // Submission projection can copy an earlier launch's run onto a later
    // inputless execution. The native start and launch terminal resolve it.
    let Some(launch) = Run::for_event(db, event, launch_id)?
        .filter(|r| r.launch && r.invocation == run.invocation)
    else {
        return Ok(false);
    };
    let starts = raw(db, &launch, "'turn.started'", Coordinate::First)?;
    let Some(first) = starts.first() else {
        return Ok(false);
    };
    launch_ended_before(db, &launch, launch_id, first, start)
}

fn absorbed(
    db: &Connection,
    event: &Value,
    run_id: &str,
    run: &Run,
    input: &str,
) -> Result<Decoration> {
    let rows = raw(
        db,
        run,
        "'input.accepted','submission.absorbed'",
        Coordinate::Input(input),
    )?;
    let Some((rank, proof)) = absorption_index(&rows, input) else {
        return Ok(Decoration::Plain);
    };
    // The producer events can arrive in either order. Only the milestone whose
    // count matches the proof's place in the raw rows is sure to follow it.
    let count = milestone_count(db, event, run_id, run, input, "handed_to_harness")?;
    if count != rank {
        return Ok(Decoration::Plain);
    }
    let Some(turn) = proof.turn() else {
        return Ok(Decoration::Incomplete);
    };
    let history = raw(
        db,
        run,
        "'turn.started','submission.executed','turn.completed','turn.failed','turn.interrupted'",
        Coordinate::Turn(turn),
    )?;
    let Some(start) = open_start(&history, proof) else {
        return Ok(Decoration::Incomplete);
    };
    if !proof.applied || proof.input() != Some(input) || proof.run.as_deref() != Some(run_id) {
        return Ok(Decoration::Incomplete);
    }
    let Some(source) =
        first_prompt(db, event, run_id)?.filter(|source| text_prompt(&source["payload"]))
    else {
        return Ok(Decoration::Incomplete);
    };
    let Some(carrier) = start.run.as_deref() else {
        // Ordinary prompts already render at admission. Preserve the gap for
        // Lance's managed thoughts, which may require a run-backed relocation.
        let may_require_relocation = run.origin_kind.as_deref() == Some("human")
            && run.origin_actor.as_deref() == Some("agent:lance")
            && run.key_class() == Some("hex64");
        return Ok(
            if !may_require_relocation && native_carrier(db, event, run, start, proof, &history)? {
                Decoration::Plain
            } else {
                Decoration::Incomplete
            },
        );
    };
    if carrier == run_id {
        return Ok(Decoration::Incomplete);
    }
    let Some(owner) =
        Run::for_event(db, event, carrier)?.filter(|owner| owner.invocation == run.invocation)
    else {
        return Ok(Decoration::Incomplete);
    };
    let owned = if owner.launch {
        start.input().is_none()
            && history.iter().any(|row| {
                row.id > start.id
                    && row.id < proof.id
                    && row.applied
                    && row.kind == "submission.executed"
                    && row.same_turn(start)
                    && row.run.as_deref() == Some(carrier)
                    && row.submission().is_some()
            })
    } else {
        start.input().is_some() && start.input() == owner.input.as_deref()
    };
    if !owned {
        return Ok(Decoration::Incomplete);
    }
    Ok(Decoration::Sidecar(execution_sidecar(
        "absorbed", run_id, run, input, carrier, source, proof,
    )))
}

fn terminal(db: &Connection, event: &Value, run_id: &str, run: &Run) -> Result<Decoration> {
    let Some(turn) = event["payload"]["turnId"].as_str() else {
        return Ok(Decoration::Plain);
    };
    let rows = raw(
        db,
        run,
        "'turn.completed','turn.failed','turn.interrupted','submission.absorbed','submission.executed'",
        Coordinate::Turn(turn),
    )?;
    let Some(end) = rows.iter().find(|row| {
        row.applied
            && row.run.as_deref() == Some(run_id)
            && matches!(
                row.kind.as_str(),
                "turn.completed" | "turn.failed" | "turn.interrupted"
            )
    }) else {
        return Ok(Decoration::Plain);
    };
    if run.launch {
        let execution = rows.iter().find(|row| {
            row.id < end.id
                && row.applied
                && row.kind == "submission.executed"
                && row.run.as_deref() == Some(run_id)
                && row.same_turn(end)
        });
        let Some(submission) = execution.and_then(Raw::submission) else {
            return Ok(Decoration::Incomplete);
        };
        if milestone_count(db, event, run_id, run, submission, "turn_started")? == 0 {
            return Ok(Decoration::Incomplete);
        }
    }
    for proof in rows.iter().filter(|row| {
        row.id < end.id && row.applied && row.kind == "submission.absorbed" && row.same_turn(end)
    }) {
        let Some((input, auxiliary)) = proof.submission().zip(proof.run.as_deref()) else {
            continue;
        };
        let Some(owner) = Run::for_event(db, event, auxiliary)? else {
            continue;
        };
        if owner.invocation != run.invocation || owner.input() != Some(input) {
            continue;
        }
        let attempts = raw(
            db,
            &owner,
            "'input.accepted','submission.absorbed'",
            Coordinate::Input(input),
        )?;
        if let Some((rank, _)) = absorption_index(&attempts, input)
            && milestone_count(db, event, auxiliary, &owner, input, "handed_to_harness")? < rank
        {
            return Ok(Decoration::Incomplete);
        }
    }
    Ok(Decoration::Plain)
}

enum Decoration {
    Plain,
    Sidecar(Value),
    Incomplete,
}

impl From<Option<Value>> for Decoration {
    fn from(value: Option<Value>) -> Self {
        value.map_or(Self::Incomplete, Self::Sidecar)
    }
}

fn classify(store: &hrc_store::Store, event: &Value) -> Result<Decoration> {
    let db = &store.sqlite;
    let kind = event["eventKind"].as_str().unwrap_or("");
    if !matches!(
        kind,
        "turn.user_prompt"
            | "turn.completed"
            | "broker.submission.milestone"
            | "broker.turn.origin"
    ) {
        return Ok(Decoration::Plain);
    }
    let Some(run_id) = event["runId"].as_str() else {
        return Ok(Decoration::Plain);
    };
    let Some(run) = Run::for_event(db, event, run_id)?.filter(Run::claude) else {
        return Ok(Decoration::Plain);
    };
    if event.get("sourceRef").is_some() || event.get("evidenceOrigin").is_some() {
        return Ok(Decoration::Incomplete);
    }
    let input = run.input();
    let payload = &event["payload"];
    let decoration = match kind {
        "turn.user_prompt"
            if run.launch
                && !terminal_before(db, event, run_id)?
                && first_prompt_is_current(db, event, run_id)? =>
        {
            startup_echo(store, event, run_id, &run)?.into()
        }
        "turn.user_prompt"
            if let Some(input) = input
                && text_prompt(payload)
                && first_prompt_is_current(db, event, run_id)? =>
        {
            let mut sidecar = json!({"kind":"admission","invocationId":run.invocation,"runId":run_id,"inputId":input});
            run.context(&mut sidecar);
            Decoration::Sidecar(sidecar)
        }
        "broker.turn.origin"
            if payload["origin"] == "hrc-dispatched"
                && let Some(input) = input
                && payload["inputId"] == input =>
        {
            if duplicate_origin(db, event, run_id, &run, input)? {
                Decoration::Plain
            } else {
                executed(db, event, run_id, &run, input)?.into()
            }
        }
        "broker.submission.milestone"
            if payload["invocationId"] == run.invocation
                && let Some(submission) = payload["submissionId"].as_str() =>
        {
            match payload["milestone"].as_str() {
                Some("turn_started") if run.launch => {
                    if milestone_count(db, event, run_id, &run, submission, "turn_started")? > 1 {
                        Decoration::Plain
                    } else {
                        startup(store, event, run_id, &run, submission)?
                    }
                }
                Some("handed_to_harness") if input == Some(submission) => {
                    absorbed(db, event, run_id, &run, submission)?
                }
                _ => Decoration::Plain,
            }
        }
        "turn.completed" if payload["invocationId"] == run.invocation => {
            terminal(db, event, run_id, &run)?
        }
        _ => Decoration::Plain,
    };
    Ok(decoration)
}

/// Returns false at a row whose presentation cannot be safely determined.
pub(super) fn decorate(store: &hrc_store::Store, event: &mut Value) -> Result<bool> {
    match classify(store, event)? {
        Decoration::Plain => {}
        Decoration::Sidecar(sidecar) => event["inputPresentation"] = sidecar,
        Decoration::Incomplete => return Ok(false),
    }
    Ok(true)
}
