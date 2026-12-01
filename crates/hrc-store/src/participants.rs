//! Direct participant identity allocation. Profile/hosting effects happen later.
mod release;
mod succession;
use crate::{Store, derive_identity, timestamp};
use anyhow::{Context, Result};
pub use release::ParticipantRelease;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use uuid::Uuid;

/// The lifecycle owner of a participant HRC registers and starts itself
/// (T-13434 section 6). Every other registration is externally owned.
pub const HRC_LAUNCHED: &str = "hrc-launched";
const EXTERNALLY_OWNED: &str = "externally-owned";

/// Evidence that the predecessor of an hrc-launched allocation is gone.
pub enum PredecessorEvidence<'a> {
    /// HRC's own statement, made under its start gate, that the processes it
    /// launched for the predecessor are gone. It admits a succession over an
    /// hrc-launched registration only.
    Gone { detail: &'a str },
    /// A transport probe of an externally-owned predecessor's endpoint, made
    /// outside the store lock. Only `transport_dead` for the attempt that is
    /// still current admits the cutover.
    Probe {
        attempt_id: &'a str,
        outcome: &'a str,
        detail: &'a str,
    },
}
pub enum ParticipantAbandon {
    /// `changed` is false for a replay over an already abandoned attempt.
    Abandoned {
        changed: bool,
    },
    Refused(Value),
}

pub enum ParticipantJoin {
    Registered(Value),
    Refused(Value),
    /// Admitted durable replacement, awaiting fresh transport evidence.
    Succession {
        registration: Value,
        attempt: Value,
    },
}
/// A refusal that no retry can change: the durable rows disagree, and nothing
/// the scheduler waits for will make them agree. Establishment work exhausts
/// on its first answer instead of spending its whole budget (T-10741).
#[derive(Debug)]
pub struct ParticipantBookkeepingConflict(pub String);
impl std::fmt::Display for ParticipantBookkeepingConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ParticipantBookkeepingConflict {}
fn bookkeeping_conflict(detail: String) -> anyhow::Error {
    ParticipantBookkeepingConflict(format!(
        "participant runtime bookkeeping conflicts with the committed attempt: {detail}"
    ))
    .into()
}
/// JS template rendering of a row value: absent is `undefined`.
fn js(v: &Value) -> String {
    match v {
        Value::Null => "undefined".into(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}
/// assertExistingParticipantRuntime: `Ok(false)` is the same attempt,
/// `Ok(true)` a same-binding, higher-epoch successor that advances the runtime.
fn advances_existing_runtime(
    db: &Connection,
    runtime: &Value,
    reg: &Value,
    attempt: &Value,
    descriptor: &Value,
) -> Result<bool> {
    if runtime["status"] == "terminated" {
        return Err(bookkeeping_conflict(format!(
            "runtime {} is terminated ({})",
            js(&runtime["runtime_id"]),
            runtime["lifecycle_terminal_reason"]
                .as_str()
                .unwrap_or("reason unrecorded")
        )));
    }
    let conflicts: Vec<String> = [
        ("hostSessionId", "host_session_id"),
        ("scopeRef", "scope_ref"),
        ("laneRef", "lane_ref"),
        ("generation", "generation"),
    ]
    .iter()
    .filter(|(_, column)| runtime[*column] != reg[*column])
    .map(|(field, column)| {
        format!(
            "{field} runtime={} registration={}",
            js(&runtime[*column]),
            js(&reg[*column])
        )
    })
    .collect();
    if !conflicts.is_empty() {
        return Err(bookkeeping_conflict(conflicts.join("; ")));
    }
    if runtime["active_operation_id"] == attempt["operation_id"]
        && runtime["active_invocation_id"] == attempt["invocation_id"]
        && runtime["selected_profile_hash"] == descriptor["descriptorHash"]
    {
        return Ok(false);
    }
    // The prior invocation is immutable evidence that the shared runtime
    // belongs to the same binding; a larger committed attach epoch is the
    // only operation allowed to advance it.
    let prior = if !runtime["active_invocation_id"].is_null()
        && reg["continuity_policy"] == "host-incarnation"
        && !attempt["host_binding_id"].is_null()
    {
        runtime["runtime_state_json"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .map(|state| state["participantRegistration"].clone())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let (prior_attempt, prior_epoch) = (&prior["attemptId"], &prior["attachEpoch"]);
    if prior_attempt.is_null() || !prior_epoch.is_number() {
        return Err(bookkeeping_conflict(format!(
            "runtime {} names no prior participant attempt to advance from (activeInvocationId={})",
            js(&runtime["runtime_id"]),
            runtime["active_invocation_id"].as_str().unwrap_or("none")
        )));
    }
    if attempt["attach_epoch"].as_f64() <= prior_epoch.as_f64() {
        return Err(bookkeeping_conflict(format!(
            "attachEpoch {} does not advance the runtime's committed epoch {prior_epoch}",
            js(&attempt["attach_epoch"])
        )));
    }
    let predecessor = db
        .query_row(
            "SELECT * FROM participant_registration_attempts WHERE attempt_id=?",
            [prior_attempt
                .as_str()
                .map_or_else(|| prior_attempt.to_string(), str::to_owned)],
            raw_row,
        )
        .optional()?;
    if !predecessor.is_some_and(|p| {
        p["host_binding_id"] == attempt["host_binding_id"]
            && p["invocation_id"] == runtime["active_invocation_id"]
            && p["operation_id"] == runtime["active_operation_id"]
            && ["ABANDONED", "TERMINAL", "SUPERSEDED"]
                .iter()
                .any(|s| p["state"] == *s)
    }) {
        return Err(ParticipantBookkeepingConflict(
            "participant runtime advance lacks an absorbing same-binding predecessor".into(),
        )
        .into());
    }
    Ok(true)
}
fn uuid(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4())
}
pub(crate) fn raw_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    use rusqlite::types::ValueRef;
    let mut out = serde_json::Map::new();
    for index in 0..row.as_ref().column_count() {
        let value = match row.get_ref(index)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) => n.into(),
            ValueRef::Real(n) => json!(n),
            ValueRef::Text(s) => String::from_utf8_lossy(s).into_owned().into(),
            ValueRef::Blob(_) => {
                return Err(rusqlite::Error::InvalidColumnType(
                    index,
                    row.as_ref().column_name(index)?.into(),
                    rusqlite::types::Type::Blob,
                ));
            }
        };
        out.insert(row.as_ref().column_name(index)?.into(), value);
    }
    Ok(out.into())
}
fn registration(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT * FROM participant_registrations WHERE registration_id=?",
            [id],
            raw_row,
        )
        .optional()?)
}
fn reservation_at(db: &Connection, scope: &str, lane: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT * FROM participant_address_reservations WHERE scope_ref=? AND lane_ref=?",
            [scope, lane],
            raw_row,
        )
        .optional()?)
}

