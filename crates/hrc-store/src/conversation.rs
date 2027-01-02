use serde_json::Value;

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

/// The continuation provider family, in continuation_ref's vocabulary.
pub fn provider_family(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some("anthropic"),
        "openai" | "codex" | "openai-codex" => Some("openai"),
        "meta" | "muse" => Some("meta"),
        "google" => Some("google"),
        _ => None,
    }
}
