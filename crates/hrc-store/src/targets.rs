use crate::{Store, stored_intent, timestamp};
use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use serde_json::Value;
impl Store {
    /// Addressed work can never be served by this latest attempt. Binding and
    /// runtime liveness deliberately do not participate: eviction leaves BOUND.
    pub fn participant_host_not_serving(&self, scope: &str, lane: &str) -> Result<bool> {
        let Some(reservation) = self.participant_reservation(scope, lane)? else {
            return Ok(false);
        };
        if reservation["state"] != "held" {
            return Ok(false);
        }
        let registration = self.participant_registration_by_scope(scope)?;
        let attempt = match registration.filter(|r| r["lane_ref"] == crate::storage_lane(lane)) {
            Some(reg) => self.participant_latest_attempt(
                reg["registration_id"]
                    .as_str()
                    .context("registration identity")?,
            )?,
            None => None,
        };
        Ok(attempt.is_none_or(|a| {
            matches!(
                a["state"].as_str(),
                Some("SUPERSEDED" | "ABANDONED" | "TERMINAL")
            ) || (a["state"] != "ACTIVE" && a["establishment_work_state"] == "exhausted")
        }))
    }

    pub fn target_birth_refusal(&self, scope: &str, lane: &str) -> Result<Option<String>> {
        let reservation=self.sqlite.query_row("SELECT reservation_id,state FROM participant_address_reservations WHERE scope_ref=? AND lane_ref=?",[scope,lane],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
        let Some((reservation, state)) = reservation else {
            return Ok(None);
        };
        if state != "held" {
            return Ok(None);
        }
        let live=self.sqlite.query_row("SELECT host_incarnation_id,state FROM participant_host_bindings WHERE reservation_id=? AND state IN ('BINDING','BOUND','DETACHED','RETIRING')",[reservation],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
        Ok(Some(match live {
            None => format!(
                "{scope} is a reserved host address with no live incarnation; the obligation stays open and no substitute runtime is born"
            ),
            Some((host, state)) => format!(
                "{scope} is bound to host incarnation {host} ({state}); its own runtime serves this address"
            ),
        }))
    }
    pub fn update_session_intent(&self, host: &str, intent: &Value) -> Result<Value> {
        let now = timestamp();
        let tx = self.sqlite.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE sessions SET last_applied_intent_json=?,updated_at=? WHERE host_session_id=?",
            [stored_intent(intent), now.clone(), host.to_owned()],
        )?;
        let session = self
            .session(host)?
            .context("target session disappeared after intent update")?;
        if changed > 0 {
            crate::append_event(
                &tx,
                &crate::EventWrite {
                    ts: &now,
                    host_session_id: session["hostSessionId"].as_str(),
                    scope_ref: session["scopeRef"].as_str(),
                    lane_ref: session["laneRef"].as_str().map(crate::storage_lane),
                    generation: session["generation"].as_i64(),
                    category: "session",
                    event_kind: "session.changed",
                    payload_json: &serde_json::json!({"cause":"session_intent_updated"})
                        .to_string(),
                    ..Default::default()
                },
            )?;
        }
        tx.commit()?;
        Ok(session)
    }
}
