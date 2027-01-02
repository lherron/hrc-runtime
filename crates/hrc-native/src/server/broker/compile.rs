//! ASP v2 compilation and admission. This module never launches a process.
use super::{ApiError, aspc::AspSession};
use anyhow::{Context, Result, ensure};
use axum::http::StatusCode;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};
use uuid::Uuid;

/// RuntimeIdentityAllocation in Bun's key order; a first user turn carries the
/// admission-time run id.
pub fn allocate(session: &Value, run_id: Option<&str>) -> Value {
    let id = |prefix: &str| format!("{prefix}-{}", Uuid::new_v4());
    let mut identity = json!({"requestId":id("req"),"operationId":id("op"),"hostSessionId":session["hostSessionId"],"generation":session["generation"],"runtimeId":id("rt"),"invocationId":id("inv"),"traceId":id("trace")});
    if let Some(run) = run_id {
        identity["initialInputId"] = id("input").into();
        identity["runId"] = run.into();
    }
    identity
}

/// A saved conversation a harness can continue: a known provider and a non-empty key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsableConversation<'a> {
    pub provider: &'a str,
    pub family: &'static str,
    pub kind: &'a str,
    pub key: &'a str,
}

/// The one check for whether a session's stored continuation JSON holds a
/// usable saved conversation (T-18575 §2.1–2.2).
pub fn usable_conversation(continuation: &Value) -> Option<UsableConversation<'_>> {
    let provider = continuation["provider"].as_str()?;
    let family = provider_family(provider)?;
    let key = continuation["key"].as_str().filter(|key| !key.is_empty())?;
    let kind = continuation["kind"].as_str().unwrap_or_default();
    Some(UsableConversation {
        provider,
        family,
        kind,
        key,
    })
}

/// The interactive harness that continues a pruned session's saved conversation,
/// chosen from its provider when no runtime row remains.
pub fn provider_harness(conversation: UsableConversation<'_>) -> Option<&'static str> {
    match conversation.family {
        "anthropic" => Some("claude-hrcpty"),
        "openai" => Some("codex-hrcpty"),
        "google" => Some("antigravity-hrcpty"),
        "meta" => Some("muse-hrcpty"),
        _ => None,
    }
}

/// The session's automatic continuation as a runtime-continuation/v1 ref
/// (session-continuation-reuse.ts + broker-decisions-harness.ts).
pub fn continuation_ref(session: &Value, reuse_disabled: bool) -> Option<Value> {
    if reuse_disabled {
        return None;
    }
    let c = &session["continuation"];
    let usable = usable_conversation(c)?;
    let mut broker = json!({"provider": usable.provider});
    if let Some(kind) = c.get("kind") {
        broker["kind"] = kind.clone();
    }
    broker["continuationId"] = usable.key.into();
    broker["key"] = usable.key.into();
    Some(
        json!({"schemaVersion":"runtime-continuation/v1","hrc":{"provider":usable.family,"continuationId":usable.key,"key":usable.key},"broker":broker,"source":"harness-broker","observedAt":hrc_store::timestamp()}),
    )
}

/// The continuation provider family, in continuation_ref's vocabulary.
pub(super) fn provider_family(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some("anthropic"),
        "openai" | "codex" | "openai-codex" => Some("openai"),
        "meta" | "muse" => Some("meta"),
        "google" => Some("google"),
        _ => None,
    }
}

/// The selection keys a carried conversation pins (T-12419): the harness and
/// its provider. The model and effort follow the profile (T-14984): a seat
/// that last ran fable resumes on the profile's opus.
const PINNED: [&str; 2] = ["harness", "model_provider"];

/// What a pin adds when ASP refuses the profile's model under the pinned
/// harness (`profile_model_refused`): the model and effort that ran with it.
/// That is the T-12419 drift case, a codex thread under a profile now naming
/// claude-hrcpty and opus.
const PINNED_MODEL: [&str; 2] = ["model", "reasoning_effort"];

pub fn staged_selection(intent: &Value) -> Option<Value> {
    let applied = &intent["provision"];
    applied["harness"].as_str()?;
    applied["model"].as_str()?;
    Some(applied_keys(
        applied,
        &["harness", "model_provider", "model", "reasoning_effort"],
    ))
}

