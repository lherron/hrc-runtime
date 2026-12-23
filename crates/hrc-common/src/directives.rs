//! The provisioning directives after a scope's first `+`
//! (`clod@proj:T-1+node=svc+model=opus`): one parser for the CLI, the
//! declaration door's `materializationIntent` and the kernel summon's keys.
use serde_json::{Map, Value};

/// The keys a caller may set. `yolo` and `sandbox` are profile-only.
pub const KEYS: [&str; 8] = [
    "harness",
    "model_provider",
    "model",
    "reasoning_effort",
    "presentation",
    "node",
    "approval",
    "remote",
];
const DENIED: [&str; 2] = ["yolo", "sandbox"];
const BOOLEANS: [&str; 2] = ["presentation", "remote"];

/// `key=value` directives joined by `+`, as the `provision` object the
/// declaration door takes. Anything else is refused, never skipped.
pub fn parse(block: &str) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for t in block.split('+') {
        if t.is_empty() {
            return Err("empty provisioning directive: expected \"+key=value\" or a bare token from a closed namespace".into());
        }
        let Some((k, v)) = t.split_once('=') else {
            return Err(format!(
                "unknown provisioning directive \"{t}\": bare tokens resolve only inside the closed namespaces (registered model aliases, reasoning effort values); every other key must be spelled \"key=value\" (node= is explicit-only)"
            ));
        };
        if DENIED.contains(&k) {
            return Err(format!(
                "provisioning directive \"{t}\" is denied: \"{k}\" can only be set in the agent profile (denied keys: yolo, sandbox)"
            ));
        }
        if !KEYS.contains(&k) {
            return Err(format!(
                "unknown provisioning key \"{k}\" in directive \"{t}\"{}; overridable keys: {}",
                if k.contains('.') {
                    " — nested harness tables are profile-only and the grammar has no dotted keys"
                } else {
                    ""
                },
                KEYS.join(", ")
            ));
        }
        if v.is_empty() {
            return Err(format!("provisioning directive \"{t}\" has an empty value"));
        }
        let value = match (BOOLEANS.contains(&k), v) {
            (false, _) => v.into(),
            (true, "true") => true.into(),
            (true, "false") => false.into(),
            (true, _) => {
                return Err(format!(
                    "invalid value \"{v}\" for provisioning key \"{k}\": expected true or false"
                ));
            }
        };
        if out.insert(k.into(), value).is_some() {
            return Err(format!(
                "provisioning key \"{k}\" is set more than once in the directive block"
            ));
        }
    }
    Ok(out)
}
