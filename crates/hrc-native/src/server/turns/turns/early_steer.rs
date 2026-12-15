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
pub(super) const INDETERMINATE: &str = "steer_delivery_indeterminate";

pub(in crate::server) struct Pending {
    pub submission_id: String,
    request: Value,
    sender: Mutex<Option<oneshot::Sender<Value>>>,
    /// A fenced steer's hold on its (host session, key), from before the key
    /// lookup until its own admission is committed and a repeat can find it.
    key_gate: Mutex<Option<tokio::sync::OwnedMutexGuard<()>>>,
}

impl Pending {
    pub fn new(request: Value, sender: oneshot::Sender<Value>) -> Self {
        Self {
            submission_id: format!("hrc-{}", uuid::Uuid::new_v4()),
            request,
            sender: Mutex::new(Some(sender)),
            key_gate: Mutex::new(None),
        }
    }

    pub async fn hold_key(&self, server: &Shared, host: &str, key: &str) {
        let gate = crate::server::broker::keyed_gate(server, format!("steer\0{host}\0{key}")).await;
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
            "effectiveDoor": "steer",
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

/// Record the delivery result. A fenced steer proved `not_written` gives its
/// key back in the same write, so a retry delivers once; every other result
/// keeps the key, because the text may have landed.
pub(super) fn finish(server: &Shared, run: &str, fenced: bool, result: &Result<Admit, ApiError>) {
    let release_key = fenced
        && matches!(result, Err(error) if matches!(admission::failed(error), admission::Outcome::Refused(_)));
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

pub(super) fn keyed_run(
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

/// Whether HRC committed this run's admission. It always does so before it
/// offers the text to a broker, so `false` proves this attempt wrote nothing.
pub(super) fn admitted(server: &Shared, run: &str) -> Result<bool, ApiError> {
    Ok(crate::server::projection::db::exists(
        &server.read()?.sqlite,
        "SELECT 1 FROM steer_admissions WHERE run_id=?",
        [run],
    )?)
}

pub(super) struct Stored {
    pub receipt: Value,
    pub route_result: Option<Value>,
    pub owner_epoch: String,
}

pub(super) fn stored(server: &Shared, run: &str) -> Result<Option<Stored>, ApiError> {
    let db = server.read()?;
    let row: Option<(String, Option<String>, String)> = db.sqlite.query_row(
        "SELECT receipt_json,route_result_json,owner_epoch FROM steer_admissions WHERE run_id=?",
        [run],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional().map_err(anyhow::Error::from)?;
    row.map(|(receipt, route_result, owner_epoch)| {
        Ok(Stored {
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

pub(super) async fn replay(
    server: &Shared,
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
        if let Some(mut result) = stored.route_result {
            if let Some(error) = result.get_mut("error") {
                // Repeating again cannot learn more, so a caller may stop on
                // this one reason. The first answer kept its own.
                if error["detail"]["deliveryEvidence"] != admission::NOT_WRITTEN {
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
                    return Err(admission::unavailable(
                        "steer delivery result could not be recorded",
                        json!({"runId":run,"reason":INDETERMINATE}),
                    ));
                }
                return Ok((status, Json(json!({"error":error}))).into_response());
            }
            let mut report = result["doorReport"].take();
            report["responseStage"] = stage.into();
            report["submissionId"] = stored.receipt["submissionId"].clone();
            return super::wait_stage(server, result["body"].take(), stage, true, Some(report))
                .await;
        }
        if stored.owner_epoch != server.started_at
            || !matches!(
                tokio::time::timeout_at(deadline, updates.changed()).await,
                Ok(Ok(()))
            )
        {
            return Err(admission::unavailable(
                "HRC admitted the steer but its delivery result is unresolved",
                json!({"runId":run,"submissionId":stored.receipt["submissionId"],"reason":INDETERMINATE}),
            ));
        }
    }
}
