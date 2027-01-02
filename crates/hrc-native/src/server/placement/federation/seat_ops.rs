//! The seat operations table (T-17513): one row for every route this daemon
//! serves on `hrc.sock`, saying where a request for a seat runs.
//!
//! The daemon serves a route only if it has a row here, so a new route has to
//! say which of these it is:
//! - `Travels`: `sender::send` runs it on the seat's home. The row's `Op`s are
//!   the whole list of what another node may do to a seat, beside the relayed
//!   routes.
//! - `Relayed`: keyed by scope and relayed to the home as it came, by
//!   `routing.rs`, or by `seat_stream_carry` for a stream.
//! - `Local`: about one seat or runtime, and served only on its own node.
//! - `NotSeat`: about a node, the fleet, or many seats at once.
use Reach::{Local, NotSeat, Relayed, Travels};
use std::time::Duration;

/// What the home's health answer must say before the request is sent.
#[derive(Clone, Copy)]
pub enum Needs {
    /// Ask nothing first.
    Nothing,
    /// Every one of these `capabilities` is `true`.
    Capabilities(&'static [&'static str]),
    /// `capabilities.seatOps` lists the operation, and
    /// `POST /v1/federation/seat-op` runs it.
    SeatOp(SeatOp),
}

/// The operations that share one peer route.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SeatOp {
    Terminate,
    ClearContext,
    DropContinuation,
    Capture,
    CaptureBySelector,
    LiteralInput,
    Steer,
}