/// T-12419: a birth that carries a continuation resumes a conversation that
/// one harness produced. ASP resolves the harness from the CURRENT profile
/// unless the request says otherwise, so a profile edit mid-conversation
/// relaunched a Codex thread under claude-code. Pin the session's applied
/// provision harness as summon directives. An explicit caller harness
/// (selection or directive) wins, and `continuation_gate` judges it.
/// Returns the directives to merge, or None when there is nothing to pin.
pub fn conversation_pin(intent: &Value, session: &Value) -> Option<Value> {
    let names_harness = |v: &Value| v.get("harness").is_some_and(|h| !h.is_null());
    if names_harness(&intent["selection"]) || names_harness(&intent["summonDirectives"]) {
        return None;
    }
    let applied = &session["lastAppliedIntentJson"]["provision"];
    applied["harness"].as_str()?;
    Some(applied_keys(applied, &PINNED))
}

/// The pin's model and effort, for the one retry `profile_model_refused`
/// permits.
pub fn conversation_model_pin(session: &Value) -> Value {
    applied_keys(
        &session["lastAppliedIntentJson"]["provision"],
        &PINNED_MODEL,
    )
}

fn applied_keys(applied: &Value, keys: &[&str]) -> Value {
    let mut pin = json!({});
    for key in keys {
        if let Some(value) = applied.get(*key).filter(|v| v.is_string()) {
            pin[*key] = value.clone();
        }
    }
    pin
}

/// ASP refused the profile's model under the pinned harness. Only this
/// refusal adds the conversation's model to the pin; any other propagates.
pub fn profile_model_refused(error: &ApiError) -> bool {
    error.code == "aspd_compile_rejected"
        && error.detail.as_ref().is_some_and(|detail| {
            detail["diagnostics"].as_array().is_some_and(|diagnostics| {
                diagnostics.iter().any(|d| d["code"] == "unsupported_model")
            })
        })
}

/// Direct the compile with a conversation pin, under any explicit caller
/// directive.
pub fn direct_pin(intent: &mut Value, pin: &Value) {
    let mut directives = pin.as_object().cloned().unwrap_or_default();
    if let Some(explicit) = intent["summonDirectives"].as_object() {
        directives.extend(explicit.clone());
    }
    intent["summonDirectives"] = Value::Object(directives);
}

/// Only ASP's typed rejection of the stored harness literal permits dropping
/// a conversation pin. Other parameter errors and transport failures propagate.
pub fn unusable_pin(error: &ApiError) -> bool {
    let Some(detail) = &error.detail else {
        return false;
    };
    let data = &detail["aspdError"]["data"];
    error.code == "aspd_refused"
        && data["reason"] == "invalid_params"
        && data["issues"].as_array().is_some_and(|issues| {
            issues.iter().any(|issue| {
                issue["path"] == "params.compileRequest.selectionContext.summonDirectives.harness"
                    && issue["code"] == "invalid_literal"
            })
        })
}

/// Replace the stored selection with the selection that actually ran, so a
/// later pin carries what ran rather than an older provision.
pub fn record_selection(intent: &mut Value, selection: &Value) {
    if !intent["provision"].is_object() {
        intent["provision"] = json!({});
    }
    let provision = intent["provision"].as_object_mut().unwrap();
    for (key, selected) in [
        ("harness", "harness"),
        ("model_provider", "modelProvider"),
        ("model", "model"),
        ("reasoning_effort", "reasoningEffort"),
    ] {
        provision.remove(key);
        if let Some(value) = selection.get(selected).filter(|v| v.is_string()) {
            provision.insert(key.into(), value.clone());
        }
    }
}

