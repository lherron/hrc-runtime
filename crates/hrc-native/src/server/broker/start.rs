//! POST /v1/runtimes/start (turn-dispatch-runtime-handlers.ts handleStartRuntime,
//! roster-claim.ts, exact-claim.ts, scope-claim-core.ts).
//!
//! Three request shapes. The ensure shape `{hostSessionId, intent}` starts (or
//! reuses) the named session's runtime. The two claim-and-start shapes pick and
//! claim a session inside the request: `conflictPolicy: "suffix"` walks the
//! celestial roster from `baseSessionRef`; `conflictPolicy: "reject"` claims
//! exactly `sessionRef` or refuses `session_scope_occupied`. Both claim shapes
//! serialize on one `roster:<agent>:<project>` lock and record the claim in
//! `roster_claims` in the same transaction as the session it names, so a retry
//! under the same idempotency key replays that claim.
use super::{
    ApiError, Shared, attached, context,
    federation::{
        gate,
        policy::ROSTER_SLOT_TOKENS,
        seat_ops::EXACT_START,
        sender::{self, Failure, Unknown},
        summon,
    },
    turns::{admission::unavailable, parse},
};
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

/// Claimed sessions whose start is still in flight (runtimeStartOperations as
/// the claim FREE predicate reads it): a mid-boot slot is occupied.
static STARTING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Whether a claimed session's start is currently in flight in this daemon.
pub(in crate::server) fn is_starting(host: &str) -> bool {
    STARTING.lock().unwrap().contains(host)
}

/// One row from `roster_claims`.
pub(in crate::server) struct RecordedClaim {
    pub request_hash: String,
    pub base_scope: String,
    pub claimed_scope: String,
    pub successor_host_session_id: String,
}

/// State of a recorded `roster_claims` row relative to its scope's current
/// active continuity session. Shared by claim-and-start replay,
/// resume-continuation replay, and summon receipt lookup.
pub(in crate::server) enum ClaimLookup {
    Active {
        claim: RecordedClaim,
        session: Value,
        lane: String,
    },
    Superseded {
        claim: RecordedClaim,
        error: ApiError,
    },
}

impl ClaimLookup {
    pub fn claim(&self) -> &RecordedClaim {
        match self {
            Self::Active { claim, .. } | Self::Superseded { claim, .. } => claim,
        }
    }
}

pub(in crate::server) fn lookup_claim(
    db: &hrc_store::Store,
    db_key: &str,
    display_key: &str,
) -> Result<Option<ClaimLookup>, ApiError> {
    let recorded = db
        .sqlite
        .query_row(
            "SELECT request_hash, base_scope, claimed_scope, successor_host_session_id FROM roster_claims WHERE idempotency_key=?",
            [db_key],
            |r| {
                Ok(RecordedClaim {
                    request_hash: r.get(0)?,
                    base_scope: r.get(1)?,
                    claimed_scope: r.get(2)?,
                    successor_host_session_id: r.get(3)?,
                })
            },
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    let Some(claim) = recorded else {
        return Ok(None);
    };
    let session = db.session(&claim.successor_host_session_id)?;
    let (lane, active) = match &session {
        Some(s) => {
            let lane = stored_lane(&db.sqlite, &claim.successor_host_session_id)?;
            let active = db
                .sqlite
                .query_row(
                    "SELECT active_host_session_id FROM continuities WHERE scope_ref=? AND lane_ref=?",
                    params![s["scopeRef"].as_str(), lane],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(anyhow::Error::from)?;
            (Some(lane), active)
        }
        None => (None, None),
    };
    match (session, lane) {
        (Some(session), Some(lane))
            if session["status"] == "active"
                && active.as_deref() == Some(claim.successor_host_session_id.as_str()) =>
        {
            Ok(Some(ClaimLookup::Active {
                claim,
                session,
                lane,
            }))
        }
        _ => {
            let error = ApiError::domain(
                StatusCode::CONFLICT,
                "roster_claim_superseded",
                "the recorded claim is no longer the scope\u{2019}s active session",
                Some(json!({
                    "idempotencyKey": display_key,
                    "claimedScope": claim.claimed_scope,
                    "successorHostSessionId": claim.successor_host_session_id,
                })),
            );
            Ok(Some(ClaimLookup::Superseded { claim, error }))
        }
    }
}

pub(in crate::server) fn slot_token(claimed: &str, base: &str) -> String {
    hrc_store::derive_identity(claimed)["taskId"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            hrc_store::derive_identity(base)["taskId"]
                .as_str()
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// A claim row written in the same transaction as the session it names.
pub struct ClaimRow {
    pub idempotency_key: String,
    pub request_hash: String,
    /// The base scope (suffix) or the exact scope (reject): provenance only.
    pub subject_scope: String,
}

impl ClaimRow {
    pub fn insert(
        &self,
        db: &Connection,
        claimed_scope: &str,
        successor: &str,
        now: &str,
    ) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO roster_claims (idempotency_key, request_hash, base_scope, claimed_scope, successor_host_session_id, created_at) VALUES (?, ?, ?, ?, ?, ?)",
            params![self.idempotency_key, self.request_hash, self.subject_scope, claimed_scope, successor, now],
        )?;
        Ok(())
    }
}

fn restart_style(body: &Value) -> Result<Option<&'static str>, ApiError> {
    match body.get("restartStyle") {
        None => Ok(None),
        Some(v) if v == "reuse_pty" => Ok(Some("reuse_pty")),
        Some(v) if v == "fresh_pty" => Ok(Some("fresh_pty")),
        Some(_) => Err(ApiError::bad(
            "restartStyle must be \"reuse_pty\" or \"fresh_pty\"",
            None,
        )),
    }
}

fn missing_intent(message: &str) -> ApiError {
    ApiError::domain(
        StatusCode::UNPROCESSABLE_ENTITY,
        "missing_runtime_intent",
        message.to_owned(),
        Some(json!({})),
    )
}

fn required(body: &Value, field: &str, message: String) -> Result<String, ApiError> {
    body[field]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ApiError::bad(message, Some(json!({"field":field}))))
}

