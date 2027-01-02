//! Durable external broker ownership: birth, then controller::consume projects
//! and ACKs the broker ledger; startup reattach replays from the durable cursor.
use super::attached::SuccessorStart;
use super::{ApiError, Shared, compile, controller, hrcpty, rpc, rpc::JsonRpc};
use anyhow::{Context, Result, bail, ensure};
use axum::http::StatusCode;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::process::Command;
use uuid::Uuid;

#[path = "dispatch_env.rs"]
mod dispatch_env;

use dispatch_env::{WriterInputs, compose_dispatch_env, dispatch_environment};

/// Admit a startup selection without recording a preparation or inspecting a
/// preview prompt. The actual birth still compiles with its own identities.
pub async fn admit_selection(
    server: &Shared,
    session: &Value,
    intent: &Value,
    seed: &Value,
) -> Result<Value, ApiError> {
    let intent = compile::normalize_placement(intent.clone(), session, None);
    let daemon = WriterInputs::from_process(&server.runtime);
    let env = dispatch_environment(session, &intent, &daemon, None)?;
    let continuation = compile::continuation_ref(&json!({"continuation":seed}), false);
    let pin = continuation
        .as_ref()
        .and_then(|_| compile::conversation_pin(&intent, session));
    let identity = compile::allocate(session, None);
    let plan = compile_dispatch(
        intent,
        session,
        &identity,
        env,
        continuation,
        None,
        pin.as_ref(),
    )
    .await?;
    Ok(plan.response["plan"]["selection"].clone())
}

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().with_context(|| format!("missing {key}"))
}
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// One start decision per continuity at a time (T-12418). A birth compiles
/// for seconds before its start graph commits, so a reuse check outside this
/// gate cannot see a sibling birth still in flight, and a rotation could
/// retire the host under it. Every birth door (route::execute,
/// attached::start) holds the gate from its reuse check through the birth,
/// and context::rotate holds it while it retires the host. Not reentrant:
/// release it before anything that may rotate or birth again.
pub async fn seat_gate(
    server: &Shared,
    scope: &str,
    lane: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    keyed_gate(
        server,
        format!("{scope}\0{}", hrc_store::storage_lane(lane)),
    )
    .await
}

/// One holder per key, in arrival order.
pub async fn keyed_gate(server: &Shared, key: String) -> tokio::sync::OwnedMutexGuard<()> {
    let gate = {
        let mut gates = server.seat_gates.lock().unwrap();
        // Forget gates nobody holds or awaits, so the map tracks live starts.
        gates.retain(|_, g| Arc::strong_count(g) > 1);
        gates.entry(key).or_default().clone()
    };
    gate.lock_owned().await
}

/// The gate for the continuity `session` belongs to.
pub async fn session_gate(server: &Shared, session: &Value) -> tokio::sync::OwnedMutexGuard<()> {
    seat_gate(
        server,
        session["scopeRef"].as_str().unwrap_or(""),
        session["laneRef"].as_str().unwrap_or("main"),
    )
    .await
}

/// Refuse a start on a host session a rotation already retired: its
/// continuity has moved to a successor (T-12418). Checked under the seat
/// gate, so no rotation can land between this check and the birth.
pub fn require_active_host(server: &Shared, session: &Value) -> Result<(), ApiError> {
    let host = session["hostSessionId"].as_str().unwrap_or("");
    let row: Option<(String, Option<String>)> = {
        let db = server.read()?;
        db.sqlite
            .query_row(
                "SELECT s.status, c.active_host_session_id FROM sessions s LEFT JOIN continuities c ON c.scope_ref=s.scope_ref AND c.lane_ref=s.lane_ref WHERE s.host_session_id=?",
                [host],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(anyhow::Error::from)?
    };
    match row {
        None => Err(ApiError::missing_host(host)),
        Some((status, active)) if status == "active" && active.as_deref() == Some(host) => Ok(()),
        Some((status, active)) => Err(retired_host(host, &status, active.as_deref())),
    }
}

fn retired_host(host: &str, status: &str, active: Option<&str>) -> ApiError {
    ApiError::domain(
        StatusCode::CONFLICT,
        "stale_context",
        "host session was retired by a rotation; refusing a start on it",
        Some(
            json!({"expectedHostSessionId":host,"activeHostSessionId":active,"sessionStatus":status,"reason":"host_session_retired","retryable":true}),
        ),
    )
}

/// The cold-birth route of an admitted turn: compile through ASP, commit the
/// frozen preparation, host the worker and persist the start graph.
pub struct Birth<'a> {
    pub session: Value,
    pub intent: Value,
    pub prompt: &'a str,
    pub run_id: &'a str,
    pub idempotency: Option<&'a Value>,
    pub origin: Option<&'a Value>,
    pub submission_origin: Option<&'a Value>,
    pub door: Option<&'a str>,
    pub response_format: Option<&'a Value>,
    pub first_turn_timeout_ms: Option<i64>,
    /// The attached door's gate (attachBeforeInvocationStart).
    pub attach: Option<AttachGate>,
    pub early_steer: Option<&'a crate::server::turns::early_steer::Pending>,
}

/// pauseForAttachedInvocationStart: a birth with an operator lease parks after
/// its start graph commits, reports the runtime ready, and starts the
/// invocation only once the attached client resumes it.
pub struct AttachGate {
    pub pending_start_id: String,
    pub ready: tokio::sync::oneshot::Sender<String>,
    /// Ok to resume; Err(reason) when the attached start is cancelled.
    pub resume: tokio::sync::oneshot::Receiver<std::result::Result<(), String>>,
}
const ATTACHED_RESUME_TIMEOUT: Duration = Duration::from_millis(120_000);

/// waitForAttachedTerminal: the operator's tmux client is on the lease's tui window.
async fn wait_attached_client(lease: &Value) -> Result<()> {
    let socket = string(lease, "socketPath")?;
    let session = string(lease, "sessionName")?;
    let window = lease["windowId"].as_str();
    let format = if window.is_some() {
        "#{window_id}"
    } else {
        "#{window_name}"
    };
    let wanted = window.unwrap_or(lease["windowName"].as_str().unwrap_or("tui"));
    let deadline = tokio::time::Instant::now() + Duration::from_millis(5_000);
    while tokio::time::Instant::now() <= deadline {
        if let Ok(out) = tmux(socket, &["list-clients", "-t", session, "-F", format]).await
            && out.lines().any(|l| l.trim() == wanted)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    bail!("tmux target has no attached client: {session}")
}
/// How long a start waits for its scratch directory.
const SCRATCH_DIR_TIMEOUT: Duration = Duration::from_secs(5);

/// Its volume may never answer: while a macOS permission prompt for an external
/// disk is open, every mkdir there blocks. The call gets its own thread, so
/// neither the start nor a stopping daemon waits for it.
async fn make_scratch_dir(dir: &str) -> Result<()> {
    let (done, made) = tokio::sync::oneshot::channel();
    let path = dir.to_owned();
    std::thread::spawn(move || done.send(fs::create_dir_all(path)));
    tokio::time::timeout(SCRATCH_DIR_TIMEOUT, made)
        .await
        .context("its volume did not answer")???;
    Ok(())
}

/// The record a revival's birth belongs to, the continuation it must start with
/// and what the resumed conversation is told.
#[derive(Clone, Copy)]
pub struct Revival<'a> {
    pub key: &'a str,
    pub seed: &'a Value,
    pub note: Option<&'a str>,
}

/// Validate that a session's stored or supplied runtime intent is complete
/// enough to birth a broker runtime (shared by `prepare_dispatch` and seat
/// `capabilities`).
pub fn validate_birth_intent(intent: &Value) -> Result<(), ApiError> {
    if !intent.is_object() {
        return Err(ApiError::domain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "missing_runtime_intent",
            "runtimeIntent is required when the session has no prior intent",
            Some(json!({})),
        ));
    }
    if !intent["placement"].is_object() {
        return Err(ApiError::domain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "missing_runtime_intent",
            "runtimeIntent must be complete before dispatch",
            Some(json!({"reason":"directive_only_runtime_intent"})),
        ));
    }
    Ok(())
}

