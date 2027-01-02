//! Runtime status vocabularies shared by native readers and controllers.
use std::sync::LazyLock;

/// Rows unavailable for presentation, leases and current runtime discovery.
pub const UNAVAILABLE: [&str; 5] = ["terminated", "dead", "stale", "crashed", "detached"];
/// Final broker projection is still allowed for stale and detached runtimes.
pub const BROKER_TERMINAL: [&str; 3] = ["terminated", "dead", "crashed"];
/// Bun CLI selection retains crashed rows; changing this changes selection results.
pub const SELECTOR_UNAVAILABLE: [&str; 4] = ["terminated", "dead", "stale", "detached"];
/// Monitor runtime-dead includes legacy end states but excludes detached observers.
pub const FORENSIC_TERMINAL: [&str; 8] = [
    "dead",
    "stale",
    "terminated",
    "stopped",
    "failed",
    "disposed",
    "crashed",
    "exited",
];

/// Runtime-list terminal set: `GET /v1/runtimes` hides these unless all=true.
pub const LISTED_TERMINAL: [&str; 10] = [
    "archived",
    "crashed",
    "dead",
    "disposed",
    "exited",
    "failed",
    "stale",
    "stopped",
    "terminal",
    "terminated",
];

/// Canonical session states on the projected seat record (T-18593 Part 1).
pub const SESSION_STATES: [&str; 2] = ["active", "archived"];

/// Canonical collapsed runtime states on the projected seat record and runtime rows.
pub const RUNTIME_STATES: [&str; 7] = [
    "starting",
    "idle",
    "working",
    "awaiting_input",
    "stopping",
    "detached",
    "none",
];

/// Canonical end reasons when `runtimeState == "none"`.
pub const RUNTIME_END_REASONS: [&str; 4] = ["stale", "dead", "crashed", "clean"];

/// One row of the single raw-status -> `(runtimeState, runtimeEndReason)` table.
/// Both the seat/runtime projector and `contract/hrc-wire.json` read this table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusMapping {
    pub raw: &'static str,
    pub runtime_state: &'static str,
    pub runtime_end_reason: Option<&'static str>,
}

pub const STATUS_TABLE: &[StatusMapping] = &[
    StatusMapping {
        raw: "starting",
        runtime_state: "starting",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "ready",
        runtime_state: "idle",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "idle",
        runtime_state: "idle",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "busy",
        runtime_state: "working",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "running",
        runtime_state: "working",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "awaiting_input",
        runtime_state: "awaiting_input",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "stopping",
        runtime_state: "stopping",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "detached",
        runtime_state: "detached",
        runtime_end_reason: None,
    },
    StatusMapping {
        raw: "stale",
        runtime_state: "none",
        runtime_end_reason: Some("stale"),
    },
    StatusMapping {
        raw: "dead",
        runtime_state: "none",
        runtime_end_reason: Some("dead"),
    },
    StatusMapping {
        raw: "crashed",
        runtime_state: "none",
        runtime_end_reason: Some("crashed"),
    },
    StatusMapping {
        raw: "failed",
        runtime_state: "none",
        runtime_end_reason: Some("crashed"),
    },
    StatusMapping {
        raw: "terminated",
        runtime_state: "none",
        runtime_end_reason: Some("clean"),
    },
    StatusMapping {
        raw: "stopped",
        runtime_state: "none",
        runtime_end_reason: Some("clean"),
    },
    StatusMapping {
        raw: "exited",
        runtime_state: "none",
        runtime_end_reason: Some("clean"),
    },
    StatusMapping {
        raw: "disposed",
        runtime_state: "none",
        runtime_end_reason: Some("clean"),
    },
    StatusMapping {
        raw: "archived",
        runtime_state: "none",
        runtime_end_reason: Some("clean"),
    },
    StatusMapping {
        raw: "terminal",
        runtime_state: "none",
        runtime_end_reason: Some("clean"),
    },
];

/// Result of classifying a raw runtime status word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassifiedRuntimeStatus {
    pub runtime_state: &'static str,
    pub runtime_end_reason: Option<&'static str>,
    pub unknown: bool,
}