/// Project the model controls handed to the broker for this launch.
pub(super) fn launch_execution(record: &Value) -> Option<Value> {
    let admission = &record["admission"];
    let selection = &admission["plan"]["selection"];
    let harness = selection["harness"].as_str()?;
    let spec = &admission["execution"]["dispatchRequest"]["startRequest"]["spec"];
    let driver = &spec["driver"];
    let args = &spec["process"]["args"];
    let (model, effort, applies) = match driver["kind"].as_str() {
        Some("codex-app-server") => (
            driver["model"].as_str(),
            driver["modelReasoningEffort"].as_str(),
            Some(true),
        ),
        Some("claude-code-hrcpty" | "claude-code-tmux") => {
            let model = launch_arg(args, "--model").or_else(|| selection["model"].as_str());
            let effort = launch_arg(args, "--effort")
                .filter(|value| matches!(*value, "low" | "medium" | "high" | "xhigh" | "max"));
            let applies = match model {
                // Fixed models with no effort parameter. Moving aliases can
                // resolve to another model and are deliberately excluded.
                Some(
                    "claude-sonnet-4-5"
                    | "claude-sonnet-4-5-20250929"
                    | "claude-haiku-4-5"
                    | "claude-haiku-4-5-20251001",
                ) => Some(false),
                Some("opus" | "opus[1m]" | "fable" | "sonnet") => Some(true),
                _ => effort.map(|_| true),
            };
            (model, effort.filter(|_| applies != Some(false)), applies)
        }
        Some("antigravity-acp") => {
            let effort = driver["reasoningEffort"].as_str();
            (driver["model"].as_str(), effort, effort.map(|_| true))
        }
        Some("antigravity-cli-hrcpty") => {
            let effort = launch_arg(args, "--effort");
            (launch_arg(args, "--model"), effort, effort.map(|_| true))
        }
        Some("muse-cli-hrcpty") => {
            let effort = launch_arg(args, "--reasoning-effort");
            (launch_arg(args, "--model"), effort, effort.map(|_| true))
        }
        _ => (None, None, None),
    };
    let model = model.or_else(|| selection["model"].as_str())?;
    Some(json!({
        "harness": harness,
        "model": model,
        "reasoningEffort": effort,
        "effortApplies": applies,
    }))
}

fn launch_arg<'a>(args: &'a Value, option: &str) -> Option<&'a str> {
    let mut args = args.as_array()?.iter().map_while(Value::as_str).peekable();
    let mut value = None;
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == option {
            value = args.next_if(|next| !next.starts_with("--"));
        } else if let Some(inline) = arg.strip_prefix(option).and_then(|s| s.strip_prefix('=')) {
            value = Some(inline);
        }
    }
    value.filter(|value| !value.is_empty())
}

/// T-12419: a continuation key belongs to the harness family that produced it.
/// ASP stamps the carried key with the LAUNCHING harness's provider, so a codex
/// thread reached claude-code as `--resume <codex key>`, never produced a first
/// turn, and looped first_turn_missing. Refuse before anything is recorded.
/// Starting fresh would silently discard the conversation the dispatcher
/// expects to continue. The remedies are the original harness or an explicit
/// drop.
pub(super) fn continuation_gate(response: &Value, request: &Value) -> Result<(), ApiError> {
    let carried = &request["continuation"]["hrc"];
    let Some(family) = carried["provider"].as_str().and_then(provider_family) else {
        return Ok(());
    };
    let spec = &response["plan"]["execution"]["dispatchRequest"]["startRequest"]["spec"]["harness"];
    let Some(launching) = spec["provider"].as_str().and_then(provider_family) else {
        return Ok(());
    };
    if launching == family {
        return Ok(());
    }
    let host = request["identity"]["hostSessionId"].as_str().unwrap_or("");
    let harness = response["plan"]["selection"]["harness"]
        .as_str()
        .unwrap_or("");
    let key = carried["key"].as_str().unwrap_or("");
    Err(ApiError::domain(
        StatusCode::CONFLICT,
        "continuation_harness_mismatch",
        format!(
            "session {host} carries a {family} continuation ({key}) that harness {harness} ({launching}) cannot resume; relaunch it on its original harness, or drop the continuation with `hrc session drop-continuation {host} --reason <why>` to start fresh"
        ),
        Some(json!({
            "hostSessionId": host,
            "continuationProvider": request["continuation"]["broker"]["provider"],
            "continuationKey": key,
            "harness": harness,
            "frontend": spec["frontend"],
            "harnessProvider": spec["provider"],
        })),
    ))
}