/// Registrations are unique by scope. An alternate lane declaration cannot
/// reuse the retained registration of a released address.
fn released_registration_refusal(
    db: &Connection,
    scope: &str,
    lane: &str,
) -> Result<Option<ParticipantJoin>> {
    let released: Option<String> = db.query_row(
        "SELECT reservation_id FROM participant_address_reservations
         WHERE scope_ref=?1 AND state='released' AND
         (lane_ref=?2 OR lane_ref=(SELECT lane_ref FROM participant_registrations WHERE scope_ref=?1))",
        [scope, crate::storage_lane(lane)],
        |row| row.get(0),
    ).optional()?;
    Ok(released.map(|id| ParticipantJoin::Refused(json!({
        "status":"rejected",
        "reason":"participant_scope_occupied",
        "detail":format!("{scope} carries a released reservation {id}; a released address is re-claimed under a new explicit operation"),
        "observed":{"reservationState":"released"},
    }))))
}

fn latest(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(db.query_row("SELECT * FROM participant_registration_attempts WHERE registration_id=? ORDER BY attach_epoch DESC LIMIT 1",[id],raw_row).optional()?)
}
fn refusal(status: &str, reason: &str, detail: impl Into<String>) -> ParticipantJoin {
    ParticipantJoin::Refused(json!({"status":status,"reason":reason,"detail":detail.into()}))
}
fn registered(reg: &Value, attempt: &Value, created: bool) -> Result<Value> {
    let attached = attempt["prepared_profile_json"].is_string();
    let selected = attempt["continuation_selected_json"]
        .as_str()
        .map(serde_json::from_str::<Value>)
        .transpose()?;
    let carried = attempt["continuation_carried"] == 1;
    Ok(
        json!({"status":"registered","scopeRef":reg["scope_ref"],"hostSessionId":reg["host_session_id"],"generation":reg["generation"],"created":created,"resumed":reg["generation"].as_i64().is_some_and(|n|n>1)&&carried,
        "observation":{"state":if attached{"attached"}else{"attachment_pending"},"detail":if attached{"the participant address and its execution profile are durable"}else{"the participant address and reserved identities are durable; attach a broker endpoint and profile to make its work runnable"}},
        "identity":{"registrationId":reg["registration_id"],"laneRef":reg["lane_ref"],"runtimeId":attempt["runtime_id"],"attemptId":attempt["attempt_id"],"invocationId":attempt["invocation_id"],"attachEpoch":attempt["attach_epoch"],"requestId":attempt["request_id"],"operationId":attempt["operation_id"]},
        "continuation":{"carried":carried,"reason":attempt["continuation_reason"].as_str().unwrap_or("no_continuation"),"selected":selected,"resumeState":attempt["continuation_resume_state"].as_str().unwrap_or("indeterminate")}}),
    )
}
/// An externally-owned address whose bindings are all retired: HRC does not
/// succeed an external host it did not launch.
fn succession_unsupported(
    db: &Connection,
    scope: &str,
    reservation_id: &str,
) -> Result<Option<ParticipantJoin>> {
    let retired: i64 = db.query_row(
        "SELECT count(*) FROM participant_host_bindings WHERE reservation_id=?",
        [reservation_id],
        |r| r.get(0),
    )?;
    Ok((retired > 0).then(|| {
        refusal(
            "pending",
            "participant_host_succession_unsupported",
            format!(
                "{scope} has {retired} retired host binding(s); succeeding a previous incarnation at a held address requires the explicit succession procedure, which this HRC release does not yet execute"
            ),
        )
    }))
}
/// A participant attempt still authorized to reconnect or finish establishment.
pub fn attempt_can_reattach(db: &Connection, runtime_id: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM participant_registration_attempts WHERE runtime_id=? AND (state='ACTIVE' OR establishment_work_state IN ('pending','retry_wait')))",
        [runtime_id],
        |row| row.get(0),
    )?)
}

fn never_attached(db: &Connection, attempt: &Value) -> Result<bool> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtimes WHERE runtime_id=?)",
        [attempt["runtime_id"].as_str().unwrap_or("")],
        |r| r.get(0),
    )?;
    Ok(attempt["state"] == "IDENTITY_MINTED"
        && attempt["attach_socket_path"].is_null()
        && attempt["prepared_profile_json"].is_null()
        && attempt["broker_identity_json"].is_null()
        && !exists)
}
impl Store {
    /// Change a reservation's display disposition and append its observation in
    /// the caller's transaction. Replays do not change the timestamp or ledger.
    pub fn set_participant_disposition(
        db: &Connection,
        reservation_id: &str,
        disposition: Option<&str>,
        now: &str,
    ) -> Result<()> {
        let changed = db.query_row(
            "UPDATE participant_address_reservations SET disposition=?,disposition_at=CASE WHEN ? IS NULL THEN NULL ELSE COALESCE(disposition_at,?) END,updated_at=CASE WHEN ? IS NOT NULL AND disposition IS NULL THEN ? ELSE updated_at END WHERE reservation_id=? AND disposition IS NOT ? RETURNING scope_ref,lane_ref,disposition_at",
            params![disposition,disposition,now,disposition,now,reservation_id,disposition],
            |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?)),
        ).optional()?;
        if let Some((scope, lane, at)) = changed {
            crate::append_event(db, &crate::EventWrite {
                ts: now,
                host_session_id: Some("hrc-participant"),
                generation: Some(0),
                scope_ref: Some(&scope),
                lane_ref: Some(&lane),
                category: "participant",
                event_kind: "participant.disposition_changed",
                payload_json: &json!({"disposition":disposition,"dispositionAt":at,"reservationId":reservation_id}).to_string(),
                ..Default::default()
            })?;
        }
        Ok(())
    }
}