/// normalizeDispatchIntent / compile: freeze and read back the committed preparation.
async fn prepare_dispatch(
    server: &Shared,
    birth: &Birth<'_>,
    revival: Option<Revival<'_>>,
    successor: Option<&SuccessorStart>,
) -> Result<(Value, Value), ApiError> {
    let session = &birth.session;
    let intent = birth.intent.clone();
    let requested_tools = compile::requested_tools(&intent)?.map(str::to_owned);
    let prompt = birth.prompt;
    let run_id = birth.run_id;
    let idempotency = birth.idempotency;
    let response_format = birth.response_format;
    let host = string(session, "hostSessionId")?.to_owned();
    // normalizeDispatchIntent: a session that never applied an intent (minted
    // with persistIntent:false, its first birth failed) has nothing to replay,
    // and a directive-only intent has no placement to birth into.
    validate_birth_intent(&intent)?;
    let reuse_disabled = server
        .read()?
        .sqlite
        .query_row(
            "SELECT continuation_reuse_disabled FROM sessions WHERE host_session_id=?",
            [&host],
            |r| r.get::<_, i64>(0),
        )
        .map_err(anyhow::Error::from)?
        != 0;
    let continuation = compile::continuation_ref(session, reuse_disabled);
    // A promptless start (the attached door without a prompt) has no run.
    let run = (!prompt.is_empty()).then_some(run_id);
    let identity = compile::allocate(session, run);
    let scope = string(session, "scopeRef")?;
    // T-12419: a carried conversation keeps the harness that produced it.
    let pin = continuation
        .as_ref()
        .and_then(|_| compile::conversation_pin(&intent, session));
    // The persisted intent is the promptless one (record.intent). Bun stamps
    // placement correlation at turn admission (normalizeDispatchIntent), so a
    // promptless start (a relaunch, the attached door) keeps the intent it was
    // given; the compile request is normalized either way.
    let given = intent.clone();
    let intent = compile::normalize_placement(intent, session, run);
    let daemon = WriterInputs::from_process(&server.runtime);
    let dispatch_env = dispatch_environment(session, &intent, &daemon, run)?;
    if let Some(dir) = dispatch_env["SCRATCH"].as_str()
        && let Err(error) = make_scratch_dir(dir).await
    {
        // A seat without its scratch dir still starts; it can create the dir itself.
        controller::log(
            "warn",
            "broker.scratch_dir_failed",
            json!({"scratch":dir,"scopeRef":session["scopeRef"],"error":error.to_string()}),
        );
    }
    let mut stored = if run.is_some() { intent.clone() } else { given };
    if run.is_some()
        && let Some(map) = stored.as_object_mut()
    {
        // persistedIntent: a launch-carried prompt never becomes the applied
        // intent, or a relaunch would type it again.
        map.remove("initialPrompt");
        map.remove("omitPriming");
    }
    let mut intent = intent;
    if run.is_some() {
        intent["initialPrompt"] = prompt.into();
    }
    // For this start only, so the stored intent never repeats it (T-18565).
    if let Some(note) = revival.and_then(|r| r.note) {
        intent["sessionNote"] = note.into();
    }
    if let Some(selection) = successor.and_then(|start| start.staged_selection.as_ref()) {
        compile::direct_pin(&mut intent, selection);
    }
    let prepared = compile_dispatch(
        intent,
        session,
        &identity,
        dispatch_env,
        continuation,
        response_format,
        pin.as_ref(),
    )
    .await?;
    let spec = &prepared.response["plan"]["execution"]["dispatchRequest"]["startRequest"]["spec"];
    if let Some(successor) = successor {
        successor.check_plan(
            session,
            &prepared.response["plan"]["selection"],
            &spec["continuation"],
        )?;
    }
    compile::require_tools(
        requested_tools.as_deref(),
        spec["harness"]["toolPolicy"].as_str(),
        string(&identity, "runtimeId")?,
    )?;
    // The stored provision names what ran, so the next pin carries it. A fresh
    // birth inherits its predecessor's provision, which a profile edit outdates.
    compile::record_selection(&mut stored, &prepared.response["plan"]["selection"]);
    // ASP's process spec is the final launch cwd. Refuse before even committing
    // the preparation: launch, leases, start graph and watch all follow it.
    compile::require_cwd(string(&spec["process"], "cwd")?, &host, scope)?;
    let mut record = preparation(&prepared, &stored, &server.runtime, idempotency)?;
    if let Some(Revival { key, seed, .. }) = revival {
        check_revival_plan(&record, seed)?;
        record["revivalRequestId"] = key.into();
    }
    server.write(|db| -> Result<(), ApiError> {
        if let Some(successor) = successor {
            successor.check_seed(db, session)?;
        }
        if let Some(Revival { seed: expected, .. }) = revival {
            let current = db
                .session(&host)?
                .ok_or_else(|| ApiError::missing_host(&host))?;
            if crate::server::revival::effective_seed(&db.sqlite, &current)? != *expected {
                return Err(crate::server::revival::successor_changed());
            }
        }
        db.prepare_broker(&record)?;
        // Both the initial compile and the unpinned retry carry profile
        // metadata here. Replace only the launch layer; the store retains
        // valid leaves, records rejections and leaves API overrides intact.
        if let Some(metadata) = prepared.response.get("sessionMetadata") {
            db.write_metadata(hrc_store::MetadataWrite {
                scope,
                lane: hrc_store::storage_lane(session["laneRef"].as_str().unwrap_or("main")),
                source: "launch",
                set: metadata,
                clear: &[],
                replace: true,
                updated_by: string(&identity, "runtimeId")?,
            })?;
        }
        Ok(())
    })?;
    // Read committed bytes at P, not the in-memory producer graph.
    let record = server
        .read()?
        .broker_preparation(string(&identity, "operationId")?)?;
    if let Some(Revival { seed, .. }) = revival {
        check_revival_plan(&record, seed)?;
    }
    Ok((identity, record))
}

/// Both side-effect-free admission and birth use the same continuation policy.
async fn compile_dispatch(
    mut intent: Value,
    session: &Value,
    identity: &Value,
    dispatch_env: Value,
    continuation: Option<Value>,
    response_format: Option<&Value>,
    pin: Option<&Value>,
) -> Result<compile::Compiled, ApiError> {
    let scope = string(session, "scopeRef")?;
    let unpinned_directives = compile::summon_directives(&intent);
    if let Some(pin) = pin {
        // The directives reach the compile only: a stored intent never replays them.
        compile::direct_pin(&mut intent, pin);
    }
    let mut request = compile::request(
        &intent,
        scope,
        identity,
        dispatch_env,
        continuation,
        response_format,
    );
    let operator = intent["presentation"]["operator"].as_str();
    let host = string(session, "hostSessionId")?;
    match compile::Compiled::prepare(request.clone(), operator).await {
        Err(error) if pin.is_some() && compile::unusable_pin(&error) => {
            controller::log(
                "warn",
                "conversation_pin.dropped",
                json!({"hostSessionId":host,"scopeRef":scope,"harness":pin.unwrap()["harness"]}),
            );
            // Restore the caller's directives, removing every selection key
            // injected by the pin. Identity, continuation and prompt stay put.
            request.as_object_mut().unwrap().remove("selectionContext");
            if let Some(directives) = unpinned_directives {
                request["selectionContext"] = json!({"summonDirectives":directives});
            }
            // Exactly one second compile; its refusal propagates unchanged.
            compile::Compiled::prepare(request, operator).await
        }
        Err(error)
            if pin.is_some()
                && compile::profile_model_refused(&error)
                && unpinned_directives
                    .as_ref()
                    .is_none_or(|d| d.get("model").is_none_or(Value::is_null)) =>
        {
            // T-14984: the profile's model cannot run under the pinned harness
            // (a drifted profile), so the conversation keeps the model and
            // effort it ran with. An explicit caller directive still wins.
            let mut directives = pin
                .as_ref()
                .unwrap()
                .as_object()
                .cloned()
                .unwrap_or_default();
            let model = compile::conversation_model_pin(session);
            directives.extend(model.as_object().cloned().unwrap_or_default());
            if let Some(explicit) = unpinned_directives.as_ref().and_then(Value::as_object) {
                directives.extend(explicit.clone());
            }
            controller::log(
                "warn",
                "conversation_pin.model_kept",
                json!({"hostSessionId":host,"scopeRef":scope,"harness":directives.get("harness"),"model":directives.get("model")}),
            );
            request["selectionContext"] = json!({"summonDirectives":directives});
            // Exactly one second compile; its refusal propagates unchanged.
            compile::Compiled::prepare(request, operator).await
        }
        result => result,
    }
}