/// normalizeDispatchIntent's placement, in the key order Bun's compile carries.
pub fn normalize_placement(mut intent: Value, session: &Value, run_id: Option<&str>) -> Value {
    let p = intent["placement"].clone();
    let cwd = ["cwd", "projectRoot", "agentRoot"]
        .iter()
        .find_map(|k| p.get(*k).filter(|v| v.is_string()).cloned())
        .unwrap_or_else(|| {
            json!(
                std::env::current_dir()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default()
            )
        });
    let project = p
        .get("projectRoot")
        .filter(|v| v.is_string())
        .cloned()
        .unwrap_or_else(|| cwd.clone());
    let agent = p
        .get("agentRoot")
        .filter(|v| v.is_string())
        .cloned()
        .unwrap_or_else(|| project.clone());
    let mut placement = json!({"agentRoot":agent,"projectRoot":project,"cwd":cwd,"runMode":p.get("runMode").cloned().unwrap_or(json!("task")),"bundle":p.get("bundle").cloned().unwrap_or(json!({"kind":"compose","compose":[]})),"dryRun":p.get("dryRun").cloned().unwrap_or(json!(true))});
    if let Value::Object(rest) = &p {
        for (k, v) in rest {
            if placement.get(k).is_none() && k != "correlation" {
                placement[k] = v.clone();
            }
        }
    }
    let mut correlation = json!({"sessionRef":{"scopeRef":session["scopeRef"],"laneRef":session["laneRef"].as_str().map(hrc_store::storage_lane)},"hostSessionId":session["hostSessionId"]});
    if let Some(run) = run_id {
        correlation["runId"] = run.into();
    }
    correlation["generation"] = session["generation"].clone();
    placement["correlation"] = correlation;
    if intent["execution"]["preferredMode"] == "headless"
        && intent["harness"]["interactive"] == true
    {
        intent["harness"]["interactive"] = false.into();
    }
    intent["placement"] = placement;
    intent
}

/// Validate the caller's policy before routing or preparing a birth.
pub fn requested_tools(intent: &Value) -> Result<Option<&str>, ApiError> {
    let requested = intent["provision"].get("tools");
    let policy = requested
        .map(|value| {
            value.as_str().ok_or_else(|| {
                ApiError::bad(
                    "provision.tools must be a string",
                    Some(json!({"field":"provision.tools"})),
                )
            })
        })
        .transpose()?;
    if let Some(raw) = intent["summonDirectives"].get("tools")
        && Some(raw) != requested
    {
        return Err(ApiError::bad(
            "summonDirectives.tools must agree with provision.tools",
            Some(json!({"field":"summonDirectives.tools","requestedTools":policy})),
        ));
    }
    Ok(policy)
}

pub fn require_tools(
    requested: Option<&str>,
    applied: Option<&str>,
    runtime_id: &str,
) -> Result<(), ApiError> {
    if requested == applied {
        return Ok(());
    }
    Err(super::turns::admission::not_written(ApiError::domain(
        StatusCode::CONFLICT,
        "provision_tools_mismatch",
        "requested provision.tools differs from the invocation's compiled tool policy",
        Some(json!({
            "requestedTools": requested,
            "appliedTools": applied,
            "runtimeId": runtime_id,
        })),
    )))
}

pub fn require_runtime_tools(
    server: &super::Shared,
    rt: &super::projection::db::Rt,
    requested: Option<&str>,
) -> Result<(), ApiError> {
    let applied: Option<String> = if let Some(invocation) = &rt.active_invocation_id {
        let store = server.read()?;
        // Only HRC-compiled invocations attest to the applied launch policy.
        // An externally owned participant can supply a descriptor but does not
        // go through HRC's compile-and-start fence.
        store
            .sqlite
            .query_row(
                "SELECT spec_projection_json ->> '$.harness.toolPolicy'
                 FROM broker_invocations JOIN runtime_operations USING (operation_id)
                 WHERE invocation_id=? AND broker_invocations.runtime_id=?
                   AND startup_method='broker.startInvocationFromRequest'
                   AND json_type(spec_projection_json, '$.harness.toolPolicy')='text'",
                (invocation, &rt.runtime_id),
                |row| row.get(0),
            )
            .optional()
            .map_err(anyhow::Error::from)?
    } else {
        None
    };
    require_tools(requested, applied.as_deref(), &rt.runtime_id)
}

