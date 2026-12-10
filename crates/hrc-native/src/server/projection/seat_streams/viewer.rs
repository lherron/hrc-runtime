use super::*;
use std::sync::Arc;

const RECOVERY_BUDGET: Duration = Duration::from_secs(3);
const RECOVERY_POLL: Duration = Duration::from_millis(50);
// The stock attach-only wrapper paints this while waiting for its rollout.
const WAITING_FOR_ROLLOUT: &str = "codex: waiting for the first turn…";

pub(super) fn eligible(rt: &db::Rt) -> bool {
    rt.state.as_ref().is_some_and(|state| {
        state["selection"]["harness"] == "codex-hrcpty"
            && state["selection"]["presentation"] == true
    })
}

pub(super) fn pending(capture: &Result<Value>) -> bool {
    match capture {
        Err(error) => hrcpty::no_child(error),
        Ok(snapshot) => snapshot["text"].as_str().is_some_and(|text| {
            text.lines()
                .map(str::trim)
                .all(|line| line.is_empty() || line == WAITING_FOR_ROLLOUT)
        }),
    }
}

pub(super) async fn recover(
    server: &Shared,
    scope: &str,
    lane: &str,
    rt: &db::Rt,
    socket: &Path,
    ops: &hrcpty::Ops,
) -> Option<Value> {
    let gate = {
        let mut gates = server.screen_recovery_gates.lock().unwrap();
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        gates.entry(rt.runtime_id.clone()).or_default().clone()
    };
    let recovery = async {
        let _guard = gate.lock_owned().await;
        if close_code(server, scope, lane, rt).is_some() {
            return Ok(None);
        }
        hold_writer(server, scope, lane, rt, socket, ops).await
    };
    match tokio::time::timeout(RECOVERY_BUDGET, recovery).await {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(error)) => {
            super::super::super::stderr_json(
                "debug",
                "seat-stream",
                "seat_stream.viewer_recovery_failed",
                json!({"runtimeId":rt.runtime_id,"error":error.to_string()}),
            );
            None
        }
        Err(_) => None,
    }
}

async fn hold_writer(
    server: &Shared,
    scope: &str,
    lane: &str,
    rt: &db::Rt,
    socket: &Path,
    ops: &hrcpty::Ops,
) -> Result<Option<Value>> {
    let captured = capture(ops, false).await;
    if !pending(&captured) {
        return captured.map(Some);
    }
    let status = ops.call("status", json!({})).await?;
    let mut writer =
        if status["clients"]["readWrite"] == 0 && close_code(server, scope, lane, rt).is_none() {
            // Omitted geometry means the current grid. Only the attach-id
            // handshake is written. Dropping the socket releases the writer,
            // also on consumer close, timeout, or runtime replacement.
            Some(attach_data(socket, ops, json!({"readOnly":false})).await?)
        } else {
            None
        };
    loop {
        if let Some((id, _)) = &writer {
            let status = ops.call("status", json!({})).await?;
            let clients = status["clients"]["sizes"]
                .as_array()
                .context("viewer recovery requires supervisor client status")?;
            if clients.iter().any(|client| {
                client["readOnly"] == false && client["attachId"].as_str() != Some(id)
            }) {
                writer = None;
            }
        }
        let captured = capture(ops, false).await;
        if !pending(&captured) {
            return captured.map(Some);
        }
        tokio::time::sleep(RECOVERY_POLL).await;
    }
}