pub async fn handle(
    server: &Shared,
    headers: &HeaderMap,
    body: Value,
) -> Result<Response, ApiError> {
    if !body.is_object() {
        return Err(ApiError::bad("request body must be an object", None));
    }
    let policy = match body.get("conflictPolicy") {
        None => return ensure(server, headers, &body).await,
        Some(v) if v == "reject" => "reject",
        Some(v) if v == "suffix" => "suffix",
        Some(v) if v == "confirm" => "confirm",
        Some(_) => {
            return Err(ApiError::bad(
                "conflictPolicy must be \"suffix\", \"confirm\" or \"reject\" when present",
                Some(json!({"field":"conflictPolicy"})),
            ));
        }
    };
    claim_start(server, &body, policy, Route::Origin).await
}

pub(super) async fn exact_for_peer(server: &Shared, body: Value) -> Result<Response, ApiError> {
    if body["conflictPolicy"] != "reject" {
        return Err(ApiError::bad(
            "exact-start requires conflictPolicy reject",
            None,
        ));
    }
    claim_start(server, &body, "reject", Route::Home).await
}

enum Route {
    Origin,
    Home,
}

async fn claim_start(
    server: &Shared,
    body: &Value,
    policy: &'static str,
    route: Route,
) -> Result<Response, ApiError> {
    let claim = Claim::parse(body, policy)?;
    // Caller text bound for a harness holds the admission lease from door entry, before replay, claim
    // or any claim effect, through the birth's routing. A promptless claim
    // (no coldBirth) takes none, as before.
    let _admission = match claim.cold_birth {
        true => Some(crate::server::lifecycle::admission_lease(server)?),
        false => None,
    };
    claim.start_routed(server, route, None).await
}

/// One exact claim-and-start on the scope's home. This node sends only the
/// canonical request; the home derives placement again and owns the claim.
async fn start_on_home(server: &Shared, home: &str, request: &Value) -> Result<Response, ApiError> {
    let op = &EXACT_START;
    let label = op.label;
    let unavailable = |cause: String| {
        sender::unavailable(home, format!("remote {label} is unavailable"), Some(cause))
    };
    sender::send(server, op, home, request.to_string(), sender::coded)
        .await
        .map(sender::Answer::relay)
        .map_err(|failure| match failure {
            Failure::NoPeer => sender::unavailable(
                home,
                "exact-scope home is not a configured peer".to_owned(),
                None,
            ),
            Failure::Unhealthy { cause, status } => sender::unhealthy(home, op, cause, status),
            Failure::Upgrade { .. } => sender::upgrade_required(home, op),
            Failure::Unknown(Unknown::Malformed(status)) => unavailable(format!(
                "peer {label} refused with malformed response (HTTP {status})"
            )),
            Failure::NotConnected(cause) => unavailable(cause),
            Failure::Unknown(unknown) => unavailable(unknown.cause()),
        })
}

pub async fn force_claim(
    server: &Shared,
    body: Value,
    successor: &attached::SuccessorStart,
) -> Result<Response, ApiError> {
    let claim = Claim::parse(&body, "reject")?;
    claim
        .start_routed(server, Route::Origin, Some(successor))
        .await
}

/// claim-and-start `coldBirth` (T-14472): the invoke door's object and
/// vocabulary, append-to-priming only. Opting in requires a prompt to deliver.
fn cold_birth(body: &Value, intent: &Value) -> Result<bool, ApiError> {
    let Some(c) = body.get("coldBirth") else {
        return Ok(false);
    };
    let field = |f: &str| Some(json!({"field":f}));
    let Some(map) = c.as_object() else {
        return Err(ApiError::bad(
            "coldBirth must be an object",
            field("coldBirth"),
        ));
    };
    if let Some(key) = map.keys().find(|k| *k != "promptMode") {
        return Err(ApiError::bad(
            format!("coldBirth.{key} is not a recognized field"),
            field(&format!("coldBirth.{key}")),
        ));
    }
    match map.get("promptMode").and_then(Value::as_str) {
        Some("append-to-priming") => {}
        Some("replace-priming") => {
            return Err(ApiError::bad(
                "claim-and-start appends initialPrompt to priming; coldBirth.promptMode \"replace-priming\" is not served",
                field("coldBirth.promptMode"),
            ));
        }
        Some(_) => {
            return Err(ApiError::bad(
                "coldBirth.promptMode must be \"append-to-priming\"",
                field("coldBirth.promptMode"),
            ));
        }
        None => {
            return Err(ApiError::bad(
                "coldBirth.promptMode is required",
                field("coldBirth.promptMode"),
            ));
        }
    }
    if !has_prompt(intent) {
        return Err(ApiError::bad(
            "coldBirth requires a non-empty runtimeIntent.initialPrompt",
            field("runtimeIntent.initialPrompt"),
        ));
    }
    Ok(true)
}

