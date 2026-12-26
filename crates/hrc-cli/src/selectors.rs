//! CLI selector grammar and snapshot resolution, matching the Bun operator CLI.
use crate::{Error, Result, SourceCode, client::Daemon};
use serde_json::{Value, json};

pub(crate) enum Target {
    Runtime(String),
    Host(String),
    Message(String),
    Sequence(u64),
}
enum Selector {
    Runtime(String),
    Host(String),
    Message(String),
    Sequence(u64),
    Scope(String, Option<String>),
}
pub(crate) struct Snapshot {
    runtimes: Vec<Value>,
    sessions: Vec<Value>,
}
const RUNTIME_FORMS: &str = "runtime selectors: raw runtimeId, runtime:<runtimeId>, scope:<scopeRef>, session:<sessionRef>, or bare target handle";
const HOST_FORMS: &str = "host-session selectors: raw hostSessionId, host:<hostSessionId>, session:<sessionRef>, scope:<scopeRef>, or bare target handle";
fn invalid(raw: &str, message: impl std::fmt::Display) -> Error {
    Error::selector(
        SourceCode::ParseError,
        format!("invalid selector \"{raw}\": {message}"),
    )
}
use hrc_common::scope;
pub use hrc_common::scope::validate_scope;
/// `session:` values are agent-scope session refs (scope ref, bare lane id).
fn session(value: &str) -> std::result::Result<(String, String), String> {
    crate::monitor::selector::split_session_ref(value)
}
fn parse(raw: &str, client: Option<&Daemon>) -> Result<Selector> {
    parse_profile_aware(raw, client, false).map_err(|failure| match failure {
        Failure::Grammar(e) => e,
        Failure::Placement(e) => invalid(raw, e.message),
    })
}
/// Why a selector did not parse: its grammar, or the daemon's placement answer
/// for a bare handle's profile role. Bun's runtime and host resolution wrap the
/// latter as an invalid selector; its continuity resolver lets it through.
enum Failure {
    Grammar(Error),
    Placement(Error),
}
impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Self::Grammar(e)
    }
}
fn parse_profile_aware(
    raw: &str,
    client: Option<&Daemon>,
    connect_for_handle: bool,
) -> std::result::Result<Selector, Failure> {
    if raw.is_empty() {
        return Err(invalid(raw, "selector must not be empty").into());
    }
    let source = if raw.starts_with("agent:") {
        format!("scope:{raw}")
    } else {
        raw.into()
    };
    if let Some((prefix, value)) = source.split_once(':')
        && source.find('@').is_none_or(|at| prefix.len() < at)
    {
        let label = match prefix {
            "msg" => "message",
            "seq" => "message-seq",
            other => other,
        };
        if value.is_empty() {
            return Err(invalid(raw, format!("{label} selector value must not be empty")).into());
        }
        return match prefix {
            "runtime" => Ok(Selector::Runtime(value.into())),
            "host" => Ok(Selector::Host(value.into())),
            "msg" => Ok(Selector::Message(value.into())),
            "seq" => {
                if !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid(raw, "message sequence must be an integer").into());
                }
                let n = value
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n <= 9007199254740991)
                    .ok_or_else(|| invalid(raw, "message sequence is too large"))?;
                Ok(Selector::Sequence(n))
            }
            "scope" => {
                validate_scope(value).map_err(|e| invalid(raw, e))?;
                Ok(Selector::Scope(value.into(), None))
            }
            "session" => {
                let (scope, lane) = session(value).map_err(|e| invalid(raw, e))?;
                Ok(Selector::Scope(scope, Some(lane)))
            }
            _ => Err(invalid(raw, format!("unknown selector prefix \"{prefix}\"")).into()),
        };
    }
    // A bare target is an agent-scope session handle (directives and bad
    // lanes refuse), qualified as `input.resolve` with no project default;
    // the profile's role applies only to an explicit task.
    let lane_ref = scope::parse_session_handle(raw)
        .map_err(|e| invalid(raw, e))?
        .lane_ref;
    let parts = scope::parse_scope_input(raw, None).map_err(|e| invalid(raw, e))?;
    let env_task = std::env::var("ASP_DEFAULT_TASK").ok();
    let opts = scope::ResolveOptions {
        env_default_task: env_task.as_deref(),
        ..Default::default()
    };
    // Search validates pure selectors before socket discovery, while handles
    // still observe placement through this same profile-aware parser.
    let owned_client;
    let client = if connect_for_handle && client.is_none() {
        owned_client = Daemon::connect().map_err(Failure::Placement)?;
        Some(&owned_client)
    } else {
        client
    };
    let mut observed_role = None;
    if let Some(client) = client {
        let r = parts
            .clone()
            .qualify(raw, &opts)
            .map_err(|e| invalid(raw, e))?;
        observed_role = placement_role(&r.agent, r.project.as_deref(), r.task.as_deref(), client)
            .map_err(Failure::Placement)?;
    }
    let opts = scope::ResolveOptions {
        default_role_name: observed_role.as_deref(),
        ..opts
    };
    let scope = parts
        .qualify(raw, &opts)
        .map_err(|e| invalid(raw, e))?
        .scope_ref;
    let lane = raw
        .contains('~')
        .then(|| scope::lane_id_from_ref(&lane_ref).to_owned());
    Ok(Selector::Scope(scope, lane))
}
/// The profile's default role for a handle (hrc-sdk resolveProfileAwareScopeInput
/// observation). An unknown agent resolves without a role; placement warnings
/// print as `[hrc] warning:` lines.
pub(crate) fn placement_role(
    agent: &str,
    project: Option<&str>,
    task: Option<&str>,
    client: &Daemon,
) -> Result<Option<String>> {
    let mut request = json!({"agentId":agent,"projectOrigin":if project.is_some(){"explicit"}else{"inferred"},"taskWorktreeAssociation":"advisory"});
    if let Some(p) = project {
        request["projectId"] = p.into();
    }
    if let Some(t) = task {
        request["taskId"] = t.into();
    }
    match client.post("/v1/placements/resolve", request) {
        Ok(answer) => {
            if let Some(warnings) = answer["warnings"].as_array() {
                for warning in warnings {
                    if let Some(w) = warning.as_str() {
                        eprintln!("[hrc] warning: {w}");
                    }
                }
            }
            Ok(answer["identity"]["role"].as_str().map(str::to_owned))
        }
        Err(e)
            if e.domain
                .as_ref()
                .is_some_and(|d| d["detail"]["producerCode"] == "agent_not_found") =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
/// A seat selector can name this runtime: it has not ended.
fn selectable(runtime: &Value) -> bool {
    !hrc_store::status::SELECTOR_UNAVAILABLE
        .iter()
        .any(|s| runtime["status"] == *s)
}
impl Snapshot {
    pub(crate) fn fetch(client: &Daemon) -> Result<Self> {
        let runtimes = client.runtimes(vec![])?;
        let sessions = client
            .get("/v1/sessions", &[("all".into(), "true".into())])?
            .as_array()
            .cloned()
            .ok_or_else(|| Error::failure("invalid session list response"))?;
        Ok(Self { runtimes, sessions })
    }
    fn resolve_parsed(&self, raw: &str, selector: Selector, latest: bool) -> Result<Target> {
        match selector {
            Selector::Runtime(id) => Ok(Target::Runtime(id)),
            Selector::Host(id) => Ok(Target::Host(id)),
            Selector::Message(id) => Ok(Target::Message(id)),
            Selector::Sequence(n) => Ok(Target::Sequence(n)),
            Selector::Scope(scope, lane) => {
                let mut matches = self
                    .runtimes
                    .iter()
                    .filter(|r| selectable(r))
                    .filter(|r| {
                        r["scopeRef"] == scope && lane.as_ref().is_none_or(|l| r["laneRef"] == *l)
                    })
                    .collect::<Vec<_>>();
                if matches.is_empty() {
                    let n = self.runtimes.len();
                    return Err(Error::selector(
                        SourceCode::NotFound,
                        format!(
                            "selector \"{raw}\" did not match any runtime among {n} known candidate{}. Accepted {RUNTIME_FORMS}. List candidates with: hrc runtime list --json",
                            if n == 1 { "" } else { "s" }
                        ),
                    ));
                }
                if matches.len() > 1 && !latest {
                    let mut ids = matches
                        .iter()
                        .take(10)
                        .map(|r| {
                            format!(
                                "{} ({})",
                                r["runtimeId"].as_str().unwrap_or("undefined"),
                                r["laneRef"].as_str().unwrap_or("undefined")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    if matches.len() > 10 {
                        ids.push_str(&format!(", … ({} more)", matches.len() - 10));
                    }
                    return Err(Error::selector(
                        SourceCode::Ambiguous,
                        format!(
                            "selector \"{raw}\" is ambiguous: matched {} runtime targets: {ids}. Retry with an explicit ID from: hrc runtime list --json",
                            matches.len()
                        ),
                    ));
                }
                if latest {
                    matches.sort_by(|a, b| {
                        b["createdAt"]
                            .as_str()
                            .cmp(&a["createdAt"].as_str())
                            .then_with(|| b["runtimeId"].as_str().cmp(&a["runtimeId"].as_str()))
                    });
                }
                Ok(Target::Runtime(
                    matches[0]["runtimeId"].as_str().unwrap_or_default().into(),
                ))
            }
        }
    }
    pub(crate) fn show(&self, raw: &str, client: &Daemon) -> Result<Target> {
        let raw = raw.trim();
        if self.runtimes.iter().any(|r| r["runtimeId"] == raw) {
            return Ok(Target::Runtime(raw.into()));
        }
        if self.sessions.iter().any(|s| s["hostSessionId"] == raw) {
            return Ok(Target::Host(raw.into()));
        }
        self.resolve_parsed(raw, parse(raw, Some(client))?, false)
    }
}
/// An id, and the scope of the seat that the selector named. HRC finds the
/// seat's home node by the scope.
pub(crate) struct OnSeat {
    pub(crate) id: String,
    pub(crate) scope: Option<String>,
}
impl OnSeat {
    fn id(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            scope: None,
        }
    }
}

pub(crate) fn runtime(raw: &str, client: &Daemon, latest: bool) -> Result<String> {
    find_runtime(raw, client, latest, false).map(|found| found.id)
}

/// The runtime a selector names, on whichever node its seat lives.
pub(crate) fn runtime_on_seat(raw: &str, client: &Daemon) -> Result<OnSeat> {
    find_runtime(raw, client, false, true)
}

fn find_runtime(raw: &str, client: &Daemon, latest: bool, any_node: bool) -> Result<OnSeat> {
    let raw = raw.trim();
    if raw.starts_with("rt-") || raw.starts_with("rt_") {
        return Ok(OnSeat::id(raw));
    }
    if raw.starts_with("runtime:")
        && let Selector::Runtime(id) = parse(raw, None)?
    {
        return Ok(OnSeat::id(id));
    }
    let mut snapshot = Snapshot::fetch(client)?;
    if snapshot.runtimes.iter().any(|r| r["runtimeId"] == raw) {
        return Ok(OnSeat::id(raw));
    }
    if snapshot.sessions.iter().any(|s| s["hostSessionId"] == raw) {
        return Err(mismatch(raw, "hostSessionId"));
    }
    let selector = parse(raw, Some(client))?;
    let scope = match &selector {
        Selector::Scope(scope, _) => Some(scope.clone()),
        _ => None,
    };
    if any_node
        && let Some(scope) = &scope
        && !snapshot
            .runtimes
            .iter()
            .any(|r| r["scopeRef"] == *scope && selectable(r))
    {
        // This node runs nothing for the seat. Its home answers this read.
        let there = client.runtimes(vec![("scopeRef".into(), scope.clone())])?;
        snapshot.runtimes.extend(there);
    }
    match snapshot.resolve_parsed(raw, selector, latest)? {
        Target::Runtime(id) => Ok(OnSeat { id, scope }),
        Target::Host(_) => Err(mismatch(raw, "host")),
        Target::Message(_) => Err(mismatch(raw, "message")),
        Target::Sequence(_) => Err(mismatch(raw, "message-seq")),
    }
}

pub(crate) fn host(raw: &str, client: &Daemon) -> Result<String> {
    find_host(raw, client, false).map(|found| found.id)
}

/// The host session a selector names, on whichever node its seat lives.
pub(crate) fn host_on_seat(raw: &str, client: &Daemon) -> Result<OnSeat> {
    find_host(raw, client, true)
}

fn find_host(raw: &str, client: &Daemon, any_node: bool) -> Result<OnSeat> {
    let raw = raw.trim();
    let mut snapshot = Snapshot::fetch(client)?;
    if snapshot.sessions.iter().any(|s| s["hostSessionId"] == raw) {
        return Ok(OnSeat::id(raw));
    }
    let mismatch = |kind: &str| {
        Error::selector(
            SourceCode::TypeMismatch,
            format!(
                "selector \"{raw}\" resolved as {kind}; expected host-session. Accepted {HOST_FORMS}"
            ),
        )
    };
    if snapshot.runtimes.iter().any(|r| r["runtimeId"] == raw) {
        return Err(mismatch("runtimeId"));
    }
    let (scope, lane) = match parse(raw, Some(client))? {
        Selector::Host(id) => return Ok(OnSeat::id(id)),
        Selector::Runtime(_) => return Err(mismatch("runtime")),
        Selector::Message(_) => return Err(mismatch("message")),
        Selector::Sequence(_) => return Err(mismatch("message-seq")),
        Selector::Scope(scope, lane) => (scope, lane),
    };
    if any_node && !snapshot.sessions.iter().any(|s| s["scopeRef"] == scope) {
        let query = [
            ("scopeRef".into(), scope.clone()),
            ("all".into(), "true".into()),
        ];
        let there = client.get("/v1/sessions", &query)?;
        snapshot
            .sessions
            .extend(there.as_array().into_iter().flatten().cloned());
    }
    let matches = snapshot
        .sessions
        .iter()
        .filter(|s| s["scopeRef"] == scope && lane.as_ref().is_none_or(|l| s["laneRef"] == *l))
        .collect::<Vec<_>>();
    if matches.is_empty() {
        let count = snapshot.sessions.len();
        return Err(Error::selector(
            SourceCode::NotFound,
            format!(
                "selector \"{raw}\" did not match any host-session among {count} known candidate{}. Accepted {HOST_FORMS}. List candidates with: hrc session list --json",
                if count == 1 { "" } else { "s" }
            ),
        ));
    }
    if matches.len() > 1 {
        let mut ids = matches
            .iter()
            .take(10)
            .map(|s| {
                format!(
                    "{} ({})",
                    s["hostSessionId"].as_str().unwrap_or("undefined"),
                    s["laneRef"].as_str().unwrap_or("undefined")
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        if matches.len() > 10 {
            ids.push_str(&format!(", … ({} more)", matches.len() - 10));
        }
        return Err(Error::selector(
            SourceCode::Ambiguous,
            format!(
                "selector \"{raw}\" is ambiguous: matched {} host-session targets: {ids}. Retry with an explicit ID from: hrc session list --json",
                matches.len()
            ),
        ));
    }
    Ok(OnSeat {
        id: matches[0]["hostSessionId"]
            .as_str()
            .unwrap_or_default()
            .into(),
        scope: Some(scope),
    })
}

/// Metadata addresses continuity directly; they need not have a live runtime.
pub(crate) fn continuity(raw: &str, client: &Daemon) -> Result<(String, String)> {
    let get_host = |id: &str| -> Result<(String, String)> {
        let row = client.get(
            &format!("/v1/sessions/by-host/{}", crate::client::path_segment(id)),
            &[],
        )?;
        Ok((
            row["scopeRef"].as_str().unwrap_or_default().into(),
            row["laneRef"].as_str().unwrap_or_default().into(),
        ))
    };
    if raw.starts_with("hsid-") || raw.starts_with("hsid_") {
        return get_host(raw);
    }
    let source = if raw.starts_with("agent:") && raw.contains("/lane:") {
        format!("session:{raw}")
    } else {
        raw.into()
    };
    let selector = parse_profile_aware(&source, Some(client), false).map_err(|failure| {
        let e = match failure {
            Failure::Placement(e) => return e,
            Failure::Grammar(e) => e,
        };
        // These handlers use the profile-aware parser directly, while runtime
        // and host resolution wrap parser failures as CliUsageError.
        let prefix = format!("invalid selector \"{source}\": ");
        let Some(reason) = e.message.strip_prefix(&prefix) else { return e; };
        let (kind, position) = match source.split_once(':') {
            Some((p, _)) if ["scope", "session", "host", "runtime", "msg", "seq"].contains(&p) => (match p { "msg" => "message", "seq" => "message-seq", other => other }, p.len()+1),
            Some(_) if !source.contains('@') => ("selector", 0),
            _ => ("target", 0),
        };
        Error { source_code: None, json_message: None, reported: false, message: reason.into(), code: 2, domain: Some(json!({"code":"invalid_selector","message":reason,"detail":{"kind":kind,"position":position,"reason":reason},"usage":true})) }
    })?;
    match selector {
        Selector::Scope(scope, lane) => Ok((scope, lane.unwrap_or_else(|| "main".into()))),
        Selector::Host(id) => get_host(&id),
        _ => get_host(&host(raw, client)?),
    }
}
/// The (scopeRef, laneRef) a scope, session or handle selector names; `None`
/// for object selectors. A lane is present only when the selector carries one.
pub(crate) fn scope_lane(raw: &str, client: &Daemon) -> Result<Option<(String, Option<String>)>> {
    Ok(match parse(raw, Some(client))? {
        Selector::Scope(scope, lane) => Some((scope, lane)),
        _ => None,
    })
}
/// Pure explicit selectors do not need a daemon; bare handles resolve their
/// profile role lazily. Placement failures retain their original message.
pub(crate) fn profile_scope(raw: &str) -> Result<Option<String>> {
    let selector = parse_profile_aware(raw, None, true).map_err(|failure| match failure {
        Failure::Grammar(e) | Failure::Placement(e) => e,
    })?;
    Ok(match selector {
        Selector::Scope(scope, _) => Some(scope),
        _ => None,
    })
}
fn mismatch(raw: &str, received: &str) -> Error {
    Error::selector(
        SourceCode::TypeMismatch,
        format!(
            "selector \"{raw}\" resolved as {received}; expected runtime. Accepted {RUNTIME_FORMS}"
        ),
    )
}
pub(crate) fn scope_filter(raw: &str) -> Result<String> {
    match parse(raw, None)? {
        Selector::Scope(scope, _) => Ok(scope),
        Selector::Runtime(_) => Err(Error::usage(
            "--scope requires a scope ref or target handle, not a runtime selector",
        )),
        Selector::Host(_) => Err(Error::usage(
            "--scope requires a scope ref or target handle, not a host selector",
        )),
        Selector::Message(_) => Err(Error::usage(
            "--scope requires a scope ref or target handle, not a message selector",
        )),
        Selector::Sequence(_) => Err(Error::usage(
            "--scope requires a scope ref or target handle, not a message-seq selector",
        )),
    }
}