pub fn summon_directives(intent: &Value) -> Option<Value> {
    let directives = intent.get("summonDirectives");
    let Some(tools) = intent["provision"]["tools"].as_str() else {
        return directives.cloned();
    };
    let mut directives = directives
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    directives.insert("tools".into(), tools.into());
    Some(Value::Object(directives))
}

/// buildV2CompileRequest, in Bun's key order.
pub fn request(
    intent: &Value,
    scope: &str,
    identity: &Value,
    dispatch_env: Value,
    continuation: Option<Value>,
    response_format: Option<&Value>,
) -> Value {
    let agent = hrc_store::derive_identity(scope);
    let mut placement = intent["placement"].clone();
    let mut correlation = placement
        .get("correlation")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(json!({}));
    for key in [
        "hostSessionId",
        "generation",
        "runtimeId",
        "invocationId",
        "initialInputId",
        "runId",
    ] {
        correlation.as_object_mut().unwrap().shift_remove(key);
        if let Some(value) = identity.get(key) {
            correlation[key] = value.clone();
        }
    }
    placement["correlation"] = correlation;
    placement["dispatchEnv"] = dispatch_env;
    let mut requested = intent.get("selection").cloned().unwrap_or(json!({}));
    match intent["presentation"]["operator"].as_str() {
        Some("none") => requested["presentation"] = false.into(),
        Some("tmux-tui" | "observer") => requested["presentation"] = true.into(),
        _ => {}
    }
    let mut material = json!({});
    for key in ["initialPrompt", "omitPriming", "sessionNote"] {
        if let Some(value) = intent.get(key) {
            material[key] = value.clone();
        }
    }
    if let Some(attachments) = intent["attachments"].as_array() {
        material["attachments"] = attachments.iter().map(|a| {
            let mut value = if a["kind"] == "url" {
                json!({"kind":"opaque","ref":a.get("url").or_else(||a.get("path")).cloned().unwrap_or(json!(""))})
            } else {
                json!({"kind":if a["contentType"].as_str().is_some_and(|s|s.starts_with("image/")){"image"}else{"local-file"},"path":a.get("path").cloned().unwrap_or(json!(""))})
            };
            if let Some(v) = a.get("contentType") { value["mimeType"] = v.clone(); }
            value
        }).collect();
    }
    if let Some(value) = intent.get("taskContext") {
        material["taskContext"] = value.clone();
    }
    if let Some(format) = response_format.filter(|f| f["kind"] == "json_schema") {
        material["responseFormat"] = format.clone();
    }
    let mut correlation = json!({});
    for (key, field) in [
        ("requestId", "requestId"),
        ("operationId", "operationId"),
        ("hostSessionId", "hostSessionId"),
        ("generation", "generation"),
        ("runtimeId", "runtimeId"),
        ("invocationId", "invocationId"),
        ("inputId", "initialInputId"),
        ("traceId", "traceId"),
        ("runId", "runId"),
    ] {
        if let Some(value) = identity.get(field) {
            correlation[key] = value.clone();
        }
    }
    correlation["scopeRef"] = scope.into();
    let mut request = json!({"schemaVersion":"agent-runtime-compile-request/v2","agent":{"id":agent["agentId"]},"identity":identity,"placement":placement});
    if let Some(directives) =
        summon_directives(intent).filter(|value| value.as_object().is_some_and(|m| !m.is_empty()))
    {
        request["selectionContext"] = json!({"summonDirectives":directives});
    }
    request["requested"] = requested;
    request["materialization"] = material;
    request["hrcPolicy"] = json!({});
    if let Some(continuation) = continuation {
        request["continuation"] = continuation;
    }
    request["correlation"] = correlation;
    request
}

/// getAspHome: ASP_HOME, else ~/.asp.
pub fn asp_home() -> String {
    std::env::var("ASP_HOME")
        .unwrap_or_else(|_| format!("{}/.asp", hrc_common::home().unwrap_or_default()))
}

