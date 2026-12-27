//! The home of a participant's scope: the node its host process runs on.
//! Registration claims it, registry first, as a birth does. Without one, no
//! other node can find the seat.
use super::super::{ApiError, Shared, federation, stderr_json};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::time::Duration;

const LATE_CLAIM_INTERVAL: Duration = Duration::from_secs(60);

pub fn foreign(node: &Value) -> ApiError {
    ApiError::domain(
        StatusCode::CONFLICT,
        "foreign_scope",
        "scope is homed on another node",
        Some(json!({"homeNodeId":node})),
    )
}

/// Claims `scope` for this node; the caller holds its authority lock.
/// `Err`: another node has it. `Some`: the claim failed under an enforcing
/// gate, and this is the refusal for an address this node does not hold yet.
pub(super) async fn claim(server: &Shared, scope: &str) -> Result<Option<ApiError>, ApiError> {
    let unknown = || {
        ApiError::domain(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_home_unknown",
            "the registry could not say where this scope is homed",
            Some(json!({"scopeRef":scope,"retryable":true})),
        )
    };
    let home = federation::session_home::home(server, scope).await;
    let failure = match home["state"].as_str() {
        Some("foreign") => return Err(foreign(&home["nodeId"])),
        Some("unknown") => unknown(),
        _ => {
            let Err(refusal) = federation::summon::claim_for_participant(server, scope).await
            else {
                return Ok(None);
            };
            let detail = refusal.detail.clone().unwrap_or_default();
            if detail["reason"] == "bound-elsewhere" {
                return Err(foreign(&detail["homeNodeId"]));
            }
            if detail["retryable"] == true {
                unknown()
            } else {
                refusal
            }
        }
    };
    Ok((server.federation.config.gate_mode == "enforce").then_some(failure))
}

/// Gives a home to live participants that have none: those that registered
/// while the registry was unreachable, and those from before registration
/// claimed one. Once at boot, then every minute.
pub fn start(server: &Shared) {
    let config = &server.federation.config;
    if !config.source_exists || config.gate_mode == "off" {
        return;
    }
    let server = server.clone();
    tokio::spawn(async move {
        // Not held across the claims, which wait on the registry.
        while server.owner_writes.enter().is_some() {
            if let Err(error) = claim_live(&server).await {
                stderr_json(
                    "warn",
                    "participant",
                    "participant.home_claim_failed",
                    json!({"error":error.message}),
                );
            }
            tokio::time::sleep(LATE_CLAIM_INTERVAL).await;
        }
    });
}

async fn claim_live(server: &Shared) -> Result<(), ApiError> {
    let homeless = server.read()?.live_participants_without_home()?;
    for scope in homeless {
        let _held = federation::summon::hold(&scope, None).await;
        match claim(server, &scope).await {
            // The registry is unreachable: the rest would wait for it too.
            Ok(Some(error)) if error.code == "session_home_unknown" => return Err(error),
            Ok(_) => {}
            Err(_) => continue,
        }
        if federation::ledger_row(&server.read()?.sqlite, &scope).is_some() {
            stderr_json(
                "info",
                "participant",
                "participant.home_claimed",
                json!({"scopeRef":scope,"homeNodeId":server.federation.node_id()}),
            );
        }
    }
    Ok(())
}