/// Map HRC's raw runtime `status` word into `(runtimeState, runtimeEndReason)`.
/// Unknown words map to `("none", Some("dead"))` with `unknown: true` so the
/// caller logs the unrecognized status.
pub fn classify_runtime_status(raw: &str) -> ClassifiedRuntimeStatus {
    for row in STATUS_TABLE {
        if row.raw == raw {
            return ClassifiedRuntimeStatus {
                runtime_state: row.runtime_state,
                runtime_end_reason: row.runtime_end_reason,
                unknown: false,
            };
        }
    }
    ClassifiedRuntimeStatus {
        runtime_state: "none",
        runtime_end_reason: Some("dead"),
        unknown: true,
    }
}

/// Live runtime states (excludes `detached` and `none`).
pub fn is_live_runtime_state(state: &str) -> bool {
    matches!(
        state,
        "starting" | "idle" | "working" | "awaiting_input" | "stopping"
    )
}

/// Whether a raw runtime status word represents a live runtime.
pub fn is_live_runtime_status(raw: &str) -> bool {
    is_live_runtime_state(classify_runtime_status(raw).runtime_state)
}

/// Map HRC's raw session `status` word into canonical `sessionState`.
/// A terminated session is `archived`.
pub fn classify_session_state(raw: &str) -> &'static str {
    if raw == "active" {
        "active"
    } else {
        "archived"
    }
}

fn literals(values: &[&str]) -> String {
    values
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// SQL literals generated from the same vocabulary as in-memory availability.
pub fn unavailable_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(|| literals(&UNAVAILABLE));
    SQL.as_str()
}

/// `status NOT IN (<unavailable>)`: the predicate of migration 0131's partial
/// index idx_runtimes_available. The planner matches it textually; keep the
/// list order identical to the migration.
pub fn available_sql() -> &'static str {
    static SQL: LazyLock<String> =
        LazyLock::new(|| format!("status NOT IN ({})", unavailable_sql()));
    SQL.as_str()
}

/// `status NOT IN (<listed terminal>)`: the predicate of migration 0131's
/// partial index idx_runtimes_live, in the migration's order.
pub fn live_sql() -> &'static str {
    static SQL: LazyLock<String> =
        LazyLock::new(|| format!("status NOT IN ({})", literals(&LISTED_TERMINAL)));
    SQL.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabularies_are_exact() {
        assert_eq!(
            UNAVAILABLE,
            ["terminated", "dead", "stale", "crashed", "detached"]
        );
        assert_eq!(BROKER_TERMINAL, ["terminated", "dead", "crashed"]);
        assert_eq!(
            SELECTOR_UNAVAILABLE,
            ["terminated", "dead", "stale", "detached"]
        );
        assert_eq!(
            FORENSIC_TERMINAL,
            [
                "dead",
                "stale",
                "terminated",
                "stopped",
                "failed",
                "disposed",
                "crashed",
                "exited"
            ]
        );
        assert_eq!(
            unavailable_sql(),
            "'terminated','dead','stale','crashed','detached'"
        );
    }

    #[test]
    fn status_table_classifies_every_known_and_unknown_status() {
        for row in STATUS_TABLE {
            let classified = classify_runtime_status(row.raw);
            assert_eq!(classified.runtime_state, row.runtime_state, "{}", row.raw);
            assert_eq!(
                classified.runtime_end_reason, row.runtime_end_reason,
                "{}",
                row.raw
            );
            assert!(!classified.unknown, "{}", row.raw);
            assert!(RUNTIME_STATES.contains(&row.runtime_state));
            if let Some(reason) = row.runtime_end_reason {
                assert!(RUNTIME_END_REASONS.contains(&reason));
            }
        }
        let unknown = classify_runtime_status("mystery_state");
        assert_eq!(unknown.runtime_state, "none");
        assert_eq!(unknown.runtime_end_reason, Some("dead"));
        assert!(unknown.unknown);

        assert!(is_live_runtime_status("starting"));
        assert!(is_live_runtime_status("ready"));
        assert!(is_live_runtime_status("busy"));
        assert!(is_live_runtime_status("awaiting_input"));
        assert!(is_live_runtime_status("stopping"));
        assert!(!is_live_runtime_status("detached"));
        assert!(!is_live_runtime_status("terminated"));
        assert!(!is_live_runtime_status("stale"));

        assert_eq!(classify_session_state("active"), "active");
        assert_eq!(classify_session_state("archived"), "archived");
        assert_eq!(classify_session_state("terminated"), "archived");
    }
}