fn check_revival_plan(record: &Value, seed: &Value) -> Result<(), ApiError> {
    let execution = &record["admission"]["execution"];
    let spec = &execution["dispatchRequest"]["startRequest"]["spec"];
    if execution["hosting"]["terminalHost"] != "hrcpty"
        || spec["interaction"]["mode"] != "interactive"
    {
        return Err(ApiError::domain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_launch_target",
            "ASP did not resolve an interactive hrcpty launch",
            None,
        ));
    }
    let frozen = &spec["continuation"];
    let family = |value: &Value| {
        value["provider"]
            .as_str()
            .and_then(compile::provider_family)
    };
    let exact = if seed.is_null() {
        frozen.is_null()
    } else {
        family(frozen).is_some()
            && family(frozen) == family(seed)
            && frozen["key"] == seed["key"]
            && frozen["kind"] == seed["kind"]
    };
    if !exact {
        return Err(crate::server::revival::successor_changed());
    }
    Ok(())
}

async fn start_invocation(
    client: &JsonRpc,
    record: &Value,
    allocation: &Value,
    attempt: &mut StartAttempt,
) -> Result<Value> {
    use crate::server::turns::startup_timing;

    let execution = &record["admission"]["execution"];
    let mut params = json!({"startRequest":execution["dispatchRequest"]["startRequest"],"dispatchEnv":record["dispatch"]["dispatchEnv"],"lifecyclePolicy":record["dispatch"]["lifecyclePolicy"]});
    if let Some(lease) = allocation.get("lease") {
        params["runtime"] = json!({"terminalSurface":lease});
    }
    // resolveViewerPaneDispatch: a viewer pane hard-requires its lease, and the
    // renderer reads the SAME observer socket the broker launch carries.
    if record["hosting"]["presentation"] == "attachable"
        && let Some(observer) = allocation.get("observerSocketPath")
    {
        params["runtime"]["terminalSurfaceRequired"] = true.into();
        params["dispatchEnv"]["HARNESS_BROKER_OBSERVER_SOCKET"] = observer.clone();
    }
    attempt.start_sent = true;
    let rpc = startup_timing::phase("brokerInvocationStartMs");
    let started = client
        .request("invocation.start", params)
        .await
        .inspect_err(|error| {
            attempt.refusal = error.downcast_ref::<rpc::ErrorReply>().map(|e| e.0.clone());
            if let Some(code) = attempt.refusal.as_ref().and_then(|v| v["code"].as_i64()) {
                startup_timing::field("brokerRpcCode", code);
            }
            attempt.error = error.to_string();
        })?;
    drop(rpc);
    startup_timing::mark("brokerAcceptedMs");
    Ok(started)
}

pub async fn birth(server: &Shared, birth: Birth<'_>) -> Result<Value, ApiError> {
    birth_impl(server, birth, None, None).await
}

pub async fn birth_successor(
    server: &Shared,
    birth: Birth<'_>,
    successor: &SuccessorStart,
) -> Result<Value, ApiError> {
    birth_impl(server, birth, None, Some(successor)).await
}

/// Revival already holds the continuity gate and refuses an unrelated live
/// runtime. Pass its expected seed to the same preparation and hosting path.
pub async fn birth_revival(
    server: &Shared,
    birth: Birth<'_>,
    revival: Revival<'_>,
) -> Result<Value, ApiError> {
    birth_impl(server, birth, Some(revival), None).await
}

fn commit_start_graph(
    server: &Shared,
    birth: &Birth<'_>,
    record: &Value,
    hello: &Value,
    allocation: &Value,
) -> Result<(), ApiError> {
    let identity = &record["admission"]["identity"];
    let early_receipt = birth.early_steer.map(|early| {
        early.receipt(
            &birth.session,
            birth.run_id,
            identity["runtimeId"].as_str().unwrap_or(""),
            &Value::Null,
        )
    });
    let steer_admission = birth
        .early_steer
        .zip(early_receipt.as_ref())
        .map(|(early, receipt)| early.record(&server.started_at, receipt));
    server
        .write(|db| {
            db.start_broker_graph(
                record,
                &birth.session,
                hello,
                allocation,
                birth.origin,
                birth.prompt.encode_utf16().count(),
                steer_admission.as_ref(),
            )
        })
        .map_err(|error| {
            if error.to_string() == hrc_store::HOST_SESSION_RETIRED {
                retired_host(
                    birth.session["hostSessionId"].as_str().unwrap_or(""),
                    "archived",
                    None,
                )
            } else {
                ApiError::from(error)
            }
        })?;
    if !birth.prompt.is_empty() {
        server.write(|db| {
            crate::server::projection::turns::arm_first_turn(
                &db.sqlite,
                identity,
                &birth.session,
                if allocation.get("tuiWindow").is_some() {
                    "tmux"
                } else {
                    "headless"
                },
                birth.first_turn_timeout_ms,
            )
        });
    }
    server.ledger_committed();
    if let (Some(early), Some(receipt)) = (birth.early_steer, early_receipt) {
        early.publish(receipt);
    }
    Ok(())
}

