//! The summon gate (federation/summon-gate.ts evaluateSummonGate,
//! summon-gate-placement.ts resolveDesignatedHome, summon-capability.ts).
//! Never fails: every session-creation attempt gets a decision.
mod capability;

use super::{Decision, ledger_row, log, policy::policy_for};
use crate::server::Shared;
use capability::capability;
use serde_json::{Value, json};

/// "local" is the deleted sentinel, never a node id (node-id.ts).
fn reserved(node: &str) -> bool {
    node.eq_ignore_ascii_case("local")
}
fn valid_node(node: &str) -> bool {
    !node.is_empty()
        && node.chars().count() <= 64
        && node
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !reserved(node)
}

pub struct Request<'a> {
    pub scope_ref: &'a str,
    pub path: &'static str,
    pub intent: &'static str,
    pub origin: Option<&'static str>,
    /// A participant registering here. Its scope lives where its host process
    /// runs, so no profile placement and no launch capability applies; only
    /// existing authority and the :primary rule can refuse it.
    pub participant_claim: bool,
    pub capability_hint: Option<&'a Value>,
    pub provision: Option<&'a Value>,
}

#[derive(Default)]
pub struct Evaluation {
    pub allow: bool,
    pub reason: &'static str,
    pub retryable: bool,
    pub diagnostic: String,
    pub home: Option<String>,
    pub capability: Option<String>,
    pub capability_source: Option<&'static str>,
    pub registry_binding: Option<Value>,
    /// A refusal's designation record.
    pub birth_designation: Option<Value>,
    /// An allowed virgin establishment's arbitration input.
    pub birth_decision: Option<Decision>,
}

fn allow(reason: &'static str) -> Evaluation {
    Evaluation {
        allow: true,
        reason,
        ..Default::default()
    }
}
fn refuse(reason: &'static str, diagnostic: impl Into<String>) -> Evaluation {
    Evaluation {
        reason,
        diagnostic: diagnostic.into(),
        ..Default::default()
    }
}

/// summon-gate-placement.ts `DesignatedHome`.
struct Designated {
    home: String,
    selection: &'static str,
    /// (kind, key) for a pin or placement home.
    constraint: Option<(&'static str, String)>,
    designation: Option<Value>,
}

fn designation_decision(home: &Designated) -> Option<Decision> {
    Some(match home.selection {
        "pin" => Decision::Supersede("pin".into()),
        "task-default" => Decision::Supersede("task_default".into()),
        "directive" | "configured-default" => Decision::Supersede("default_home_node".into()),
        "explicit-local" => Decision::Supersede("explicit_local".into()),
        "birth-designation" => Decision::Enforce,
        _ => return None,
    })
}
fn permits_remote(home: &Designated) -> bool {
    matches!(
        home.selection,
        "pin" | "task-default" | "directive" | "configured-default"
    )
}

/// summon-gate-placement.ts `placementPinKey`.
fn pin_key(scope: &str) -> Option<String> {
    let (_, project, task) = super::policy::scope_parts(scope);
    Some(format!("{}:{}", project?, task?))
}
fn undeclared(scope: &str, local: &str) -> String {
    [
        format!("No placement declared for {scope}, so this node cannot establish it."),
        String::new(),
        "Add to the agent's agent-profile.toml:".into(),
        String::new(),
        "  [provisioning]".into(),
        format!("  node = \"{local}\""),
        String::new(),
        "Or pin this exact scope to a node:".into(),
        String::new(),
        "  [placement.pins]".into(),
        format!(
            "  \"{}\" = \"{local}\"",
            pin_key(scope).unwrap_or_else(|| "<project>:<task>".into())
        ),
    ]
    .join("\n")
}

/// resolvePlacementDirectiveNode.
// A refusal is the cold path; boxing every construction buys nothing.
#[allow(clippy::result_large_err)]
fn directive(provision: Option<&Value>, known: &[String]) -> Result<Option<String>, Evaluation> {
    let Some(raw) = provision.and_then(|p| p.get("node")) else {
        return Ok(None);
    };
    let Some(node) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(refuse(
            "invalid-provision-value",
            "The provisioning directive \"node\" must name a node id. Spell it as node=<nodeId>.",
        ));
    };
    if reserved(node) {
        return Err(refuse(
            "invalid-provision-value",
            format!(
                "The provisioning directive node=\"{node}\" is invalid: \"local\" is not a node id — the sentinel was deleted, and omitting the directive is what means \"here\". Name a real node."
            ),
        ));
    }
    if !valid_node(node) {
        return Err(refuse(
            "invalid-provision-value",
            format!(
                "The provisioning directive node=\"{node}\" is not a valid node id (allowed: A-Z a-z 0-9 . _ -, up to 64 characters)."
            ),
        ));
    }
    if !known.iter().any(|k| k == node) {
        return Err(refuse(
            "unknown-node",
            format!(
                "The provisioning directive node=\"{node}\" names no node this daemon knows. Known nodes: {}. Add it to the federation peer registry, or name one of those.",
                known.join(", ")
            ),
        ));
    }
    Ok(Some(node.to_owned()))
}

