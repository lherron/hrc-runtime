//! The caller's receipt and the broker's delivery evidence have separate owners.
use super::{Admit, admission};
use crate::server::{ApiError, Shared};
use axum::{Json, http::StatusCode, response::IntoResponse};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::sync::Mutex;
use tokio::sync::oneshot;

/// `detail.reason` of every repeat whose earlier delivery stays unresolved.
/// ACP matches this name.
pub(in crate::server) const INDETERMINATE: &str = "steer_delivery_indeterminate";

pub(in crate::server) struct Pending {
    pub submission_id: String,
    pub answer_at_admission: bool,
    door: String,
    request: Value,
    sender: Mutex<Option<oneshot::Sender<Value>>>,
    /// A keyed send's hold on its (scope, lane, key), from before the key
    /// lookup until its own admission is committed and a repeat can find it.
    key_gate: Mutex<Option<tokio::sync::OwnedMutexGuard<()>>>,
}

impl Pending {
    pub fn new(
        door: String,
        request: Value,
        sender: oneshot::Sender<Value>,
        answer_at_admission: bool,
    ) -> Self {
        Self {
            submission_id: format!("hrc-{}", uuid::Uuid::new_v4()),
            answer_at_admission,
            door,
            request,
            sender: Mutex::new(Some(sender)),
            key_gate: Mutex::new(None),
        }
    }

    pub async fn hold_key(&self, server: &Shared, scope: &str, lane: &str, key: &str) {
        let lane = hrc_store::storage_lane(lane);
        let gate =
            crate::server::broker::keyed_gate(server, format!("send\0{scope}\0{lane}\0{key}"))
                .await;
        *self.key_gate.lock().unwrap() = Some(gate);
    }

    pub fn release_key(&self) {
        self.key_gate.lock().unwrap().take();
    }

    pub fn receipt(&self, session: &Value, run: &str, runtime: &str, report: &Value) -> Value {
        let mut receipt = json!({
            "admission": "admitted",
            "responseStage": "admitted",
            "submissionId": self.submission_id,
            "runId": run,
            "hostSessionId": session["hostSessionId"],
            "generation": session["generation"],
            "runtimeId": runtime,
            "effectiveDoor": self.door,
            "replayed": false,
        });
        if let Some(fields) = report.as_object() {
            receipt.as_object_mut().unwrap().extend(fields.clone());
        }
        receipt
    }

    pub fn record<'a>(
        &'a self,
        epoch: &'a str,
        receipt: &'a Value,
    ) -> hrc_store::SteerAdmission<'a> {
        hrc_store::SteerAdmission {
            submission_id: &self.submission_id,
            owner_epoch: epoch,
            request: &self.request,
            receipt,
        }
    }

    /// The admission is committed.
    pub fn publish(&self, receipt: Value) {
        self.release_key();
        if let Some(sender) = self.sender.lock().unwrap().take() {
            let _ = sender.send(receipt);
        }
    }
}

/// Record the delivery result. A keyed send proved `not_written` (an error
/// with `deliveryEvidence: "not_written"` or a broker rejection) gives its key
/// back in the same write, so a retry delivers once; every other result keeps
/// the key, because the text may have landed.
pub(super) fn finish(server: &Shared, run: &str, has_key: bool, result: &Result<Admit, ApiError>) {
    let release_key = has_key
        && match result {
            Err(error) => admission::is_not_written(error),
            Ok(Admit::Receipt(body, false, _)) => body["admission"] == "rejected",
            _ => false,
        };
    let result = match result {
        Ok(Admit::Receipt(body, false, door)) => {
            let mut result = json!({"body":body,"doorReport":door});
            if body["admission"] == "rejected" {
                result["delivery"] = json!({
                    "type":"submission.rejected",
                    "reason":body["reason"].as_str().unwrap_or("broker-rejected"),
                    "authoredBy":"hrc"
                });
            }
            result
        }
        Ok(_) => return,
        Err(error) => {
            let not_written = error
                .detail
                .as_ref()
                .is_some_and(|d| d["deliveryEvidence"] == admission::NOT_WRITTEN);
            json!({
                "status":error.status.as_u16(),
                "error":{"code":error.code,"message":error.message,"detail":error.detail},
                "delivery": {
                    "type": if not_written { "submission.rejected" } else { "submission.indeterminate" },
                    "reason": error.detail.as_ref().and_then(|d| d["reason"].as_str()).unwrap_or(error.code),
                    "authoredBy":"hrc"
                }
            })
        }
    };
    let written = server.write(|db| {
        let tx = db.sqlite.transaction()?;
        let updated = tx.execute(
            "UPDATE steer_admissions SET route_result_json=? WHERE run_id=?",
            params![result.to_string(), run],
        )?;
        if release_key && updated > 0 {
            tx.execute(
                "UPDATE runs SET dispatch_idempotency_key=NULL WHERE run_id=?",
                [run],
            )?;
        }
        tx.commit()?;
        Ok::<_, rusqlite::Error>(updated)
    });
    match written {
        Ok(0) => {}
        Ok(_) => server.ledger_committed(),
        Err(error) => crate::server::controller::log(
            "error",
            "steer.route_result.persist_failed",
            json!({"runId":run,"error":error.to_string()}),
        ),
    }
}