async fn birth_impl(
    server: &Shared,
    birth: Birth<'_>,
    revival: Option<Revival<'_>>,
    successor: Option<&SuccessorStart>,
) -> Result<Value, ApiError> {
    // assertParticipantAddressNotSubstituted: delivery routes a participant
    // into its own runtime before any birth; this backstop is for any caller
    // that reaches a birth with one anyway.
    let scope = birth.session["scopeRef"].as_str().unwrap_or("");
    let registration = server.read()?.participant_registration_by_scope(scope)?;
    if let Some(registration) = registration {
        return Err(crate::server::turns::admission::unavailable(
            "participant address cannot be served by a substitute runtime",
            json!({"scopeRef":scope,"registrationId":registration["registration_id"],"reason":"participant_address_reserved"}),
        ));
    }
    use crate::server::turns::startup_timing;
    startup_timing::field("brokerPath", "birth");
    let prepare = startup_timing::phase("brokerPrepareMs");
    let (identity, record) = prepare_dispatch(server, &birth, revival, successor).await?;
    drop(prepare);
    if let Some(runtime) = identity["runtimeId"].as_str() {
        startup_timing::field("runtimeId", runtime);
    }
    let mut birth = birth;
    let mut attach = birth.attach.take();
    let host = string(&birth.session, "hostSessionId")?.to_owned();
    let run = (!birth.prompt.is_empty()).then_some(birth.run_id);
    let mut attempt = StartAttempt::default();
    let launched = async {
        let spawn = startup_timing::phase("brokerLaunchMs");
        let (client, events, hello, allocation) = launch(server, &record).await?;
        drop(spawn);
        attempt.client = Some(client.clone());
        super::response_format::preflight(&record, &hello, birth.response_format)?;
        commit_start_graph(server, &birth, &record, &hello, &allocation)?;
        attempt.graph_committed = true;
        let attach_pending = attach.is_some() && allocation.get("lease").is_some();
        // A tmux client attaches before invocation.start. An hrcpty supervisor
        // keeps the screen itself, and its attach descriptor exists only once
        // finish_broker_start records the leased-hrcpty hosting, so its gate
        // fires after the committed start, below.
        if allocation.get("hrcpty").is_none()
            && let Some(gate) = attach.take()
            && let Some(lease) = allocation.get("lease").cloned()
        {
            let _ = gate.ready.send(string(&identity, "runtimeId")?.to_owned());
            match tokio::time::timeout(ATTACHED_RESUME_TIMEOUT, gate.resume).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(reason))) => return Err(anyhow::anyhow!(reason).into()),
                Ok(Err(_)) => {
                    return Err(anyhow::anyhow!(
                        "attached run cancelled: {}",
                        gate.pending_start_id
                    )
                    .into());
                }
                Err(_) => {
                    return Err(anyhow::anyhow!(
                        "timed out waiting for attached launch resume: {}",
                        gate.pending_start_id
                    )
                    .into());
                }
            }
            wait_attached_client(&lease).await?;
        }
        let started = start_invocation(&client, &record, &allocation, &mut attempt).await?;
        Ok::<_, ApiError>((client, events, hello, allocation, started, attach_pending))
    }
    .await;
    let sub_door = birth.door.unwrap_or("invoke");
    let sub_class = crate::server::projection::submissions::class_for_door(sub_door);
    let sub_origin = birth.submission_origin.cloned().unwrap_or_else(|| {
        json!({
            "principalRef": birth.origin.and_then(|o| o["actor"].as_str()).unwrap_or("system:hrc"),
            "scopeRef": birth.session["scopeRef"].as_str().unwrap_or(""),
        })
    });
    let (client, events, hello, allocation, started, attach_pending) = match launched {
        Ok(launched) => launched,
        Err(error) => {
            return Err(failed_start(
                server,
                &record,
                &attempt,
                sub_door,
                sub_class,
                &sub_origin,
                error,
            )
            .await);
        }
    };
    let execution = &record["admission"]["execution"];
    // An argv-carried prompt has no initialInput: the broker names that turn
    // only when it observes it, after the binding (waitForLaunchCarriedSubmissionIdentity).
    let mut submission = execution["dispatchRequest"]["startRequest"]["initialInput"]["inputId"]
        .as_str()
        .map(str::to_owned);
    if let Some(Revival { key, .. }) = revival {
        verify_revival_start(
            server,
            key,
            &identity,
            &allocation,
            run.zip(submission.as_deref()),
        )
        .await?;
    }
    let snapshot = client
        .request(
            "invocation.snapshot",
            json!({"invocationId":identity["invocationId"]}),
        )
        .await?;
    let launch_execution = compile::launch_execution(&record);
    server.write(|db| {
        db.finish_broker_start(
            &record,
            &hello,
            &allocation,
            &started,
            &snapshot,
            submission.as_deref(),
            Some(sub_door),
            Some(sub_class),
            Some(&sub_origin),
            attach_pending,
            launch_execution.as_ref(),
        )
    })?;
    server.ledger_committed();
    let runtime_id = string(&identity, "runtimeId")?.to_owned();
    let invocation_id = string(&identity, "invocationId")?.to_owned();
    controller::bind(server, &runtime_id, &invocation_id, client.clone());
    if let Err(error) = controller::project_capture_state(server, &runtime_id, &snapshot["capture"])
    {
        controller::log(
            "warn",
            "broker initial capture snapshot unavailable",
            json!({"runtimeId":runtime_id,"invocationId":invocation_id,"error":error.to_string()}),
        );
    }
    controller::consume(server, &runtime_id, events, client);
    if let Some(socket) = allocation["hrcpty"]["socketPath"].as_str() {
        hrcpty::watch(server, &runtime_id, Path::new(socket));
    }
    // The invocation is already running, so an attach that never resumes
    // leaves the seat running unattached rather than failing the start.
    if let Some(gate) = attach.take() {
        let _ = gate.ready.send(runtime_id.clone());
        let resumed = tokio::time::timeout(ATTACHED_RESUME_TIMEOUT, gate.resume).await;
        if !matches!(resumed, Ok(Ok(Ok(())))) {
            controller::log(
                "warn",
                "hrcpty attached run not resumed; the seat runs unattached",
                json!({"runtimeId":runtime_id,"pendingStartId":gate.pending_start_id,"outcome":format!("{resumed:?}")}),
            );
        }
    }
    if let Some(run_id) = run
        && submission.is_none()
    {
        let _wait = startup_timing::phase("launchCarriedSubmissionMs");
        submission = Some(launch_carried_submission(server, run_id, &runtime_id).await?);
    }
    let from_seq = server
        .read()?
        .sqlite
        .query_row("SELECT COALESCE(MAX(hrc_seq),0) FROM hrc_events", [], |r| {
            r.get::<_, i64>(0)
        })
        .map_err(anyhow::Error::from)?;
    let selector = json!({"runId":identity["runId"],"runtimeId":identity["runtimeId"],"generation":identity["generation"]});
    let mut broker_selector = selector.clone();
    broker_selector["invocationId"] = identity["invocationId"].clone();
    let mut response = json!({"runId":identity["runId"],"hostSessionId":host,"generation":identity["generation"],"runtimeId":identity["runtimeId"],"transport":"headless","status":"accepted","supportsInFlightInput":false});
    if let Some(id) = submission {
        response["submissionId"] = id.into();
    }
    let rest = json!({"admission":"admitted","startIdentity":{"kind":"broker","invocationId":identity["invocationId"]},"observation":{"lifecycle":{"selector":selector,"fromSeq":from_seq},"broker":{"selector":broker_selector,"afterSeq":0}},"stage":"accepted","replayed":false,"executionFormat":"format1"});
    response
        .as_object_mut()
        .unwrap()
        .extend(rest.as_object().unwrap().clone());
    Ok(response)
}

/// Confirm the exact supervisor before recording a revival runtime as live.
async fn verify_revival_start(
    server: &Shared,
    key: &str,
    identity: &Value,
    allocation: &Value,
    submission: Option<(&str, &str)>,
) -> Result<(), ApiError> {
    if let Some((run_id, submission_id)) = submission {
        crate::server::revival::accepted(server, key, run_id, submission_id)?;
    }
    let supervisor = &allocation["hrcpty"];
    let socket = string(supervisor, "socketPath")?;
    let rt = crate::server::projection::db::runtime(
        &server.read()?.sqlite,
        string(identity, "runtimeId")?,
    )?
    .context("revival runtime missing after invocation.start")?;
    let status = super::lease::hrcpty_status(Path::new(socket), supervisor["pid"].as_i64()).await;
    if super::lease::hrcpty_dead_reason(&rt, status.as_ref()).is_some() {
        // The invocation accepted above may have delivered its prompt.
        return Err(ApiError::domain(
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime_unavailable",
            "revival supervisor did not confirm a live interactive runtime",
            None,
        ));
    }
    Ok(())
}

/// waitForLaunchCarriedSubmissionIdentity: the projected runs.broker_submission_id
/// of a run whose body rode the launch. 60 s covers the measured p99 of 6.5 s
/// to the launch turn's start; both identity-less endings are errors.
/// What one start attempt reached before it failed (dispatch.ts StartAttempt).
#[derive(Default)]
struct StartAttempt {
    client: Option<JsonRpc>,
    graph_committed: bool,
    start_sent: bool,
    refusal: Option<Value>,
    error: String,
}

fn start_refusal_not_written(refusal: &Value) -> bool {
    refusal["data"]["deliveryEvidence"].as_str()
        == Some(crate::server::turns::admission::NOT_WRITTEN)
}

/// Settle a failed start. A start proves `not_written` only if HRC never sent
/// `invocation.start` or the broker's error carries `data.deliveryEvidence:
/// "not_written"` (T-18577). Settling the failed start itself still runs on
/// any error reply from `invocation.start`.
#[allow(clippy::too_many_arguments)]
async fn failed_start(
    server: &Shared,
    record: &Value,
    attempt: &StartAttempt,
    door: &str,
    class: &str,
    origin: &Value,
    error: ApiError,
) -> ApiError {
    let proven_not_written = !attempt.start_sent
        || attempt
            .refusal
            .as_ref()
            .is_some_and(start_refusal_not_written);
    release_failed_start(
        server,
        record,
        attempt,
        door,
        class,
        origin,
        proven_not_written,
        &error,
    )
    .await;
    if proven_not_written {
        crate::server::turns::admission::not_written(error)
    } else {
        error
    }
}