/// A stale task placement is a terminal admission refusal, never a request to
/// fall back to another checkout. Call before recording or realizing a start:
/// the refusal says that no input was written.
pub fn require_cwd(cwd: &str, host: &str, scope: &str) -> Result<(), ApiError> {
    match fs::metadata(cwd) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(anyhow::Error::from(error).into());
        }
        _ => {}
    }
    Err(super::turns::admission::not_written(ApiError::domain(
        StatusCode::UNPROCESSABLE_ENTITY,
        "cwd_missing",
        format!("cannot start session {host} ({scope}): working directory does not exist: {cwd}"),
        Some(json!({"cwd":cwd,"hostSessionId":host,"scopeRef":scope,"retryable":false})),
    )))
}

pub struct Compiled {
    pub response: Value,
    pub service: Value,
    pub request: Value,
    pub executable: PathBuf,
}
impl Compiled {
    pub async fn prepare(request: Value, operator: Option<&str>) -> Result<Self, ApiError> {
        let asp = AspSession::connect(&["compileHarnessInvocation"]).await?;
        let response = asp
            .call(
                "aspc.compileHarnessInvocation",
                json!({"compileRequest":request,"dispatchEnv":request["placement"]["dispatchEnv"],"aspHome":asp_home()}),
            )
            .await?;
        if response["schemaVersion"] == "aspc-compile-harness-invocation-response/v2"
            && response["ok"] != true
        {
            // ASP's diagnostic text is the useful part; carry it in the message.
            let reasons: Vec<&str> = response["diagnostics"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["message"].as_str())
                .collect();
            let message = if reasons.is_empty() {
                "ASP compile rejected the invocation".to_owned()
            } else {
                format!(
                    "ASP compile rejected the invocation: {}",
                    reasons.join("; ")
                )
            };
            return Err(ApiError::domain(
                StatusCode::UNPROCESSABLE_ENTITY,
                "aspd_compile_rejected",
                message,
                Some(
                    json!({"route":"aspd","endpoint":asp.service()["endpoint"],"admissionCode":"compile-not-ok","rejectedBy":"producer","diagnostics":response["diagnostics"]}),
                ),
            ));
        }
        admit(&response, &request, operator).map_err(ApiError::from)?;
        continuation_gate(&response, &request)?;
        let executable = validate_release(
            &response["executionRelease"],
            &response["plan"]["execution"]["driver"],
        )
        .map_err(ApiError::from)?;
        Ok(Self {
            response,
            service: asp.service(),
            request,
            executable,
        })
    }
}
fn nonempty(value: &Value) -> bool {
    value.as_str().is_some_and(|v| !v.is_empty())
}