/// The ensure shape (parseEnsureRuntimeRequest): auto-rotate a stale session,
/// then startRuntimeForSession.
async fn ensure(server: &Shared, headers: &HeaderMap, body: &Value) -> Result<Response, ApiError> {
    let host = required(body, "hostSessionId", "hostSessionId is required".into())?;
    if !body["intent"].is_object() {
        return Err(missing_intent("intent is required"));
    }
    let style = restart_style(body)?;
    let allow_stale = match body.get("allowStaleGeneration") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(ApiError::bad(
                "allowStaleGeneration must be a boolean",
                Some(json!({"field":"allowStaleGeneration"})),
            ));
        }
    };
    parse::require_harness(&body["intent"])?;
    let intent = parse::runtime_intent(&body["intent"]);
    let session = {
        let db = server.read()?;
        db.session(&host)?
    }
    .ok_or_else(|| ApiError::missing_host(&host))?;
    if has_prompt(&intent) {
        return Err(prompt_unported());
    }
    let session = context::auto_rotate(server, session, allow_stale, "runtime-start").await?;
    let session = if style == Some("fresh_pty") {
        attached::replace_live(server, headers, session, &intent).await?
    } else {
        session
    };
    let started = attached::start(server, session, intent, None).await?;
    Ok(Json(with_identity(server, started)?).into_response())
}

pub(in crate::server) fn with_identity(server: &Shared, started: Value) -> Result<Value, ApiError> {
    if started.get("identity").is_some() {
        return Ok(started);
    }
    let host = started["hostSessionId"].as_str().unwrap_or("");
    let identity = {
        let db = server.read()?;
        let scope: Option<String> = db
            .sqlite
            .query_row(
                "SELECT scope_ref FROM sessions WHERE host_session_id=?",
                [host],
                |r| r.get(0),
            )
            .optional()
            .map_err(anyhow::Error::from)?;
        match scope {
            Some(scope) => db.stored_identity(&scope, &stored_lane(&db.sqlite, host)?)?,
            None => None,
        }
    };
    let Some(identity) = identity else {
        return Ok(started);
    };
    let mut out = json!({"identity":identity});
    if let Value::Object(fields) = started {
        out.as_object_mut().unwrap().extend(fields);
    }
    Ok(out)
}

fn has_prompt(intent: &Value) -> bool {
    intent["initialPrompt"]
        .as_str()
        .is_some_and(|p| !p.is_empty())
}

/// admitRuntimeStartPrompt is not ported: no live caller sends a START with a
/// non-empty initialPrompt. The refusal names the door that starts a cold seat
/// on a message in one turn (README "Turn doors").
fn prompt_unported() -> ApiError {
    unavailable(
        "runtime start with intent.initialPrompt is not served natively; to start a seat on a message use POST /v1/submissions/invoke with runtimeIntent and coldBirth (after POST /v1/targets/ensure if the seat has no session), or POST /v1/turns when the caller needs fences, attachments or a waited answer",
        json!({"route":"runtime-start","reason":"start-prompt-not-ported","retryable":false}),
    )
}

/// parseClaimScopeIdentity: a project- and task-qualified agent scope.
struct Scope {
    scope_ref: String,
    lane_ref: String,
    agent: String,
    project: String,
    task: String,
    role: Option<String>,
}

impl Scope {
    fn parse(session_ref: &str, field: &str) -> Result<Self, ApiError> {
        let (scope, lane) = session_ref
            .split_once('/')
            .and_then(|(s, l)| Some((s.trim(), l.strip_prefix("lane:")?.trim())))
            .filter(|(s, l)| !s.is_empty() && !l.is_empty() && !l.contains('/'))
            .ok_or_else(|| {
                ApiError::bad(
                    "sessionRef must use \"<scopeRef>/lane:<laneRef>\" format",
                    Some(json!({"sessionRef":session_ref})),
                )
            })?;
        if let Err(e) = hrc_common::scope::validate_scope(scope) {
            return Err(ApiError::bad(
                format!("{field} carries an invalid scope ref: {e}"),
                Some(json!({"field":field,field:session_ref})),
            ));
        }
        let identity = hrc_store::derive_identity(scope);
        let text = |k: &str| identity[k].as_str().map(str::to_owned);
        let (Some(project), Some(task)) = (text("projectId"), text("taskId")) else {
            return Err(ApiError::bad(
                format!("claim-and-start requires a project- and task-qualified scope in {field}"),
                Some(json!({"field":field,field:session_ref})),
            ));
        };
        Ok(Self {
            scope_ref: scope.to_owned(),
            lane_ref: lane.to_owned(),
            agent: text("agentId").unwrap_or_default(),
            project,
            task,
            role: text("roleName"),
        })
    }

