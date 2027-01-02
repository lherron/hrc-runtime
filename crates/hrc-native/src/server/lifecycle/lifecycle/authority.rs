//! Verified caller identity is separate from authority to stop a node.
use super::credentials;
use crate::server::{ApiError, Server, stderr_json};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

pub struct Authorized {
    pub requested_by: String,
    pub caller_kind: &'static str,
    pub project: String,
}
pub fn error(action: &str, target: &str, code: &'static str, message: String) -> ApiError {
    stderr_json(
        "warn",
        "server",
        "server.lifecycle.refused",
        json!({"refusal":code,"message":message,"action":action,"targetNode":target}),
    );
    let mut detail = json!({"refusal":code});
    if code == "lifecycle_in_progress" {
        detail["retryable"] = true.into();
    }
    ApiError::domain(
        StatusCode::FORBIDDEN,
        "server_lifecycle_refused",
        message,
        Some(detail),
    )
}
pub fn project(scope: Option<&str>) -> &str {
    scope
        .and_then(|s| hrc_common::scope::legacy_project(s))
        .unwrap_or("<project>")
}
pub fn refused(
    _server: &Server,
    action: &str,
    target: &str,
    project: &str,
    code: &'static str,
    detail: &str,
) -> ApiError {
    error(
        action,
        target,
        code,
        refusal_text(action, target, project, detail),
    )
}
/// The Mable seats that hold operator authority, in any project and on every
/// node (Lance, 2026-12-25; `delta` dropped 2026-12-30,
/// `hrcdev` 2027-01-02).
const OPERATOR_SEATS: [&str; 3] = ["primary", "alphawin", "minisvc"];
/// How a refusal names them.
const OPERATORS: &str = "mable@<project>:primary, :alphawin or :minisvc";
/// Whether a scope is one of them: canonical, and role-free.
pub fn mable_operator(scope: &str) -> bool {
    hrc_common::scope::ScopeRef::parse(scope).is_ok_and(|p| {
        p.agent == "mable"
            && p.project.is_some()
            && p.role.is_none()
            && p.task.is_some_and(|task| OPERATOR_SEATS.contains(&task))
    })
}
/// lifecycleRefusalText plus the parenthesized detail.
pub fn refusal_text(action: &str, target: &str, project: &str, detail: &str) -> String {
    format!(
        "only {OPERATORS}, or Lance, may {action} the HRC server on {target}; request it from mable@{project}:primary ({detail})"
    )
}
fn presents_credential(headers: &HeaderMap) -> bool {
    headers
        .keys()
        .any(|key| key.as_str().starts_with("x-hrc-lifecycle-"))
}
/// The scope that a caller's lifecycle credential proves. `None` for a caller
/// that presents none: a process with access to this node's socket. Only this
/// daemon can verify a credential it issued, so a request that another node
/// will run is identified here.
pub fn verified_caller(
    server: &Server,
    headers: &HeaderMap,
    action: &str,
) -> Result<Option<String>, ApiError> {
    if !presents_credential(headers) {
        return Ok(None);
    }
    credentials::verify_caller(server, headers)
        .map(|binding| Some(binding.scope_ref))
        .map_err(|e| error(action, server.federation.node_id(), e.code, e.detail))
}
/// The rule for a seat on another node that ends, clears or drops the
/// conversation of `scope` (T-17513). `caller` was verified on its own node.
pub fn authorize_other_node(caller: &str, scope: &str, action: &str) -> Result<(), ApiError> {
    if caller == scope || mable_operator(caller) {
        return Ok(());
    }
    Err(ApiError::domain(
        StatusCode::FORBIDDEN,
        "not_authorized",
        format!(
            "only {OPERATORS}, or the seat itself, may {action} {scope} from another node; request it from mable@{}:primary (caller {caller} is not authorized)",
            project(Some(caller)),
        ),
        Some(json!({"caller":caller,"scopeRef":scope})),
    ))
}
/// Operator routes preserve the legacy headerless contract. Any lifecycle
/// header opts into verified owner authority, including partial credentials.
/// Termination additionally permits another runtime belonging to this seat.
pub fn authorize_operator(
    server: &Server,
    headers: &HeaderMap,
    action: &str,
    own_runtime: Option<&str>,
) -> Result<(), ApiError> {
    if !presents_credential(headers) {
        return Ok(());
    }
    let refusal = |code, scope: Option<&str>, detail: &str| {
        error(
            action,
            server.federation.node_id(),
            code,
            format!(
                "only {OPERATORS}{} may {action}; request it from mable@{}:primary ({detail})",
                if own_runtime.is_some() {
                    ", or the runtime's own seat,"
                } else {
                    ""
                },
                project(scope),
            ),
        )
    };
    let binding = credentials::verify_caller(server, headers)
        .map_err(|e| refusal(e.code, e.scope_ref.as_deref(), &e.detail))?;
    if mable_operator(&binding.scope_ref) {
        return Ok(());
    }
    if let Some(id) = own_runtime {
        let store = server.read()?;
        if crate::server::projection::db::runtime(&store.sqlite, id)?
            .is_some_and(|runtime| runtime.scope_ref == binding.scope_ref)
        {
            return Ok(());
        }
    }
    Err(refusal(
        "not_authorized",
        Some(&binding.scope_ref),
        &format!("caller {} is not authorized", binding.scope_ref),
    ))
}