/// releaseNeverStartedLease: a lease that never carried invocation.start
/// holds no native invocation and is HRC's to reclaim, released only while the
/// operation is still prepared or this attempt committed its start graph.
/// Once invocation.start was sent the outcome is recorded (markAspdStartOutcome);
/// an uncertain start keeps its lease. An error reply settles this attempt's
/// graph and reclaims its lease, but may have produced durable broker evidence.
#[allow(clippy::too_many_arguments)]
async fn release_failed_start(
    server: &Shared,
    record: &Value,
    attempt: &StartAttempt,
    door: &str,
    class: &str,
    origin: &Value,
    proven_not_written: bool,
    error: &ApiError,
) {
    let operation = record["operationId"].as_str().unwrap_or_default();
    if let Some(client) = &attempt.client {
        client.close();
    }
    if attempt.start_sent {
        let outcome = if attempt.refusal.is_some() {
            "rejected"
        } else {
            "uncertain"
        };
        let marked = server.write(|db| db.mark_start_outcome(operation, outcome, &attempt.error));
        if let Err(error) = marked {
            controller::log(
                "warn",
                "broker start outcome not recorded",
                json!({"operationId":operation,"error":error.to_string()}),
            );
        }
        if attempt.refusal.is_none() {
            if attempt.graph_committed {
                // Broker died or dropped connection during `invocation.start`:
                // keep the lease (uncertain) and settle the submission as `lost`.
                match settle_failed_start_submission(
                    server,
                    record,
                    door,
                    class,
                    origin,
                    false,
                    "broker-invocation-start",
                ) {
                    Ok(true) => server.ledger_committed(),
                    Ok(false) => {}
                    Err(e) => controller::log(
                        "warn",
                        "broker uncertain start submission settlement failed",
                        json!({"operationId":operation,"error":e.to_string()}),
                    ),
                }
            }
            return;
        }
        if attempt.graph_committed {
            match settle_refused_start(
                server,
                record,
                attempt.refusal.as_ref().unwrap(),
                door,
                class,
                origin,
                proven_not_written,
                error,
            ) {
                Ok(true) => server.ledger_committed(),
                Ok(false) => return,
                Err(error) => {
                    controller::log(
                        "error",
                        "broker start refusal settlement failed",
                        json!({"operationId":operation,"error":error.to_string()}),
                    );
                    return;
                }
            }
        }
    } else if attempt.graph_committed {
        // Failed after start graph committed but before `invocation.start` was
        // sent (e.g. attached resume cancelled): proven `not_written`.
        match settle_failed_start_submission(
            server,
            record,
            door,
            class,
            origin,
            true,
            "broker-start-before-invocation",
        ) {
            Ok(true) => server.ledger_committed(),
            Ok(false) => {}
            Err(e) => controller::log(
                "warn",
                "broker pre-invocation start submission settlement failed",
                json!({"operationId":operation,"error":e.to_string()}),
            ),
        }
    } else {
        let status = server.read().and_then(|db| db.operation_status(operation));
        if !matches!(status, Ok(Some(ref s)) if s == "prepared") {
            return;
        }
    }
    let paths = &record["hosting"]["paths"];
    // Hosting paths are frozen beneath our runtime root. Never tear down an
    // external endpoint if the stored preparation is inconsistent.
    if [
        "btmuxSocketPath",
        "hrcptySocketPath",
        "brokerIpcSocketPath",
        "observerSocketPath",
    ]
    .iter()
    .filter_map(|key| paths[*key].as_str())
    .any(|path| !Path::new(path).starts_with(&server.runtime))
    {
        controller::log(
            "warn",
            "broker failed-start teardown outside runtime root",
            json!({"operationId":operation}),
        );
        return;
    }
    if let Some(socket) = paths["btmuxSocketPath"].as_str()
        && let Err(error) = tmux(socket, &["kill-server"]).await
    {
        controller::log(
            "warn",
            "never-started broker lease release failed",
            json!({"runtimeId":record["runtimeId"],"error":error.to_string()}),
        );
    }
    if let Some(socket) = paths["hrcptySocketPath"].as_str()
        && let Err(error) = hrcpty::end_lease(Path::new(socket), None).await
    {
        controller::log(
            "warn",
            "never-started broker lease release failed",
            json!({"runtimeId":record["runtimeId"],"error":error.to_string()}),
        );
    }
    // Keep the ledger, index and diagnostics, including events committed
    // before a post-registration start failure. Only dead sockets are removed.
    for key in [
        "brokerIpcSocketPath",
        "hrcptySocketPath",
        "observerSocketPath",
    ] {
        if let Some(socket) = paths[key].as_str() {
            let _ = fs::remove_file(socket);
        }
    }
    controller::log(
        "info",
        "broker.lease.released_never_started",
        json!({"runtimeId":record["runtimeId"],"operationId":operation,"startSent":attempt.start_sent}),
    );
}