pub(super) fn admit(response: &Value, request: &Value, operator: Option<&str>) -> Result<()> {
    ensure!(
        response["schemaVersion"] == "aspc-compile-harness-invocation-response/v2",
        "v2-envelope-required"
    );
    ensure!(
        response["ok"] == true,
        "ASP compile rejected: {}",
        response["diagnostics"]
    );
    let plan = &response["plan"];
    ensure!(
        plan["schemaVersion"] == "agent-runtime-plan/v2",
        "v2-plan-required"
    );
    ensure!(
        ["planHash", "compileId", "createdAt"]
            .iter()
            .all(|k| nonempty(&plan[*k]))
            && plan["diagnostics"].is_array(),
        "v2-plan-required: metadata"
    );
    let selection = &plan["selection"];
    let sources = [
        "compile-request",
        "summon-directive",
        "project-target",
        "agent-profile",
        "catalog-default",
    ];
    ensure!(
        ["harness", "modelProvider", "model"]
            .iter()
            .all(|k| nonempty(&selection[*k]))
            && selection["presentation"].is_boolean(),
        "execution-selection-invalid"
    );
    for key in ["harness", "modelProvider", "model", "presentation"] {
        ensure!(
            selection["provenance"][key]
                .as_str()
                .is_some_and(|v| sources.contains(&v)),
            "execution-selection-invalid: provenance {key}"
        );
    }
    if selection.get("reasoningEffort").is_some() {
        ensure!(
            nonempty(&selection["reasoningEffort"])
                && selection["provenance"]["reasoningEffort"]
                    .as_str()
                    .is_some_and(|v| sources.contains(&v)),
            "execution-selection-invalid: reasoningEffort"
        );
    } else {
        ensure!(
            selection["provenance"].get("reasoningEffort").is_none(),
            "execution-selection-invalid: reasoningEffort provenance"
        );
    }
    ensure!(
        plan["agent"]["id"] == request["agent"]["id"],
        "execution-identity-mismatch: plan.agent.id"
    );
    let identity = &request["identity"];
    for key in [
        "requestId",
        "operationId",
        "hostSessionId",
        "generation",
        "runtimeId",
        "invocationId",
        "initialInputId",
        "runId",
        "traceId",
    ] {
        ensure!(
            plan["identity"].get(key) == identity.get(key),
            "execution-identity-mismatch: plan.identity.{key}"
        );
    }
    let execution = &plan["execution"];
    ensure!(
        ["recipeId", "driver"]
            .iter()
            .all(|k| nonempty(&execution[*k]))
            && execution["dispatchRequest"]["startRequest"].is_object(),
        "execution-invalid"
    );
    ensure!(
        execution["protocol"] == "harness-broker/0.2",
        "execution-protocol-invalid"
    );
    let hosting = &execution["hosting"];
    let terminal = hosting["terminalRequired"]
        .as_bool()
        .context("execution-hosting-invalid: terminalRequired")?;
    // T-12046 §5: hrcpty is the supervisor-process terminal host beside tmux,
    // for pty harnesses and, T-12162 §4.3, jsonrpc-stdio ones (codex-hrcpty).
    let host = hosting["terminalHost"].as_str();
    #[cfg(windows)]
    ensure!(
        host == Some("hrcpty"),
        "tmux_unsupported_on_windows: terminalHost must be hrcpty"
    );
    ensure!(
        matches!(host, None | Some("tmux" | "hrcpty")),
        "execution-hosting-invalid: terminalHost"
    );
    ensure!(
        terminal == host.is_some(),
        "execution-hosting-invalid: terminal coherence"
    );
    ensure!(
        match hosting["executionTransport"].as_str() {
            Some("jsonrpc-stdio" | "pty") if host == Some("hrcpty") => {
                hosting["processExecution"] == "supervisor-process"
            }
            Some("jsonrpc-stdio") => hosting["processExecution"] == "broker-process",
            Some("pty") => hosting["processExecution"] == "broker-process" && terminal,
            Some("native-worker") => hosting["processExecution"] == "native-worker",
            _ => false,
        },
        "execution-hosting-invalid"
    );
    let fulfillment = execution["presentationFulfillment"].as_str().unwrap_or("");
    ensure!(
        ["intrinsic", "attachable", "birth-variant"].contains(&fulfillment)
            && (fulfillment != "intrinsic" || terminal),
        "execution-presentation-invalid"
    );
    if let Some(surface) = execution.get("presentationSurface") {
        ensure!(
            surface.is_object()
                && fulfillment == "attachable"
                && surface["terminalHost"] == host.unwrap_or("tmux")
                && (surface["transport"] == "websocket-unix"
                    || (surface["transport"] == "terminal" && terminal)),
            "execution-presentation-invalid: surface"
        );
    }
    if operator == Some("tmux-tui") {
        ensure!(
            selection["presentation"] == true
                && selection["provenance"]["presentation"] == "compile-request"
                && terminal
                && execution["presentationSurface"]["terminalHost"] == host.unwrap_or("tmux"),
            "execution_presentation_constraint_mismatch"
        );
    }
    ensure!(
        [
            "profileId",
            "profileHash",
            "compatibilityHash",
            "startRequestHash"
        ]
        .iter()
        .all(|k| nonempty(&execution["profile"][*k])),
        "execution-profile-invalid"
    );
    let start = &execution["dispatchRequest"]["startRequest"];
    ensure!(
        start["spec"]["driver"]["kind"] == execution["driver"],
        "execution-driver-mismatch"
    );
    ensure!(
        start["spec"]["invocationId"] == identity["invocationId"],
        "execution-identity-mismatch: spec.invocationId"
    );
    for key in [
        "requestId",
        "operationId",
        "hostSessionId",
        "runtimeId",
        "runId",
        "traceId",
    ] {
        ensure!(
            start["spec"]["correlation"].get(key) == identity.get(key),
            "execution-identity-mismatch: spec.correlation.{key}"
        );
    }
    if identity.get("initialInputId").is_some()
        && (start.get("initialInput").is_some() || !terminal)
    {
        ensure!(
            start["initialInput"]["inputId"] == identity["initialInputId"],
            "execution-identity-mismatch: initialInput.inputId"
        );
    }
    ensure!(
        neutral_start_hash(start) == execution["profile"]["startRequestHash"],
        "execution-hash-mismatch"
    );
    Ok(())
}