/// How the home's answer is read.
#[derive(Clone, Copy)]
pub enum Reads {
    /// JSON. A 404 `not_found` means that the home has no such route.
    Json,
    /// JSON. Any 404 means that the home has no such route.
    JsonNo404,
    /// Status and body as they came, readable or not.
    AsIs,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Effect {
    Read,
    Write,
}

/// One operation that another node may run on a seat's home.
pub struct Op {
    pub name: &'static str,
    /// The peer route that serves it.
    pub path: &'static str,
    /// What an error calls it.
    pub label: &'static str,
    pub needs: Needs,
    pub reads: Reads,
    pub timeout: Duration,
    pub effect: Effect,
}

const fn op(
    name: &'static str,
    path: &'static str,
    label: &'static str,
    needs: Needs,
    seconds: u64,
) -> Op {
    Op {
        name,
        path,
        label,
        needs,
        reads: Reads::Json,
        timeout: Duration::from_secs(seconds),
        effect: Effect::Write,
    }
}

const SEAT_FORWARD: Needs = Needs::Capabilities(&["seatForward"]);
const SEAT_FORWARD_LABEL: &str = "seat forwarding";
/// A cold start on the home resolves, places and births the seat; a restart
/// door waits for its outcome. Both are bounded by the home's own work.
const START_SECONDS: u64 = 180;

pub static EXACT_START: Op = Op {
    reads: Reads::JsonNo404,
    ..op(
        "exact-start",
        "/v1/federation/exact-start",
        "exact-scope provisioning",
        Needs::Capabilities(&["exactStart"]),
        10,
    )
};
pub static FENCED_STEER: Op = op(
    "fenced-steer",
    super::steer::PATH,
    "fenced steer",
    Needs::Capabilities(&["fencedSteer"]),
    30,
);
pub static SEAT_IMAGE: Op = op(
    "seat-image",
    super::seat_image::PATH,
    "seat image",
    Needs::Capabilities(&["seatImage"]),
    60,
);
pub static SEAT_SUMMON: Op = op(
    "seat-summon",
    super::seat_forward::SUMMON_PATH,
    SEAT_FORWARD_LABEL,
    SEAT_FORWARD,
    START_SECONDS,
);
pub static SEAT_DOOR: Op = op(
    "seat-door",
    super::seat_forward::DOOR_PATH,
    SEAT_FORWARD_LABEL,
    SEAT_FORWARD,
    START_SECONDS,
);
/// A home that doesn't know this mode would take it for another revival.
pub static SESSION_REPLACE: Op = op(
    "session-replace",
    super::seat_forward::DOOR_PATH,
    "resuming an earlier session",
    Needs::Capabilities(&["sessionReplace"]),
    START_SECONDS,
);
/// The caller names the home in `node`.
pub static INTERRUPT: Op = Op {
    reads: Reads::AsIs,
    ..op(
        "interrupt",
        "/v1/federation/interrupt",
        "interrupt",
        Needs::Nothing,
        30,
    )
};

const fn seat_op(name: &'static str, kind: SeatOp, seconds: u64, effect: Effect) -> Op {
    Op {
        effect,
        ..op(
            name,
            super::seat_op::PATH,
            name,
            Needs::SeatOp(kind),
            seconds,
        )
    }
}
pub static TERMINATE: Op = seat_op("terminate", SeatOp::Terminate, 90, Effect::Write);
/// `relaunch` starts a runtime.
pub static CLEAR_CONTEXT: Op = seat_op("clear-context", SeatOp::ClearContext, 180, Effect::Write);
pub static DROP_CONTINUATION: Op = seat_op(
    "drop-continuation",
    SeatOp::DropContinuation,
    90,
    Effect::Write,
);
pub static CAPTURE: Op = seat_op("capture", SeatOp::Capture, 20, Effect::Read);
pub static CAPTURE_BY_SELECTOR: Op = seat_op(
    "capture-by-selector",
    SeatOp::CaptureBySelector,
    20,
    Effect::Read,
);
pub static LITERAL_INPUT: Op = seat_op("literal-input", SeatOp::LiteralInput, 90, Effect::Write);
/// A steer without fences. It can start an idle seat.
pub static STEER: Op = seat_op("steer", SeatOp::Steer, 90, Effect::Write);

pub enum Reach {
    Travels(&'static [&'static Op]),
    Relayed,
    /// Why it does not travel, for the reader who wants it to.
    Local(#[cfg_attr(not(test), expect(dead_code))] &'static str),
    NotSeat,
}
pub struct Route {
    pub method: &'static str,
    pub path: &'static str,
    pub reach: Reach,
}

const MESSAGE: &str = "A message to a seat on another node is a steer, because delivery always steers. This route holds a connection for a turn or acts on this node's own queue.";
const DIAGNOSIS: &str = "Operator diagnosis of one node's own runtimes.";
const EVIDENCE: &str = "One node's own broker evidence. A scoped event read travels.";
const ATTACH: &str =
    "A terminal attaches through /v1/streams/open, which already carries to the home.";
const ATTACHED_RUN: &str = "Starts a run in the caller's own terminal, on this node.";
const OWN_HANDOFF: &str =
    "A seat writes and acknowledges its own handoffs, on the node it runs on.";
const TRANSCRIPT: &str = "Transcript search and loading stay on the node that holds the store.";
const PARTICIPANT: &str =
    "An external host registers its address with the daemon on its own machine.";
const HOOK: &str = "A harness calls it on the node it runs on.";
const BY_ID: &str =
    "It names no scope to find a home by. The recap module reads it from the home's peer listener.";

const REVIVAL_READ: &str = "`mode=replace` names a scope and is read on its home. The other modes are read by id, on one node.";

const fn row(method: &'static str, path: &'static str, reach: Reach) -> Route {
    Route {
        method,
        path,
        reach,
    }
}
/// A `:name` segment in a path matches as `matches` says.
const BY_HOST: &str = "/v1/sessions/by-host/:hostSessionId";
const RUNTIME_SEAT: &str = "/v1/runtimes/:runtimeId/seat";

#[rustfmt::skip]
pub static ROUTES: &[Route] = &[
    // Start, end and change a seat.
    row("POST", "/v1/runtimes/start", Travels(&[&EXACT_START])),
    row("POST", hrc_domain::summon::ROUTE, Travels(&[&SEAT_SUMMON])),
    row("POST", "/v1/seats/restart", Travels(&[&SEAT_DOOR])),
    row("POST", "/v1/seats/force-new-session", Travels(&[&SEAT_DOOR])),
    row("POST", crate::server::revival::ROUTE, Travels(&[&SEAT_DOOR, &SESSION_REPLACE])),
    row("POST", "/v1/terminate", Travels(&[&TERMINATE])),
    row("POST", "/v1/clear-context", Travels(&[&CLEAR_CONTEXT])),
    row("POST", "/v1/sessions/drop-continuation", Travels(&[&DROP_CONTINUATION])),
    row("POST", "/v1/sessions/restart", Local("Restarts from other nodes use /v1/seats/restart, which travels.")),
    row("POST", "/v1/sessions/resume-continuation", Local("A summon with `continuation` travels and does this on the home.")),
    row("POST", "/v1/runtimes/restart-self", Local("A seat arms its own restart, on the node it runs on.")),
    row("POST", "/v1/runtimes/retire", Local("Each node's kernel runs the retirement module for its own seats.")),
    row("POST", "/v1/federation/retire", Local("The home gives up its own binding. No other node can.")),
    row("POST", "/v1/targets/ensure", Local("A summon travels and does this on the home.")),
    // Send to a seat.
    row("POST", "/v1/submissions/steer", Travels(&[&FENCED_STEER, &STEER])),
    row("POST", "/v1/interrupt", Travels(&[&INTERRUPT])),
    row("POST", "/v1/literal-input/by-selector", Travels(&[&LITERAL_INPUT])),
    row("POST", super::seat_image::ROUTE, Travels(&[&SEAT_IMAGE])),
    row("POST", "/v1/submissions/enqueue", Local(MESSAGE)),
    row("POST", "/v1/submissions/invoke", Local(MESSAGE)),
    row("POST", "/v1/submissions/preempt", Local(MESSAGE)),
    row("POST", "/v1/submissions/preempt/admission", Local(MESSAGE)),
    row("POST", "/v1/submissions/withdraw", Local(MESSAGE)),
    row("GET", "/v1/submissions/receipt", Relayed),
    row("GET", "/v1/seats/summon/receipt", NotSeat),
    row("POST", "/v1/turns", Local(MESSAGE)),
    row("POST", "/v1/active-run-contributions", Local(MESSAGE)),
    row("POST", "/v1/messages/turn-handoff", Local(MESSAGE)),
    // Look at a seat.
    row("GET", "/v1/capture", Travels(&[&CAPTURE])),
    row("POST", "/v1/capture/by-selector", Travels(&[&CAPTURE_BY_SELECTOR])),
    row("GET", "/v1/streams/open", Relayed),
    row("GET", "/v1/sessions", Relayed),
    row("GET", "/v1/sessions/get", Relayed),
    row("GET", crate::server::generations::ROUTE, Relayed),
    row("POST", "/v1/sessions/resolve", Relayed),
    row("GET", "/v1/sessions/metadata", Relayed),
    row("PATCH", "/v1/sessions/metadata", Relayed),
    row("GET", "/v1/sessions/work", Relayed),
    row("PUT", "/v1/sessions/work", Relayed),
    row("GET", "/v1/sessions/annotations", Relayed),
    row("PUT", "/v1/sessions/annotations", Relayed),
    row("POST", "/v1/sessions/annotations/delete", Relayed),
    row("POST", "/v1/sessions/annotations/act", Relayed),
    // Relayed with an exact `scopeRef`. Without one it lists this node.
    row("GET", "/v1/runtimes", Relayed),
    row("GET", "/v1/runs", Relayed),
    row("GET", "/v1/events/tail", Relayed),
    row("GET", "/v1/events/bounded-stream", Relayed),
    row("POST", "/v1/seat-handoffs", Local(OWN_HANDOFF)),
    row("POST", "/v1/seat-handoffs/acknowledge", Local(OWN_HANDOFF)),
    row("GET", "/v1/seat-handoffs", Relayed),
    row("GET", "/v1/seat-handoffs/get", Relayed),
    row("POST", "/v1/runtimes/attach", Local(ATTACH)),
    row("GET", "/v1/attach", Local(ATTACH)),
    row("POST", "/v1/surfaces/bind", Local(ATTACH)),
    row("POST", "/v1/runs/prepare-attached", Local(ATTACHED_RUN)),
    row("POST", "/v1/runs/resume-attached", Local(ATTACHED_RUN)),
    row("POST", "/v1/runtimes/capture/status", Local(DIAGNOSIS)),
    row("POST", "/v1/runtimes/inspect", Local(DIAGNOSIS)),
    row("POST", "/v1/runtimes/broker/inspect", Local(DIAGNOSIS)),
    row("GET", "/v1/runtime-diagnostics", Local(DIAGNOSIS)),
    row("GET", RUNTIME_SEAT, Local(DIAGNOSIS)),
    row("GET", "/v1/doctor", Local(DIAGNOSIS)),
    row("GET", "/v1/broker-stats", Local(EVIDENCE)),
    row("GET", "/v1/broker-forensics", Local(EVIDENCE)),
    row("GET", "/v1/broker-events", Local(EVIDENCE)),
    row("GET", "/v1/broker-events/query", Local(EVIDENCE)),
    row("GET", "/v1/broker-events/follow", Local(EVIDENCE)),
    row("GET", "/v1/targets/by-session-ref", Local("/v1/sessions/get travels and answers for the same seat.")),
    row("GET", "/v1/sessions/attention", Local("The home's kernel derives it from the home's own ledger.")),
    row("GET", BY_HOST, Local(BY_ID)),
    row("GET", crate::server::revival::ROUTE, Local(REVIVAL_READ)),
    row("GET", "/v1/transcript-turns", Local("Peers read one named seat's kept turns from its home's peer listener.")),
    row("POST", "/v1/transcript-turns", Local(TRANSCRIPT)),
    row("POST", "/v1/transcript-search", Local(TRANSCRIPT)),
    row("POST", "/v1/recovered-prompts", Local(TRANSCRIPT)),
    // Called from the seat's own node.
    row("POST", "/v1/participants/attach", Local(PARTICIPANT)),
    row("POST", "/v1/participants/register", Local(PARTICIPANT)),
    row("POST", "/v1/participants/release", Local(PARTICIPANT)),
    row("POST", "/v1/participants/unpark", Local(PARTICIPANT)),
    row("POST", "/v1/events/append", Local(HOOK)),
    row("POST", "/v1/internal/mail/stop-decision", Local(HOOK)),
    row("POST", "/v1/internal/mail/hint-decision", Local(HOOK)),
    // Many seats at once.
    row("GET", "/v1/seats/get", Local("Answers for this node only; a client asks each node directly.")),
    row("POST", "/v1/seats/read", NotSeat),
    row("GET", "/v1/seats/page", NotSeat),
    row("POST", "/v1/runtimes/read", NotSeat),
    row("GET", "/v1/runtimes/live-refs", NotSeat),
    row("POST", "/v1/sessions/read", NotSeat),
    row("POST", crate::server::member_continuities::ROUTE, NotSeat),
    row("POST", crate::server::annotation_presence::ROUTE, NotSeat),
    row("GET", "/v1/sessions/page", NotSeat),
    row("GET", "/v1/sessions/facets", NotSeat),
    row("GET", "/v1/targets", NotSeat),
    row("GET", "/v1/events", NotSeat),
    row("GET", "/v1/events/page", NotSeat),
    row("GET", "/v1/events/head", NotSeat),
    row("GET", "/v1/events/latest-by-session", NotSeat),
    row("POST", "/v1/messages/query", NotSeat),
    row("POST", "/v1/presentation/seats/read", NotSeat),
    row("GET", "/v1/presentation/runtimes", NotSeat),
    row("GET", "/v1/federation/runtimes", NotSeat),
    // A node or the fleet.
    row("GET", "/v1/health", NotSeat),
    row("GET", "/v1/status", NotSeat),
    row("GET", crate::server::node_load::ROUTE, NotSeat),
    row("POST", "/v1/server/lifecycle", NotSeat),
    row("GET", "/v1/server/subscribers", NotSeat),
    row("POST", "/v1/server/subscribers", NotSeat),
    row("POST", "/v1/server/subscribers/ack", NotSeat),
    row("GET", crate::server::retained::needed::ROUTE, NotSeat),
    row("POST", "/v1/runtimes/prune", NotSeat),
    row("POST", "/v1/runtimes/sweep", NotSeat),
    row("POST", "/v1/runs/sweep-zombies", NotSeat),
    row("POST", "/v1/runs/reconcile-active", NotSeat),
    row("GET", "/v1/federation/locate", NotSeat),
    row("GET", "/v1/federation/bindings", NotSeat),
    row("GET", "/v1/federation/designations", NotSeat),
    row("GET", "/v1/placement/bindings", NotSeat),
    // Compile and placement helpers, and command jobs.
    row("POST", "/v1/declarations/resolve", NotSeat),
    row("POST", "/v1/placements/resolve", NotSeat),
    row("POST", "/v1/previews/run", NotSeat),
    row("POST", "/v1/command-runs/launch", NotSeat),
];

/// The row that serves a request, or `None`: the daemon does not serve it.
pub fn route(method: &str, path: &str) -> Option<&'static Route> {
    ROUTES
        .iter()
        .find(|r| r.method == method && matches(r.path, path))
}