fn start_submission_id(record: &Value) -> Option<String> {
    record["admission"]["execution"]["dispatchRequest"]["startRequest"]["initialInput"]["inputId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            record["admission"]["identity"]["initialInputId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

fn settle_failed_start_submission(
    server: &Shared,
    record: &Value,
    door: &str,
    class: &str,
    origin: &Value,
    proven_not_written: bool,
    phase: &str,
) -> Result<bool> {
    use crate::server::projection::{db, submissions};
    let id = &record["admission"]["identity"];
    let Some(run) = id["runId"].as_str() else {
        return Ok(false);
    };
    let runtime = string(id, "runtimeId")?;
    let invocation = string(id, "invocationId")?;
    server.write(|store| {
        let tx = store.sqlite.unchecked_transaction()?;
        let sub = start_submission_id(record)
            .or_else(|| {
                tx.query_row(
                    "SELECT submission_id FROM steer_admissions WHERE run_id = ?",
                    [run],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            })
            .unwrap_or_else(|| run.to_owned());
        let Some(rt) = db::runtime(&tx, runtime)? else {
            return Ok(false);
        };
        let now = hrc_store::timestamp();
        let disposition = if proven_not_written {
            "submission.rejected"
        } else {
            "submission.lost"
        };
        let settled = submissions::settle(
            &tx,
            &submissions::Settle {
                submission_id: &sub,
                disposition,
                reason: Some(phase),
                author: "hrc",
                at: &now,
                now: &now,
                only_if_open: true,
                proven_not_written,
                runtime_id: Some(runtime),
                invocation_id: Some(invocation),
                run_id: Some(run),
                landed_run_id: None,
                turn_id: None,
                door: Some(door),
                admission_class: Some(class),
                origin: Some(origin),
                envelope_id: origin["envelopeId"].as_str(),
                admitted_at: Some(&now),
                session_ctx: Some(submissions::SessionCtx {
                    host_session_id: &rt.host_session_id,
                    scope_ref: &rt.scope_ref,
                    lane_ref: &rt.lane_ref,
                    generation: rt.generation,
                }),
            },
        )?;
        tx.commit()?;
        Ok(settled)
    })
}

/// A positive start refusal owns only the exact graph this birth committed.
/// No controller consumer was installed; buffered events cannot race this
/// transaction. Keep their ledger and frozen reader identity for retained
/// recovery, which cannot reopen this run's terminal.
#[allow(clippy::too_many_arguments)]
fn settle_refused_start(
    server: &Shared,
    record: &Value,
    refusal: &Value,
    door: &str,
    class: &str,
    origin: &Value,
    proven_not_written: bool,
    error: &ApiError,
) -> Result<bool> {
    use crate::server::projection::{db, events, submissions, turns};
    use rusqlite::params;
    let id = &record["admission"]["identity"];
    let runtime = string(id, "runtimeId")?;
    let operation = string(id, "operationId")?;
    let invocation = string(id, "invocationId")?;
    server.write(|store| {
        let tx = store.sqlite.unchecked_transaction()?;
        let Some(rt) = db::runtime(&tx, runtime)? else {
            return Ok(false);
        };
        let Some(inv) = db::invocation(&tx, invocation)? else {
            return Ok(false);
        };
        if rt.status != "starting"
            || rt.controller_kind.as_deref() != Some("harness-broker")
            || controller::external_lifecycle(&rt)
            || rt.active_operation_id.as_deref() != Some(operation)
            || rt.active_invocation_id.as_deref() != Some(invocation)
            || rt.active_run_id.as_deref() != id["runId"].as_str()
            || inv.runtime_id != runtime
            || inv.operation_id != operation
            || inv.invocation_state != "starting"
            || store.operation_status(operation)?.as_deref() != Some("starting")
        {
            return Ok(false);
        }
        let now = hrc_store::timestamp();
        let reason = "broker_start_refused";
        let code = if error.code == "internal_error" {
            "broker_start_failed"
        } else {
            error.code
        };
        let message = refusal["message"].as_str().unwrap_or(&error.message);
        let ev = events::Ev {
            ts: now.clone(),
            host_session_id: rt.host_session_id.clone(),
            scope_ref: rt.scope_ref.clone(),
            lane_ref: rt.lane_ref.clone(),
            generation: rt.generation,
            runtime_id: Some(runtime.into()),
            run_id: id["runId"].as_str().map(str::to_owned),
            transport: Some(rt.transport.clone()),
            error_code: Some(code.into()),
            ..Default::default()
        };
        let payload = json!({"reason":reason,"operationId":operation,"invocationId":invocation,"error":{"code":code,"message":message,"brokerRpcCode":refusal["code"]}});
        if let Some(run) = id["runId"].as_str() {
            let changed = tx.execute("UPDATE runs SET status='failed',completed_at=?,updated_at=?,error_code=?,error_message=? WHERE run_id=? AND runtime_id=? AND operation_id=? AND invocation_id=? AND status='accepted' AND completed_at IS NULL", params![now,now,code,message,run,runtime,operation,invocation])?;
            if changed > 0 {
                events::append(&tx, "turn.failed", &ev, &payload)?;
            }
            let sub = start_submission_id(record)
                .or_else(|| {
                    tx.query_row(
                        "SELECT submission_id FROM steer_admissions WHERE run_id = ?",
                        [run],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                })
                .unwrap_or_else(|| run.to_owned());
            submissions::settle(
                &tx,
                &submissions::Settle {
                    submission_id: &sub,
                    disposition: if proven_not_written {
                        "submission.rejected"
                    } else {
                        "submission.lost"
                    },
                    reason: Some("broker-invocation-start"),
                    author: "hrc",
                    at: &now,
                    now: &now,
                    only_if_open: true,
                    proven_not_written,
                    runtime_id: Some(runtime),
                    invocation_id: Some(invocation),
                    run_id: Some(run),
                    landed_run_id: None,
                    turn_id: None,
                    door: Some(door),
                    admission_class: Some(class),
                    origin: Some(origin),
                    envelope_id: origin["envelopeId"].as_str(),
                    admitted_at: Some(&now),
                    session_ctx: Some(submissions::SessionCtx {
                        host_session_id: &rt.host_session_id,
                        scope_ref: &rt.scope_ref,
                        lane_ref: &rt.lane_ref,
                        generation: rt.generation,
                    }),
                },
            )?;
        }
        tx.execute("UPDATE broker_invocations SET invocation_state='disposed',lifecycle_terminal_reason=?,updated_at=? WHERE invocation_id=?",params![reason,now,invocation])?;
        tx.execute("UPDATE runtime_operations SET status='failed',completed_at=?,updated_at=?,error_code=?,error_message=? WHERE operation_id=?",params![now,now,code,message,operation])?;
        let mut state = rt.state_object();
        state["status"] = "terminated".into();
        state["terminalReason"] = reason.into();
        state["updatedAt"] = now.clone().into();
        state["startRefusal"] = payload.clone();
        state["executionRelease"] = record["executionRelease"].clone();
        state["executionRelease"]["source"] = "aspd".into();
        state["executionRelease"]["worker"]["executable"] = record["hosting"]["executable"].clone();
        state["broker"] = json!({"eventLedgerPath":record["hosting"]["paths"]["eventLedgerPath"]});
        tx.execute("UPDATE runtimes SET status='terminated',status_changed_at=?,updated_at=?,lifecycle_terminal_reason=?,active_run_id=NULL,active_operation_id=NULL,active_invocation_id=NULL,runtime_state_json=? WHERE runtime_id=?",params![now,now,reason,state.to_string(),runtime])?;
        turns::disarm_first_turn(&tx, runtime, rt.generation, reason, &now);
        events::append(&tx, "runtime.terminated", &ev, &payload)?;
        tx.commit()?;
        Ok(true)
    })
}

async fn launch_carried_submission(
    server: &Shared,
    run_id: &str,
    runtime_id: &str,
) -> Result<String, ApiError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let row = {
            let db = server.read()?;
            crate::server::projection::db::run(&db.sqlite, run_id)?
        };
        if let Some(row) = row {
            if let Some(id) = row.broker_submission_id {
                return Ok(id);
            }
            if !matches!(row.status.as_str(), "accepted" | "started" | "running") {
                let message: Option<String> = server
                    .read()?
                    .sqlite
                    .query_row(
                        "SELECT error_message FROM runs WHERE run_id=?",
                        [run_id],
                        |r| r.get(0),
                    )
                    .map_err(anyhow::Error::from)?;
                return Err(ApiError::domain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "runtime_unavailable",
                    "launch-carried run ended without broker submission identity",
                    Some(
                        json!({"runtimeId":runtime_id,"runId":run_id,"status":row.status,"errorCode":row.error_code,"errorMessage":message}),
                    ),
                ));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ApiError::domain(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime_unavailable",
                "launch-carried submission identity timed out",
                Some(json!({"runtimeId":runtime_id,"runId":run_id,"waitMs":60000})),
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn preparation(
    compiled: &compile::Compiled,
    intent: &Value,
    runtime_root: &Path,
    idempotency: Option<&Value>,
) -> Result<Value> {
    let identity = &compiled.request["identity"];
    let execution = &compiled.response["plan"]["execution"];
    let runtime = string(identity, "runtimeId")?;
    let driver = string(execution, "driver")?;
    let leaf = &compile::digest(format!("{driver}:{runtime}").as_bytes())[..12];
    let ipc = runtime_root.join("bipc").join(leaf);
    let sanitize = |v: &str, n: usize| {
        v.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(n)
            .collect::<String>()
    };
    let tmux = runtime_root.join("btmux").join(format!(
        "{}-{}.sock",
        sanitize(driver, 12),
        sanitize(runtime, 32)
    ));
    let socket = ipc.join("b.sock");
    #[cfg(windows)]
    hrc_platform::check_socket_path(&ipc.join("hooks").join("claude-hooks.0000000000000000.sock"))?;
    #[cfg(unix)]
    ensure!(
        socket.as_os_str().len() < 104 && tmux.as_os_str().len() < 104,
        "broker socket path too long"
    );
    let presentation = if execution["presentationSurface"]["transport"] == "websocket-unix" {
        "attachable"
    } else if execution["hosting"]["terminalRequired"] == true {
        "terminal"
    } else {
        "none"
    };
    let mut paths = json!({"brokerIpcSocketPath":socket,"ipcDir":ipc,"btmuxSocketPath":tmux,"sessionName":format!("hrc-{driver}-{runtime}"),"attachTokenPath":ipc.join("attach.token"),"eventLedgerPath":ipc.join("events.ndjson"),"brokerStderrPath":ipc.join("broker.err")});
    // T-12046 §5 step 2: an hrcpty seat's supervisor socket replaces the btmux one.
    if execution["hosting"]["terminalHost"] == "hrcpty" {
        let map = paths.as_object_mut().unwrap();
        map.shift_remove("btmuxSocketPath");
        map.shift_remove("sessionName");
        paths["hrcptySocketPath"] = json!(ipc.join("hrcpty.sock"));
        paths["hrcptyPidPath"] = json!(ipc.join("hrcpty.pid"));
    }
    // describeAspdHostingPaths: a viewer serves ONE observer socket beside b.sock.
    // An hrcpty viewer attaches to its supervisor instead (T-12162 §7: the
    // observer-renderer variant is not ported), so its broker argv matches a
    // claude-hrcpty broker's.
    if presentation == "attachable" && paths.get("hrcptySocketPath").is_none() {
        paths["observerSocketPath"] = json!(ipc.join("observer.sock"));
    }
    let mut argv = compiled.response["executionRelease"]["worker"]["argvPrefix"]
        .as_array()
        .context("worker argv")?
        .clone();
    for (flag, value) in [
        ("--socket", paths["brokerIpcSocketPath"].clone()),
        ("--event-ledger", paths["eventLedgerPath"].clone()),
        ("--runtime-id", identity["runtimeId"].clone()),
        ("--host-session-id", identity["hostSessionId"].clone()),
        ("--generation", json!(identity["generation"].to_string())),
        ("--attach-token-file", paths["attachTokenPath"].clone()),
        (
            "--experimental-observer-socket",
            paths["observerSocketPath"].clone(),
        ),
    ] {
        if !value.is_null() {
            argv.push(flag.into());
            argv.push(value);
        }
    }
    let policy_driver = format!("policy-route-headless-broker:{driver}");
    let mut policy = json!({"schemaVersion":"harness-broker.lifecycle-policy/v1","policyId":policy_driver,"retention":{"mode":"keep-alive"},"harnessRecovery":{"mode":"none"},"turnRetry":{"mode":"none"}});
    policy["policyHash"] = compile::digest(compile::canonical(&policy).as_bytes()).into();
    // HRC's own map is the base; aspd's dispatchRequest.dispatchEnv only echoed it.
    let dispatch_env = compose_dispatch_env(
        compiled.request["placement"]["dispatchEnv"].clone(),
        identity,
        &execution["dispatchRequest"]["startRequest"]["spec"]["process"]["lockedEnv"],
    );
    let mut route = json!({"route":"broker","selectedBy":"producer-selected-execution","headlessRoute":"durable-leased","brokerTransport":"unix-jsonrpc-ndjson","hostingPresentation":presentation,"preparation":"aspd","aspdEndpoint":compiled.service["endpoint"],"aspdRelease":compiled.service["release"],"executionReleaseId":compiled.response["executionRelease"]["releaseId"]});
    if execution["dispatchRequest"]["startRequest"]["spec"]["launch"]
        .get("initialPrompt")
        .is_some()
    {
        route["launchCarriedPrompt"] = json!({"mode":"append-to-priming"});
    }
    if let Some(home) =
        execution["dispatchRequest"]["startRequest"]["spec"]["process"]["lockedEnv"].get("ASP_HOME")
    {
        route["aspHome"] = home.clone();
    }
    let mut plan = compiled.response["plan"].clone();
    plan.as_object_mut().unwrap().retain(|k, _| {
        [
            "schemaVersion",
            "planHash",
            "compileId",
            "createdAt",
            "diagnostics",
            "selection",
        ]
        .contains(&k.as_str())
    });
    let mut record = json!({"schemaVersion":"hrc-aspd-preparation/v1","route":"producer-selected-execution","preparedAt":hrc_store::timestamp(),"hostSessionId":identity["hostSessionId"],"generation":identity["generation"],"runtimeId":identity["runtimeId"],"runId":identity["runId"],"operationId":identity["operationId"],"aspd":compiled.service,"response":compiled.response,"executionRelease":compiled.response["executionRelease"],"admission":{"plan":plan,"execution":execution,"hrcPolicy":{},"identity":identity,"executionFormat":"format1","specHash":compile::digest(compile::canonical(&compile::neutral_spec(&execution["dispatchRequest"]["startRequest"]["spec"])).as_bytes())},"hosting":{"driverKind":driver,"presentation":presentation,"executable":compiled.executable,"argv":argv,"paths":paths},"dispatch":{"dispatchEnv":dispatch_env,"lifecyclePolicy":policy,"routeDecision":route},"intent":intent});
    if let Some(key) = idempotency {
        record["dispatchIdempotencyKey"] = key.clone();
    }
    Ok(record)
}

pub(super) fn seat_command(program: impl AsRef<OsStr>, scope: &str) -> Command {
    if !super::lifecycle::actuation::systemd_managed() {
        return Command::new(program);
    }
    // Detaching with setsid leaves descendants in the service cgroup. Put
    // the seat in its own scope before it can start the supervisor or broker.
    let mut command = Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--unit={scope}"))
        .arg("--")
        .arg(program);
    command
}

async fn tmux(socket: &str, args: &[&str]) -> Result<String> {
    let mut command = if args.first() == Some(&"new-session") {
        seat_command(
            "tmux",
            &format!("hrc-tmux-{}", compile::digest(socket.as_bytes())),
        )
    } else {
        Command::new("tmux")
    };
    let output = command
        .args(["-S", socket])
        .args(args)
        .env("PRAESIDIUM_CALLER", "rusthrc")
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "tmux {}: {}",
        args.first().unwrap_or(&""),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}
async fn window(socket: &str, session: &str, name: &str, command: Option<&str>) -> Result<Value> {
    let mut args = if name == "broker" {
        vec!["new-session", "-d", "-s", session, "-n", name]
    } else {
        vec!["new-window", "-d", "-t", session, "-n", name]
    };
    args.extend(["-P", "-F", "#{session_id}\t#{window_id}\t#{pane_id}"]);
    if let Some(cmd) = command {
        args.push(cmd);
    }
    let raw = tmux(socket, &args).await?;
    let ids = raw.split('\t').collect::<Vec<_>>();
    ensure!(ids.len() == 3, "tmux window identity missing");
    Ok(
        json!({"socketPath":socket,"sessionName":session,"windowName":name,"sessionId":ids[0],"windowId":ids[1],"paneId":ids[2]}),
    )
}
pub(super) async fn hello(client: &JsonRpc, release: &Value) -> Result<Value> {
    let hello = client.request("broker.hello",json!({"clientInfo":{"name":"hrc-server"},"protocolVersions":["harness-broker/0.2"],"capabilities":{"permissionRequests":true}})).await?;
    ensure!(
        hello["protocolVersion"] == release["worker"]["protocol"],
        "worker_protocol_mismatch"
    );
    for key in ["releaseId", "sourceCommit", "builtAt"] {
        ensure!(
            hello["release"][key] == release[key],
            "worker_release_mismatch: {key}"
        );
    }
    Ok(hello)
}
async fn launch(
    server: &Shared,
    record: &Value,
) -> Result<(
    JsonRpc,
    tokio::sync::mpsc::UnboundedReceiver<Value>,
    Value,
    Value,
)> {
    let release = &record["executionRelease"];
    let executable =
        compile::validate_release(release, &record["admission"]["execution"]["driver"])?;
    ensure!(
        executable == Path::new(string(&record["hosting"], "executable")?),
        "launch_description_mismatch"
    );
    let paths = &record["hosting"]["paths"];
    let ipc = PathBuf::from(string(paths, "ipcDir")?);
    fs::create_dir_all(&ipc)?;
    #[cfg(unix)]
    fs::set_permissions(&ipc, hrc_platform::permissions(0o700))?;
    let hrcpty_socket = paths["hrcptySocketPath"].as_str();
    if hrcpty_socket.is_none() {
        fs::create_dir_all(
            Path::new(string(paths, "btmuxSocketPath")?)
                .parent()
                .unwrap(),
        )?;
    }
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    fs::write(string(paths, "attachTokenPath")?, token)?;
    #[cfg(unix)]
    fs::set_permissions(
        string(paths, "attachTokenPath")?,
        hrc_platform::permissions(0o600),
    )?;
    let mut argv = vec![executable.to_string_lossy().into_owned()];
    argv.extend(
        record["hosting"]["argv"]
            .as_array()
            .context("hosting argv")?
            .iter()
            .map(|v| v.as_str().unwrap().to_owned()),
    );
    if let Some(socket) = hrcpty_socket {
        let allocation = allocate_hrcpty(server, record, Path::new(socket), &argv).await?;
        let (client, events, hello) = connect(server, paths, release).await?;
        return Ok((client, events, hello, allocation));
    }
    let command = format!(
        "exec {} 2>{}",
        argv.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" "),
        // Bun leaves the redirect target unquoted (substrate-allocator.ts).
        string(paths, "brokerStderrPath")?
    );
    let socket = string(paths, "btmuxSocketPath")?;
    let session = string(paths, "sessionName")?;
    let broker_window = window(socket, session, "broker", Some(&command)).await?;
    // Each seat owns its tmux server, so -g scopes to this seat. Passthrough and
    // focus events let a harness draw Kitty graphics through tmux (T-12028).
    // A terminal's graphics reply ends in ESC \, which tmux reads as the key
    // M-\; an operator ~/.tmux.conf binding it (Lance's splits the window) then
    // fires on every image redraw, so the seat drops that root binding.
    for args in [
        &["set-option", "-g", "remain-on-exit", "on"][..],
        &["set-option", "-g", "allow-passthrough", "on"],
        &["set-option", "-s", "focus-events", "on"],
        &["unbind-key", "-T", "root", "M-\\"],
    ] {
        tmux(socket, args).await?;
    }
    let mut allocation = json!({"brokerWindow":broker_window,"allocatedAt":hrc_store::timestamp(),"brokerCommand":command});
    // allocateBrokerSubstrate: terminal and the tmux-tui viewer (attachable +
    // terminalRequired) lease a tui pane; the observer viewer (attachable,
    // headless) leases an observer pane. Never the broker pane.
    let presentation = &record["hosting"]["presentation"];
    let terminal_required = record["admission"]["execution"]["hosting"]["terminalRequired"] == true;
    let viewer =
        if presentation == "terminal" || (presentation == "attachable" && terminal_required) {
            Some("tui")
        } else if presentation == "attachable" {
            Some("observer")
        } else {
            None
        };
    if let Some(name) = viewer {
        let pane = window(socket, session, name, None).await?;
        let mut lease = pane.clone();
        lease["kind"] = "tmux-pane".into();
        lease["ownership"] = "hrc".into();
        lease["allowedOps"] = if presentation == "terminal" {
            json!({"inspect":true,"sendInput":true,"sendInterrupt":true,"capture":true,"resize":true})
        } else {
            json!({"inspect":true,"sendInput":true,"sendInterrupt":true,"capture":true,"resize":false})
        };
        allocation[if name == "tui" {
            "tuiWindow"
        } else {
            "observerWindow"
        }] = pane;
        allocation["lease"] = lease;
    }
    if let Some(observer) = paths.get("observerSocketPath") {
        allocation["observerSocketPath"] = observer.clone();
    }
    let pid = tmux(
        socket,
        &[
            "display-message",
            "-p",
            "-t",
            string(&broker_window, "paneId")?,
            "#{pane_pid}",
        ],
    )
    .await?
    .parse::<i64>()?;
    allocation["brokerPid"] = pid.into();
    let (client, events, hello) = connect(server, paths, release).await?;
    Ok((client, events, hello, allocation))
}
/// T-12046 §5 steps 2-3: `hrc-pty serve` owns the broker (and later Claude);
/// the broker's lease is the supervisor's ops socket. No tmux call.
async fn allocate_hrcpty(
    server: &Shared,
    record: &Value,
    socket: &Path,
    argv: &[String],
) -> Result<Value> {
    let paths = &record["hosting"]["paths"];
    let runtime_id = string(&record["admission"]["identity"], "runtimeId")?;
    let pid = hrcpty::serve(
        &server.runtime,
        socket,
        argv,
        string(paths, "brokerStderrPath")?,
        runtime_id,
    )
    .await?;
    let status = hrcpty::Ops::connect(socket)
        .await?
        .call("status", json!({}))
        .await?;
    let resize = record["hosting"]["presentation"] == "terminal";
    Ok(json!({
        "allocatedAt":hrc_store::timestamp(),
        "brokerCommand":argv.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" "),
        "brokerPid":status["broker"]["pid"],
        "hrcpty":{"socketPath":socket,"pid":pid,"attachCommand":hrcpty::attach_command(&socket.to_string_lossy())},
        "lease":hrcpty::lease(socket, resize),
    }))
}
async fn connect(
    server: &Shared,
    paths: &Value,
    release: &Value,
) -> Result<(JsonRpc, tokio::sync::mpsc::UnboundedReceiver<Value>, Value)> {
    let ipc_socket = Path::new(string(paths, "brokerIpcSocketPath")?);
    let mut connection = None;
    for _ in 0..200 {
        if let Ok(client) = JsonRpc::connect_broker(
            ipc_socket,
            Duration::from_secs(120),
            controller::permission_handler(Arc::downgrade(server)),
        )
        .await
        {
            connection = Some(client);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (client, events) = connection.context("broker did not listen")?;
    let hello = hello(&client, release).await?;
    Ok((client, events, hello))
}

#[cfg(test)]
mod seat_gate_tests {
    //! T-12418: one restartme birthed three runtimes. A start decided on a
    //! host a rotation was retiring (fault 1), and two starts on the new host
    //! each missed the other's in-flight birth (fault 2). The start decision
    //! and the rotation now share one gate per continuity.
    use super::*;
    use crate::server::turns::admission::tests::server;
    use rusqlite::params;

    const SCOPE: &str = "agent:test:project:fixture:task:t12418";

    fn seat(server: &Shared) -> Value {
        server
            .write(|db| db.create_session(SCOPE, "main"))
            .unwrap()
            .0
    }
    fn rotation() -> crate::server::context::Rotation {
        crate::server::context::Rotation {
            relaunch: false,
            drop_continuation: true,
            runtime_intent: None,
            reason: Some("self-restart".into()),
            claim: None,
            forwarded: None,
        }
    }
    fn intent() -> Value {
        json!({"placement":{"agentRoot":"/nowhere","projectRoot":"/nowhere","cwd":"/nowhere","runMode":"task","bundle":{"kind":"agent-project","agentName":"test","projectRoot":"/nowhere"},"dryRun":false},"harness":{"provider":"anthropic","interactive":true}})
    }
    fn assert_retired(error: ApiError, host: &str) {
        assert_eq!(error.code, "stale_context", "{}", error.message);
        let detail = error.detail.expect("detail");
        assert_eq!(detail["reason"], "host_session_retired");
        assert_eq!(detail["expectedHostSessionId"], host);
    }

    /// Fault 1: a rotation waits for a start already deciding on the seat,
    /// and every start after it is refused on the retired host.
    #[tokio::test]
    async fn rotation_waits_for_the_gate_and_retires_the_host_for_later_starts() {
        let (_scratch, server) = server("off", false).unwrap();
        let old = seat(&server);
        let host = old["hostSessionId"].as_str().unwrap().to_owned();
        let held = session_gate(&server, &old).await;
        let rotating = {
            let (server, old) = (server.clone(), old.clone());
            tokio::spawn(
                async move { crate::server::context::rotate(&server, &old, rotation()).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !rotating.is_finished(),
            "rotation must wait for the in-flight start decision"
        );
        require_active_host(&server, &old)
            .expect("the host is live while the start holds the gate");
        drop(held);
        let next = rotating.await.unwrap().unwrap();
        assert_retired(require_active_host(&server, &old).unwrap_err(), &host);
        let next = crate::server::context::session(&server, &next).unwrap();
        require_active_host(&server, &next).expect("the successor host is live");
        // The attached/start door (red-fault1's door) refuses before any compile.
        let error = crate::server::attached::start(&server, old, intent(), None)
            .await
            .unwrap_err();
        assert_retired(error, &host);
        let on_retired: i64 = server
            .read()
            .unwrap()
            .sqlite
            .query_row(
                "SELECT count(*) FROM runtimes WHERE host_session_id=?",
                [&host],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(on_retired, 0);
    }

    /// Fault 2: a second start waits for the sibling birth on the same host and
    /// then selects the runtime it produced instead of birthing again.
    #[tokio::test]
    async fn a_concurrent_start_reuses_the_sibling_birth_instead_of_birthing() {
        let (_scratch, server) = server("off", false).unwrap();
        let session = seat(&server);
        let host = session["hostSessionId"].as_str().unwrap().to_owned();
        let sibling = session_gate(&server, &session).await;
        let second = {
            let (server, session) = (server.clone(), session.clone());
            tokio::spawn(async move {
                crate::server::attached::start(&server, session, intent(), None).await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !second.is_finished(),
            "the second start must wait for the sibling birth"
        );
        // The sibling's birth lands its runtime, then releases the gate.
        server.write(|db| db.sqlite.execute("INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,created_at,updated_at) VALUES('rt-sibling',?,?,'main',1,'headless','ready',1,'harness-broker','now','now')", params![host, SCOPE])).unwrap();
        drop(sibling);
        let started = second.await.unwrap().unwrap();
        assert_eq!(started["runtimeId"], "rt-sibling");
        let live: i64 = server
            .read()
            .unwrap()
            .sqlite
            .query_row(
                "SELECT count(*) FROM runtimes WHERE host_session_id=?",
                [&host],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 1, "exactly one runtime for the seat");
    }

    /// Gates are per continuity: another seat's start is never held up.
    #[tokio::test]
    async fn gates_are_per_continuity() {
        let (_scratch, server) = server("off", false).unwrap();
        let _held = seat_gate(&server, SCOPE, "main").await;
        tokio::time::timeout(
            Duration::from_millis(200),
            seat_gate(&server, "agent:test:project:fixture:task:other", "main"),
        )
        .await
        .expect("another continuity's gate is free");
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                seat_gate(&server, SCOPE, "lane:main")
            )
            .await
            .is_err(),
            "the same continuity under either lane spelling is one gate"
        );
    }

    #[test]
    fn start_refusal_proof_requires_broker_not_written_evidence() {
        assert!(start_refusal_not_written(
            &json!({"code":-32000,"message":"x","data":{"deliveryEvidence":"not_written"}})
        ));
        assert!(!start_refusal_not_written(
            &json!({"code":-32000,"message":"x","data":{"deliveryEvidence":"possibly_written"}})
        ));
        assert!(!start_refusal_not_written(
            &json!({"code":-32000,"message":"x","data":{}})
        ));
        assert!(!start_refusal_not_written(
            &json!({"code":-32000,"message":"x"})
        ));
    }
}