fn conflict(scope: &str, kind: &str, key: &str, declared: &str, directed: &str) -> Evaluation {
    Evaluation {
        home: Some(declared.into()),
        ..refuse(
            "placement-directive-conflict",
            format!(
                "{scope} is declared by {kind} \"{key}\" = \"{declared}\", but the request directs node=\"{directed}\". A directive fills a gap in [placement]; it never moves a declared scope. Summon it on {declared}, or change that declaration."
            ),
        )
    }
}

/// Lance's rule (2026-12-21): every `<agent>@<project>:primary` seat lives on
/// max3, on every node and for every agent. One constant, not per-node config.
pub const PRIMARY_HOME: &str = "max3";
const PRIMARY_RULE: &str =
    "every :primary seat starts on max3, whichever node summons it (Lance, 2026-12-21).";

pub fn is_primary(scope: &str) -> bool {
    hrc_common::scope::ScopeRef::parse(scope).is_ok_and(|s| s.task == Some("primary"))
}

/// A pin or placement home the profile declares for a `:primary` scope.
fn primary_declaration<'a>(
    scope: &str,
    placement: Option<&'a Value>,
) -> Option<(&'static str, String, &'a str)> {
    let placement = placement?;
    if let Some(key) = pin_key(scope)
        && let Some(pin) = placement["pins"][&key].as_str()
    {
        return Some(("[placement.pins]", key, pin));
    }
    super::policy::home_declaration(Some("primary"), &placement["homes"])
        .map(|(key, node)| ("[placement.homes]", key.to_owned(), node))
}

/// resolveDesignatedHome: pin, placement home, directive, explicit_local,
/// provisioning.node (omission means here).
#[allow(clippy::result_large_err)]
fn designated_home(
    scope: &str,
    policy: Option<&Value>,
    local: &str,
    request: &Request<'_>,
    known: &[String],
) -> Result<Designated, Evaluation> {
    let placement = policy.map(|p| &p["placement"]);
    let directed = directive(request.provision, known)?;
    let plain = |home: String, selection| Designated {
        home,
        selection,
        constraint: None,
        designation: None,
    };
    if is_primary(scope) {
        if let Some((kind, key, node)) = primary_declaration(scope, placement)
            && node != PRIMARY_HOME
        {
            return Err(refuse(
                "primary-home-conflict",
                format!(
                    "{scope} is a :primary seat, and {PRIMARY_RULE} The agent profile's {kind} \"{key}\" = \"{node}\" contradicts it. Remove that line."
                ),
            ));
        }
        if let Some(d) = directed.as_deref().filter(|d| *d != PRIMARY_HOME) {
            return Err(conflict(
                scope,
                "the :primary rule",
                "primary",
                PRIMARY_HOME,
                d,
            ));
        }
        return Ok(Designated {
            constraint: Some(("task-default", "primary".into())),
            ..plain(PRIMARY_HOME.into(), "task-default")
        });
    }
    if let (Some(key), Some(placement)) = (pin_key(scope), placement)
        && let Some(pin) = placement["pins"][&key].as_str()
    {
        if reserved(pin) {
            return Err(refuse(
                "invalid-pin",
                format!(
                    "Placement pin \"{key}\" = \"{pin}\" is invalid: \"local\" is not a node id. Name a real node."
                ),
            ));
        }
        if let Some(d) = directed.as_deref().filter(|d| *d != pin) {
            return Err(conflict(scope, "pin", &key, pin, d));
        }
        return Ok(Designated {
            constraint: Some(("pin", key)),
            ..plain(pin.into(), "pin")
        });
    }
    if let Some(placement) = placement
        && let Some((key, node)) = super::policy::home_declaration(
            super::policy::scope_parts(scope).2,
            &placement["homes"],
        )
    {
        if reserved(node) {
            return Err(refuse(
                "invalid-pin",
                format!(
                    "Placement home [placement.homes] \"{key}\" = \"{node}\" is invalid: \"local\" is not a node id. Name a real node."
                ),
            ));
        }
        if let Some(d) = directed.as_deref().filter(|d| *d != node) {
            return Err(conflict(scope, "placement home", key, node, d));
        }
        return Ok(Designated {
            constraint: Some(("task-default", key.into())),
            ..plain(node.into(), "task-default")
        });
    }
    if let Some(node) = directed {
        return Ok(plain(node, "directive"));
    }
    if request.intent == "explicit_local" {
        return Ok(plain(local.into(), "explicit-local"));
    }
    let fallback = policy.and_then(|p| p["provisioning"]["node"].as_str());
    match (fallback, policy) {
        (None, Some(_)) => Ok(plain(local.into(), "local-default")),
        (None, None) => Err(refuse("undeclared-placement", undeclared(scope, local))),
        (Some(node), _) if reserved(node) => Err(refuse(
            "invalid-pin",
            format!(
                "Provisioning node \"{node}\" is invalid: \"local\" is not a node id. Name a real node."
            ),
        )),
        (Some(node), _) => Ok(plain(node.into(), "configured-default")),
    }
}

