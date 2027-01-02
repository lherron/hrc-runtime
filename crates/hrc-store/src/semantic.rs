//! Canonical raw-ledger-kind to semantic-event-kind mapping (T-18593 Part 2).
//!
//! Shared by the seat record projector (`asOfHrcSeq`, `lastTurn`, `lastActivityAt`),
//! the semantic event page/stream (T-18606), and `contract/hrc-wire.json` generation.
use serde_json::Value;

/// Canonical outcomes of `turn.ended`.
pub const TURN_OUTCOMES: [&str; 5] = ["completed", "failed", "interrupted", "zombied", "reaped"];

/// Canonical outcomes of `submission.settled`.
pub const SUBMISSION_OUTCOMES: [&str; 3] = ["landed", "not_written", "lost"];

/// Canonical states of `activeTurn`.
pub const ACTIVE_TURN_STATES: [&str; 2] = ["accepted", "started"];

/// One semantic event kind and its contract payload fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticKindSpec {
    pub kind: &'static str,
    pub payload_fields: &'static [&'static str],
    /// True when the payload passes through the raw event's existing object shape.
    pub passthrough_payload: bool,
}

/// Every canonical semantic event kind, in spec order.
pub const SEMANTIC_KINDS: &[SemanticKindSpec] = &[
    SemanticKindSpec {
        kind: "submission.admitted",
        payload_fields: &["submissionId", "inputId", "door", "class", "origin"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "submission.settled",
        payload_fields: &[
            "submissionId",
            "door",
            "class",
            "origin",
            "outcome",
            "reason",
            "disposition",
        ],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "turn.started",
        payload_fields: &["startedAt"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "turn.ended",
        payload_fields: &[
            "invocationId",
            "outcome",
            "code",
            "message",
            "reason",
            "retryable",
            "submissionIds",
            "prompts",
            "finalText",
            "finalTextTruncated",
            "contextReading",
        ],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "turn.awaiting_input",
        payload_fields: &[],
        passthrough_payload: true,
    },
    SemanticKindSpec {
        kind: "turn.attention",
        payload_fields: &[],
        passthrough_payload: true,
    },
    SemanticKindSpec {
        kind: "seat.created",
        payload_fields: &["reason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "seat.archived",
        payload_fields: &["reason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "seat.reopened",
        payload_fields: &["reason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "seat.generation_rotated",
        payload_fields: &["from", "to", "reason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "runtime.started",
        payload_fields: &["runtimeState", "endReason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "runtime.ended",
        payload_fields: &["runtimeState", "endReason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "runtime.detached",
        payload_fields: &["runtimeState", "endReason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "runtime.attached",
        payload_fields: &["runtimeState", "endReason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "conversation.cleared",
        payload_fields: &["reason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "conversation.compacted",
        payload_fields: &["reason"],
        passthrough_payload: false,
    },
    SemanticKindSpec {
        kind: "seat.handoff.changed",
        payload_fields: &[],
        passthrough_payload: true,
    },
    SemanticKindSpec {
        kind: "seat.work.changed",
        payload_fields: &[],
        passthrough_payload: true,
    },
    SemanticKindSpec {
        kind: "seat.disposition.changed",
        payload_fields: &[],
        passthrough_payload: true,
    },
    SemanticKindSpec {
        kind: "seat.metadata.changed",
        payload_fields: &[],
        passthrough_payload: true,
    },
    SemanticKindSpec {
        kind: "seat.annotation.changed",
        payload_fields: &[],
        passthrough_payload: true,
    },
    SemanticKindSpec {
        kind: "seat.changed",
        payload_fields: &["cause"],
        passthrough_payload: false,
    },
];

/// Condition gating when a raw ledger `event_kind` produces a semantic kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawCondition {
    /// Always matches this raw kind (when `evidenceOrigin` is absent).
    Always,
    /// `broker.submission.milestone` with `payload.milestone == "accepted"` and `payload.repeated` null/absent.
    AcceptedMilestone,
    /// `turn.zombied` / `turn.reaped` with a non-empty `payload.turnId` (the turn had started).
    HasTurnId,
    /// `session.created` for initial seat creation (`generation <= 1` and `priorHostSessionId` absent).
    InitialSession,
    /// `session.created` for a rotated generation (`generation > 1` or `priorHostSessionId` present).
    RotatedSession,
}

impl RawCondition {
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Always => None,
            Self::AcceptedMilestone => {
                Some("payload.milestone == \"accepted\" && payload.repeated == null")
            }
            Self::HasTurnId => Some("payload.turnId != null"),
            Self::InitialSession => Some("generation <= 1 && payload.priorHostSessionId == null"),
            Self::RotatedSession => Some("generation > 1 || payload.priorHostSessionId != null"),
        }
    }
}

/// One row of the raw `hrc_events.event_kind` -> semantic `kind` table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawToSemanticRow {
    pub raw_kind: &'static str,
    pub semantic_kind: &'static str,
    pub condition: RawCondition,
}

/// Single authoritative table mapping raw `hrc_events.event_kind` rows to semantic kinds.
/// Rows with `evidenceOrigin` always yield `None` regardless of this table.
pub const RAW_TO_SEMANTIC: &[RawToSemanticRow] = &[
    // Submissions
    RawToSemanticRow {
        raw_kind: "broker.submission.milestone",
        semantic_kind: "submission.admitted",
        condition: RawCondition::AcceptedMilestone,
    },
    RawToSemanticRow {
        raw_kind: "submission.settled",
        semantic_kind: "submission.settled",
        condition: RawCondition::Always,
    },
    // Turns
    RawToSemanticRow {
        raw_kind: "turn.started",
        semantic_kind: "turn.started",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "turn.completed",
        semantic_kind: "turn.ended",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "turn.zombied",
        semantic_kind: "turn.ended",
        condition: RawCondition::HasTurnId,
    },
    RawToSemanticRow {
        raw_kind: "turn.reaped",
        semantic_kind: "turn.ended",
        condition: RawCondition::HasTurnId,
    },
    RawToSemanticRow {
        raw_kind: "turn.awaiting_input",
        semantic_kind: "turn.awaiting_input",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "turn.attention",
        semantic_kind: "turn.attention",
        condition: RawCondition::Always,
    },
    // Sessions / seats
    RawToSemanticRow {
        raw_kind: "session.created",
        semantic_kind: "seat.created",
        condition: RawCondition::InitialSession,
    },
    RawToSemanticRow {
        raw_kind: "session.created",
        semantic_kind: "seat.generation_rotated",
        condition: RawCondition::RotatedSession,
    },
    RawToSemanticRow {
        raw_kind: "session.archived",
        semantic_kind: "seat.archived",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.reopened",
        semantic_kind: "seat.reopened",
        condition: RawCondition::Always,
    },
    // Runtimes
    RawToSemanticRow {
        raw_kind: "runtime.created",
        semantic_kind: "runtime.started",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.terminated",
        semantic_kind: "runtime.ended",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.dead",
        semantic_kind: "runtime.ended",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.crashed",
        semantic_kind: "runtime.ended",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.stale",
        semantic_kind: "runtime.ended",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.detached",
        semantic_kind: "runtime.detached",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.attached",
        semantic_kind: "runtime.attached",
        condition: RawCondition::Always,
    },
    // Conversation
    RawToSemanticRow {
        raw_kind: "context.cleared",
        semantic_kind: "conversation.cleared",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "context.compacted",
        semantic_kind: "conversation.compacted",
        condition: RawCondition::Always,
    },
    // Coordination
    RawToSemanticRow {
        raw_kind: "session.handoff.changed",
        semantic_kind: "seat.handoff.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.work.changed",
        semantic_kind: "seat.work.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "participant.disposition_changed",
        semantic_kind: "seat.disposition.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.metadata.changed",
        semantic_kind: "seat.metadata.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.annotation.changed",
        semantic_kind: "seat.annotation.changed",
        condition: RawCondition::Always,
    },
    // Other record-changing events -> seat.changed
    RawToSemanticRow {
        raw_kind: "session.changed",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.continuation_changed",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.continuation_dropped",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.retired",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.restart_armed",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.restart_cancelled",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.restart_executed",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.restart_failed",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.force_new_session",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.generation_auto_rotated",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "session.retitled",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.presentation",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.ensured",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.restarted",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.reassociated",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.settled",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "runtime.interrupted",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "turn.input_resumed",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "turn.accepted",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
    RawToSemanticRow {
        raw_kind: "participant.address_released",
        semantic_kind: "seat.changed",
        condition: RawCondition::Always,
    },
];

/// Map one raw `hrc_events` row into its canonical semantic kind, or `None`
/// if the raw row emits no semantic event.
///
/// Rows carrying `evidenceOrigin` always return `None` (spec Part 2).
pub fn semantic_kind(
    raw_kind: &str,
    evidence_origin: Option<&str>,
    generation: Option<i64>,
    payload: &Value,
) -> Option<&'static str> {
    if evidence_origin.is_some() {
        return None;
    }
    for row in RAW_TO_SEMANTIC {
        if row.raw_kind != raw_kind {
            continue;
        }
        let matches = match row.condition {
            RawCondition::Always => true,
            RawCondition::AcceptedMilestone => {
                payload["milestone"] == "accepted" && payload["repeated"].is_null()
            }
            RawCondition::HasTurnId => payload["turnId"].as_str().is_some_and(|s| !s.is_empty()),
            RawCondition::InitialSession => {
                generation.unwrap_or(1) <= 1 && payload["priorHostSessionId"].is_null()
            }
            RawCondition::RotatedSession => {
                generation.unwrap_or(1) > 1 || !payload["priorHostSessionId"].is_null()
            }
        };
        if matches {
            return Some(row.semantic_kind);
        }
    }
    None
}

/// Raw `event_kind` values that map to `turn.ended`.
pub const TURN_ENDED_RAW_KINDS: [&str; 3] = ["turn.completed", "turn.zombied", "turn.reaped"];

/// Outcome of a `turn.ended` row from its raw `event_kind` and payload.
/// `turn.zombied` and `turn.reaped` carry `turnId` only when the turn had
/// started; rows without one do not produce a `turn.ended`.
pub fn turn_ended_outcome(raw_kind: &str, payload: &Value) -> Option<&'static str> {
    let has_turn_id = payload["turnId"].as_str().is_some_and(|s| !s.is_empty());
    match raw_kind {
        "turn.completed" => {
            if payload["success"] == true {
                Some("completed")
            } else if payload["interrupted"] == true {
                Some("interrupted")
            } else {
                Some("failed")
            }
        }
        "turn.zombied" => has_turn_id.then_some("zombied"),
        "turn.reaped" => has_turn_id.then_some("reaped"),
        _ => None,
    }
}

/// SQL `IN (...)` literal list of all raw `event_kind`s that can ever emit a
/// semantic event (superset before checking `RawCondition` and `evidence_origin IS NULL`).
pub fn semantic_raw_kinds_sql() -> &'static str {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let mut seen = std::collections::BTreeSet::new();
        for row in RAW_TO_SEMANTIC {
            seen.insert(row.raw_kind);
        }
        seen.into_iter()
            .map(|k| format!("'{k}'"))
            .collect::<Vec<_>>()
            .join(",")
    });
    SQL.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn every_raw_row_targets_a_declared_semantic_kind() {
        let declared: HashSet<_> = SEMANTIC_KINDS.iter().map(|s| s.kind).collect();
        assert_eq!(declared.len(), SEMANTIC_KINDS.len());
        for row in RAW_TO_SEMANTIC {
            assert!(
                declared.contains(row.semantic_kind),
                "undeclared semantic kind {}",
                row.semantic_kind
            );
        }
        let mapped: HashSet<_> = RAW_TO_SEMANTIC.iter().map(|r| r.semantic_kind).collect();
        assert_eq!(
            declared, mapped,
            "every declared semantic kind must have at least one raw mapping"
        );
    }

    #[test]
    fn semantic_kind_rules() {
        assert_eq!(
            semantic_kind("turn.completed", Some("retained"), Some(1), &json!({})),
            None
        );
        assert_eq!(
            semantic_kind("turn.tool_call", None, Some(1), &json!({})),
            None
        );
        assert_eq!(
            semantic_kind("runtime.context.updated", None, Some(1), &json!({})),
            None
        );
        assert_eq!(
            semantic_kind(
                "broker.submission.milestone",
                None,
                Some(1),
                &json!({"milestone": "accepted"})
            ),
            Some("submission.admitted")
        );
        assert_eq!(
            semantic_kind(
                "broker.submission.milestone",
                None,
                Some(1),
                &json!({"milestone": "accepted", "repeated": true})
            ),
            None
        );
        assert_eq!(
            semantic_kind(
                "broker.submission.milestone",
                None,
                Some(1),
                &json!({"milestone": "turn_started"})
            ),
            None
        );
        assert_eq!(
            semantic_kind("session.created", None, Some(1), &json!({"created": true})),
            Some("seat.created")
        );
        assert_eq!(
            semantic_kind(
                "session.created",
                None,
                Some(2),
                &json!({"priorHostSessionId": "hsid-1"})
            ),
            Some("seat.generation_rotated")
        );
        assert_eq!(
            turn_ended_outcome("turn.completed", &json!({"success": true})),
            Some("completed")
        );
        assert_eq!(
            turn_ended_outcome("turn.completed", &json!({"interrupted": true})),
            Some("interrupted")
        );
        assert_eq!(
            turn_ended_outcome("turn.completed", &json!({"success": false})),
            Some("failed")
        );
        assert_eq!(
            semantic_kind("turn.zombied", None, Some(1), &json!({})),
            None
        );
        assert_eq!(
            semantic_kind("turn.zombied", None, Some(1), &json!({"turnId": ""})),
            None
        );
        assert_eq!(
            semantic_kind("turn.zombied", None, Some(1), &json!({"turnId": "t-1"})),
            Some("turn.ended")
        );
        assert_eq!(
            semantic_kind("turn.reaped", None, Some(1), &json!({})),
            None
        );
        assert_eq!(
            semantic_kind("turn.reaped", None, Some(1), &json!({"turnId": "t-1"})),
            Some("turn.ended")
        );
        assert_eq!(turn_ended_outcome("turn.zombied", &json!({})), None);
        assert_eq!(
            turn_ended_outcome("turn.zombied", &json!({"turnId": "t-1"})),
            Some("zombied")
        );
        assert_eq!(turn_ended_outcome("turn.reaped", &json!({})), None);
        assert_eq!(
            turn_ended_outcome("turn.reaped", &json!({"turnId": "t-1"})),
            Some("reaped")
        );
    }
}
