//! HRC-owned execution state for wrkq Stop gates and local enqueue hints.
//! Collaboration envelopes remain exclusively in wrkq.
use super::{Store, timestamp};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
impl Store {
    pub fn mail_runtime(&self, id: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .sqlite
            .query_row(
                "SELECT scope_ref,lane_ref FROM runtimes WHERE runtime_id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }
    pub fn mail_hint(&self, runtime: &str, target: &str) -> Result<Option<(i64, &'static str)>> {
        let tx = self.sqlite.unchecked_transaction()?;
        let count:i64=tx.query_row("SELECT COUNT(*) FROM submission_admissions WHERE runtime_id=? AND door='enqueue' AND envelope_id IS NOT NULL AND disposition IS NULL",[runtime],|r|r.get(0))?;
        if count == 0 {
            return Ok(None);
        }
        let previous: Option<(Option<String>, i64)> = tx
            .query_row(
                "SELECT last_hint_at,last_count FROM hrcmail_seat_hints WHERE runtime_id=?",
                [runtime],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let now = chrono::Utc::now();
        let reason = match previous {
            None => "first",
            Some((_, old)) if old != count => "count_changed",
            Some((Some(at), _))
                if chrono::DateTime::parse_from_rfc3339(&at).is_ok_and(|at| {
                    now.signed_duration_since(at).num_milliseconds() >= 120_000
                }) =>
            {
                "periodic"
            }
            Some((None, _)) if now.timestamp_millis() >= 120_000 => "periodic",
            _ => return Ok(None),
        };
        tx.execute("INSERT INTO hrcmail_seat_hints(runtime_id,target_session_ref,hint_count,last_hint_at,last_count) VALUES(?,?,1,?,?) ON CONFLICT(runtime_id) DO UPDATE SET target_session_ref=excluded.target_session_ref,hint_count=hrcmail_seat_hints.hint_count+1,last_hint_at=excluded.last_hint_at,last_count=excluded.last_count",params![runtime,target,timestamp(),count])?;
        tx.commit()?;
        Ok(Some((count, reason)))
    }
    pub fn mail_stop(&self, runtime: &str, target: &str, blocking: &[Value]) -> Result<Value> {
        let tx = self.sqlite.unchecked_transaction()?;
        let previous:Option<(i64,i64,i64,String)>=tx.query_row("SELECT observed_envelope_seq,refusal_count,total_refusal_count,updated_at FROM hrcmail_stop_refusals WHERE runtime_id=?",[runtime],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        let (seen, old, total, refused_at) = previous.unwrap_or_default();
        if blocking.is_empty() {
            return Ok(
                json!({"decision":"allow","reason":"clear","runtimeId":runtime,"targetSessionRef":target,"unackedCount":0,"refusalCount":old,"totalRefusalCount":total}),
            );
        }
        let newest = blocking
            .iter()
            .filter_map(|e| e["id"].as_str()?.strip_prefix("EN-")?.parse::<i64>().ok())
            .max()
            .unwrap_or(0);
        let (reports, rest): (Vec<&Value>, Vec<&Value>) =
            blocking.iter().partition(|e| e["reportRequired"] == true);
        // A brief stays open for the whole task, so its refusals count per turn.
        let restart = newest > seen
            || !reports.is_empty()
                && tx
                    .query_row(
                        "SELECT ts FROM hrc_events INDEXED BY idx_hrc_events_runtime_seq WHERE runtime_id=? AND event_kind='turn.started' ORDER BY hrc_seq DESC LIMIT 1",
                        [runtime],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .is_some_and(|started| started > refused_at);
        let refusal = (if restart { 1 } else { old + 1 }).min(3);
        let total = (total + 1).min(50);
        let now = timestamp();
        tx.execute("INSERT INTO hrcmail_stop_refusals(runtime_id,target_session_ref,observed_envelope_seq,refusal_count,total_refusal_count,created_at,updated_at) VALUES(?,?,?,?,?,?,?) ON CONFLICT(runtime_id) DO UPDATE SET target_session_ref=excluded.target_session_ref,observed_envelope_seq=excluded.observed_envelope_seq,refusal_count=excluded.refusal_count,total_refusal_count=excluded.total_refusal_count,updated_at=excluded.updated_at",params![runtime,target,newest,refusal,total,now,now])?;
        tx.commit()?;
        let reason = if total >= 50 {
            "hard_cap".to_owned()
        } else if refusal >= 3 {
            "refusal_cap".to_owned()
        } else {
            let mut lines: Vec<String> = reports.iter().map(|e| report_owed(e)).collect();
            if !rest.is_empty() {
                lines.extend(unanswered(&rest, refusal));
            }
            clip(&lines.join("\n"), 4096)
        };
        Ok(
            json!({"decision":if total>=50||refusal>=3{"allow"}else{"block"},"reason":reason,"runtimeId":runtime,"targetSessionRef":target,"unackedCount":blocking.len(),"refusalCount":refusal,"totalRefusalCount":total}),
        )
    }
}
fn sender(envelope: &Value) -> &str {
    envelope["from"]["scopeRef"]
        .as_str()
        .or_else(|| envelope["from"]["principalRef"].as_str())
        .unwrap_or_default()
}

/// The three ways to finish with a brief that only a report naming it clears.
/// The defer is timed because an untimed one would leave the gate off.
fn report_owed(envelope: &Value) -> String {
    let id = envelope["id"].as_str().unwrap_or_default();
    let room = envelope["roomKey"].as_str().unwrap_or_default();
    let from = sender(envelope);
    let to = envelope["replyTo"].as_str().unwrap_or(from);
    format!(
        "Turn finish paused: report owed on {id} ({room}, from {from}).\n\
         - Finished?  prae room say {room} --to {to} --discharges {id} - <<'EOF'\n\
         - Already reported?  prae room say {id} --to {to} --note --discharges {id} -m 'reported in EN-…'\n\
         - Waiting on someone, or on your own run?  prae room mail defer {id} --reason '…' --retry-after 30m"
    )
}

fn unanswered(blocking: &[&Value], refusal: i64) -> Vec<String> {
    let count = blocking.len();
    let noun = if count == 1 { "envelope" } else { "envelopes" };
    let mut lines = vec![format!(
        "Turn finish paused: {count} unanswered {noun} remain (refusal {refusal}/3)."
    )];
    for envelope in blocking.iter().take(8) {
        let body = envelope["body"]
            .as_str()
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!(
            "- {} from {}: {}",
            clip(envelope["roomKey"].as_str().unwrap_or_default(), 80),
            clip(sender(envelope), 120),
            clip(&body, 160)
        ));
    }
    if count > 8 {
        lines.push(format!("- … and {} more", count - 8));
    }
    lines.push("Run `prae room mail find --to me`, then read `prae room mail get <EN-id> --json` for the body, replyTo and etag. Reply (`prae room say <EN-id> --to <replyTo> - <<'EOF'`) or defer (`prae room mail defer <EN-id> --reason '<why>' --if-match <etag>`) every envelope before stopping. Replying IS the ack; deferred envelopes leave this gate.".into());
    lines
}

fn clip(value: &str, max: usize) -> String {
    if value.encode_utf16().count() <= max {
        return value.into();
    }
    let mut n = 0;
    let prefix: String = value
        .chars()
        .take_while(|c| {
            n += c.len_utf16();
            n < max
        })
        .collect();
    format!("{prefix}…")
}

/// Both native hook paths share the same hint wording; every seat is on prae.
pub fn mail_hint_text(count: i64) -> String {
    let noun = if count == 1 {
        "envelope is"
    } else {
        "envelopes are"
    };
    let (inbox, read, reply) = (
        "prae room mail find --to me",
        "prae room mail get EN-xxxxx",
        "prae room say <EN-id> --to <replyTo> - <<'EOF'",
    );
    format!(
        "Mail hint from HRC: {count} {noun} waiting for this seat. Run `{inbox}` to see them and `{read}` to read one. Replying with `{reply}` answers it now; anything unanswered presents at turn end."
    )
}