/// How a designation relates its node to the sender: the sender's home, or
/// the node observed running an unbound sender (T-13508).
fn sender_basis(designation: &Value) -> &'static str {
    if designation["provenance"] == super::registry_listener::OBSERVED_PROVENANCE {
        "the node running"
    } else {
        "the home of"
    }
}

/// applyBirthDesignation: only the last tier, only implicit local summons.
#[allow(clippy::result_large_err)]
async fn birth_designation(
    server: &Shared,
    scope: &str,
    request: &Request<'_>,
    designated: Designated,
    known: &[String],
) -> Result<Designated, Evaluation> {
    if designated.selection != "local-default"
        || request.intent != "implicit"
        || request.origin == Some("federated-establish")
    {
        return Ok(designated);
    }
    let result = match server.federation.designate_birth(server, scope).await {
        None => return Ok(designated),
        Some(Ok(result)) => result,
        Some(Err(error)) => {
            let refused = matches!(error, super::RegistryError::Refused(_));
            return Err(Evaluation {
                retryable: !refused,
                ..refuse(
                    if refused {
                        "registry-refused"
                    } else {
                        "registry-unreachable"
                    },
                    format!(
                        "Cannot designate a birth node for {scope}: {}. Refusing to birth it locally, because a local fallback on every node is the simultaneous birth this designation exists to prevent.",
                        error.message()
                    ),
                )
            });
        }
    };
    if result["kind"] != "designated" {
        return Ok(designated);
    }
    let designation = result["designation"].clone();
    let home = designation["homeNodeId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if !known.contains(&home) {
        return Err(Evaluation {
            retryable: true,
            home: Some(home.clone()),
            birth_designation: Some(designation.clone()),
            ..refuse(
                "designated-home-unreachable",
                format!(
                    "{scope} is designated to {home} (from {} {}, birth envelope {}), which is not a peer this node knows. Nothing here can birth it. Add that peer, or start the scope explicitly on a node that can reach it — an explicit start supersedes the designation.",
                    sender_basis(&designation),
                    designation["senderScopeRef"].as_str().unwrap_or_default(),
                    designation["birthEnvelopeId"].as_str().unwrap_or_default()
                ),
            )
        });
    }
    Ok(Designated {
        home,
        selection: "birth-designation",
        constraint: None,
        designation: Some(designation),
    })
}