impl Store {
    /// Host-requested clear of the parked marker at an exact address (T-13189).
    /// Returns the reservation id and whether the stored value changed; the
    /// reservation, its bindings and attempts are untouched.
    pub fn unpark_participant(
        &mut self,
        scope: &str,
        lane: &str,
    ) -> Result<Option<(String, bool)>> {
        let tx = self
            .sqlite
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((id, parked)) = tx
            .query_row(
                "SELECT reservation_id,disposition IS NOT NULL FROM participant_address_reservations WHERE scope_ref=? AND lane_ref=?",
                [scope, crate::storage_lane(lane)],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        Self::set_participant_disposition(&tx, &id, None, &timestamp())?;
        tx.commit()?;
        Ok(Some((id, parked)))
    }
    /// The body has crossed the direct-registration grammar before this call.
    /// A transaction serializes local allocation and refuses occupied addresses.
    pub fn register_direct_participant(
        &mut self,
        body: &Value,
        home: &str,
    ) -> Result<ParticipantJoin> {
        let tx = self
            .sqlite
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let joined = register_direct(&tx, body, home, EXTERNALLY_OWNED)?;
        if !matches!(joined, ParticipantJoin::Refused(_)) {
            tx.commit()?;
        }
        Ok(joined)
    }
    /// HRC as the registrant (T-13434 section 6). The first allocation for a
    /// scope registers it `hrc-launched`; every later one is a host succession
    /// over the latest binding, with HRC supplying the expected predecessor and
    /// `evidence` that it is gone. One transaction: a refusal writes nothing.
    pub fn allocate_hrc_launched_participant(
        &mut self,
        body: &Value,
        home: &str,
        evidence: PredecessorEvidence<'_>,
    ) -> Result<ParticipantJoin> {
        self.allocate_hrc_launched_participant_then(body, home, evidence, |_, _| Ok(()))
    }

    /// Record launch-associated state in the allocation transaction. A failed
    /// callback rolls back registration, succession and its claim together.
    pub fn allocate_hrc_launched_participant_then(
        &mut self,
        body: &Value,
        home: &str,
        evidence: PredecessorEvidence<'_>,
        record: impl FnOnce(&Connection, &Value) -> Result<()>,
    ) -> Result<ParticipantJoin> {
        let scope = body["requestedSessionRef"]
            .as_str()
            .context("validated scope")?;
        let tx = self
            .sqlite
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let lane = body["laneRef"].as_str().unwrap_or("main");
        if let Some(refused) = released_registration_refusal(&tx, scope, lane)? {
            return Ok(refused);
        }
        let reg = tx
            .query_row(
                "SELECT * FROM participant_registrations WHERE scope_ref=?",
                [scope],
                raw_row,
            )
            .optional()?;
        let joined = match reg {
            None => register_direct(&tx, body, home, HRC_LAUNCHED)?,
            Some(reg) => succession::hrc_launched(&tx, &reg, body, evidence)?,
        };
        Ok(match joined {
            ParticipantJoin::Registered(reply) => {
                record(&tx, &reply)?;
                tx.commit()?;
                ParticipantJoin::Registered(reply)
            }
            // A freshly minted incarnation at an unregistered scope cannot
            // name a predecessor; never commit a two-phase admission here.
            ParticipantJoin::Succession { .. } => refusal(
                "pending",
                "participant_successor_gate_changed",
                "the address gained a registration during allocation",
            ),
            refused => refused,
        })
    }
    /// End an hrc-launched attempt that never reached ACTIVE (a failed or
    /// interrupted launch): abandon it, complete its establishment work so no
    /// recovery resumes it, and retire its binding. The reservation stays held.
    pub fn abandon_hrc_launched_attempt(
        &mut self,
        attempt_id: &str,
        reason: &str,
    ) -> Result<ParticipantAbandon> {
        anyhow::ensure!(!reason.trim().is_empty(), "abandon reason is required");
        let tx = self
            .sqlite
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let refused = |reason: &str, detail: String| {
            Ok(ParticipantAbandon::Refused(
                json!({"status":"rejected","reason":reason,"detail":detail}),
            ))
        };
        let Some(a) = tx
            .query_row(
                "SELECT * FROM participant_registration_attempts WHERE attempt_id=?",
                [attempt_id],
                raw_row,
            )
            .optional()?
        else {
            return refused(
                "participant_attempt_unknown",
                format!("no participant attempt {attempt_id}"),
            );
        };
        let reg = registration(&tx, a["registration_id"].as_str().unwrap_or(""))?
            .context("attempt registration")?;
        if reg["lifecycle_owner"] != HRC_LAUNCHED {
            return refused(
                "participant_not_hrc_launched",
                format!(
                    "registration {} is {}; HRC abandons only an attempt it launched",
                    js(&reg["registration_id"]),
                    js(&reg["lifecycle_owner"])
                ),
            );
        }
        let absorbing = ["ABANDONED", "TERMINAL", "SUPERSEDED"]
            .iter()
            .any(|s| a["state"] == *s);
        // Activation precedes replay. If replay exhausts during initial launch,
        // the launch still failed and owns cleanup; a completed ACTIVE seat is
        // never an abandoned start (its caller must terminate it instead).
        let failed_establishment = a["establishment_work_state"] == "exhausted";
        if !absorbing
            && !failed_establishment
            && (a["state"] == "ACTIVE" || !a["initial_activation_confirmed_at"].is_null())
        {
            return refused(
                "participant_attempt_active",
                format!(
                    "attempt {attempt_id} reached ACTIVE; ending it is a termination, not an abandoned start"
                ),
            );
        }
        let now = timestamp();
        let changed = abandon_attempt(&tx, &a, reason, &now, failed_establishment)?;
        tx.commit()?;
        Ok(ParticipantAbandon::Abandoned { changed })
    }
}

fn abandon_attempt(
    db: &Connection,
    a: &Value,
    reason: &str,
    now: &str,
    failed_establishment: bool,
) -> Result<bool> {
    let attempt_id = a["attempt_id"].as_str().context("attempt identity")?;
    let mut changed = db.execute("UPDATE participant_registration_attempts SET state='ABANDONED',disposition_reason=?,establishment_work_state='completed',establishment_next_attempt_at=NULL,establishment_last_error=?,updated_at=? WHERE attempt_id=? AND state NOT IN ('ABANDONED','TERMINAL','SUPERSEDED')",params![reason,reason,now,attempt_id])? == 1;
    changed |= db.execute("UPDATE participant_registration_attempts SET recovery_disposition='abandoned',recovery_reason=?,updated_at=? WHERE attempt_id=? AND recovery_disposition='unresolved'",params![reason,now,attempt_id])? == 1;
    if let Some(binding) = a["host_binding_id"].as_str() {
        changed |= db.execute("UPDATE participant_host_bindings SET state='RETIRED',retired_at=?,disposition_reason=?,updated_at=? WHERE binding_id=? AND state!='RETIRED'",params![now,reason,now,binding])? == 1;
    }
    db.execute("UPDATE runtimes SET status='failed',status_changed_at=?,lifecycle_terminal_reason=?,updated_at=? WHERE runtime_id=? AND (status='starting' OR ?)", params![now,reason,now,a["runtime_id"].as_str(),failed_establishment])?;
    db.execute("UPDATE runtime_operations SET status='failed',completed_at=?,updated_at=? WHERE operation_id=? AND (status='starting' OR ?)", params![now,now,a["operation_id"].as_str(),failed_establishment])?;
    db.execute("UPDATE broker_invocations SET invocation_state='failed',updated_at=? WHERE invocation_id=? AND invocation_state IN ('starting','ready')", params![now,a["invocation_id"].as_str()])?;
    Ok(changed)
}

/// Direct registration in the caller's transaction, which commits it.
/// `owner` is the new registration's lifecycle owner.
fn register_direct(
    tx: &Connection,
    body: &Value,
    home: &str,
    owner: &str,
) -> Result<ParticipantJoin> {
    let scope = body["requestedSessionRef"]
        .as_str()
        .context("validated scope")?;
    let lane = body["laneRef"].as_str().unwrap_or("main");
    if let Some(refused) = released_registration_refusal(tx, scope, lane)? {
        return Ok(refused);
    }
    let incarnation = body["hostIncarnationId"]
        .as_str()
        .context("validated incarnation")?;
    let existing = tx
        .query_row(
            "SELECT * FROM participant_registrations WHERE scope_ref=? AND host_incarnation_id=?",
            [scope, incarnation],
            raw_row,
        )
        .optional()?;
    if let Some(reg) = existing {
        let Some(attempt) = latest(tx, reg["registration_id"].as_str().unwrap_or(""))? else {
            return Ok(refusal(
                "pending",
                "participant_attempt_unavailable",
                "the registered participant has no durable attempt",
            ));
        };
        if let Some(predecessor) = body.get("expectedPredecessor") {
            if predecessor["hostIncarnationId"] == incarnation
                && predecessor["runtimeId"] == attempt["runtime_id"]
                && predecessor["generation"] == reg["generation"]
                && never_attached(tx, &attempt)?
            {
                let selected = attempt["continuation_selected_json"]
                    .as_str()
                    .map(serde_json::from_str::<Value>)
                    .transpose()?
                    .unwrap_or(Value::Null);
                if attempt["continuation_carried"] == 1
                    && selected["provider"] == "arris"
                    && selected["kind"] == "host-incarnation"
                {
                    return succession::admit(tx, &reg, &attempt, body);
                }
                let contradicts = if body["continuation"] == "fresh" {
                    attempt["continuation_carried"] == 1
                } else {
                    attempt["continuation_reason"] == "participant_fresh"
                };
                if contradicts {
                    return Ok(refusal(
                        "rejected",
                        "host_binding_precondition_failed",
                        format!(
                            "this allocation's continuation selection ({}) was made for a different continuation declaration; a selection is fixed once its attempt is allocated",
                            attempt["continuation_reason"]
                                .as_str()
                                .unwrap_or("undefined")
                        ),
                    ));
                }
                return Ok(ParticipantJoin::Registered(registered(
                    &reg, &attempt, false,
                )?));
            }
            return succession::admit(tx, &reg, &attempt, body);
        }
        return Ok(ParticipantJoin::Registered(registered(
            &reg, &attempt, false,
        )?));
    }
    let held=tx.query_row("SELECT b.reservation_id,r.scope_ref FROM participant_host_bindings b LEFT JOIN participant_address_reservations r ON r.reservation_id=b.reservation_id WHERE b.host_incarnation_id=? AND b.state IN ('BINDING','BOUND')",[incarnation],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).optional()?;
    if let Some((reservation, held_scope)) = held {
        return Ok(refusal(
            "rejected",
            "participant_host_incarnation_bound_elsewhere",
            format!(
                "host incarnation {incarnation} already holds {}; one incarnation holds at most one address",
                held_scope.unwrap_or(reservation)
            ),
        ));
    }
    let reservation = reservation_at(tx, scope, lane)?;
    let reservation_id = if let Some(ref reservation) = reservation {
        let id = reservation["reservation_id"]
            .as_str()
            .context("reservation identity")?;
        if reservation["state"] == "held" && reservation["home_node_id"] != home {
            let remote = reservation["home_node_id"].as_str().unwrap_or("");
            return Ok(ParticipantJoin::Refused(
                json!({"status":"rejected","reason":"participant_scope_bound_elsewhere","detail":format!("{scope} is reserved on {remote}; register the host there"),"observed":{"homeNodeId":remote}}),
            ));
        }
        id.to_owned()
    } else {
        let occupied=tx.query_row("SELECT c.active_host_session_id FROM continuities c WHERE c.scope_ref=? AND c.lane_ref=? AND (EXISTS (SELECT 1 FROM participant_registrations p WHERE p.scope_ref=c.scope_ref) OR EXISTS (SELECT 1 FROM runtimes r WHERE r.host_session_id=c.active_host_session_id AND r.status NOT IN ('terminated','dead','stale','crashed','detached')))",[scope,lane],|r|r.get::<_,String>(0)).optional()?;
        if let Some(host) = occupied {
            return Ok(refusal(
                "rejected",
                "participant_scope_occupied",
                format!(
                    "{scope} is occupied by a live runtime on session {host}; retire the occupant before a participant claims this address"
                ),
            ));
        }
        uuid("participant-reservation")
    };
    let occupant:Option<String>=tx.query_row("SELECT registration_id FROM participant_host_bindings WHERE reservation_id=? AND state IN ('BINDING','BOUND','DETACHED','RETIRING')",[&reservation_id],|r|r.get(0)).optional()?;
    if let Some(id) = occupant {
        let (Some(registration), Some(predecessor)) = (registration(tx, &id)?, latest(tx, &id)?)
        else {
            return Ok(refusal(
                "pending",
                "participant_attempt_unavailable",
                "the occupied participant address has no durable predecessor attempt",
            ));
        };
        if body.get("expectedPredecessor").is_none() && !never_attached(tx, &predecessor)? {
            let occupant: String=tx.query_row("SELECT host_incarnation_id FROM participant_host_bindings WHERE registration_id=? AND state IN ('BINDING','BOUND','DETACHED','RETIRING')",[&id],|r|r.get(0))?;
            let state = predecessor["state"].as_str().unwrap_or("");
            let detail = if state == "DETACHED" {
                format!(
                    "attempt DETACHED, reconnect {}; not evidence of host death or life",
                    predecessor["establishment_work_state"]
                        .as_str()
                        .unwrap_or("undefined")
                )
            } else {
                format!("attempt {state}")
            };
            return Ok(refusal(
                "rejected",
                "host_binding_conflict",
                format!(
                    "{scope} is held by host incarnation {occupant} ({detail}); an explicit matching expectedPredecessor is required"
                ),
            ));
        }
        return succession::admit(tx, &registration, &predecessor, body);
    }
    if let Some(refused) = succession_unsupported(tx, scope, &reservation_id)? {
        return Ok(refused);
    }
    let now = timestamp();
    // targets/ensure can precede the first HRC launch (mail delivery does
    // this). Adopt its provisional session in this registration transaction;
    // there has been no process, so the first process remains generation 1.
    // External registration keeps its existing allocation semantics.
    let provisional = if owner == HRC_LAUNCHED {
        tx.query_row(
            "SELECT s.* FROM continuities c JOIN sessions s ON s.host_session_id=c.active_host_session_id WHERE c.scope_ref=? AND c.lane_ref=?",
            params![scope, lane], raw_row,
        ).optional()?
    } else {
        None
    };
    if let Some(session) = &provisional {
        let used: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtimes WHERE host_session_id=?)",
            [session["host_session_id"].as_str()],
            |r| r.get(0),
        )?;
        if used {
            return Ok(refusal(
                "rejected",
                "host_binding_conflict",
                "an unregistered session with a runtime cannot be adopted as a first participant launch",
            ));
        }
    }
    let host = provisional
        .as_ref()
        .and_then(|s| s["host_session_id"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid("hsid"));
    let generation = provisional
        .as_ref()
        .and_then(|s| s["generation"].as_i64())
        .unwrap_or(1);
    let reg = uuid("participant-registration");
    let binding = uuid("participant-binding");
    let attempt = uuid("participant-attempt");
    let runtime = uuid("rt");
    let request = uuid("req");
    let operation = uuid("op");
    let invocation = uuid("inv");
    let opt = |key: &str| body[key].as_str();
    if reservation.is_none() {
        tx.execute("INSERT INTO participant_address_reservations(reservation_id,class_id,scope_ref,lane_ref,home_node_id,state,created_at,updated_at) VALUES (?,?,?,?,?,'held',?,?)",params![reservation_id,opt("classId"),scope,lane,home,now,now])?;
    }
    if provisional.is_some() {
        // No continuation belongs to this agent's process yet. In particular,
        // never offer a stale key that happened to be on the provisional row.
        tx.execute("UPDATE sessions SET status='active',continuation_json=NULL,continuation_reuse_disabled=0,updated_at=? WHERE host_session_id=?", params![now,host])?;
    } else {
        tx.execute("INSERT INTO sessions(host_session_id,scope_ref,lane_ref,generation,status,created_at,updated_at) VALUES (?,?,?,?,'active',?,?)",params![host,scope,lane,generation,now,now])?;
    }
    let identity = derive_identity(scope);
    let new_continuity = !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM continuities WHERE scope_ref=? AND lane_ref=?)",
        params![scope, lane],
        |r| r.get::<_, bool>(0),
    )?;
    tx.execute("INSERT INTO continuities(scope_ref,lane_ref,active_host_session_id,updated_at,scope_kind,agent_id,project_id,task_id,role_name) VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(scope_ref,lane_ref) DO UPDATE SET active_host_session_id=excluded.active_host_session_id,updated_at=excluded.updated_at",params![scope,lane,host,now,identity["kind"].as_str(),identity["agentId"].as_str(),identity["projectId"].as_str(),identity["taskId"].as_str(),identity["roleName"].as_str()])?;
    if new_continuity {
        crate::seat_work::initialize_seat(tx, scope, lane)?;
    }
    tx.execute("INSERT INTO participant_registrations(registration_id,class_id,join_direction,participant_key,scope_ref,lane_ref,host_session_id,generation,workspace_cwd,serving_socket_path,address_policy,continuity_policy,lifecycle_owner,replay_semantics,host_incarnation_id,created_at,updated_at) VALUES (?,?,'participant-served',?,?,?,?,?, ?,?,'selected-scope','host-incarnation',?,'full-source-replay',?,?,?)",params![reg,opt("classId"),opt("participantKey"),scope,lane,host,generation,opt("workspaceCwd"),opt("socketPath"),owner,incarnation,now,now])?;
    tx.execute("INSERT INTO participant_host_bindings(binding_id,reservation_id,registration_id,host_incarnation_id,host_session_id,generation,runtime_id,state,admitted_at,updated_at) VALUES (?,?,?,?,?,?,?,'BINDING',?,?)",params![binding,reservation_id,reg,incarnation,host,generation,runtime,now,now])?;
    Store::set_participant_disposition(tx, &reservation_id, None, &now)?;
    tx.execute("INSERT INTO participant_registration_attempts(attempt_id,registration_id,attach_epoch,request_id,operation_id,invocation_id,runtime_id,host_binding_id,state,recovery_disposition,establishment_work_state,establishment_attempt_count,continuation_carried,continuation_reason,continuation_resume_state,created_at,updated_at) VALUES (?,?,1,?,?,?,?,?,'IDENTITY_MINTED','unresolved','pending',0,0,'no_continuation','not_requested',?,?)",params![attempt,reg,request,operation,invocation,runtime,binding,now,now])?;
    if provisional.is_none() {
        crate::append_event_at(
            tx,
            &json!({"hostSessionId":host,"scopeRef":scope,"laneRef":lane,"generation":generation}),
            "session.created",
            &json!({"created":true}),
            &now,
        )?;
    }
    let reply = registered(
        &registration(tx, &reg)?.context("new registration")?,
        &latest(tx, &reg)?.context("new attempt")?,
        true,
    )?;
    Ok(ParticipantJoin::Registered(reply))
}

