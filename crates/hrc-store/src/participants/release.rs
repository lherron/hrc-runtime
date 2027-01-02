use super::{abandon_attempt, raw_row, reservation_at};
use crate::{
    EventWrite, Store, append_event, append_event_at, status, storage_lane, timestamp,
    usable_conversation,
};
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

pub enum ParticipantRelease {
    Released(Value),
    Refused {
        code: &'static str,
        message: &'static str,
        detail: Value,
    },
}

impl Store {
    pub fn release_participant_address(
        &mut self,
        scope: &str,
        lane: &str,
        home: &str,
        principal: &str,
        reason: &str,
    ) -> Result<ParticipantRelease> {
        let lane = storage_lane(lane);
        let tx = self
            .sqlite
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let refused = |code, message, detail| {
            Ok(ParticipantRelease::Refused {
                code,
                message,
                detail,
            })
        };
        let Some(reservation) = reservation_at(&tx, scope, lane)? else {
            return refused(
                "unknown_reservation",
                "no participant reservation for this address",
                json!({"scopeRef":scope,"laneRef":lane}),
            );
        };
        let id = reservation["reservation_id"]
            .as_str()
            .context("reservation identity")?;
        let mut detail = json!({
            "scopeRef":scope, "laneRef":lane, "reservationId":id,
            "homeNodeId":reservation["home_node_id"], "state":reservation["state"],
            "releasedAt":reservation["released_at"], "releasedBy":reservation["released_by"],
            "releaseReason":reservation["release_reason"],
        });
        if reservation["home_node_id"] != home {
            return refused(
                "reservation_not_home",
                "release this reservation on its home node",
                detail,
            );
        }
        if reservation["state"] != "held" {
            return refused(
                "already_released",
                "participant address is already released",
                detail,
            );
        }
        let registration: Option<String> = tx.query_row(
            "SELECT registration_id FROM participant_registrations WHERE scope_ref=? AND lane_ref=?",
            [scope, lane],
            |row| row.get(0),
        ).optional()?;
        // A binding whose runtime row is gone (pruned) or ended has no host
        // left to end it through its own lifecycle, since the self-brokered
        // launch path is retired. Release retires it; a refusal below rolls
        // this back with the transaction.
        let now = timestamp();
        let orphaned = tx.execute(
            &format!(
                "UPDATE participant_host_bindings
                 SET state='RETIRED',retired_at=?1,disposition_reason='address_released_orphan',updated_at=?1
                 WHERE reservation_id=?2 AND state IN ('BINDING','BOUND','DETACHED','RETIRING')
                   AND runtime_id IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM runtimes r
                                   WHERE r.runtime_id=participant_host_bindings.runtime_id AND r.{})",
                status::live_sql()
            ),
            params![now, id],
        )?;
        let host_live: bool = tx.query_row(
            &format!(
                "SELECT EXISTS (
                SELECT 1 FROM participant_host_bindings
                WHERE reservation_id=?1 AND state IN ('BINDING','BOUND','DETACHED','RETIRING')
            ) OR EXISTS (
                SELECT 1 FROM participant_registration_attempts a
                WHERE a.registration_id=?2 AND (a.state='ACTIVE' OR (
                    a.initial_activation_confirmed_at IS NOT NULL AND EXISTS (
                        SELECT 1 FROM runtimes WHERE runtime_id=a.runtime_id AND {}
                    )
                ))
            )",
                status::live_sql()
            ),
            params![id, registration],
            |row| row.get(0),
        )?;
        if host_live {
            return refused(
                "participant_host_live",
                "end the participant host through its own lifecycle before release",
                detail,
            );
        }
        let (host, generation, conversation): (String, i64, Option<String>) = tx
            .query_row(
                "SELECT s.host_session_id,s.generation,
                        CASE WHEN s.continuation_reuse_disabled=0 THEN s.continuation_json END FROM continuities c
             JOIN sessions s ON s.host_session_id=c.active_host_session_id
             WHERE c.scope_ref=? AND c.lane_ref=?",
                [scope, lane],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .context("participant address has no current session")?;
        let attempts = {
            let mut stmt = tx.prepare(
                "SELECT * FROM participant_registration_attempts
                 WHERE registration_id=? AND state NOT IN ('ABANDONED','TERMINAL','SUPERSEDED')",
            )?;
            stmt.query_map([&registration], raw_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for attempt in &attempts {
            // A release only fails rows left starting. The launch-failure
            // path also updates materialized rows after exhausted replay.
            abandon_attempt(&tx, attempt, "address_released", &now)?;
        }
        tx.execute(
            "UPDATE participant_address_reservations
             SET state='released',released_at=?1,released_by=?2,release_reason=?3,updated_at=?1
             WHERE reservation_id=?4",
            params![now, principal, reason, id],
        )?;
        let abandoned = attempts.len();
        append_event(
            &tx,
            &EventWrite {
                ts: &now,
                host_session_id: Some(&host),
                generation: Some(generation),
                scope_ref: Some(scope),
                lane_ref: Some(lane),
                category: "participant",
                event_kind: "participant.address_released",
                payload_json: &json!({
                    "reservationId":id, "registrationId":registration,
                    "reason":reason, "releasedBy":principal, "abandonedAttempts":abandoned,
                    "retiredOrphanBindings":orphaned,
                })
                .to_string(),
                ..Default::default()
            },
        )?;
        // HRC may start the seat again, so its saved conversation counts again.
        // Other nodes reread a seat record on `session.*` only (T-18575 §2.1).
        let usable = conversation
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|saved| usable_conversation(&saved).is_some());
        if usable {
            append_event_at(
                &tx,
                &json!({"hostSessionId":host,"scopeRef":scope,"laneRef":lane,"generation":generation}),
                "session.continuation_changed",
                &json!({"hostSessionId":host,"hasRun":true,"hasResumableContinuation":true}),
                &now,
            )?;
        }
        tx.commit()?;
        detail["state"] = "released".into();
        detail["releasedAt"] = now.into();
        detail["releasedBy"] = principal.into();
        detail["releaseReason"] = reason.into();
        detail["abandonedAttempts"] = abandoned.into();
        detail["retiredOrphanBindings"] = orphaned.into();
        Ok(ParticipantRelease::Released(detail))
    }
}