async fn virgin_placement(
    server: &Shared,
    scope: &str,
    request: &Request<'_>,
    designated: Designated,
) -> Evaluation {
    let local = server.federation.node_id();
    if request.origin == Some("federated-establish") && !permits_remote(&designated) {
        return Evaluation {
            home: Some(local.into()),
            ..refuse(
                "routed-elsewhere",
                format!(
                    "{scope} has no concrete named-node policy granting remote establishment authority; {} is node-local only.",
                    designated.selection
                ),
            )
        };
    }
    if designated.home == local {
        let decision = designation_decision(&designated);
        return capability(
            server,
            request,
            Evaluation {
                home: Some(designated.home),
                birth_decision: decision,
                ..allow("virgin-establishment")
            },
        )
        .await;
    }
    let home = designated.home.clone();
    if let Some(designation) = designated.designation {
        return Evaluation {
            home: Some(home.clone()),
            ..refuse(
                "birth-designated-elsewhere",
                format!(
                    "{scope} is designated to be born on {home}, following {} {}, which sent its birth envelope {}. This node is {local} and takes no part in the birth; {home} births it from the same ledger insert. An explicit start, a pin, or a +node= dispatch supersedes the designation.",
                    sender_basis(&designation),
                    designation["senderScopeRef"].as_str().unwrap_or_default(),
                    designation["birthEnvelopeId"].as_str().unwrap_or_default()
                ),
            )
        }
        .with_designation(designation);
    }
    match &designated.constraint {
        Some(("task-default", key)) => Evaluation {
            home: Some(home.clone()),
            ..refuse(
                "pin-mismatch",
                format!(
                    "{scope} matches placement home [placement.homes] \"{key}\" = \"{home}\"; it establishes and summons only there. This node is {local}. Summon it on {home}, or change that home line."
                ),
            )
        },
        Some(_) => Evaluation {
            home: Some(home.clone()),
            ..refuse(
                "pin-mismatch",
                format!(
                    "{scope} is pinned to {home}; it establishes and summons only there. This node is {local}. Summon it on {home}, or change the pin."
                ),
            )
        },
        None => Evaluation {
            home: Some(home.clone()),
            ..refuse(
                "routed-elsewhere",
                format!(
                    "{scope} routes to {home} by provisioning.node; this node is {local}. Summon it on {home}."
                ),
            )
        },
    }
}

impl Evaluation {
    fn with_designation(mut self, designation: Value) -> Self {
        self.birth_designation = Some(designation);
        self
    }
}

/// The home a virgin birth of `request.scope_ref` is designated to: policy,
/// participant-only, pin / placement home / :primary / directive / profile
/// default, then a mail birth's designation. `decide` and the kernel summon's
/// router (T-17118) share it, so a summon goes where the claim will.
#[allow(clippy::result_large_err)]
async fn designation(
    server: &Shared,
    scope: &str,
    request: &Request<'_>,
) -> Result<Designated, Evaluation> {
    let local = server.federation.node_id();
    let policy = if request.participant_claim {
        None
    } else {
        policy_for(server, scope)
            .await
            .for_gate()
            .map_err(|detail| Evaluation {
                retryable: true,
                ..refuse(
                    "policy-unavailable",
                    format!("Cannot resolve placement policy for {scope}: {detail}"),
                )
            })?
    };
    if policy
        .as_ref()
        .is_some_and(|p| p["placement"]["launch"] == "participant-only")
    {
        return Err(refuse(
            "participant-only",
            format!(
                "{scope} is participant-only, no seat registered. Register its direct participant before sending mail to this scope."
            ),
        ));
    }
    let known = server.federation.known_node_ids();
    let designated = designated_home(scope, policy.as_ref(), local, request, &known)?;
    birth_designation(server, scope, request, designated, &known).await
}

/// The node an implicit kernel summon of `scope` is designated to, for an
/// unbound scope; `None` when the gate would refuse, so the claim refuses
/// here with its own code.
pub async fn summon_designation(
    server: &Shared,
    scope: &str,
    provision: Option<&Value>,
) -> Option<String> {
    let request = Request {
        scope_ref: scope,
        path: "/v1/runtimes/start",
        intent: "implicit",
        origin: None,
        participant_claim: false,
        capability_hint: None,
        provision,
    };
    designation(server, scope, &request)
        .await
        .ok()
        .map(|d| d.home)
}