pub(in crate::server) fn record_interrupted(
    conn: &rusqlite::Connection,
    epoch: &str,
) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE steer_admissions SET route_result_json=?
         WHERE route_result_json IS NULL AND owner_epoch<>?",
        params![json!({
            "status":503,
            "error":{"code":"runtime_unavailable","message":"HRC restarted before recording the steer delivery result"},
            "delivery":{"type":"submission.indeterminate","reason":"owner-interrupted","authoredBy":"hrc"}
        }).to_string(), epoch],
    )?;
    Ok(())
}

pub(in crate::server) fn keyed_run(
    server: &Shared,
    host: &str,
    key: &str,
) -> Result<Option<String>, ApiError> {
    Ok(server
        .read()?
        .sqlite
        .query_row(
            "SELECT run_id FROM runs WHERE host_session_id=? AND dispatch_idempotency_key=?",
            params![host, key],
            |r| r.get(0),
        )
        .optional()
        .map_err(anyhow::Error::from)?)
}

/// Look up an unfenced send's key across every host session of the seat
/// (scope_ref, lane_ref), finding both fenced and unfenced attempts. If
/// several host sessions hold the key, the newest attempt answers (T-18577).
pub(in crate::server) fn keyed_run_on_seat(
    server: &Shared,
    scope: &str,
    lane: &str,
    key: &str,
) -> Result<Option<String>, ApiError> {
    let lane = hrc_store::storage_lane(lane);
    Ok(server
        .read()?
        .sqlite
        .query_row(
            "SELECT run_id FROM runs
             WHERE scope_ref=? AND lane_ref=? AND dispatch_idempotency_key=?
             ORDER BY COALESCE(accepted_at, updated_at) DESC, generation DESC, rowid DESC
             LIMIT 1",
            params![scope, lane, key],
            |r| r.get(0),
        )
        .optional()
        .map_err(anyhow::Error::from)?)
}

/// Whether HRC committed a `runs` row for this run id. HRC always commits it
/// before offering text to a broker (live input or start), so `false` proves
/// this attempt wrote nothing (T-18577).
pub(super) fn run_exists(server: &Shared, run: &str) -> Result<bool, ApiError> {
    if run.is_empty() {
        return Ok(false);
    }
    Ok(crate::server::projection::db::exists(
        &server.read()?.sqlite,
        "SELECT 1 FROM runs WHERE run_id=?",
        [run],
    )?)
}

pub(in crate::server) struct Stored {
    pub request: Value,
    pub receipt: Value,
    pub route_result: Option<Value>,
    pub owner_epoch: String,
}