/// The same semantic projection used by spaces-runtime-contracts. Object keys
/// sort by UTF-16 code units as in JavaScript; locked environment stays material.
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys = map
                .keys()
                .filter(|k| {
                    !["_at", "At", "_ts", "Ts", "timestamp", "Timestamp"]
                        .iter()
                        .any(|suffix| k.ends_with(suffix))
                })
                .collect::<Vec<_>>();
            keys.sort_by_cached_key(|k| k.encode_utf16().collect::<Vec<_>>());
            format!(
                "{{{}}}",
                keys.into_iter()
                    .map(|k| format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap(),
                        canonical(&map[k])
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        _ => value.to_string(),
    }
}
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn neutral_spec(spec: &Value) -> Value {
    let mut spec = spec.clone();
    if let Some(map) = spec.as_object_mut() {
        map.remove("invocationId");
        map.remove("correlation");
    }
    spec
}
pub fn neutral_start(start: &Value) -> Value {
    let mut value = start.clone();
    value["spec"] = neutral_spec(&start["spec"]);
    if let Some(input) = start.get("initialInput") {
        let mut neutral = json!({});
        for key in ["inputId", "responseFormat"] {
            if let Some(v) = input.get(key) {
                neutral[key] = v.clone();
            }
        }
        value["initialInput"] = neutral;
    }
    value
}
pub fn neutral_start_hash(start: &Value) -> String {
    digest(canonical(&neutral_start(start)).as_bytes())
}

/// Re-run immediately before launch from the persisted preparation, never PATH.
pub fn validate_release(release: &Value, driver: &Value) -> Result<PathBuf> {
    ensure!(
        ["releaseId", "sourceCommit", "builtAt", "releaseRoot"]
            .iter()
            .all(|k| nonempty(&release[*k])),
        "execution_release_missing"
    );
    let root = PathBuf::from(release["releaseRoot"].as_str().unwrap());
    let manifest: Value = serde_json::from_slice(
        &fs::read(root.join("release.json")).context("release_unavailable")?,
    )?;
    ensure!(
        manifest["releaseId"] == release["releaseId"]
            && manifest["sourceCommit"] == release["sourceCommit"],
        "release_identity_mismatch"
    );
    let root = root.canonicalize()?;
    let worker = &release["worker"];
    let executable = PathBuf::from(
        worker["executable"]
            .as_str()
            .context("execution_release_missing: executable")?,
    )
    .canonicalize()?;
    ensure!(
        executable.starts_with(&root) && executable != root,
        "worker_executable_outside_release"
    );
    #[cfg(windows)]
    ensure!(
        executable.is_file()
            && executable
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("exe")),
        "release_unavailable: worker must be an .exe"
    );
    #[cfg(unix)]
    ensure!(
        hrc_platform::executable(fs::metadata(&executable)?.permissions()),
        "release_unavailable: worker not executable"
    );
    ensure!(
        worker["protocol"] == "harness-broker/0.2",
        "unsupported_worker_protocol"
    );
    ensure!(
        worker["argvPrefix"]
            .as_array()
            .is_some_and(|v| v.iter().all(Value::is_string)),
        "execution_release_missing: argvPrefix"
    );
    ensure!(
        worker["hostedDrivers"]
            .as_array()
            .is_some_and(|v| v.contains(driver)),
        "execution-driver-unsupported"
    );
    Ok(executable)
}