/// The decision, before mode and logging (summon-gate.ts `decide`).
async fn decide(server: &Shared, request: &Request<'_>) -> Evaluation {
    let scope = request.scope_ref.trim();
    if scope.is_empty() || hrc_common::scope::validate_scope(scope).is_err() {
        return allow("non-agent-scope");
    }
    let node = &server.federation;
    let local = node.node_id();
    let row = match server.read() {
        Ok(db) => ledger_row(&db.sqlite, scope),
        Err(error) => {
            return Evaluation {
                retryable: true,
                ..refuse(
                    "placement-read-failed",
                    format!("Could not read local placement for {scope}: {error}"),
                )
            };
        }
    };
    if row.as_ref().is_some_and(|r| r.state == "retired") {
        // Retirement bars this node only. Name the home the scope moved to, so
        // that a start can go there.
        if let Ok(Some(bound)) = node.consult(scope).await
            && bound.home != local
        {
            return Evaluation {
                home: Some(bound.home.clone()),
                ..refuse(
                    "scope-retired",
                    format!(
                        "{scope} is permanently retired on {local} and now lives on {}. Summon it there.",
                        bound.home
                    ),
                )
            };
        }
        return refuse(
            "scope-retired",
            format!(
                "{scope} is permanently retired on {local}; establish it fresh on another node after the shared binding is absent."
            ),
        );
    }
    if let Some(row) = row.filter(|r| r.state == "active") {
        if row.binding.home == local {
            return capability(
                server,
                request,
                Evaluation {
                    home: Some(row.binding.home),
                    ..allow("local-authority")
                },
            )
            .await;
        }
        return Evaluation {
            home: Some(row.binding.home.clone()),
            ..refuse(
                "bound-elsewhere",
                format!(
                    "{scope} is homed on {}, not this node ({local}). Summon it there.",
                    row.binding.home
                ),
            )
        };
    }
    match node.consult(scope).await {
        Err(super::RegistryError::Refused(code)) => {
            let status = match code {
                "unauthorized" => 401,
                "authenticated_node_mismatch" => 403,
                _ => 400,
            };
            return refuse(
                "registry-refused",
                format!(
                    "The binding registry refused this node's consult for {scope} ({status} {code}). This is a configuration defect, not a transient failure — retrying will not help. Check this node's peer entry and bearer token in federation.json."
                ),
            );
        }
        Err(error) => {
            return Evaluation {
                retryable: true,
                ..refuse(
                    "registry-unreachable",
                    format!(
                        "Cannot reach the binding registry to establish {scope} ({}). Refusing rather than risking a second authority for this scope; retry once the registry node is reachable.",
                        error.message()
                    ),
                )
            };
        }
        Ok(Some(bound)) => {
            let binding = json!({"scopeRef":scope,"homeNodeId":bound.home,"createdAt":bound.created_at,"updatedAt":bound.updated_at});
            if bound.home == local {
                return capability(
                    server,
                    request,
                    Evaluation {
                        home: Some(bound.home),
                        registry_binding: Some(binding),
                        ..allow("registry-bound-local")
                    },
                )
                .await;
            }
            return Evaluation {
                home: Some(bound.home.clone()),
                ..refuse(
                    "bound-elsewhere",
                    format!(
                        "{scope} is already established on {}. A placement policy edit alone never grants this node authority.",
                        bound.home
                    ),
                )
            };
        }
        Ok(None) => {}
    }
    let designated = match designation(server, scope, request).await {
        Ok(d) => d,
        Err(refusal) => return refusal,
    };
    virgin_placement(server, scope, request, designated).await
}