/// A door served to exactly one principal (T-14454: the seat-retirement
/// module's retire door). A kernel module's write reaches HRC with its
/// admitted identity as `x-hrc-principal-ref` and `x-hrc-session-ref` and no
/// lifecycle credential; a caller presenting one is a runtime, verified as
/// the operator routes verify it, and never that principal. Every other
/// caller is refused 403 `not_authorized`.
pub fn authorize_principal(
    server: &Server,
    headers: &HeaderMap,
    action: &str,
    principal: &str,
    scope: &str,
) -> Result<(), ApiError> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
    };
    let caller = if presents_credential(headers) {
        match credentials::verify_caller(server, headers) {
            Ok(binding) => binding.scope_ref,
            Err(refusal) => format!("unverified runtime ({})", refusal.code),
        }
    } else if header("x-hrc-principal-ref") == Some(principal)
        && header("x-hrc-session-ref") == Some(scope)
    {
        return Ok(());
    } else {
        header("x-hrc-session-ref")
            .or(header("x-hrc-principal-ref"))
            .unwrap_or("anonymous")
            .to_owned()
    };
    let message =
        format!("only {principal} ({scope}) may {action}; caller {caller} is not authorized");
    stderr_json(
        "warn",
        "server",
        "server.lifecycle.refused",
        json!({"refusal":"not_authorized","message":message,"action":action,
               "targetNode":server.federation.node_id(),"caller":caller}),
    );
    Err(ApiError::domain(
        StatusCode::FORBIDDEN,
        "not_authorized",
        message,
        Some(json!({"caller":caller,"principalRef":principal})),
    ))
}

/// Address release requires a verified operator seat even on the local listener.
pub fn authorize_participant_release(
    server: &Server,
    headers: &HeaderMap,
) -> Result<&'static str, ApiError> {
    let action = "release a participant address";
    let target = server.federation.node_id();
    let binding = credentials::verify_caller(server, headers)
        .map_err(|e| error(action, target, e.code, e.detail))?;
    if !mable_operator(&binding.scope_ref) {
        return Err(error(
            action,
            target,
            "not_authorized",
            format!(
                "only {OPERATORS} may {action}; caller is {}",
                binding.scope_ref
            ),
        ));
    }
    Ok("agent:mable")
}

pub fn authorize(
    server: &Server,
    headers: &HeaderMap,
    action: &str,
    target: &str,
) -> Result<Authorized, ApiError> {
    let binding = credentials::verify_caller(server, headers).map_err(|e| {
        let detail = if e.code == "credential_missing" {
            format!("{}; Lance acts through a Mable primary or the documented break-glass (launchctl kickstart -k gui/$UID/com.praesidium.hrc-server), which the next boot records as unattributed",e.detail)
        } else { e.detail };
        refused(server, action, target, project(e.scope_ref.as_deref()), e.code, &detail)
    })?;
    let scope = &binding.scope_ref;
    if !mable_operator(scope) {
        return Err(refused(
            server,
            action,
            target,
            project(Some(scope)),
            "not_authorized",
            &format!("caller {scope} is not authorized"),
        ));
    }
    Ok(Authorized {
        requested_by: scope.clone(),
        // The wire name for every operator seat; peers accept no other.
        caller_kind: "mable-primary",
        project: project(Some(scope)).to_owned(),
    })
}
pub fn grant(caller: &Authorized, node: &str, action: &str, reason: &str, flags: Value) -> Value {
    json!({"requestId":format!("lifecycle-{}",uuid::Uuid::new_v4()),"requestedBy":caller.requested_by,"callerKind":caller.caller_kind,"originNode":node,"reason":reason,"action":action,"flags":flags})
}