impl Store {
    /// The runtime id is minted by allocation. Bind its deterministic IPC path
    /// before launching, while the attempt is still identity-minted.
    pub fn set_hrc_launch_endpoint(&self, attempt: &str, socket: &std::path::Path) -> Result<()> {
        let changed = self.sqlite.execute("UPDATE participant_registrations SET serving_socket_path=? WHERE lifecycle_owner='hrc-launched' AND registration_id=(SELECT registration_id FROM participant_registration_attempts WHERE attempt_id=? AND state='IDENTITY_MINTED')", params![socket.to_string_lossy(),attempt])?;
        anyhow::ensure!(
            changed == 1,
            "self-brokered launch endpoint allocation fence changed"
        );
        Ok(())
    }
    /// Canonical participant rows used to fence attachment against the latest epoch.
    pub fn participant_registration(&self, id: &str) -> Result<Option<Value>> {
        registration(&self.sqlite, id)
    }
    pub fn participant_latest_attempt(&self, registration_id: &str) -> Result<Option<Value>> {
        latest(&self.sqlite, registration_id)
    }
    pub fn participant_reservation(&self, scope: &str, lane: &str) -> Result<Option<Value>> {
        reservation_at(&self.sqlite, scope, crate::storage_lane(lane))
    }

    /// Claim admission keeps scope-wide occupancy even on lanes other than main.
    pub fn participant_scope_reserved(&self, scope: &str) -> Result<bool> {
        let held: bool = self.sqlite.query_row(
            "SELECT EXISTS(SELECT 1 FROM participant_address_reservations WHERE scope_ref=? AND state='held')",
            [scope],
            |row| row.get(0),
        )?;
        Ok(held || self.participant_registration_by_scope(scope)?.is_some())
    }