/// evaluateSummonGate: dark when unconfigured or off; refusals are logged in
/// advisory and enforce alike. Returns (evaluation, enforced).
pub async fn evaluate(server: &Shared, request: &Request<'_>) -> (Evaluation, bool) {
    let config = &server.federation.config;
    if !config.source_exists || config.gate_mode == "off" {
        return (allow("gate-dark"), false);
    }
    let evaluation = decide(server, request).await;
    let enforced = config.gate_mode == "enforce" && !evaluation.allow;
    if !evaluation.allow {
        let mut data = json!({"path":request.path,"scopeRef":request.scope_ref,"reason":evaluation.reason,"wouldBeDecision":"refuse","enforced":enforced,"mode":config.gate_mode,"retryable":evaluation.retryable,"localNodeId":server.federation.node_id()});
        if let Some(home) = &evaluation.home {
            data["homeNodeId"] = home.clone().into();
        }
        if let Some(c) = &evaluation.capability {
            data["capability"] = c.clone().into();
        }
        if let Some(s) = evaluation.capability_source {
            data["capability_source"] = s.into();
        }
        data["intent"] = request.intent.into();
        data["intentSource"] = "typed".into();
        data["diagnostic"] = evaluation.diagnostic.clone().into();
        log("warn", "federation.summon_gate.refusal", data);
    }
    (evaluation, enforced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::turns::admission::tests::{binding, server};

    #[tokio::test]
    async fn evaluate_decision_table() -> anyhow::Result<()> {
        evaluate_cases().await?;
        placement_cases().await?;
        registry_local_case().await
    }
    async fn evaluate_cases() -> anyhow::Result<()> {
        // Mode, config presence, scope, ledger home/state, capability hint,
        // expected reason/allow/enforced/retryable. No shared daemon is used.
        let rows = [
            (
                "enforce",
                false,
                "",
                None,
                false,
                false,
                "gate-dark",
                true,
                false,
                false,
            ),
            (
                "off",
                true,
                "",
                None,
                false,
                false,
                "gate-dark",
                true,
                false,
                false,
            ),
            (
                "enforce",
                true,
                "",
                None,
                false,
                false,
                "non-agent-scope",
                true,
                false,
                false,
            ),
            (
                "enforce",
                true,
                "invalid",
                None,
                false,
                false,
                "non-agent-scope",
                true,
                false,
                false,
            ),
            (
                "enforce",
                true,
                "agent:test",
                Some("test-node"),
                true,
                false,
                "scope-retired",
                false,
                true,
                false,
            ),
            (
                "enforce",
                true,
                "agent:test",
                Some("other"),
                false,
                false,
                "bound-elsewhere",
                false,
                true,
                false,
            ),
            (
                "advisory",
                true,
                "agent:test",
                Some("other"),
                false,
                false,
                "bound-elsewhere",
                false,
                false,
                false,
            ),
            (
                "enforce",
                true,
                "agent:test",
                None,
                false,
                false,
                "registry-unreachable",
                false,
                true,
                true,
            ),
            (
                "advisory",
                true,
                "agent:test",
                None,
                false,
                false,
                "registry-unreachable",
                false,
                false,
                true,
            ),
            (
                "enforce",
                true,
                "agent:test",
                Some("test-node"),
                false,
                false,
                "local-authority",
                true,
                false,
                false,
            ),
            (
                "enforce",
                true,
                "agent:test",
                Some("test-node"),
                false,
                true,
                "capability-project-checkout-missing",
                false,
                true,
                false,
            ),
        ];
        for (
            mode,
            configured,
            scope,
            home,
            retired,
            missing,
            reason,
            allowed,
            enforced,
            retryable,
        ) in rows
        {
            let (scratch, server) = server(mode, configured)?;
            if let Some(home) = home {
                binding(&server, scope, home, retired)?;
            }
            let hint = json!({"placement":{"agentRoot":scratch.root,"projectRoot":if missing { scratch.root.join("absent") } else { scratch.root.clone() }},"harness":{"id":null}});
            let request = Request {
                scope_ref: scope,
                path: "/v1/sessions/resolve",
                intent: "implicit",
                origin: None,
                participant_claim: false,
                capability_hint: Some(&hint),
                provision: None,
            };
            let (evaluation, actual_enforced) = evaluate(&server, &request).await;
            assert_eq!(
                (
                    evaluation.reason,
                    evaluation.allow,
                    actual_enforced,
                    evaluation.retryable
                ),
                (reason, allowed, enforced, retryable),
                "{mode} {scope} {home:?}: {}",
                evaluation.diagnostic
            );
            assert_eq!(evaluation.home.as_deref(), home.filter(|_| !retired));
            if missing {
                assert_eq!(evaluation.capability.as_deref(), Some("project-checkout"));
                assert_eq!(evaluation.capability_source, Some("presence-heuristic"));
            }
        }
        Ok(())
    }
    async fn placement_cases() -> anyhow::Result<()> {
        // Placement decisions use the same evaluator's pure policy stage. Keep
        // these isolated from ASP profile discovery and remote registry IO.
        let (scratch, server) = server("enforce", true)?;
        let hint = json!({"placement":{"agentRoot":scratch.root},"harness":{"id":null}});
        let scope = "agent:test:project:fixture:task:work";
        let known = vec!["test-node".into(), "other".into()];
        let rows = [
            (None, None, "implicit", None, "undeclared-placement"),
            (
                None,
                Some(json!({"node":false})),
                "implicit",
                None,
                "invalid-provision-value",
            ),
            (
                None,
                Some(json!({"node":"local"})),
                "implicit",
                None,
                "invalid-provision-value",
            ),
            (
                None,
                Some(json!({"node":"bad node"})),
                "implicit",
                None,
                "invalid-provision-value",
            ),
            (
                None,
                Some(json!({"node":"unknown"})),
                "implicit",
                None,
                "unknown-node",
            ),
            (
                Some(json!({"placement":{"pins":{"fixture:work":"local"}}})),
                None,
                "implicit",
                None,
                "invalid-pin",
            ),
            (
                Some(json!({"placement":{"pins":{"fixture:work":"test-node"}}})),
                Some(json!({"node":"other"})),
                "implicit",
                None,
                "placement-directive-conflict",
            ),
            (
                Some(json!({"placement":{"pins":{"fixture:work":"other"}}})),
                None,
                "implicit",
                None,
                "pin-mismatch",
            ),
            (
                Some(json!({"placement":{"homes":{"work":"other"}}})),
                None,
                "implicit",
                None,
                "pin-mismatch",
            ),
            (
                Some(json!({"placement":{"homes":{"work":"local"}}})),
                None,
                "implicit",
                None,
                "invalid-pin",
            ),
            (
                Some(json!({"placement":{"homes":{"work":"test-node"}}})),
                Some(json!({"node":"other"})),
                "implicit",
                None,
                "placement-directive-conflict",
            ),
            (
                None,
                Some(json!({"node":"other"})),
                "implicit",
                None,
                "routed-elsewhere",
            ),
            (
                Some(json!({"provisioning":{"node":"other"}})),
                None,
                "implicit",
                None,
                "routed-elsewhere",
            ),
            (
                Some(json!({"provisioning":{"node":"local"}})),
                None,
                "implicit",
                None,
                "invalid-pin",
            ),
            (None, None, "explicit_local", None, "virgin-establishment"),
            (
                Some(json!({"placement":{}})),
                None,
                "implicit",
                None,
                "virgin-establishment",
            ),
            (
                Some(json!({"placement":{}})),
                None,
                "implicit",
                Some("federated-establish"),
                "routed-elsewhere",
            ),
            (
                None,
                Some(json!({"node":"test-node"})),
                "implicit",
                Some("federated-establish"),
                "virgin-establishment",
            ),
        ];
        for (policy, provision, intent, origin, reason) in rows {
            let request = Request {
                scope_ref: scope,
                path: "/v1/sessions/resolve",
                intent,
                origin,
                participant_claim: false,
                capability_hint: Some(&hint),
                provision: provision.as_ref(),
            };
            let evaluation =
                match designated_home(scope, policy.as_ref(), "test-node", &request, &known) {
                    Err(refusal) => refusal,
                    Ok(designated) => virgin_placement(&server, scope, &request, designated).await,
                };
            assert_eq!(
                evaluation.reason, reason,
                "policy={policy:?}, provision={provision:?}"
            );
            assert_eq!(evaluation.allow, reason == "virgin-establishment");
        }
        Ok(())
    }
    async fn registry_local_case() -> anyhow::Result<()> {
        // The registry-local variant must carry its concrete binding, rather
        // than silently degrading to local-authority or virgin placement.
        let (scratch, mut server) = server("enforce", true)?;
        let mut config = server.federation.config.clone();
        config.registry_host = Some("test-node".into());
        config.registry_bind = Some("http://127.0.0.1:1".into());
        std::sync::Arc::get_mut(&mut server)
            .expect("unshared test server")
            .federation = super::super::Node::new(config, &scratch.root.join("state"), false)?;
        server
            .federation
            .registry_db
            .as_ref()
            .expect("local registry")
            .lock()
            .expect("registry lock")
            .execute(
                "INSERT INTO binding_registry VALUES('agent:test','test-node','created','updated')",
                [],
            )?;
        let hint = json!({"placement":{"agentRoot":scratch.root},"harness":{"id":null}});
        let request = Request {
            scope_ref: "agent:test",
            path: "/v1/sessions/resolve",
            intent: "implicit",
            origin: None,
            participant_claim: false,
            capability_hint: Some(&hint),
            provision: None,
        };
        let (evaluation, enforced) = evaluate(&server, &request).await;
        assert_eq!(
            (evaluation.reason, evaluation.allow, enforced),
            ("registry-bound-local", true, false)
        );
        assert_eq!(
            evaluation.registry_binding,
            Some(
                json!({"scopeRef":"agent:test","homeNodeId":"test-node","createdAt":"created","updatedAt":"updated"})
            )
        );
        Ok(())
    }
}
