//! Runtime maintenance transactions. Process/terminal probes belong to the caller.
use crate::{
    Store, append_event_at, participants::raw_row, session_row, timestamp,
    transcript_index::PRUNABLE_TURN,
};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn rows(db: &Connection, sql: &str, id: &str) -> Result<Vec<Value>> {
    Ok(db
        .prepare(sql)?
        .query_map([id], raw_row)?
        .collect::<rusqlite::Result<_>>()?)
}
fn terminal(state: &Value) -> bool {
    ["exited", "failed", "disposed"].iter().any(|s| state == *s)
}
fn absorbed(db: &Connection, runtime: &str) -> Result<Vec<Value>> {
    let mut result = Vec::new();
    // The planner prefers the type index, which walks every absorbed event in the table.
    for mut row in rows(
        db,
        "SELECT * FROM broker_invocation_events INDEXED BY idx_broker_invocation_events_runtime_time_invocation_seq WHERE runtime_id=? AND type='submission.absorbed' ORDER BY invocation_id,seq",
        runtime,
    )? {
        let event: Value = serde_json::from_str(
            row["broker_event_json"]
                .as_str()
                .context("absorbed event JSON")?,
        )?;
        let Some(submission) = event["submissionId"].as_str() else {
            continue;
        };
        let invocation = row["invocation_id"]
            .as_str()
            .context("absorbed invocation")?;
        let admitted = rows(db,"SELECT broker_event_json FROM broker_invocation_events WHERE invocation_id=? AND type='admission.admitted'",invocation)?.iter().any(|r| {
            serde_json::from_str::<Value>(r["broker_event_json"].as_str().unwrap_or("")).is_ok_and(|p|p["submissionId"]==submission && p["class"]=="steer")
        });
        if !admitted {
            continue;
        }
        let run = db
            .query_row(
                "SELECT * FROM runs WHERE broker_submission_id=? LIMIT 1",
                [submission],
                raw_row,
            )
            .optional()?;
        let Some(run) = run else { continue };
        let state: Option<String> = db
            .query_row(
                "SELECT invocation_state FROM broker_invocations WHERE invocation_id=?",
                [invocation],
                |r| r.get(0),
            )
            .optional()?;
        let unowned: bool = if let Some(turn) = event["turnId"].as_str() {
            db.query_row("SELECT EXISTS(SELECT 1 FROM broker_invocation_events WHERE invocation_id=? AND type IN ('turn.completed','turn.failed','turn.interrupted') AND COALESCE(CASE WHEN json_valid(broker_envelope_json) THEN CASE WHEN json_type(broker_envelope_json,'$.turnId')='text' THEN json_extract(broker_envelope_json,'$.turnId') END END,CASE WHEN json_valid(broker_event_json) THEN CASE WHEN json_type(broker_event_json,'$.turnId')='text' THEN json_extract(broker_event_json,'$.turnId') END END)=? AND run_id IS NULL)",params![invocation,turn],|r|r.get(0))?
        } else {
            false
        };
        row["terminal"] = terminal(&json!(state)).into();
        row["unownedTerminal"] = unowned.into();
        row["run"] = run;
        result.push(row);
    }
    Ok(result)
}
fn unresolved(run: &Value) -> bool {
    run["started_at"].is_null()
        && run["coalesced_into_run_id"].is_null()
        && !run["error_message"]
            .as_str()
            .is_some_and(|s| s.contains("absorbed_submission_owner_unresolved"))
}
fn settle_absorbed(db: &Connection, runtime: &str, only_terminal: bool, now: &str) -> Result<()> {
    settle_absorbed_where(db, runtime, now, |entry| {
        !only_terminal || entry["terminal"] == true
    })
}
/// failUnresolvedAbsorbedAuxiliaries: an ended invocation can never name the
/// owner of its absorbed steers, so they settle with the unresolved marker.
pub fn fail_unresolved_absorbed(
    db: &Connection,
    runtime: &str,
    invocation: Option<&str>,
    now: &str,
) -> Result<()> {
    settle_absorbed_where(db, runtime, now, |entry| {
        invocation.is_none_or(|id| entry["invocation_id"] == id)
    })
}
fn settle_absorbed_where(
    db: &Connection,
    runtime: &str,
    now: &str,
    keep: impl Fn(&Value) -> bool,
) -> Result<()> {
    for entry in absorbed(db, runtime)? {
        let run = &entry["run"];
        if !unresolved(run) || !keep(&entry) {
            continue;
        }
        let detail = format!(
            "absorbed_submission_owner_unresolved: invocation {} ended before exact turn ownership was established",
            entry["invocation_id"].as_str().unwrap_or("")
        );
        if run["status"] == "accepted" || run["status"] == "completed" {
            let changed = db.execute("UPDATE runs SET status='failed',completed_at=COALESCE(completed_at,?),updated_at=?,error_code='runtime_unavailable',error_message=? WHERE run_id=?",params![now,now,detail,run["run_id"].as_str()])?;
            if changed > 0 {
                let _ = crate::append_event(
                    db,
                    &crate::EventWrite {
                        ts: now,
                        host_session_id: run["host_session_id"].as_str(),
                        scope_ref: run["scope_ref"].as_str(),
                        lane_ref: run["lane_ref"].as_str(),
                        generation: run["generation"].as_i64(),
                        runtime_id: Some(runtime),
                        run_id: run["run_id"].as_str(),
                        category: "session",
                        event_kind: "session.changed",
                        payload_json: &json!({"cause":"unresolved_absorbed_failed","runId":run["run_id"],"runtimeId":runtime}).to_string(),
                        ..Default::default()
                    },
                );
            }
        } else {
            let message = run["error_message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| format!("{s}; {detail}"))
                .unwrap_or(detail);
            db.execute(
                "UPDATE runs SET updated_at=?,error_message=? WHERE run_id=?",
                params![now, message, run["run_id"].as_str()],
            )?;
        }
    }
    Ok(())
}
fn runtime_event(
    db: &Connection,
    session: &Value,
    runtime: Option<&str>,
    kind: &str,
    payload: &Value,
    now: &str,
) -> Result<()> {
    let mut stored_session = session.clone();
    stored_session["laneRef"] =
        crate::storage_lane(session["laneRef"].as_str().unwrap_or("")).into();
    let seq = append_event_at(db, &stored_session, kind, payload, now)?;
    db.execute(
        "UPDATE hrc_events SET category='runtime',runtime_id=? WHERE hrc_seq=?",
        params![runtime, seq],
    )?;
    Ok(())
}
impl Store {
    /// Immutable evidence for advisory probes; aging rechecks the full fence.
    pub fn maintenance_facts(&self, runtime: &Value) -> Result<Value> {
        let id = runtime["runtimeId"].as_str().context("runtime id")?;
        let nonterminal: bool=self.sqlite.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE runtime_id=? AND status NOT IN ('completed','failed','cancelled','zombie','coalesced'))",[id],|r|r.get(0))?;
        // Aging and prune eligibility only inspect invocation lifecycle metadata.
        let invocations = rows(
            &self.sqlite,
            "SELECT b.*,(SELECT outcome FROM retained_evidence_outcomes o WHERE o.runtime_id=b.runtime_id AND o.invocation_id=b.invocation_id ORDER BY outcome_id DESC LIMIT 1) AS retained_outcome FROM broker_invocations b WHERE runtime_id=? ORDER BY created_at,invocation_id",
            id,
        )?;
        let invocation = if let Some(active) = runtime["activeInvocationId"].as_str() {
            self.sqlite
                .query_row(
                    "SELECT * FROM broker_invocations WHERE invocation_id=?",
                    [active],
                    raw_row,
                )
                .optional()?
        } else {
            None
        };
        let unsettled = absorbed(&self.sqlite, id)?.iter().any(|e| {
            unresolved(&e["run"])
                && e["terminal"] != true
                && !(e["run"]["completed_at"].is_string() && e["unownedTerminal"] == true)
        });
        Ok(
            json!({"nonterminalRun":nonterminal,"invocations":invocations,"invocation":invocation,"unsettledAbsorbed":unsettled}),
        )
    }
    /// The liveness probes are advisory until this compare-and-set wins.
    pub fn age_runtime(
        &mut self,
        r: &Value,
        evidence: &Value,
        drop_continuation: bool,
        reason: &str,
    ) -> Result<bool> {
        if crate::external_lifecycle(&r["runtimeStateJson"]) {
            return Ok(false);
        }
        let tx = self.sqlite.transaction()?;
        let now = timestamp();
        let changed=tx.execute("UPDATE runtimes SET status='stale',status_changed_at=?,updated_at=? WHERE runtime_id=? AND status=? AND active_run_id IS ? AND active_operation_id IS ? AND active_invocation_id IS ? AND last_activity_at IS ? AND runtime_state_json IS ? AND (? IS NULL OR EXISTS(SELECT 1 FROM broker_invocations WHERE invocation_id=? AND broker_pid IS ? AND child_pid IS ?)) AND NOT EXISTS(SELECT 1 FROM runs WHERE runtime_id=runtimes.runtime_id AND status NOT IN ('completed','failed','cancelled','zombie','coalesced'))",params![now,now,r["runtimeId"].as_str(),r["status"].as_str(),r["activeRunId"].as_str(),r["activeOperationId"].as_str(),r["activeInvocationId"].as_str(),r["lastActivityAt"].as_str(),r.get("runtimeStateJson").map(Value::to_string),r["activeInvocationId"].as_str(),r["activeInvocationId"].as_str(),evidence["broker_pid"].as_i64(),evidence["child_pid"].as_i64()])?;
        if changed == 0 {
            return Ok(false);
        }
        let host = r["hostSessionId"]
            .as_str()
            .context("runtime host session")?;
        let session = tx.query_row(
            "SELECT * FROM sessions WHERE host_session_id=?",
            [host],
            session_row,
        )?;
        if drop_continuation {
            tx.execute("UPDATE sessions SET continuation_reuse_disabled=1,updated_at=? WHERE host_session_id=?",params![now,host])?;
        }
        let now = timestamp();
        if r["controllerKind"] == "harness-broker" {
            settle_absorbed(&tx, r["runtimeId"].as_str().unwrap_or(""), false, &now)?;
            if let Some(id) = r["activeInvocationId"].as_str() {
                tx.execute("UPDATE broker_invocations SET invocation_state='disposed',updated_at=? WHERE invocation_id=? AND invocation_state NOT IN ('exited','failed','disposed')",params![now,id])?;
            }
        }
        let payload = json!({"runtimeId":r["runtimeId"],"reason":reason,"priorStatus":r["status"],"transport":r["transport"],"droppedContinuation":drop_continuation});
        let mut state = r
            .get("runtimeStateJson")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        state["status"] = "stale".into();
        state["updatedAt"] = now.clone().into();
        state["staleReason"] = reason.into();
        state["stalePayload"] = payload.clone();
        if let Some(id) = r.get("activeInvocationId") {
            state["terminalInvocation"] =
                json!({"invocationId":id,"eventType":"hrc.runtime.stale"});
        }
        tx.execute("UPDATE runtimes SET status='stale',updated_at=?,runtime_state_json=? WHERE runtime_id=?",params![now,state.to_string(),r["runtimeId"].as_str()])?;
        if let Some(rt_id) = r["runtimeId"].as_str() {
            crate::turn_endings::reap_runtime_open_turns(
                &tx,
                rt_id,
                &now,
                reason,
                "runtime-aging",
                Some("runtime_unavailable"),
            )?;
        }
        runtime_event(
            &tx,
            &session,
            r["runtimeId"].as_str(),
            "runtime.stale",
            &payload,
            &now,
        )?;
        tx.commit()?;
        Ok(true)
    }
    pub fn runtime_sweep_summary(
        &mut self,
        summary: &Value,
        first_host: Option<&str>,
    ) -> Result<()> {
        let tx = self.sqlite.transaction()?;
        let mut session = first_host
            .map(|host| {
                tx.query_row(
                    "SELECT * FROM sessions WHERE host_session_id=?",
                    [host],
                    session_row,
                )
                .optional()
            })
            .transpose()?
            .flatten();
        if session.is_none() {
            let now = timestamp();
            tx.execute("INSERT OR IGNORE INTO sessions(host_session_id,scope_ref,lane_ref,generation,status,created_at,updated_at) VALUES ('hrc-sweep-summary','system:hrc/sweep','default',1,'active',?,?)",params![now,now])?;
            session = Some(tx.query_row(
                "SELECT * FROM sessions WHERE host_session_id='hrc-sweep-summary'",
                [],
                session_row,
            )?);
        }
        runtime_event(
            &tx,
            &session.unwrap(),
            None,
            "runtime.sweep_completed",
            summary,
            &timestamp(),
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn ledger_predicate(table: &str) -> &'static str {
    match table {
        "runtime_artifacts" => {
            "operation_id IN (SELECT operation_id FROM runtime_operations WHERE runtime_id IN (SELECT runtime_id FROM selected))"
        }
        "broker_projection_dispositions" => {
            "invocation_id IN (SELECT invocation_id FROM broker_invocations WHERE runtime_id IN (SELECT runtime_id FROM selected))"
        }
        "runtime_buffers" => {
            "runtime_id IN (SELECT runtime_id FROM selected) OR run_id IN (SELECT run_id FROM runs WHERE runtime_id IN (SELECT runtime_id FROM selected))"
        }
        _ => "runtime_id IN (SELECT runtime_id FROM selected)",
    }
}
/// What every read and delete of a table's rows here also requires: the prune
/// and its sweep never see a kept turn (T-16753).
fn prunable(table: &str) -> &'static str {
    if table == "transcript_turns" {
        PRUNABLE_TURN
    } else {
        "TRUE"
    }
}
fn table_exists(db: &Connection, table: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [table],
        |r| r.get(0),
    )?)
}
/// The runtime cascade, children first. The lake must hold every table here:
/// change this with hrc-analytics `docs/prune-contract.md` section 2.
/// `retained_evidence_outcomes` is left out on purpose and kept for good.
const CASCADE: &[&str] = &[
    "transcript_turns",
    "transcript_index_invocations",
    "broker_invocation_events",
    "hrc_events",
    "runtime_artifacts",
    "broker_projection_dispositions",
    "broker_invocations",
    "runtime_first_turn_watch",
    "tool_result_blob_parts",
    "tool_result_blobs",
    "runtime_operations",
    "payload_refs",
    "runtime_buffers",
    "surface_bindings",
    "runs",
    "runtimes",
];
fn prune_payload_refs(tx: &rusqlite::Transaction<'_>, selected: &str) -> Result<(usize, usize)> {
    let hashes = tx
        .prepare(
            "DELETE FROM payload_refs
         WHERE runtime_id IN (SELECT CAST(value AS TEXT) FROM json_each(?))
         RETURNING hash",
        )?
        .query_map([selected], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let ref_count = hashes.len();
    let hashes: BTreeSet<_> = hashes.into_iter().collect();
    let bodies = tx.execute(
        "DELETE FROM payloads
         WHERE hash IN (SELECT value FROM json_each(?))
         AND NOT EXISTS (SELECT 1 FROM payload_refs WHERE payload_refs.hash=payloads.hash)",
        [serde_json::to_string(&hashes)?],
    )?;
    Ok((ref_count, bodies))
}
/// Indirect children inherit their runtime from the corresponding cascade parent.
fn orphan_source(table: &str) -> (String, &'static str) {
    match table {
        "runtime_artifacts" => (
            "runtime_operations AS owner JOIN runtime_artifacts AS row USING (operation_id)".into(),
            "owner.runtime_id",
        ),
        "broker_projection_dispositions" => (
            "broker_invocations AS owner JOIN broker_projection_dispositions AS row USING (invocation_id)".into(),
            "owner.runtime_id",
        ),
        _ => (format!("{table} AS row"), "row.runtime_id"),
    }
}

fn orphan_fence(table: &str) -> String {
    let (time, key) = match table {
        "hrc_events" => ("row.ts", " OR row.hrc_seq >= ?3"),
        "broker_invocation_events" => ("MAX(row.time, row.created_at)", " OR row.id >= ?4"),
        "surface_bindings" => ("COALESCE(row.unbound_at, row.bound_at)", ""),
        "transcript_turns" => ("row.completed_at", ""),
        "transcript_index_invocations"
        | "broker_invocations"
        | "runtime_operations"
        | "runtime_first_turn_watch"
        | "runs" => ("row.updated_at", ""),
        // Parts have no clock of their own. Their blob is checked separately.
        "tool_result_blob_parts" => (
            "(SELECT b.created_at FROM tool_result_blobs AS b WHERE b.blob_id=row.blob_id)",
            "",
        ),
        _ => ("row.created_at", ""),
    };
    // Unparseable timestamps can't establish that a row predates the mark.
    format!("(julianday({time}) < julianday(?2)) IS NOT TRUE{key}")
}

fn cascade_predicate(table: &str, orphan: bool) -> String {
    let owned = if orphan && table == "runtime_buffers" {
        // A run reference cannot make a different runtime's row an orphan.
        "runtime_id IN (SELECT runtime_id FROM selected)"
    } else {
        ledger_predicate(table)
    };
    format!("({owned}) AND {}", prunable(table))
}

fn delete_cascade(
    tx: &rusqlite::Transaction<'_>,
    selected: &str,
    orphan: bool,
) -> Result<Vec<(&'static str, usize)>> {
    let mut rows = Vec::new();
    for table in CASCADE {
        if (orphan && *table == "runtimes")
            || (matches!(*table, "tool_result_blob_parts" | "tool_result_blobs")
                && !table_exists(tx, table)?)
        {
            continue;
        }
        if *table == "payload_refs" {
            let (refs, bodies) = prune_payload_refs(tx, selected)?;
            rows.extend([("payload_refs", refs), ("payloads", bodies)]);
            continue;
        }
        let n = tx.execute(&format!("WITH selected AS MATERIALIZED (SELECT CAST(value AS TEXT) AS runtime_id FROM json_each(?)) DELETE FROM {table} WHERE {}",cascade_predicate(table, orphan)),[selected])?;
        rows.push((*table, n));
    }
    Ok(rows)
}

fn eligible_orphans(
    db: &Connection,
    ids: &[String],
    reconciled_at: &str,
    anchors: [i64; 2],
) -> Result<Vec<String>> {
    let selected = serde_json::to_string(ids)?;
    let mut blocked: BTreeSet<String> = db
        .prepare("SELECT runtime_id FROM runtimes WHERE runtime_id IN (SELECT CAST(value AS TEXT) FROM json_each(?))")?
        .query_map([&selected], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for &table in CASCADE {
        if table == "runtimes" || !table_exists(db, table)? {
            continue;
        }
        let (source, runtime) = orphan_source(table);
        let fence = orphan_fence(table);
        let mut stmt = db.prepare(&format!(
            "SELECT DISTINCT {runtime} FROM {source}
             WHERE {runtime} IN (SELECT CAST(value AS TEXT) FROM json_each(?1)) AND ({fence}) AND {}",
            prunable(table)
        ))?;
        let parameters = params![selected, reconciled_at, anchors[0], anchors[1]];
        for id in stmt.query_map(&parameters[..stmt.parameter_count()], |row| row.get(0))? {
            blocked.insert(id?);
        }
    }
    Ok(ids
        .iter()
        .filter(|id| !blocked.contains(*id))
        .cloned()
        .collect())
}

impl Store {
    /// The turns of `ids` the cascade keeps for good.
    pub fn kept_turn_count(&self, ids: &[String]) -> Result<usize> {
        let n: i64 = self.sqlite.query_row(
            &format!("SELECT COUNT(*) FROM transcript_turns WHERE runtime_id IN (SELECT CAST(value AS TEXT) FROM json_each(?)) AND NOT ({PRUNABLE_TURN})"),
            [serde_json::to_string(ids)?],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }
    /// One transaction: every cascade table's rows for `ids`, or none. Returns
    /// the runtimes removed and the rows deleted per table.
    pub fn prune_runtime_batch(
        &mut self,
        ids: &[String],
    ) -> Result<(usize, Vec<(&'static str, usize)>)> {
        let selected = serde_json::to_string(ids)?;
        let tx = self.sqlite.transaction()?;
        let count: i64=tx.query_row("SELECT COUNT(*) FROM runtimes WHERE runtime_id IN (SELECT CAST(value AS TEXT) FROM json_each(?))",[&selected],|r|r.get(0))?;
        anyhow::ensure!(
            count == ids.len() as i64,
            "runtime prune manifest changed before apply: expected {}, found {count}",
            ids.len()
        );
        let now = timestamp();
        for id in ids {
            settle_absorbed(&tx, id, true, &now)?;
        }
        // Record that each pruned runtime's seat has run before its runtime
        // rows disappear, in the same transaction (T-18575 §2.2).
        tx.execute(
            "UPDATE continuities SET has_run = 1
             WHERE (scope_ref, lane_ref) IN (
               SELECT DISTINCT scope_ref, lane_ref FROM runtimes
               WHERE runtime_id IN (SELECT CAST(value AS TEXT) FROM json_each(?))
             ) AND has_run = 0",
            [&selected],
        )?;
        let rows = delete_cascade(&tx, &selected, false)?;
        tx.commit()?;
        Ok((count as usize, rows))
    }
    /// Find orphan ids using each cascade table with a runtime_id. Indirect
    /// children are reachable only through a parent that already names the id.
    pub fn orphan_prune_candidates(&self) -> Result<Vec<String>> {
        let mut ids = BTreeSet::new();
        for &table in CASCADE {
            if matches!(
                table,
                "runtimes" | "runtime_artifacts" | "broker_projection_dispositions"
            ) || !table_exists(&self.sqlite, table)?
            {
                continue;
            }
            let mut stmt = self.sqlite.prepare(&format!(
                "SELECT DISTINCT runtime_id FROM {table} WHERE runtime_id IS NOT NULL AND {}
                 EXCEPT SELECT runtime_id FROM runtimes",
                prunable(table)
            ))?;
            for id in stmt.query_map([], |row| row.get::<_, String>(0))? {
                ids.insert(id?);
            }
        }
        Ok(ids.into_iter().collect())
    }

    pub fn orphan_prune_eligible(
        &self,
        ids: &[String],
        reconciled_at: &str,
        anchors: [i64; 2],
    ) -> Result<Vec<String>> {
        eligible_orphans(&self.sqlite, ids, reconciled_at, anchors)
    }

    pub fn prune_orphan_batch(
        &mut self,
        ids: &[String],
        reconciled_at: &str,
        anchors: [i64; 2],
    ) -> Result<(usize, Vec<(&'static str, usize)>)> {
        let tx = self.sqlite.transaction()?;
        let eligible = eligible_orphans(&tx, ids, reconciled_at, anchors)?;
        let rows = delete_cascade(&tx, &serde_json::to_string(&eligible)?, true)?;
        tx.commit()?;
        Ok((eligible.len(), rows))
    }

    /// Rows the cascade would delete for `ids`, per table (read only).
    pub fn runtime_cascade_counts(&self, ids: &[String]) -> Result<Vec<(&'static str, usize)>> {
        self.cascade_counts(ids, false)
    }

    pub fn orphan_cascade_counts(&self, ids: &[String]) -> Result<Vec<(&'static str, usize)>> {
        self.cascade_counts(ids, true)
    }

    fn cascade_counts(&self, ids: &[String], orphan: bool) -> Result<Vec<(&'static str, usize)>> {
        let selected = serde_json::to_string(ids)?;
        let mut rows = Vec::new();
        for table in CASCADE {
            if (orphan && *table == "runtimes") || !table_exists(&self.sqlite, table)? {
                continue;
            }
            let n: i64 = self.sqlite.query_row(&format!("WITH selected AS MATERIALIZED (SELECT CAST(value AS TEXT) AS runtime_id FROM json_each(?)) SELECT COUNT(*) FROM {table} WHERE {}",cascade_predicate(table, orphan)),[&selected],|r|r.get(0))?;
            rows.push((*table, n as usize));
        }
        Ok(rows)
    }
    /// A prune mark anchor row's stored creation timestamp, read by primary
    /// key: `ts` on hrc_events, `time` on broker_invocation_events.
    pub fn ledger_anchor_created(&self, ledger: &str, key: i64) -> Result<Option<String>> {
        let sql = match ledger {
            "hrc_events" => "SELECT ts FROM hrc_events WHERE hrc_seq=?",
            "broker_invocation_events" => "SELECT time FROM broker_invocation_events WHERE id=?",
            _ => anyhow::bail!("not an event ledger: {ledger}"),
        };
        Ok(self.sqlite.query_row(sql, [key], |r| r.get(0)).optional()?)
    }
    /// The runtime's highest `hrc_seq` and highest broker event id, through
    /// the two per-runtime indexes (never a primary-key walk).
    pub fn runtime_ledger_heads(&self, id: &str) -> Result<(Option<i64>, Option<i64>)> {
        let hrc = self.sqlite.query_row(
            "SELECT MAX(hrc_seq) FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq WHERE runtime_id=?",
            [id],
            |r| r.get(0),
        )?;
        let broker = self.sqlite.query_row(
            "SELECT MAX(id) FROM broker_invocation_events INDEXED BY idx_broker_invocation_events_runtime_time_invocation_seq WHERE runtime_id=?",
            [id],
            |r| r.get(0),
        )?;
        Ok((hrc, broker))
    }
    /// How many candidates sort after `after` (the deadline's backlog).
    pub fn ledger_prune_backlog(&self, after: &str, cutoff: &str) -> Result<usize> {
        let statuses = serde_json::to_string(&crate::status::UNAVAILABLE)?;
        let n: i64 = self.sqlite.query_row(
            "SELECT COUNT(*) FROM runtimes WHERE runtime_id > ? AND status IN (SELECT value FROM json_each(?)) AND updated_at < ?",
            params![after, statuses, cutoff],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }
    /// One page of terminal runtimes whose `updated_at` sorts before `cutoff`,
    /// keyed by runtime id (immutable) after `after`.
    pub fn ledger_prune_candidates(
        &self,
        after: &str,
        cutoff: &str,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let statuses = serde_json::to_string(&crate::status::UNAVAILABLE)?;
        Ok(self
            .sqlite
            .prepare("SELECT * FROM runtimes WHERE runtime_id > ? AND status IN (SELECT value FROM json_each(?)) AND updated_at < ? ORDER BY runtime_id LIMIT ?")?
            .query_map(params![after, statuses, cutoff, limit as i64], crate::runtime_row)?
            .collect::<rusqlite::Result<_>>()?)
    }
    /// Record the operator's disposition of each open invocation. This ends the
    /// evidence hold and deletes nothing: the mark-gated prune deletes the
    /// runtime later, like any other (T-16753).
    pub fn dispose_retained_runtime(&mut self, id: &str, by: &str, reason: &str) -> Result<()> {
        let tx = self.sqlite.transaction()?;
        let now = timestamp();
        for row in rows(
            &tx,
            "SELECT b.invocation_id,(SELECT outcome FROM retained_evidence_outcomes o WHERE o.runtime_id=b.runtime_id AND o.invocation_id=b.invocation_id ORDER BY outcome_id DESC LIMIT 1) AS outcome,(SELECT attempts FROM retained_evidence_outcomes o WHERE o.runtime_id=b.runtime_id AND o.invocation_id=b.invocation_id ORDER BY outcome_id DESC LIMIT 1) AS attempts FROM broker_invocations b WHERE runtime_id=? ORDER BY created_at,invocation_id",
            id,
        )? {
            if [
                "recovered",
                "operator_disposed",
                "offline_reader_unsupported_unbound_release",
            ]
            .iter()
            .any(|s| row["outcome"] == *s)
            {
                continue;
            }
            let detail = json!({"schema":"hrc.offline-evidence/v1","outcome":"operator_disposed","class":"disposed","trigger":"operator","disposition":{"by":by,"reason":reason,"at":now,"priorOutcome":row["outcome"].as_str().unwrap_or("not_attempted")}});
            tx.execute("INSERT INTO retained_evidence_outcomes(runtime_id,invocation_id,recorded_at,outcome,outcome_class,trigger,attempts,detail_json) VALUES (?,?,?,'operator_disposed','disposed','operator',?,?)",params![id,row["invocation_id"].as_str(),now,row["attempts"].as_i64().unwrap_or(0),detail.to_string()])?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Nightly metadata retention: the predicates are the retired Bun job's SQL,
/// including its deliberately narrower terminal-runtime set (no detached).
pub const RETENTION_TABLES: [&str; 3] = [
    "runtime_buffers",
    "broker_projection_dispositions",
    "hrcmail_stop_refusals",
];
fn retention_plan(table: &str) -> Result<(&'static str, &'static str)> {
    Ok(match table {
        "runtime_buffers" => (
            "e.created_at < ? AND EXISTS (SELECT 1 FROM runs AS run WHERE run.run_id=e.run_id AND run.status IN ('completed','failed','cancelled','zombie')) AND EXISTS (SELECT 1 FROM runtimes AS runtime WHERE runtime.runtime_id=e.runtime_id AND runtime.status IN ('terminated','dead','stale','crashed') AND runtime.active_run_id IS NULL)",
            "e.created_at ASC,e.rowid ASC",
        ),
        "broker_projection_dispositions" => (
            "(NOT EXISTS (SELECT 1 FROM broker_invocations AS i WHERE i.invocation_id=e.invocation_id) OR EXISTS (SELECT 1 FROM broker_invocations AS i WHERE i.invocation_id=e.invocation_id AND i.invocation_state IN ('exited','failed','disposed') AND julianday(i.updated_at)<julianday(?) AND e.seq<=i.last_projected_seq))",
            "e.rowid ASC",
        ),
        "hrcmail_stop_refusals" => (
            "julianday(e.updated_at)<julianday(?) AND EXISTS (SELECT 1 FROM runtimes AS runtime WHERE runtime.runtime_id=e.runtime_id AND runtime.status='terminated')",
            "e.rowid ASC",
        ),
        _ => anyhow::bail!("unknown retention table"),
    })
}
impl Store {
    /// Discovery is a read; expensive ineligible prefixes never hold the writer.
    pub fn retention_candidates(
        &mut self,
        table: &str,
        cutoff: &str,
        size: usize,
        limit: std::time::Duration,
    ) -> Result<Vec<i64>> {
        let (predicate, order) = retention_plan(table)?;
        self.retention_statement(limit, |store| {
            Ok(store
                .sqlite
                .prepare(&format!(
                    "SELECT e.rowid FROM {table} AS e WHERE {predicate} ORDER BY {order} LIMIT ?"
                ))?
                .query_map(params![cutoff, size as i64], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }
    /// A statement deadline without a transaction, for read discovery.
    pub fn retention_statement<T>(
        &mut self,
        limit: std::time::Duration,
        action: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        let until = std::time::Instant::now() + limit;
        self.sqlite
            .progress_handler(1000, Some(move || std::time::Instant::now() >= until))?;
        let result = action(self);
        self.sqlite.progress_handler(0, None::<fn() -> bool>)?;
        result
    }
    /// Full authority recheck, restricted to the discovered integer key set.
    pub fn retention_delete(&self, table: &str, cutoff: &str, keys: &[i64]) -> Result<usize> {
        let (predicate, _) = retention_plan(table)?;
        Ok(self.sqlite.execute(&format!("DELETE FROM {table} WHERE rowid IN (SELECT e.rowid FROM {table} AS e WHERE e.rowid IN (SELECT CAST(value AS INTEGER) FROM json_each(?)) AND {predicate})"), params![serde_json::to_string(keys)?,cutoff])?)
    }
    /// Bound SQL execution and roll back interrupted writes. The caller holds
    /// the owner mutex; no other statement can inherit this temporary handler.
    /// Commit/fsync and rollback are not preemptible SQLite VM work.
    pub fn retention_step<T>(
        &mut self,
        limit: std::time::Duration,
        action: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        let until = std::time::Instant::now() + limit;
        let busy_ms: i64 = self
            .sqlite
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
        // Busy waiting does not execute VM opcodes and cannot be interrupted by
        // the progress handler. Yield to the next night instead of waiting.
        self.sqlite.busy_timeout(std::time::Duration::ZERO)?;
        self.sqlite
            .progress_handler(1000, Some(move || std::time::Instant::now() >= until))?;
        let result = (|| {
            self.sqlite.execute_batch("BEGIN IMMEDIATE")?;
            let value = action(self)?;
            anyhow::ensure!(std::time::Instant::now() < until, "retention write budget");
            self.sqlite.execute_batch("COMMIT")?;
            Ok(value)
        })();
        self.sqlite.progress_handler(0, None::<fn() -> bool>)?;
        if result.is_err() && !self.sqlite.is_autocommit() {
            self.sqlite.execute_batch("ROLLBACK")?;
        }
        self.sqlite
            .busy_timeout(std::time::Duration::from_millis(busy_ms as u64))?;
        result
    }
    pub fn retention_vacuum(&self, pages: usize) -> Result<usize> {
        anyhow::ensure!((1..=100).contains(&pages), "vacuum chunk out of bounds");
        let before: i64 = self
            .sqlite
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        // Drain the returned rows: SQLite incremental vacuum may return once per page.
        let mut stmt = self
            .sqlite
            .prepare(&format!("PRAGMA incremental_vacuum({pages})"))?;
        let mut rows = stmt.query([])?;
        while rows.next()?.is_some() {}
        let after: i64 = self
            .sqlite
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        Ok(before.saturating_sub(after) as usize)
    }
    pub fn retention_auto_vacuum(&self) -> Result<i64> {
        Ok(self
            .sqlite
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?)
    }
}

impl Store {
    pub fn retention_tables() -> &'static [&'static str; 3] {
        &RETENTION_TABLES
    }
    pub fn retention_bundle_trips(&self) -> Result<Vec<Value>> {
        Ok(self.sqlite.prepare("SELECT * FROM runtime_first_turn_watch WHERE first_turn_missing_tripped_at IS NOT NULL AND bundle_dir IS NOT NULL AND trip_event_seq IS NOT NULL ORDER BY first_turn_missing_tripped_at DESC")?
            .query_map([], raw_row)?.collect::<rusqlite::Result<_>>()?)
    }
}