pub(in crate::server) fn stored(server: &Shared, run: &str) -> Result<Option<Stored>, ApiError> {
    let db = server.read()?;
    let row: Option<(String, String, Option<String>, String)> = db
        .sqlite
        .query_row(
            "SELECT request_json,receipt_json,route_result_json,owner_epoch FROM steer_admissions WHERE run_id=?",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    row.map(|(request, receipt, route_result, owner_epoch)| {
        Ok(Stored {
            request: serde_json::from_str(&request).map_err(anyhow::Error::from)?,
            receipt: serde_json::from_str(&receipt).map_err(anyhow::Error::from)?,
            route_result: route_result
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(anyhow::Error::from)?,
            owner_epoch,
        })
    })
    .transpose()
}

/// Pure non-blocking resolution of a recorded `steer_admissions` row. Shared
/// by `replay` (which waits on `Unsettled`) and receipt lookup (which returns
/// `Unsettled` immediately without waiting or mutating state).
pub(in crate::server) enum StoredResolution {
    /// Settled with a recorded JSON error body and HTTP status.
    Error(StatusCode, Value),
    /// Settled with an `ApiError` (e.g. a stored 500 or interrupted epoch).
    ApiError(ApiError),
    /// Settled with a delivery body ready for `wait_stage` / `project_accepted`.
    Body { body: Value, report: Option<Value> },
    /// Still in flight in this daemon (`route_result` not yet recorded).
    Unsettled(Value),
}

pub(in crate::server) fn resolve_stored(
    server: &Shared,
    door: &str,
    run: &str,
    stage: &str,
    mut stored: Stored,
) -> Result<StoredResolution, ApiError> {
    if let Some(mut result) = stored.route_result {
        if let Some(error) = result.get_mut("error") {
            let not_written = error["detail"]["deliveryEvidence"] == admission::NOT_WRITTEN;
            // Repeating again cannot learn more, so a caller may stop on
            // this one reason. The first answer kept its own.
            if !not_written {
                if !error["detail"].is_object() {
                    error["detail"] = json!({});
                }
                error["detail"]["reason"] = INDETERMINATE.into();
            }
            let error = error.clone();
            let status = result["status"]
                .as_u64()
                .and_then(|n| StatusCode::from_u16(n as u16).ok())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            if status == StatusCode::INTERNAL_SERVER_ERROR {
                if not_written {
                    return Ok(StoredResolution::ApiError(admission::not_written(
                        admission::unavailable(
                            "submission failed before delivery",
                            json!({"runId":run}),
                        ),
                    )));
                }
                return Ok(StoredResolution::ApiError(admission::unavailable(
                    "steer delivery result could not be recorded",
                    json!({"runId":run,"reason":INDETERMINATE}),
                )));
            }
            return Ok(StoredResolution::Error(status, json!({"error":error})));
        }
        let mut body = result["body"].take();
        if body["admission"] != "rejected" {
            let (run_row, run_err) = super::run_error(server, run)?;
            let current_stage = if run_row
                .as_ref()
                .and_then(|r| super::terminal_outcome(&r.status))
                .is_some()
            {
                "terminal"
            } else {
                "accepted"
            };
            body = super::public_body(body, current_stage, true, run_row.as_ref(), run_err);
        }
        let report = if door == "steer" {
            let mut report = result["doorReport"].take();
            if !report.is_object() {
                report = json!({"effectiveDoor": "steer"});
            }
            report["responseStage"] = stage.into();
            if stored.request["waitFor"] == "admitted" || body["submissionId"].is_null() {
                report["submissionId"] = stored.receipt["submissionId"].clone();
            }
            Some(report)
        } else {
            None
        };
        return Ok(StoredResolution::Body { body, report });
    }
    if stored.owner_epoch != server.started_at {
        return Ok(StoredResolution::ApiError(admission::unavailable(
            "HRC admitted the steer but its delivery result is unresolved",
            json!({"runId":run,"submissionId":stored.receipt["submissionId"],"reason":INDETERMINATE}),
        )));
    }
    stored.receipt["replayed"] = true.into();
    Ok(StoredResolution::Unsettled(stored.receipt))
}

pub(super) async fn replay(
    server: &Shared,
    door: &str,
    run: &str,
    stage: &str,
    mut stored: Stored,
) -> Result<axum::response::Response, ApiError> {
    if stage == "admitted" {
        stored.receipt["replayed"] = true.into();
        return Ok((StatusCode::ACCEPTED, Json(stored.receipt)).into_response());
    }
    let mut updates = server.ledger.subscribe();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        stored = self::stored(server, run)?.ok_or_else(|| {
            admission::unavailable("steer receipt is no longer retained", json!({"runId":run}))
        })?;
        let submission_id = stored.receipt["submissionId"].clone();
        match resolve_stored(server, door, run, stage, stored)? {
            StoredResolution::Error(status, body) => {
                return Ok((status, Json(body)).into_response());
            }
            StoredResolution::ApiError(error) => return Err(error),
            StoredResolution::Body { body, report } => {
                return super::wait_stage(server, body, stage, true, report).await;
            }
            StoredResolution::Unsettled(_) => {
                if !matches!(
                    tokio::time::timeout_at(deadline, updates.changed()).await,
                    Ok(Ok(()))
                ) {
                    return Err(admission::unavailable(
                        "HRC admitted the steer but its delivery result is unresolved",
                        json!({"runId":run,"submissionId":submission_id,"reason":INDETERMINATE}),
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::turns::admission::tests::server;

    #[test]
    fn seat_key_lookup_spans_host_sessions_and_prefers_newest() -> anyhow::Result<()> {
        let (_scratch, server) = server("off", false)?;
        let scope = "agent:test:project:fixture:task:seat-key";
        let (h1, h2) = server.write(|db| -> anyhow::Result<_> {
            let s1 = db.create_session(scope, "main")?.0;
            let h1 = s1["hostSessionId"].as_str().unwrap().to_owned();
            let h2 = "hsid-gen2".to_owned();
            db.sqlite.execute(
                "INSERT INTO sessions(host_session_id,scope_ref,lane_ref,generation,status,created_at,updated_at)
                 VALUES(?1,?2,'main',2,'active','2027-01-02T00:01:00.000Z','2027-01-02T00:01:00.000Z')",
                params![h2, scope],
            )?;
            db.sqlite.execute(
                "INSERT INTO runs(run_id,host_session_id,scope_ref,lane_ref,generation,transport,status,accepted_at,updated_at,dispatch_idempotency_key)
                 VALUES('run-1',?1,?2,'main',1,'headless','completed','2027-01-02T00:00:01.000Z','2027-01-02T00:00:01.000Z','k1')",
                params![h1, scope],
            )?;
            db.sqlite.execute(
                "INSERT INTO runs(run_id,host_session_id,scope_ref,lane_ref,generation,transport,status,accepted_at,updated_at,dispatch_idempotency_key)
                 VALUES('run-2',?1,?2,'main',2,'headless','completed','2027-01-02T00:01:01.000Z','2027-01-02T00:01:01.000Z','k1')",
                params![h2, scope],
            )?;
            Ok((h1, h2))
        })?;
        // Per-host lookup stays scoped to each host session.
        assert_eq!(
            keyed_run(&server, &h1, "k1")
                .map_err(|e| anyhow::anyhow!("{}", e.message))?
                .as_deref(),
            Some("run-1")
        );
        assert_eq!(
            keyed_run(&server, &h2, "k1")
                .map_err(|e| anyhow::anyhow!("{}", e.message))?
                .as_deref(),
            Some("run-2")
        );
        // Per-seat lookup finds the newest run across all host sessions.
        assert_eq!(
            keyed_run_on_seat(&server, scope, "lane:main", "k1")
                .map_err(|e| anyhow::anyhow!("{}", e.message))?
                .as_deref(),
            Some("run-2")
        );
        // Freeing gen 2's key leaves gen 1's row visible to the seat lookup.
        server.write(|db| {
            db.sqlite.execute(
                "UPDATE runs SET dispatch_idempotency_key=NULL WHERE run_id='run-2'",
                [],
            )
        })?;
        assert_eq!(
            keyed_run_on_seat(&server, scope, "main", "k1")
                .map_err(|e| anyhow::anyhow!("{}", e.message))?
                .as_deref(),
            Some("run-1")
        );
        Ok(())
    }

    #[tokio::test]
    async fn draining_refusal_proves_not_written_without_key_lookup() -> anyhow::Result<()> {
        let (_scratch, server) = server("off", false)?;
        let session = server
            .write(|db| db.create_session("agent:test:project:fixture:task:drain", "main"))?
            .0;
        server
            .lifecycle
            .admission
            .close(&json!({"operationId":"drain-test"}))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.message))?;
        let req = admission::Request {
            door: "submission",
            intent: "steer",
            target: admission::Target::Session(session),
            fences: None,
            idempotency_key: Some("k-drain"),
            established: None,
            fresh_context: None,
            runtime_intent: None,
            allow_stale_generation: false,
            run_id: Some("run-drain".into()),
            origin: None,
        };
        let (res, trace) = admission::admit(&server, &req).await;
        let err = admission::send_refusal(&server, &req, &trace, res.err().expect("draining"));
        let detail = err.detail.expect("detail");
        assert_eq!(detail["deliveryEvidence"], admission::NOT_WRITTEN);
        assert!(detail.get("keyLookup").is_none());
        Ok(())
    }
}