fn matches(pattern: &str, path: &str) -> bool {
    match pattern {
        BY_HOST => path.starts_with("/v1/sessions/by-host/"),
        RUNTIME_SEAT => crate::server::runtime_seat_id(path).is_some(),
        exact => exact == path,
    }
}

/// Every operation that travels, once each.
pub fn ops() -> Vec<&'static Op> {
    let mut all: Vec<&'static Op> = Vec::new();
    for route in ROUTES {
        if let Travels(ops) = route.reach {
            for op in ops {
                if !all.iter().any(|seen| seen.name == op.name) {
                    all.push(op);
                }
            }
        }
    }
    all
}

/// The operations `POST /v1/federation/seat-op` runs here, as the health
/// answer lists them.
pub fn seat_ops() -> Vec<&'static Op> {
    let mut all = ops();
    all.retain(|op| matches!(op.needs, Needs::SeatOp(_)));
    all
}

/// The seat operation a local request asks for, when its route has one.
pub fn seat_op_of(method: &str, path: &str) -> Option<(&'static Op, SeatOp)> {
    let Travels(ops) = route(method, path)?.reach else {
        return None;
    };
    ops.iter().find_map(|op| match op.needs {
        Needs::SeatOp(kind) => Some((*op, kind)),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::federation::{peer_listener, scope_of};
    use std::collections::{HashMap, HashSet};

    /// A route is served because it has a row, so what is left to check is
    /// that no route has two and that no reason is empty.
    #[test]
    fn every_route_has_one_row_and_every_local_row_a_reason() {
        let mut seen = HashSet::new();
        for r in ROUTES {
            assert!(seen.insert((r.method, r.path)), "{} {}", r.method, r.path);
            match r.reach {
                Local(reason) => assert!(reason.ends_with('.'), "{} {}", r.method, r.path),
                Travels(ops) => assert!(!ops.is_empty(), "{} {}", r.method, r.path),
                Relayed | NotSeat => {}
            }
        }
        assert!(route("POST", "/v1/no-such-route").is_none());
    }

    /// The peer listener serves the table's operations, and no other route
    /// under /v1/federation that acts on a seat.
    #[test]
    fn the_peer_listener_serves_exactly_the_operations() {
        let paths: HashSet<_> = ops().iter().map(|op| format!("POST {}", op.path)).collect();
        for path in &paths {
            assert!(peer_listener::ROUTE_KEYS.contains(&path.as_str()), "{path}");
        }
        let not_operations = [
            "GET /v1/federation/health",
            "GET /v1/federation/stream",
            "POST /v1/federation/locate",
            "POST /v1/federation/observed-runtimes",
            "POST /v1/federation/establish",
            "POST /v1/federation/server-lifecycle",
            "POST /v1/federation/history/replicate",
            "POST /v1/federation/history/query",
            "POST /v1/federation/history/checkpoint",
        ];
        for key in peer_listener::ROUTE_KEYS {
            if key.contains("/v1/federation/") && !not_operations.contains(&key) {
                assert!(paths.contains(key), "{key} is not in the table");
            }
        }
    }

    /// A row says `Relayed` exactly when `routing.rs` relays it, or it is the
    /// stream that `seat_stream_carry` carries.
    #[test]
    fn relayed_rows_are_what_routing_relays() {
        let scope = "agent:clod:project:hrc-runtime";
        let query = HashMap::from([("scopeRef".to_owned(), scope.to_owned())]);
        let body = format!(r#"{{"scopeRef":"{scope}","sessionRef":"{scope}/lane:main"}}"#);
        for r in ROUTES {
            let relayed =
                scope_of(&r.method.parse().unwrap(), r.path, &query, body.as_bytes()).is_some();
            let says = matches!(r.reach, Relayed) && r.path != "/v1/streams/open";
            assert_eq!(relayed, says, "{} {}", r.method, r.path);
        }
    }
}