    /// The current registration by scope. Legacy rows without a reservation still own it.
    pub fn participant_registration_by_scope(&self, scope: &str) -> Result<Option<Value>> {
        Ok(self
            .sqlite
            .query_row(
                "SELECT p.* FROM participant_registrations p WHERE p.scope_ref=? AND NOT EXISTS (
                    SELECT 1 FROM participant_address_reservations a
                    WHERE a.scope_ref=p.scope_ref AND a.lane_ref=p.lane_ref AND a.state='released'
                )",
                [scope],
                raw_row,
            )
            .optional()?)
    }
    pub fn participant_host_binding(&self, id: &str) -> Result<Option<Value>> {
        Ok(self
            .sqlite
            .query_row(
                "SELECT * FROM participant_host_bindings WHERE binding_id=?",
                [id],
                raw_row,
            )
            .optional()?)
    }
    pub fn participant_attempt(&self, id: &str) -> Result<Option<Value>> {
        Ok(self
            .sqlite
            .query_row(
                "SELECT * FROM participant_registration_attempts WHERE attempt_id=?",
                [id],
                raw_row,
            )
            .optional()?)
    }
    /// Runtime identity is reserved before establishment creates a runtime row.
    pub fn participant_attempt_for_runtime(&self, runtime: &str) -> Result<Option<Value>> {
        Ok(self.sqlite.query_row(
            "SELECT * FROM participant_registration_attempts WHERE runtime_id=? ORDER BY attach_epoch DESC LIMIT 1",
            [runtime], raw_row,
        ).optional()?)
    }
    pub fn participant_resume_unsupported(&self, attempt: &Value, reason: &str) -> Result<bool> {
        Ok(self.sqlite.execute("UPDATE participant_registration_attempts SET continuation_resume_state='unsupported',continuation_resume_reason=?,updated_at=? WHERE attempt_id=? AND attach_epoch=?",params![reason,timestamp(),attempt["attempt_id"].as_str(),attempt["attach_epoch"].as_i64()])?==1)
    }
    /// The profile and dispatch environment are paired write-once columns.
    /// A converging caller compares the already frozen descriptor after false.
    pub fn freeze_participant_descriptor(
        &mut self,
        registration: &Value,
        attempt: &Value,
        body: &Value,
    ) -> Result<bool> {
        let now = timestamp();
        let tx = self.sqlite.transaction()?;
        let prepared=tx.execute("UPDATE participant_registration_attempts SET prepared_profile_json=?,adapter_dispatch_env_json=?,attach_socket_path=COALESCE(?,attach_socket_path),continuation_resume_state=?,state='PREPARED',establishment_work_state='pending',establishment_attempt_count=0,establishment_next_attempt_at=NULL,establishment_last_error=NULL,updated_at=? WHERE attempt_id=? AND attach_epoch=? AND state='IDENTITY_MINTED' AND prepared_profile_json IS NULL AND adapter_dispatch_env_json IS NULL",params![body["descriptor"].to_string(),body.get("dispatchEnv").unwrap_or(&Value::Null).to_string(),body["socketPath"].as_str(),if attempt["continuation_carried"]==1{"requested"}else{"not_requested"},now,attempt["attempt_id"].as_str(),attempt["attach_epoch"].as_i64()])?==1;
        if !prepared {
            return Ok(false);
        }
        if let Some(socket) = body["socketPath"].as_str() {
            tx.execute("UPDATE participant_registrations SET serving_socket_path=?,updated_at=? WHERE registration_id=? AND serving_socket_path IS NULL",params![socket,now,registration["registration_id"].as_str()])?;
        }
        if let Some(binding) = attempt["host_binding_id"].as_str() {
            tx.execute("UPDATE participant_host_bindings SET state='BOUND',updated_at=?,bound_at=COALESCE(bound_at,?) WHERE binding_id=? AND state IN ('BINDING','DETACHED')",params![now,now,binding])?;
        }
        tx.commit()?;
        Ok(true)
    }
    /// Persist a hosting boundary without rewriting a previously frozen value.
    pub fn participant_snapshot_if_absent(
        &self,
        attempt_id: &str,
        column: &str,
        snapshot: &Value,
    ) -> Result<bool> {
        anyhow::ensure!(
            [
                "hosting_intent_json",
                "realized_hosting_json",
                "dispatch_json",
                "broker_identity_json"
            ]
            .contains(&column),
            "unknown participant snapshot column"
        );
        Ok(self.sqlite.execute(&format!("UPDATE participant_registration_attempts SET {column}=?,updated_at=? WHERE attempt_id=? AND {column} IS NULL"),params![snapshot.to_string(),timestamp(),attempt_id])?==1)
    }
    pub fn participant_transition(
        &self,
        attempt_id: &str,
        from: &[&str],
        to: &str,
    ) -> Result<bool> {
        let placeholders = vec!["?"; from.len()].join(",");
        let now = timestamp();
        let values = std::iter::once(to)
            .chain(std::iter::once(now.as_str()))
            .chain(std::iter::once(attempt_id))
            .chain(from.iter().copied());
        Ok(self.sqlite.execute(&format!("UPDATE participant_registration_attempts SET state=?,updated_at=? WHERE attempt_id=? AND state IN ({placeholders})"),rusqlite::params_from_iter(values))?==1)
    }
}

