//! Target-session minting and intent persistence on the local authority path.
use super::{
    ApiError, Shared,
    federation::summon::{SummonRequest, with_summon_authority},
    runtime_views,
};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
pub async fn ensure(server: &Shared, body: Value) -> Result<Response, ApiError> {
    if !body.is_object() && !body.is_array() {
        return Err(ApiError::bad(
            "request body must be an object",
            Some(json!({})),
        ));
    }
    let raw = body["sessionRef"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            ApiError::bad(
                "sessionRef is required",
                Some(json!({"field":"sessionRef"})),
            )
        })?;
    let intent = &body["runtimeIntent"];
    if !intent.is_object() && !intent.is_array() {
        return Err(ApiError::bad(
            "runtimeIntent is required",
            Some(json!({"field":"runtimeIntent"})),
        ));
    }
    if body.get("persistIntent").is_some_and(|v| !v.is_boolean()) {
        return Err(ApiError::bad(
            "persistIntent must be a boolean",
            Some(json!({"field":"persistIntent"})),
        ));
    }
    if body.get("birthCause").is_some_and(|v| v != "assignment") {
        return Err(ApiError::bad(
            "birthCause must be 'assignment' when present",
            Some(json!({"field":"birthCause"})),
        ));
    }
    let session = ensure_target_session(
        server,
        raw,
        intent,
        body["persistIntent"] != false,
        body["birthCause"].as_str(),
    )
    .await?;
    let Some(mut session) = session else {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    };
    // The answer names a conversation only when the next start continues it.
    if super::revival::effective_seed(&server.read()?.sqlite, &session)?.is_null()
        && let Some(fields) = session.as_object_mut()
    {
        fields.shift_remove("continuation");
    }
    Ok(Json(runtime_views::target_session_view(server, &session, false).await?).into_response())
}

/// Shared materializer for lazy admission. Authority stays inside the helper:
/// a caller cannot mint a session before reserved-address/retirement/summon
/// checks, including when an archived continuation needs a successor.
pub async fn ensure_target_session(
    server: &Shared,
    raw: &str,
    intent: &Value,
    persist: bool,
    birth_cause: Option<&str>,
) -> Result<Option<Value>, ApiError> {
    let (scope, lane) = runtime_views::parse_target_ref(raw)?;
    super::federation::summon::assert_reserved_address_allows_birth(server, scope, lane, "ensure")
        .await?;
    let existing = runtime_views::find_target_session(server, raw)?;
    let session = if let Some(mut session) = existing {
        if session["status"] == "archived" {
            let summon = SummonRequest {
                scope_ref: scope,
                lane_ref: Some(lane),
                path: "archived-successor",
                intent: "implicit",
                known_session: Some(true),
                origin: Some("local"),
                capability_hint: Some(json!({"placement":intent["placement"]})),
                provision: intent.get("provision").cloned(),
            };
            let successor = with_summon_authority(server, summon, || async {
                // Authority resolution can yield: a concurrent ensure may have
                // already published the successor while we were awaiting it.
                if let Some(raced) = runtime_views::find_target_session(server, raw)?
                    && raced["hostSessionId"] != session["hostSessionId"]
                {
                    return Ok(raced);
                }
                server.write(|db| {
                    // No start is allowed on an archived session, so one with
                    // no conversation gets a successor too. A dropped one stays
                    // dropped: only an explicit resume brings it back.
                    let host_session = session["hostSessionId"].as_str().unwrap_or("");
                    let kept = session["continuation"]["key"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
                        && !super::revival::reuse_disabled(&db.sqlite, host_session)?;
                    let host = super::resume::mint(
                        &db.sqlite,
                        &session,
                        session["generation"].as_i64().unwrap_or(0) + 1,
                        if persist { Some(intent) } else { None },
                        kept.then_some(&session["continuation"]),
                        json!({
                            "created": true,
                            "summon": true,
                            "priorHostSessionId": session["hostSessionId"],
                            "reason": if kept { "successor-from-continuation" } else { "successor-without-continuation" },
                        }),
                    )?;
                    let mut successor = db
                        .session(&host)?
                        .ok_or_else(|| ApiError::missing_host(&host))?;
                    // Unlike a fresh address, this continuity already existed
                    // when Bun inserted the successor and supplies its identity.
                    if let Some(identity) = db.optional_identity(scope, lane)? {
                        successor["identity"] = identity;
                    }
                    Ok(successor)
                })
            })
            .await?;
            server.ledger_committed();
            return Ok(Some(successor));
        }
        // T-09762: an existing session is not authority over a retired scope.
        super::federation::summon::assert_scope_not_retired(server, scope, "ensure-target").await?;
        if persist {
            let identity = session.get("identity").cloned();
            session = server.write(|db| {
                db.update_session_intent(session["hostSessionId"].as_str().unwrap_or(""), intent)
            })?;
            if let Some(identity) = identity {
                session["identity"] = identity;
            }
        }
        session
    } else {
        let summon = SummonRequest {
            scope_ref: scope,
            lane_ref: Some(lane),
            path: "ensure-target",
            intent: "implicit",
            known_session: None,
            origin: None,
            capability_hint: Some(json!({"placement":intent["placement"]})),
            provision: intent.get("provision").cloned(),
        };
        let (mut session, created) = with_summon_authority(server, summon, || async {
            Ok(server.write(|db| {
                db.create_target_session(
                    scope,
                    lane,
                    if persist { Some(intent) } else { None },
                    birth_cause,
                )
            })?)
        })
        .await?;
        // Bun's fresh response is the pre-continuity insert result. Identity
        // becomes available on subsequent reads, after continuity publication.
        if !created {
            session["identity"] = server.read()?.identity(scope, lane)?;
        }
        session
    };
    Ok(Some(session))
}
