//! Durable seat → successor obligations. Rows and ledger changes commit together.
use crate::{Store, append_session_event, canonical_lane, storage_lane};
use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

/// A refusal whose detail names the handoffs involved.
#[derive(Debug)]
pub struct HandoffRefusal {
    pub code: &'static str,
    pub message: String,
    pub detail: Value,
}
impl std::fmt::Display for HandoffRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for HandoffRefusal {}

/// The handoff was written before the seat's current generation began, so the
/// generation that is now writing has not read it.
fn unread(pending: &Value) -> HandoffRefusal {
    let (id, etag) = (pending["id"].as_str().unwrap_or(""), &pending["etag"]);
    let title = match pending["title"].as_str().unwrap_or("").trim() {
        "" => String::new(),
        title => format!(" ({title})"),
    };
    let acknowledge = format!(
        "prae seat handoff acknowledge {id} --if-match {etag} -m 'Consumed; <retained context>'"
    );
    HandoffRefusal {
        code: "handoff_pending",
        message: format!(
            "an earlier generation of this seat left {id}{title}, etag {etag}, and it is not acknowledged. Read it with `prae seat handoff get {id} --json`, then run `{acknowledge}`"
        ),
        detail: json!({"pending":{"id":id,"etag":etag,"title":pending["title"],"createdAt":pending["createdAt"]},"acknowledge":acknowledge}),
    }
}

const COLUMNS: &str =
    "id,scope_ref,lane_ref,title,body,state,etag,created_at,acknowledged_at,note,legacy_scope";
fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(
        json!({"id":r.get::<_,String>(0)?,"scopeRef":r.get::<_,String>(1)?,
        "laneRef":canonical_lane(&r.get::<_,String>(2)?),"title":r.get::<_,String>(3)?,
        "body":r.get::<_,String>(4)?,"state":r.get::<_,String>(5)?,"etag":r.get::<_,i64>(6)?,
        "createdAt":r.get::<_,String>(7)?,"acknowledgedAt":r.get::<_,Option<String>>(8)?,
        "note":r.get::<_,String>(9)?,"legacyScope":r.get::<_,Option<String>>(10)?}),
    )
}
impl Store {
    pub fn seat_handoff(&self, id: &str) -> Result<Option<Value>> {
        Ok(self
            .sqlite
            .query_row(
                &format!("SELECT {COLUMNS} FROM seat_handoffs WHERE id=?"),
                [id],
                row,
            )
            .optional()?)
    }
    /// A full id, or a prefix with at least 8 hex digits that matches exactly
    /// one handoff. `seat` (scope, lane) limits which handoffs a prefix can match.
    pub fn resolve_seat_handoff(
        &self,
        id: &str,
        seat: Option<(&str, &str)>,
    ) -> Result<Option<Value>> {
        if let Some(value) = self.seat_handoff(id)? {
            return Ok(Some(value));
        }
        let is_prefix = id.strip_prefix("H-").is_some_and(|rest| {
            rest.chars()
                .all(|c| matches!(c, '0'..='9' | 'a'..='f' | '-'))
                && rest.chars().filter(|c| *c != '-').count() >= 8
        });
        if !is_prefix {
            return Ok(None);
        }
        // 'g' sorts after every character an id can hold.
        let mut stmt = self.sqlite.prepare(&format!(
            "SELECT {COLUMNS} FROM seat_handoffs WHERE id>=?1 AND id<?1||'g' AND (?2 IS NULL OR (scope_ref=?2 AND lane_ref=?3)) ORDER BY created_at DESC,id DESC"
        ))?;
        let mut found = stmt
            .query_map(
                params![id, seat.map(|s| s.0), seat.map(|s| storage_lane(s.1))],
                row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if found.len() > 1 {
            let matches: Vec<_> = found
                .iter()
                .map(|v| json!({"id":v["id"],"title":v["title"],"state":v["state"],"scopeRef":v["scopeRef"]}))
                .collect();
            let ids: Vec<_> = found.iter().filter_map(|v| v["id"].as_str()).collect();
            return Err(HandoffRefusal {
                code: "handoff_ambiguous",
                message: format!("{id} matches {}; use a full id", ids.join(", ")),
                detail: json!({"matches":matches}),
            }
            .into());
        }
        Ok(found.pop())
    }
    pub fn list_seat_handoffs(
        &self,
        scope: Option<&str>,
        lane: Option<&str>,
        project: Option<&str>,
        all: bool,
    ) -> Result<Vec<Value>> {
        let mut clauses = Vec::new();
        let mut values: Vec<&str> = Vec::new();
        if let Some(scope) = scope {
            clauses.push("scope_ref=?");
            values.push(scope);
        }
        if let Some(lane) = lane {
            clauses.push("lane_ref=?");
            values.push(storage_lane(lane));
        }
        if let Some(project) = project {
            clauses.push("project_id=?");
            values.push(project);
        }
        if !all {
            clauses.push("state='pending'");
        }
        let filter = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let mut stmt = self.sqlite.prepare(&format!(
            "SELECT {COLUMNS} FROM seat_handoffs{filter} ORDER BY created_at DESC,id DESC"
        ))?;
        Ok(stmt
            .query_map(rusqlite::params_from_iter(values), row)?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn pending_seat_handoff(&self, scope: &str, lane: &str) -> Result<Option<Value>> {
        Ok(self.sqlite.query_row(&format!("SELECT {COLUMNS} FROM seat_handoffs WHERE scope_ref=? AND lane_ref=? AND state='pending'"), params![scope,storage_lane(lane)],row).optional()?)
    }
    /// Pending wins; acknowledged metadata remains visible for 24 hours.
    pub fn projected_seat_handoff(
        &self,
        scope: &str,
        lane: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Value>> {
        let value = self.sqlite.query_row(
            "SELECT id,state,acknowledged_at FROM seat_handoffs WHERE scope_ref=? AND lane_ref=? ORDER BY (state='pending') DESC,created_at DESC,id DESC LIMIT 1",
            params![scope,storage_lane(lane)],
            |r| Ok(json!({"id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"acknowledgedAt":r.get::<_,Option<String>>(2)?})),
        ).optional()?;
        Ok(value.filter(|v| {
            v["state"] == "pending"
                || v["acknowledgedAt"]
                    .as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|at| at.with_timezone(&Utc) + Duration::hours(24) > now)
        }))
    }
    /// Projected seat-record handoff `{id, state, expiresAt}` (T-18593 Part 1).
    /// `expiresAt` is null when pending, and `acknowledgedAt + 24h` when acknowledged.
    pub fn seat_record_handoff(
        &self,
        scope: &str,
        lane: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Value>> {
        let Some(h) = self.projected_seat_handoff(scope, lane, now)? else {
            return Ok(None);
        };
        let expires_at = if h["state"] == "pending" {
            Value::Null
        } else {
            h["acknowledgedAt"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|at| {
                    (at.with_timezone(&Utc) + Duration::hours(24))
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                        .into()
                })
                .unwrap_or(Value::Null)
        };
        Ok(Some(json!({
            "id": h["id"],
            "state": h["state"],
            "expiresAt": expires_at,
        })))
    }
    /// A seat's own pending handoff is replaced: no successor has read it. One
    /// from an earlier generation is refused until this one acknowledges it.
    pub fn create_seat_handoff(
        &mut self,
        scope: &str,
        lane: &str,
        title: &str,
        body: &str,
    ) -> Result<Value> {
        ensure!(
            !body.trim().is_empty(),
            "handoff_invalid: body must not be empty"
        );
        let session = self
            .continuity_session(scope, storage_lane(lane))?
            .ok_or_else(|| anyhow::anyhow!("handoff_unknown_seat"))?;
        let identity = crate::derive_identity(scope);
        let project = identity["projectId"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("handoff_invalid: project seat required"))?;
        let tx = Transaction::new_unchecked(&self.sqlite, TransactionBehavior::Immediate)?;
        let id = format!("H-{}", uuid::Uuid::new_v4());
        let replaced = self.pending_seat_handoff(scope, lane)?;
        if let Some(old) = &replaced {
            // Both are `timestamp()` strings, which sort by time.
            if old["createdAt"].as_str() < session["createdAt"].as_str() {
                return Err(unread(old).into());
            }
            tx.execute("UPDATE seat_handoffs SET state='acknowledged',etag=etag+1,acknowledged_at=?,note=? WHERE id=?", params![crate::timestamp(),format!("Replaced by {id} before a successor read it"),old["id"].as_str()])?;
            append_session_event(
                &tx,
                &session,
                "session.handoff.changed",
                &json!({"id":old["id"],"state":"acknowledged","replacedBy":id}),
            )?;
        }
        tx.execute("INSERT INTO seat_handoffs(id,scope_ref,lane_ref,project_id,title,body,state,created_at) VALUES (?,?,?,?,?,?,'pending',?)", params![id,scope,storage_lane(lane),project,title,body,crate::timestamp()])?;
        append_session_event(
            &tx,
            &session,
            "session.handoff.changed",
            &json!({"id":id,"state":"pending"}),
        )?;
        let mut value = self.seat_handoff(&id)?.unwrap();
        if let Some(old) = replaced {
            value["replaced"] = json!({"id":old["id"],"title":old["title"]});
        }
        tx.commit()?;
        Ok(value)
    }
    pub fn acknowledge_seat_handoff(&mut self, id: &str, etag: i64, note: &str) -> Result<Value> {
        let tx = Transaction::new_unchecked(&self.sqlite, TransactionBehavior::Immediate)?;
        let value = self
            .resolve_seat_handoff(id, None)?
            .ok_or_else(|| anyhow::anyhow!("handoff_not_found"))?;
        let id = value["id"].as_str().unwrap();
        ensure!(
            value["etag"].as_i64() == Some(etag),
            "handoff_stale: etag does not match"
        );
        ensure!(value["state"] == "pending", "handoff_not_pending");
        let changed = tx.execute("UPDATE seat_handoffs SET state='acknowledged',etag=etag+1,acknowledged_at=?,note=? WHERE id=? AND etag=? AND state='pending'", params![crate::timestamp(),note,id,etag])?;
        if changed != 1 {
            bail!("handoff_stale");
        }
        if let Some(session) = self.continuity_session(
            value["scopeRef"].as_str().unwrap(),
            storage_lane(value["laneRef"].as_str().unwrap()),
        )? {
            append_session_event(
                &tx,
                &session,
                "session.handoff.changed",
                &json!({"id":id,"state":"acknowledged"}),
            )?;
        }
        let value = self.seat_handoff(id)?.unwrap();
        tx.commit()?;
        Ok(value)
    }
}