    fn mutex_key(&self) -> String {
        format!("roster:{}:{}", self.agent, self.project)
    }

    /// buildScopeRef with the task token replaced.
    fn with_task(&self, task: &str) -> String {
        let mut scope = format!("agent:{}:project:{}:task:{task}", self.agent, self.project);
        if let Some(role) = &self.role {
            scope.push_str(&format!(":role:{role}"));
        }
        scope
    }

    /// Base task token first, then the ten suffixed slots.
    fn roster(&self) -> Vec<String> {
        std::iter::once(self.task.clone())
            .chain(
                ROSTER_SLOT_TOKENS
                    .iter()
                    .map(|s| format!("{}-{s}", self.task)),
            )
            .collect()
    }
}

/// Stable key-sorted JSON (scope-claim-core.ts canonicalJson).
pub(crate) fn canonical(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Object(map) => {
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort();
            format!(
                "{{{}}}",
                keys.iter()
                    .map(|k| format!("{}:{}", Value::from(k.as_str()), canonical(&map[*k])))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        other => other.to_string(),
    }
}

struct Claim {
    policy: &'static str,
    confirmed_task_id: Option<String>,
    scope: Scope,
    intent: Value,
    key: String,
    summon_intent: Option<&'static str>,
    local_only: bool,
    hash: String,
    /// coldBirth append-to-priming: deliver initialPrompt on the call that births.
    cold_birth: bool,
    /// The parsed request as a peer home receives it.
    canonical: Value,
}

fn local_only_refusal(scope: &str, home: &str, local: &str) -> ApiError {
    ApiError::domain(
        StatusCode::UNPROCESSABLE_ENTITY,
        "scope_not_local",
        format!("{scope} is homed on {home}, not this node ({local}); localOnly start refused"),
        Some(json!({
            "scopeRef": scope,
            "homeNodeId": home,
            "localNodeId": local,
            "retryable": false,
        })),
    )
}

impl Claim {
    fn parse(body: &Value, policy: &'static str) -> Result<Self, ApiError> {
        let suffix = policy != "reject";
        let field = if suffix {
            "baseSessionRef"
        } else {
            "sessionRef"
        };
        let session_ref = required(
            body,
            field,
            format!("{field} is required for conflictPolicy \"{policy}\""),
        )?;
        if body.get("hostSessionId").is_some() {
            return Err(ApiError::bad(
                format!("hostSessionId must not be supplied with conflictPolicy \"{policy}\""),
                Some(json!({"field":"hostSessionId"})),
            ));
        }
        if !suffix && body.get("baseSessionRef").is_some() {
            return Err(ApiError::bad(
                "baseSessionRef must not be supplied with conflictPolicy \"reject\"",
                Some(json!({"field":"baseSessionRef"})),
            ));
        }
        if !body["runtimeIntent"].is_object() {
            return Err(missing_intent(&format!(
                "runtimeIntent is required for conflictPolicy \"{policy}\""
            )));
        }
        let key = required(
            body,
            "idempotencyKey",
            format!("idempotencyKey is required for conflictPolicy \"{policy}\""),
        )?;
        let (restart, summon_intent) = if suffix {
            let restart = restart_style(body)?;
            let summon_intent = match body.get("summonIntent") {
                None => None,
                Some(v) if v == "implicit" => Some("implicit"),
                Some(v) if v == "explicit_local" => Some("explicit_local"),
                Some(_) => {
                    return Err(ApiError::bad(
                        "summonIntent must be \"implicit\" or \"explicit_local\"",
                        None,
                    ));
                }
            };
            (restart, summon_intent)
        } else {
            if body.get("summonIntent") != Some(&json!("implicit")) {
                return Err(ApiError::bad(
                    "summonIntent must be \"implicit\" for conflictPolicy \"reject\"",
                    Some(json!({"field":"summonIntent"})),
                ));
            }
            (restart_style(body)?, Some("implicit"))
        };
        parse::require_harness(&body["runtimeIntent"])?;
        let intent = parse::runtime_intent(&body["runtimeIntent"]);
        let local_only = match body.get("localOnly") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(ApiError::bad(
                    "localOnly must be a boolean",
                    Some(json!({"field":"localOnly"})),
                ));
            }
        };
        if local_only && summon_intent != Some("implicit") {
            return Err(ApiError::bad(
                "localOnly requires implicit summonIntent",
                Some(json!({"field":"localOnly"})),
            ));
        }
        let cold_birth = cold_birth(body, &intent)?;
        let scope = Scope::parse(&session_ref, field)?;
        let confirmed_task_id = if policy == "confirm" {
            if summon_intent != Some("implicit") {
                return Err(ApiError::bad(
                    "confirm requires implicit summonIntent",
                    None,
                ));
            }
            match body.get("confirmedTaskId") {
                None => None,
                Some(Value::String(task)) if scope.roster().iter().skip(1).any(|t| t == task) => {
                    Some(task.clone())
                }
                Some(_) => {
                    return Err(ApiError::bad(
                        "confirmedTaskId must name an alternate member of the base roster",
                        Some(json!({"field":"confirmedTaskId"})),
                    ));
                }
            }
        } else {
            if body.get("confirmedTaskId").is_some() {
                return Err(ApiError::bad(
                    "confirmedTaskId requires confirm policy",
                    None,
                ));
            }
            None
        };
        // suffixStartRequestHash / exactStartRequestHash. An absent
        // restartStyle hashes as null; suffix includes summonIntent only when
        // implicit, preserving the pre-federation hash of operator retries.
        let mut hashed = json!({field:session_ref,"conflictPolicy":policy,"runtimeIntent":intent,"restartStyle":restart});
        if !suffix || summon_intent == Some("implicit") {
            hashed["summonIntent"] = "implicit".into();
        }
        if policy == "confirm" {
            hashed["confirmedTaskId"] = json!(confirmed_task_id);
        }
        if local_only {
            hashed["localOnly"] = true.into();
        }
        let hash = format!("{:x}", Sha256::digest(canonical(&hashed)));
        let mut forwarded = json!({field:session_ref,"runtimeIntent":intent,"conflictPolicy":policy,"idempotencyKey":key});
        if let Some(r) = restart {
            forwarded["restartStyle"] = r.into();
        }
        if let Some(s) = summon_intent {
            forwarded["summonIntent"] = s.into();
        }
        if !suffix && let Some(cold) = body.get("coldBirth") {
            forwarded["coldBirth"] = cold.clone();
        }
        Ok(Self {
            policy,
            confirmed_task_id,
            scope,
            intent,
            key,
            summon_intent,
            local_only,
            hash,
            cold_birth,
            canonical: forwarded,
        })
    }

    fn capability_hint(&self) -> Value {
        json!({"placement":self.intent["placement"],"harness":self.intent["harness"]})
    }

    /// startRoutedSuffixRosterRuntime / startRoutedExactScopeRuntime. An
    /// explicit-local (or legacy omitted) suffix start claims here without
    /// consulting placement; every implicit start resolves its home first.
    async fn start_routed(
        mut self,
        server: &Shared,
        route: Route,
        successor: Option<&attached::SuccessorStart>,
    ) -> Result<Response, ApiError> {
        if self.policy != "reject" && self.summon_intent != Some("implicit") {
            return Ok(Json(self.start(server, successor).await?).into_response());
        }
        let config = &server.federation.config;
        if !config.source_exists || config.gate_mode == "off" {
            let message = if self.policy != "reject" {
                "implicit suffix-roster provisioning requires federation configuration"
            } else {
                "exact-scope provisioning requires federation configuration"
            };
            return Err(unavailable(
                message,
                json!({"scopeRef":self.scope.scope_ref,"retryable":true}),
            ));
        }
        // The gate checks checkout paths. Localize its hint after hashing the received claim.
        if matches!(route, Route::Home) {
            self.intent =
                super::resume::localize(server, &self.scope.scope_ref, self.intent).await?;
        }
        let home = self.home(server, &self.scope.scope_ref).await?;
        let local = server.federation.node_id().to_owned();
        if home != local {
            if self.local_only {
                return Err(local_only_refusal(&self.scope.scope_ref, &home, &local));
            }
            // A roster start claims only at home: summon carries one there first.
            if self.policy != "reject" || matches!(route, Route::Home) || successor.is_some() {
                return Err(ApiError::domain(
                    StatusCode::CONFLICT,
                    "stale_context",
                    if successor.is_some() {
                        "the exact Force scope is owned by another node"
                    } else if self.policy != "reject" {
                        "the roster scope is owned by another node"
                    } else {
                        "the exact scope is owned by another node"
                    },
                    Some(
                        json!({"scopeRef":self.scope.scope_ref,"homeNodeId":home,"retryable":false}),
                    ),
                ));
            }
            return start_on_home(server, &home, &self.canonical).await;
        }
        // preflightExactScope / preflightSuffixRosterFamily: every member the
        // claim could land on must be authoritative here before anything mutates.
        let members = if self.policy != "reject" {
            self.scope
                .roster()
                .iter()
                .map(|t| self.scope.with_task(t))
                .collect()
        } else {
            vec![self.scope.scope_ref.clone()]
        };
        for member in &members[usize::from(members.len() > 1)..] {
            let member_home = self.home(server, member).await?;
            if member_home != local {
                if self.local_only {
                    return Err(local_only_refusal(member, &member_home, &local));
                }
                return Err(ApiError::domain(
                    StatusCode::CONFLICT,
                    "stale_context",
                    format!(
                        "{} scope {member} is not authoritative on {local}",
                        if self.policy != "reject" {
                            "suffix-roster"
                        } else {
                            "exact"
                        }
                    ),
                    Some(json!({"scopeRef":member,"homeNodeId":member_home,"retryable":false})),
                ));
            }
        }
        Ok(Json(self.start(server, successor).await?).into_response())
    }

    /// resolveImplicitScopeHome over the native summon gate.
    async fn home(&self, server: &Shared, scope: &str) -> Result<String, ApiError> {
        let hint = self.capability_hint();
        let request = gate::Request {
            scope_ref: scope,
            path: "resolve-session",
            intent: "implicit",
            origin: None,
            participant_claim: false,
            capability_hint: Some(&hint),
            provision: self.intent.get("provision"),
        };
        let (evaluation, _) = gate::evaluate(server, &request).await;
        let local = server.federation.node_id();
        if let Some(home) = evaluation.home.as_deref().filter(|h| *h != local) {
            return Ok(home.to_owned());
        }
        if !evaluation.allow {
            let mut detail = json!({"scopeRef":scope,"reason":evaluation.reason,"retryable":evaluation.retryable});
            if let Some(home) = &evaluation.home {
                detail["homeNodeId"] = home.clone().into();
            }
            let (status, code) = match evaluation.reason {
                "placement-directive-conflict" => {
                    (StatusCode::CONFLICT, "placement_directive_conflict")
                }
                "unknown-node" => (StatusCode::UNPROCESSABLE_ENTITY, "unknown_node"),
                "invalid-provision-value" => {
                    (StatusCode::UNPROCESSABLE_ENTITY, "invalid_provision_value")
                }
                _ if evaluation.retryable => {
                    (StatusCode::SERVICE_UNAVAILABLE, "runtime_unavailable")
                }
                _ => (StatusCode::CONFLICT, "stale_context"),
            };
            return Err(ApiError::domain(
                status,
                code,
                evaluation.diagnostic,
                Some(detail),
            ));
        }
        Ok(local.to_owned())
    }

    /// startSuffixRosterRuntime / startExactScopeRuntime on the home node.
    async fn start(
        &self,
        server: &Shared,
        successor: Option<&attached::SuccessorStart>,
    ) -> Result<Value, ApiError> {
        let lock = summon::namespace_lock(self.scope.mutex_key());
        let (session, slot, replayed, minted) = {
            let _held = lock.lock().await;
            let replayed = self.replay(server)?;
            // A minted session's record carries no identity (Bun joins it on
            // read), so a fresh mint's claim omits it; replay and recycle read it.
            let (session, slot, replayed, minted) = match replayed {
                Some((session, slot)) => (session, slot, true, false),
                None => {
                    let (session, slot, minted) = self.claim(server, successor.is_some()).await?;
                    (session, slot, false, minted)
                }
            };
            // Registered before the lock is released, so the next claimant
            // reads this slot occupied while it boots.
            let host = session["hostSessionId"].as_str().unwrap_or("").to_owned();
            STARTING.lock().unwrap().insert(host);
            (session, slot, replayed, minted)
        };
        let host = session["hostSessionId"].as_str().unwrap_or("").to_owned();
        let mut intent = localize(&self.intent, &session);
        // T-12316: without coldBirth, initialPrompt binds the claim
        // request/hash only and the door never delivers it; its caller follows
        // with a pinned /v1/turns call. With coldBirth (T-14472) the prompt
        // rides a minted run into the birth, and only when this call's start
        // births inside the continuity gate.
        // Keep self.intent intact so a changed-message retry still conflicts.
        intent.as_object_mut().unwrap().remove("initialPrompt");
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let carry = self.cold_birth.then(|| attached::Carry {
            prompt: self.intent["initialPrompt"].as_str().unwrap_or(""),
            run_id: &run_id,
            replayed,
        });
        // A claim meets a live runtime only on a keyed replay or a lost race.
        // Either returns that runtime, whatever restartStyle asks.
        let started = match successor {
            Some(successor) => {
                attached::start_successor(server, session.clone(), intent, carry, successor).await
            }
            None => attached::start_claim(server, session.clone(), intent, carry).await,
        };
        STARTING.lock().unwrap().remove(&host);
        let started = match started {
            Err(error) if error.code != "successor_provision_conflict" => return Err(error),
            result => result,
        };
        let scope = session["scopeRef"].as_str().unwrap_or("");
        let (lane, identity) = {
            let db = server.read()?;
            let lane = stored_lane(&db.sqlite, &host)?;
            let identity = db.identity(scope, &lane)?;
            (lane, identity)
        };
        let mut claim = json!({"identity":identity,"slot":slot,"scopeRef":scope,"sessionRef":format!("{scope}/lane:{lane}"),"hostSessionId":host,"idempotencyKey":self.key,"replayed":replayed,"conflictPolicy":self.policy});
        if minted || claim["identity"].is_null() {
            claim.as_object_mut().unwrap().remove("identity");
        }
        let (started, delivered) = started.map_err(|mut error| {
            let detail = error.detail.get_or_insert_with(|| json!({}));
            detail["committed"] = true.into();
            detail["claim"] = claim.clone();
            error
        })?;
        let mut started = with_identity(server, started)?;
        if self.cold_birth {
            started["initialPrompt"] = match delivered {
                // A repeat may withhold the prompt, and says so itself.
                Some(withheld) if withheld["delivered"] == false => withheld,
                Some(mut evidence) => {
                    evidence["delivered"] = true.into();
                    evidence
                }
                None => json!({"delivered":false,"reason":"runtime_reused"}),
            };
        }
        started["claim"] = claim;
        Ok(started)
    }

    /// replayRecordedClaim: an identical retry resumes its recorded successor;
    /// a different body under the key, or a superseded successor, refuses.
    fn replay(&self, server: &Shared) -> Result<Option<(Value, String)>, ApiError> {
        let db = server.read()?;
        let Some(found) = lookup_claim(&db, &self.key, &self.key)? else {
            return Ok(None);
        };
        let claim = found.claim();
        if claim.request_hash != self.hash {
            return Err(ApiError::domain(
                StatusCode::CONFLICT,
                "idempotency_key_conflict",
                "idempotencyKey was already used for a different claim-and-start request",
                Some(json!({
                    "idempotencyKey": self.key,
                    "baseScope": claim.base_scope,
                    "claimedScope": claim.claimed_scope,
                })),
            ));
        }
        match found {
            ClaimLookup::Active { claim, session, .. } => {
                let slot = slot_of(&claim.claimed_scope, &self.scope);
                Ok(Some((session, slot)))
            }
            ClaimLookup::Superseded { error, .. } => Err(error),
        }
    }

    /// prepareClaimTarget / prepareExactClaimTarget, materialized.
    async fn claim(
        &self,
        server: &Shared,
        stage_intent: bool,
    ) -> Result<(Value, String, bool), ApiError> {
        let row = ClaimRow {
            idempotency_key: self.key.clone(),
            request_hash: self.hash.clone(),
            subject_scope: self.scope.scope_ref.clone(),
        };
        let (reason, details) = if self.policy != "reject" {
            (
                "roster-suffix-claim",
                json!({"baseScope":self.scope.scope_ref}),
            )
        } else {
            (
                "exact-scope-claim",
                json!({"exactScope":self.scope.scope_ref}),
            )
        };
        let slots = if self.policy == "confirm" {
            vec![
                self.confirmed_task_id
                    .clone()
                    .unwrap_or_else(|| self.scope.task.clone()),
            ]
        } else if self.policy != "reject" {
            self.scope.roster()
        } else {
            vec![self.scope.task.clone()]
        };
        let lane = &self.scope.lane_ref;
        for slot in slots {
            let scope = self.scope.with_task(&slot);
            let existing = server.read()?.continuity_session(&scope, lane)?;
            let Some(existing) = existing else {
                return Ok((
                    self.mint(server, &scope, row, reason, details, stage_intent)
                        .await?,
                    slot,
                    true,
                ));
            };
            if stage_intent || !free(server, &existing)? {
                if self.policy == "confirm" {
                    return Err(self.propose_alternate(server, &existing)?);
                }
                if self.policy == "reject" {
                    let host_not_serving =
                        server.read()?.participant_host_not_serving(&scope, lane)?;
                    if host_not_serving {
                        summon::assert_reserved_address_allows_birth(server, &scope, lane, "start")
                            .await?;
                    }
                    return Err(ApiError::domain(
                        StatusCode::CONFLICT,
                        "session_scope_occupied",
                        "the exact scope is occupied by a live session",
                        Some(
                            json!({"scopeRef":scope,"laneRef":lane,"sessionRef":format!("{scope}/lane:{lane}"),"occupyingHostSessionId":existing["hostSessionId"],"retryable":false}),
                        ),
                    ));
                }
                continue;
            }
            // Rotation always drops the continuation: a claimed scope starts a
            // fresh conversation, never a stranger's.
            let rotation = context::rotate(
                server,
                &existing,
                context::Rotation {
                    relaunch: false,
                    drop_continuation: true,
                    runtime_intent: None,
                    reason: Some(reason.into()),
                    claim: Some(row),
                    forwarded: None,
                },
            )
            .await?;
            return Ok((context::session(server, &rotation)?, slot, false));
        }
        Err(ApiError::domain(
            StatusCode::CONFLICT,
            "session_roster_exhausted",
            "every roster slot for this scope is occupied by a live session",
            Some(
                json!({"baseScope":self.scope.scope_ref,"laneRef":lane,"slots":self.scope.roster()}),
            ),
        ))
    }

    /// Called under the roster namespace gate. A proposal reserves and mutates nothing.
    fn propose_alternate(&self, server: &Shared, occupied: &Value) -> Result<ApiError, ApiError> {
        for task in self.scope.roster().into_iter().skip(1) {
            let scope = self.scope.with_task(&task);
            let existing = server
                .read()?
                .continuity_session(&scope, &self.scope.lane_ref)?;
            if let Some(session) = existing
                && !free(server, &session)?
            {
                continue;
            }
            let host = occupied["hostSessionId"].as_str().unwrap_or("");
            let is_live = {
                let db = server.read()?;
                let mut stmt = db
                    .sqlite
                    .prepare("SELECT status FROM runtimes WHERE host_session_id=?")
                    .map_err(anyhow::Error::from)?;
                let statuses = stmt
                    .query_map([host], |r| r.get::<_, String>(0))
                    .map_err(anyhow::Error::from)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(anyhow::Error::from)?;
                statuses
                    .iter()
                    .any(|status| !super::lease::unavailable(status))
            };
            let occupied_scope = occupied["scopeRef"].as_str().unwrap_or("");
            return Ok(ApiError::domain(
                StatusCode::CONFLICT,
                "session_scope_confirmation_required",
                "confirm the alternate scope before creating a session",
                Some(json!({"scopeConfirmation":{
                    "baseTaskId":self.scope.task, "proposedTaskId":task,
                    "occupied":{"scopeRef":occupied_scope,
                        "sessionRef":format!("{occupied_scope}/lane:{}", self.scope.lane_ref),
                        "hostSessionId":host, "generation":occupied["generation"], "isLive":is_live}
                }})),
            ));
        }
        Ok(ApiError::domain(
            StatusCode::CONFLICT,
            "session_roster_exhausted",
            "every alternate roster slot is occupied",
            Some(
                json!({"baseScope":self.scope.scope_ref,"laneRef":self.scope.lane_ref,"slots":self.scope.roster()}),
            ),
        ))
    }

    /// mintClaimedSession: the resolve --create chain under the summon gate,
    /// with the claim row in the session's own transaction.
    async fn mint(
        &self,
        server: &Shared,
        scope: &str,
        row: ClaimRow,
        reason: &str,
        details: Value,
        stage_intent: bool,
    ) -> Result<Value, ApiError> {
        let lane = self.scope.lane_ref.as_str();
        let hint = self.capability_hint();
        let request = summon::SummonRequest {
            scope_ref: scope,
            lane_ref: Some(lane),
            path: "resolve-session",
            intent: if self.local_only {
                "implicit"
            } else {
                "explicit_local"
            },
            known_session: None,
            origin: None,
            capability_hint: Some(hint),
            provision: if self.local_only {
                self.intent.get("provision").cloned()
            } else {
                None
            },
        };
        let mut payload = json!({"created":true,"reason":reason});
        payload
            .as_object_mut()
            .unwrap()
            .extend(details.as_object().cloned().unwrap_or_default());
        let mut staged = self.intent.clone();
        staged.as_object_mut().unwrap().remove("initialPrompt");
        let result = summon::with_summon_authority(server, request, || async {
            server.write(|db| {
                let (session, created) =
                    db.create_session_then(scope, lane, stage_intent.then_some(&staged), &payload, |tx, host, now| {
                        row.insert(tx, scope, host, now)
                    })?;
                if stage_intent && !created {
                    return Err(ApiError::domain(StatusCode::CONFLICT, "session_scope_occupied",
                        "the exact scope was claimed concurrently", Some(json!({"scopeRef":scope,"laneRef":lane,"occupyingHostSessionId":session["hostSessionId"]}))));
                }
                Ok(session)
            })
        })
        .await;
        if self.local_only {
            let local = server.federation.node_id();
            return result.map_err(|err| {
                if let Some(home) = err
                    .detail
                    .as_ref()
                    .and_then(|d| d["homeNodeId"].as_str())
                    .filter(|h| *h != local)
                {
                    local_only_refusal(scope, home, local)
                } else {
                    err
                }
            });
        }
        result
    }
}