impl Store {
    pub fn pending_participant_work(&self) -> Result<Vec<(String, String)>> {
        Ok(self.sqlite.prepare("SELECT registration_id,attempt_id FROM participant_registration_attempts WHERE establishment_work_state IN ('pending','retry_wait') AND ((prepared_profile_json IS NOT NULL AND hosting_intent_json IS NOT NULL) OR replacement_intent_json IS NOT NULL)")?.query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
    }
    pub fn participant_work_failed(
        &self,
        attempt: &Value,
        error: &str,
        delay_ms: i64,
        max_attempts: i64,
    ) -> Result<()> {
        let now = timestamp();
        let next = self.sqlite.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ',?,? || ' seconds')",
            params![now, delay_ms as f64 / 1000.0],
            |r| r.get::<_, String>(0),
        )?;
        self.sqlite.execute("UPDATE participant_registration_attempts SET establishment_attempt_count=establishment_attempt_count+1,establishment_work_state=CASE WHEN establishment_attempt_count+1>=?1 THEN 'exhausted' ELSE 'retry_wait' END,establishment_next_attempt_at=CASE WHEN establishment_attempt_count+1>=?1 THEN NULL ELSE ?2 END,establishment_last_error=?3,updated_at=?4 WHERE attempt_id=?5 AND attach_epoch=?6 AND establishment_work_state IN ('pending','retry_wait')",params![max_attempts,next,error,now,attempt["attempt_id"].as_str(),attempt["attach_epoch"].as_i64()])?;
        Ok(())
    }
    pub fn participant_broker_graph(
        &self,
        reg: &Value,
        attempt: &Value,
        hello: &Value,
    ) -> Result<()> {
        let descriptor: Value = serde_json::from_str(
            attempt["prepared_profile_json"]
                .as_str()
                .context("missing descriptor")?,
        )?;
        let intent: Value = serde_json::from_str(
            attempt["hosting_intent_json"]
                .as_str()
                .context("missing hosting intent")?,
        )?;
        let realized: Value = serde_json::from_str(
            attempt["realized_hosting_json"]
                .as_str()
                .context("missing realized hosting")?,
        )?;
        let dispatch: Value = serde_json::from_str(
            attempt["dispatch_json"]
                .as_str()
                .context("missing dispatch")?,
        )?;
        let start = &dispatch["startRequest"];
        let now = timestamp();
        let transport = if realized["presentation"]["kind"] == "tmux-tui" {
            "tmux"
        } else if realized["presentation"]["kind"] == "hrcpty" {
            "hrcpty"
        } else {
            "headless"
        };
        let harness = match start["spec"]["harness"]["frontend"].as_str().unwrap_or("") {
            "claude-code-cli" => "claude-code",
            "claude-agent-sdk" => "agent-sdk",
            "pi-cli" => "pi-cli",
            "pi-sdk" => "pi-sdk",
            "muse-cli" => "muse-cli",
            _ => "codex-cli",
        };
        let provider = match start["spec"]["harness"]["provider"].as_str() {
            Some("openai") => "openai",
            Some("anthropic") => "anthropic",
            _ => "participant-adapter",
        };
        anyhow::ensure!(
            hello["protocolVersion"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "participant broker hello did not report its negotiated protocol"
        );
        let state = json!({"schemaVersion":"runtime-state/v1","kind":"harness-broker","runtimeId":attempt["runtime_id"],"hostSessionId":reg["host_session_id"],"generation":reg["generation"],"status":"starting","lifecycleOwner":"external","participantRegistration":{"registrationId":reg["registration_id"],"attemptId":attempt["attempt_id"],"attachEpoch":attempt["attach_epoch"],"join":reg["join_direction"]},"broker":{"protocolVersion":hello["protocolVersion"],"endpoint":realized["endpoint"],"substrate":realized["substrate"],"presentation":realized["presentation"]},"invocation":{"invocationId":attempt["invocation_id"],"state":"ready","driver":descriptor["brokerDriver"]},"control":{"mode":"broker-ipc","brokerAttached":false}});
        // A self-brokered seat is HRC's to start and stop, and its broker is
        // still the participant's own (T-13434 §7). Externally-owned state is
        // exactly what it was.
        let launched = reg["lifecycle_owner"] == HRC_LAUNCHED;
        let mut state = state;
        if launched {
            state["lifecycleOwner"] = "hrc".into();
            state["participant"] = json!({"lifecycleOwner":HRC_LAUNCHED});
            state["broker"]["brokerPid"] = realized["brokerPid"].clone();
        }
        let tx = self.sqlite.unchecked_transaction()?;
        let existing = tx
            .query_row(
                "SELECT * FROM runtimes WHERE runtime_id=?",
                [attempt["runtime_id"].as_str()],
                raw_row,
            )
            .optional()?;
        if let Some(existing) = existing {
            let advance = advances_existing_runtime(&tx, &existing, reg, attempt, &descriptor)?;
            let mut runtime_state = existing["runtime_state_json"]
                .as_str()
                .map(serde_json::from_str::<Value>)
                .transpose()?
                .unwrap_or_else(|| json!({}));
            let owner_drift = runtime_state["lifecycleOwner"] != state["lifecycleOwner"]
                || (launched && runtime_state["participant"]["lifecycleOwner"] != HRC_LAUNCHED);
            if advance {
                runtime_state["status"] = "starting".into();
                runtime_state["participantRegistration"] = state["participantRegistration"].clone();
                runtime_state["invocation"] = state["invocation"].clone();
            }
            if owner_drift {
                runtime_state["lifecycleOwner"] = state["lifecycleOwner"].clone();
                if launched {
                    runtime_state["participant"]["lifecycleOwner"] = HRC_LAUNCHED.into();
                }
            }
            if advance {
                tx.execute("UPDATE runtimes SET active_operation_id=?,active_invocation_id=?,selected_profile_hash=?,status='starting',status_changed_at=?,runtime_state_json=?,updated_at=? WHERE runtime_id=?",params![attempt["operation_id"].as_str(),attempt["invocation_id"].as_str(),descriptor["descriptorHash"].as_str(),now,runtime_state.to_string(),now,attempt["runtime_id"].as_str()])?;
            } else if owner_drift {
                tx.execute(
                    "UPDATE runtimes SET runtime_state_json=?,updated_at=? WHERE runtime_id=?",
                    params![
                        runtime_state.to_string(),
                        now,
                        attempt["runtime_id"].as_str()
                    ],
                )?;
            }
        } else {
            tx.execute("INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,harness,provider,status,status_changed_at,supports_inflight_input,controller_kind,active_operation_id,active_invocation_id,selected_profile_hash,runtime_state_json,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,'starting',?,1,'harness-broker',?,?,?,?,?,?)",params![attempt["runtime_id"].as_str(),reg["host_session_id"].as_str(),reg["scope_ref"].as_str(),reg["lane_ref"].as_str(),reg["generation"].as_i64(),transport,harness,provider,now,attempt["operation_id"].as_str(),attempt["invocation_id"].as_str(),descriptor["descriptorHash"].as_str(),state.to_string(),now,now])?;
        }
        if launched {
            tx.execute(
                "UPDATE runtimes SET presentation_json=? WHERE runtime_id=?",
                params![
                    json!({"operatorAttachable":true,"viewerRequested":false}).to_string(),
                    attempt["runtime_id"].as_str()
                ],
            )?;
        }
        tx.execute("INSERT INTO runtime_operations(operation_id,runtime_id,host_session_id,generation,operation_kind,controller,selected_profile_id,selected_profile_hash,startup_method,turn_delivery,status,route_decision_json,capability_resolution_json,created_at,started_at,updated_at) SELECT ?,?,?,?,'broker_invocation','harness-broker',?,?,'broker.ensureInvocation','invocation.input','starting',?,?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM runtime_operations WHERE operation_id=?)",params![attempt["operation_id"].as_str(),attempt["runtime_id"].as_str(),reg["host_session_id"].as_str(),reg["generation"].as_i64(),descriptor["descriptorId"].as_str(),descriptor["descriptorHash"].as_str(),json!({"origin":"participant-registration","join":reg["join_direction"]}).to_string(),json!({"brokerHello":hello.get("capabilities").unwrap_or(&json!({}))}).to_string(),now,now,now,attempt["operation_id"].as_str()])?;
        let existing=tx.query_row("SELECT operation_id,runtime_id,start_request_hash,selected_profile_hash FROM broker_invocations WHERE invocation_id=?",[attempt["invocation_id"].as_str()],raw_row).optional()?;
        if let Some(existing) = existing {
            anyhow::ensure!(
                existing["operation_id"] == attempt["operation_id"]
                    && existing["runtime_id"] == attempt["runtime_id"]
                    && existing["start_request_hash"]
                        == descriptor["harnessInvocation"]["startRequestHash"]
                    && existing["selected_profile_hash"] == descriptor["descriptorHash"],
                "participant broker invocation bookkeeping conflicts with the committed attempt"
            );
        } else {
            let mut stored = start.clone();
            Self::externalize_payloads(
                &tx,
                attempt["runtime_id"]
                    .as_str()
                    .context("participant runtime id")?,
                &mut stored,
            )?;
            tx.execute("INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,execution_format,broker_protocol,broker_driver,invocation_state,capabilities_json,spec_hash,start_request_hash,selected_profile_hash,spec_projection_json,start_request_projection_json,lifecycle_policy_hash,created_at,updated_at) VALUES (?,?,?,'format1',?,?,'ready',?,?,?,?,?,?,?,?,?)",params![attempt["invocation_id"].as_str(),attempt["operation_id"].as_str(),attempt["runtime_id"].as_str(),hello["protocolVersion"].as_str(),descriptor["brokerDriver"].as_str(),hello.get("capabilities").unwrap_or(&json!({})).to_string(),descriptor["harnessInvocation"]["specHash"].as_str(),descriptor["harnessInvocation"]["startRequestHash"].as_str(),descriptor["descriptorHash"].as_str(),stored["spec"].to_string(),stored.to_string(),intent["lifecyclePolicy"]["policyHash"].as_str(),now,now])?;
        }
        if launched {
            tx.execute(
                "UPDATE broker_invocations SET broker_pid=COALESCE(broker_pid,?) WHERE invocation_id=?",
                params![realized["brokerPid"].as_i64(), attempt["invocation_id"].as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    /// A participant's release is what its own broker reports in `broker.hello`
    /// (T-13703): stored as `executionRelease` with source `broker.hello`, so
    /// the aspd-release readers (`source == "aspd"`) never take it for a frozen
    /// worker. Every establishment overwrites it, so a respawned broker's
    /// release replaces its predecessor's; a hello without one removes it.
    pub fn participant_execution_release(&self, runtime_id: &str, hello: &Value) -> Result<()> {
        let tx = self.sqlite.unchecked_transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT runtime_state_json FROM runtimes WHERE runtime_id=?",
                [runtime_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let Some(raw) = raw else {
            return Ok(());
        };
        let mut state: Value = serde_json::from_str(&raw)?;
        let release = crate::broker::hello_release(hello).map(|mut r| {
            r["source"] = "broker.hello".into();
            r
        });
        if state.get("executionRelease") == release.as_ref() {
            return Ok(());
        }
        match release {
            Some(r) => state["executionRelease"] = r,
            None => {
                if let Some(o) = state.as_object_mut() {
                    o.remove("executionRelease");
                }
            }
        }
        tx.execute(
            "UPDATE runtimes SET runtime_state_json=?,updated_at=? WHERE runtime_id=?",
            params![state.to_string(), timestamp(), runtime_id],
        )?;
        tx.commit()?;
        Ok(())
    }
    /// Commit continuity activation before publishing the held controller.
    pub fn activate_participant(&self, reg: &Value, attempt: &Value) -> Result<()> {
        let now = timestamp();
        let tx = self.sqlite.unchecked_transaction()?;
        let current = tx.query_row(
            "SELECT * FROM participant_registration_attempts WHERE attempt_id=?",
            [attempt["attempt_id"].as_str()],
            raw_row,
        )?;
        anyhow::ensure!(
            current["attach_epoch"] == attempt["attach_epoch"],
            "participant activation work is stale"
        );
        if current["state"] == "ATTACH_CONFIRMED"
            && current["initial_activation_confirmed_at"].is_null()
        {
            let changed=tx.execute("UPDATE participant_registration_attempts SET state='ACTIVE',initial_activation_confirmed_at=?,updated_at=? WHERE attempt_id=? AND state='ATTACH_CONFIRMED' AND initial_activation_confirmed_at IS NULL",params![now,now,attempt["attempt_id"].as_str()])?;
            anyhow::ensure!(changed == 1, "participant activation compare-and-set lost");
            let raw: String = tx.query_row(
                "SELECT runtime_state_json FROM runtimes WHERE runtime_id=?",
                [attempt["runtime_id"].as_str()],
                |r| r.get(0),
            )?;
            let mut state: Value = serde_json::from_str(&raw)?;
            let classification = current["activation_classification"]
                .as_str()
                .unwrap_or("attached_unknown");
            state["participantActivation"] = json!({"attemptId":attempt["attempt_id"],"attachEpoch":attempt["attach_epoch"],"classification":classification,"activatedAt":now});
            tx.execute(
                "UPDATE runtimes SET runtime_state_json=?,updated_at=? WHERE runtime_id=?",
                params![state.to_string(), now, attempt["runtime_id"].as_str()],
            )?;
            let transport = if state["broker"]["presentation"]["kind"] == "tmux-tui" {
                "tmux"
            } else if state["broker"]["presentation"]["kind"] == "hrcpty" {
                "hrcpty"
            } else {
                "headless"
            };
            crate::append_event(&tx, &crate::EventWrite {
                ts: &now, host_session_id: reg["host_session_id"].as_str(), scope_ref: reg["scope_ref"].as_str(),
                lane_ref: reg["lane_ref"].as_str(), generation: reg["generation"].as_i64(),
                runtime_id: attempt["runtime_id"].as_str(), category: "runtime", event_kind: "runtime.ensured", transport: Some(transport),
                payload_json: &json!({"source":"participant-activation","attemptId":attempt["attempt_id"],"attachEpoch":attempt["attach_epoch"],"classification":classification}).to_string(),
                ..Default::default()
            })?;
        } else if current["state"] == "ATTACH_CONFIRMED"
            && !current["initial_activation_confirmed_at"].is_null()
        {
            tx.execute("UPDATE participant_registration_attempts SET state='ACTIVE',updated_at=? WHERE attempt_id=?",params![now,attempt["attempt_id"].as_str()])?;
        } else {
            anyhow::ensure!(
                current["state"] == "ACTIVE"
                    && !current["initial_activation_confirmed_at"].is_null(),
                "participant activation requires current attach confirmation"
            );
        }
        tx.commit()?;
        Ok(())
    }
}