/// isClaimScopeFree: no participant registration or held reservation on the
/// scope, no claimed start in flight, and every runtime unavailable.
fn free(server: &Shared, session: &Value) -> Result<bool, ApiError> {
    let host = session["hostSessionId"].as_str().unwrap_or("");
    let scope = session["scopeRef"].as_str().unwrap_or("");
    if STARTING.lock().unwrap().contains(host) {
        return Ok(false);
    }
    let db = server.read()?;
    if db.participant_scope_reserved(scope)? {
        return Ok(false);
    }
    let mut stmt = db
        .sqlite
        .prepare("SELECT status FROM runtimes WHERE host_session_id=?")
        .map_err(anyhow::Error::from)?;
    let statuses = stmt
        .query_map([host], |r| r.get::<_, String>(0))
        .map_err(anyhow::Error::from)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(anyhow::Error::from)?;
    Ok(statuses.iter().all(|s| super::lease::unavailable(s)))
}

fn stored_lane(db: &Connection, host: &str) -> Result<String, ApiError> {
    Ok(db
        .query_row(
            "SELECT lane_ref FROM sessions WHERE host_session_id=?",
            [host],
            |r| r.get(0),
        )
        .map_err(anyhow::Error::from)?)
}

/// slotTokenOf: the task token of the claimed scope.
fn slot_of(claimed: &str, base: &Scope) -> String {
    hrc_store::derive_identity(claimed)["taskId"]
        .as_str()
        .map_or_else(|| base.task.clone(), str::to_owned)
}

/// localizeIntentToSession: the correlation names the session being started.
fn localize(intent: &Value, session: &Value) -> Value {
    let mut intent = intent.clone();
    if !intent["placement"].is_object() {
        return intent;
    }
    let placement = &mut intent["placement"];
    if !placement["correlation"].is_object() {
        placement["correlation"] = json!({});
    }
    let correlation = &mut placement["correlation"];
    correlation["sessionRef"] =
        json!({"scopeRef":session["scopeRef"],"laneRef":session["laneRef"]});
    correlation["hostSessionId"] = session["hostSessionId"].clone();
    correlation["generation"] = session["generation"].clone();
    intent
}
