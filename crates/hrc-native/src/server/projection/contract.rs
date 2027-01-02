//! Wire contract generation (`contract/hrc-wire.json`) and conformance tests
//! (T-18593 Part 4).
//!
//! Everything in `wire_contract()` is built directly from the live Rust
//! constants and tables the daemon runs on:
//! - `hrc_store::status` (`STATUS_TABLE`, vocabularies)
//! - `hrc_store::semantic` (`SEMANTIC_KINDS`, `RAW_TO_SEMANTIC`, outcomes)
//! - `peer_listener::ROUTE_KEYS`
//! - the seat record and activity frame field descriptors below.
use crate::server::{federation::peer_listener, receipt};
use hrc_store::{semantic, status};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy)]
struct FieldSpec {
    name: &'static str,
    ty: &'static str,
}

const fn field(name: &'static str, ty: &'static str) -> FieldSpec {
    FieldSpec { name, ty }
}

const SEAT_RECORD_FIELDS: &[FieldSpec] = &[
    // Identity
    field("scopeRef", "string"),
    field("laneRef", "string"),
    field("sessionRef", "string"),
    field("nodeId", "string"),
    field("agentRef", "string|null"),
    field("projectRef", "string|null"),
    field("taskId", "string|null"),
    field("identity", "object|null"),
    field("kind", "string|null"),
    field("title", "string|null"),
    field("metadata", "object"),
    // Continuity
    field("hostSessionId", "string"),
    field("generation", "integer"),
    field("priorHostSessionId", "string|null"),
    field("createdAt", "string"),
    field("hasRun", "boolean"),
    field("hasResumableContinuation", "boolean"),
    // State
    field("sessionState", "sessionState"),
    field("runtimeState", "runtimeState"),
    field("runtimeEndReason", "runtimeEndReason|null"),
    field("capabilities", "capabilities"),
    field("windowUntil", "string|null"),
    // Runtime
    field("activeRuntimeId", "string|null"),
    field("runtimeId", "string|null"),
    field("runtimeStatus", "string|null"),
    field("activeInvocationId", "string|null"),
    field("execution", "object|null"),
    field("executionMode", "string|null"),
    field("transport", "string|null"),
    field("attach", "attach|null"),
    field("hrcpty", "hrcpty|null"),
    field("tmux", "tmux|null"),
    // Turns
    field("activeTurn", "activeTurn|null"),
    field("lastTurn", "lastTurn|null"),
    field("lastMessage", "lastMessage|null"),
    field("contextReading", "contextReading|null"),
    field("lastTurnAt", "string|null"),
    field("lastActivityAt", "string|null"),
    // Coordination
    field("work", "object|null"),
    field("workEtag", "integer|null"),
    field("disposition", "string|null"),
    field("dispositionAt", "string|null"),
    field("participantHeld", "boolean"),
    field("attention", "object|null"),
    field("handoff", "handoff|null"),
    field("armedRestart", "armedRestart|null"),
    field("openAsks", "object|null"),
    // Position
    field("asOfHrcSeq", "integer"),
    // Phase-4 compatibility fields
    field("displayRef", "string"),
    field("status", "string"),
    field("summaryStatus", "string"),
    field("sessionStatus", "string"),
    field("effectiveStatus", "string"),
    field("lastHrcSeq", "integer"),
    field("latestEvent", "latestEvent|null"),
    // Embedded collections
    field("runtimes", "array<runtime>"),
    field("generations", "array<generation>"),
];

const CAPABILITIES_FIELDS: &[FieldSpec] = &[
    field("steer", "boolean"),
    field("literalInput", "boolean"),
    field("queueInput", "boolean"),
    field("imageInput", "boolean"),
    field("interrupt", "boolean"),
    field("canStartTurn", "boolean"),
    field("reason", "string|null"),
];

const ACTIVE_TURN_FIELDS: &[FieldSpec] = &[
    field("turnId", "string|null"),
    field("runId", "string|null"),
    field("state", "activeTurnState"),
    field("startedAt", "string|null"),
];

const LAST_TURN_FIELDS: &[FieldSpec] = &[
    field("turnId", "string|null"),
    field("runId", "string|null"),
    field("outcome", "turnOutcome"),
    field("endedAt", "string"),
    field("hrcSeq", "integer"),
    field("submissionIds", "array<string>"),
];

const LAST_MESSAGE_FIELDS: &[FieldSpec] = &[
    field("role", "string"),
    field("preview", "string|null"),
    field("at", "string"),
    field("hrcSeq", "integer"),
];

const CONTEXT_READING_FIELDS: &[FieldSpec] = &[
    field("turnId", "string"),
    field("usedTokens", "integer"),
    field("observedAt", "string"),
    field("windowTokens", "integer?"),
    field("model", "object?"),
];

const HANDOFF_FIELDS: &[FieldSpec] = &[
    field("id", "string"),
    field("state", "string"),
    field("expiresAt", "string|null"),
];

const ARMED_RESTART_FIELDS: &[FieldSpec] = &[
    field("state", "string"),
    field("armedAt", "string"),
    field("onBehalfOf", "string|null"),
];

const LATEST_EVENT_FIELDS: &[FieldSpec] = &[
    field("kind", "string"),
    field("at", "string"),
    field("preview", "string|null"),
];

const ATTACH_FIELDS: &[FieldSpec] = &[
    field("transport", "string"),
    field("node", "string"),
    field("streams", "array<string>"),
    field("modes", "array<string>"),
];

const HRCPTY_FIELDS: &[FieldSpec] = &[
    field("socketPath", "string"),
    field("supervisorPid", "integer"),
    field("attachCommand", "string|null"),
];

const TMUX_FIELDS: &[FieldSpec] = &[
    field("socketPath", "string"),
    field("attachTarget", "string"),
];

const RUNTIME_ROW_FIELDS: &[FieldSpec] = &[
    field("runtimeId", "string"),
    field("hostSessionId", "string"),
    field("scopeRef", "string"),
    field("laneRef", "string"),
    field("sessionRef", "string"),
    field("nodeId", "string"),
    field("agentRef", "string|null"),
    field("projectRef", "string|null"),
    field("generation", "integer"),
    field("transport", "string|null"),
    field("harness", "string|null"),
    field("provider", "string|null"),
    field("execution", "object|null"),
    field("status", "string|null"),
    field("runtimeState", "runtimeState"),
    field("runtimeEndReason", "runtimeEndReason|null"),
    field("statusChangedAt", "string|null"),
    field("createdAt", "string|null"),
    field("lastActivityAt", "string|null"),
    field("supportsInflightInput", "boolean"),
    field("controllerKind", "string|null"),
    field("contextReading", "contextReading|null"),
    field("attach", "attach|null"),
    field("hrcpty", "hrcpty|null"),
    field("tmux", "tmux|null"),
    field("identity", "object|null"),
    field("title", "string|null"),
    field("operatorSurfaces", "array<object>"),
    field("presentation", "object|null"),
    field("metadata", "object"),
];

const GENERATION_ROW_FIELDS: &[FieldSpec] = &[
    field("hostSessionId", "string"),
    field("generation", "integer"),
    field("createdAt", "string"),
    field("runtimeIds", "array<string>"),
];

const MISSING_SEAT_FIELDS: &[FieldSpec] =
    &[field("scopeRef", "string"), field("laneRef", "string")];

const SEATS_GET_RESPONSE_FIELDS: &[FieldSpec] = &[
    field("nodeId", "string"),
    field("ledgerIncarnationId", "string"),
    field("headHrcSeq", "integer"),
    field("seat", "seatRecord"),
];

const SEATS_READ_RESPONSE_FIELDS: &[FieldSpec] = &[
    field("nodeId", "string"),
    field("ledgerIncarnationId", "string"),
    field("headHrcSeq", "integer"),
    field("seats", "array<seatRecord>"),
    field("missing", "array<missingSeat>"),
];

const SEATS_PAGE_RESPONSE_FIELDS: &[FieldSpec] = &[
    field("nodeId", "string"),
    field("ledgerIncarnationId", "string"),
    field("headHrcSeq", "integer"),
    field("seats", "array<seatRecord>"),
    field("nextCursor", "string|null"),
];

const ACTIVITY_FRAME_FIELDS: &[FieldSpec] = &[
    field("scopeRef", "string"),
    field("laneRef", "string"),
    field("hostSessionId", "string"),
    field("generation", "integer"),
    field("runtimeId", "string|null"),
    field("turnId", "string|null"),
    field("asOfHrcSeq", "integer"),
    field("lastHrcSeq", "integer"),
    field("latestEvent", "latestEvent|null"),
    field("lastActivityAt", "string|null"),
    field("contextReading", "contextReading|null"),
];

const SUBMISSION_RECEIPT_RESPONSE_FIELDS: &[FieldSpec] = &[
    field("lookup", "receiptLookup"),
    field("settled", "boolean?"),
    field("httpStatus", "integer?"),
    field("receipt", "object?"),
];

const SUMMON_RECEIPT_RESPONSE_FIELDS: &[FieldSpec] = &[
    field("lookup", "receiptLookup"),
    field("kind", "summonReceiptKind?"),
    field("settled", "boolean?"),
    field("httpStatus", "integer?"),
    field("receipt", "object?"),
];

const SUMMON_RECEIPT_ENTRY_FIELDS: &[FieldSpec] = &[
    field("settled", "boolean"),
    field("httpStatus", "integer"),
    field("receipt", "object"),
];

fn field_map(specs: &[FieldSpec]) -> Value {
    let mut map = Map::new();
    for s in specs {
        map.insert(s.name.into(), json!(s.ty));
    }
    Value::Object(map)
}

/// Generate the canonical `contract/hrc-wire.json` document from live constants.
#[allow(dead_code)]
pub fn wire_contract() -> Value {
    let status_table: Vec<Value> = status::STATUS_TABLE
        .iter()
        .map(|row| {
            json!({
                "raw": row.raw,
                "runtimeState": row.runtime_state,
                "runtimeEndReason": row.runtime_end_reason,
            })
        })
        .collect();
    let semantic_kinds: Vec<Value> = semantic::SEMANTIC_KINDS
        .iter()
        .map(|spec| {
            json!({
                "kind": spec.kind,
                "payloadFields": spec.payload_fields,
                "passthroughPayload": spec.passthrough_payload,
            })
        })
        .collect();
    let raw_to_semantic: Vec<Value> = semantic::RAW_TO_SEMANTIC
        .iter()
        .map(|row| {
            json!({
                "rawKind": row.raw_kind,
                "semanticKind": row.semantic_kind,
                "condition": row.condition.as_str(),
            })
        })
        .collect();
    json!({
        "version": 1,
        "capabilities": ["seatRecord", "receiptLookup"],
        "statusTable": status_table,
        "vocabularies": {
            "sessionState": status::SESSION_STATES,
            "runtimeState": status::RUNTIME_STATES,
            "runtimeEndReason": status::RUNTIME_END_REASONS,
            "unavailableRuntimeStatuses": status::UNAVAILABLE,
            "listedTerminalRuntimeStatuses": status::LISTED_TERMINAL,
            "turnOutcome": semantic::TURN_OUTCOMES,
            "submissionOutcome": semantic::SUBMISSION_OUTCOMES,
            "activeTurnState": semantic::ACTIVE_TURN_STATES,
            "receiptLookup": receipt::RECEIPT_LOOKUP_VALUES,
            "summonReceiptKind": receipt::SUMMON_RECEIPT_KINDS,
        },
        "semanticKinds": semantic_kinds,
        "rawToSemantic": raw_to_semantic,
        "seatRecord": {
            "fields": field_map(SEAT_RECORD_FIELDS),
            "nested": {
                "capabilities": field_map(CAPABILITIES_FIELDS),
                "activeTurn": field_map(ACTIVE_TURN_FIELDS),
                "lastTurn": field_map(LAST_TURN_FIELDS),
                "lastMessage": field_map(LAST_MESSAGE_FIELDS),
                "contextReading": field_map(CONTEXT_READING_FIELDS),
                "handoff": field_map(HANDOFF_FIELDS),
                "armedRestart": field_map(ARMED_RESTART_FIELDS),
                "latestEvent": field_map(LATEST_EVENT_FIELDS),
                "attach": field_map(ATTACH_FIELDS),
                "hrcpty": field_map(HRCPTY_FIELDS),
                "tmux": field_map(TMUX_FIELDS),
                "runtime": field_map(RUNTIME_ROW_FIELDS),
                "generation": field_map(GENERATION_ROW_FIELDS),
                "missingSeat": field_map(MISSING_SEAT_FIELDS),
            },
            "responses": {
                "seatsGet": field_map(SEATS_GET_RESPONSE_FIELDS),
                "seatsRead": field_map(SEATS_READ_RESPONSE_FIELDS),
                "seatsPage": field_map(SEATS_PAGE_RESPONSE_FIELDS),
            },
        },
        "activityFrame": {
            "fields": field_map(ACTIVITY_FRAME_FIELDS),
        },
        "receiptLookup": {
            "routes": {
                "submission": format!("GET {}", receipt::SUBMISSION_ROUTE),
                "summon": format!("GET {}", receipt::SUMMON_ROUTE),
            },
            "responses": {
                "submissionReceipt": field_map(SUBMISSION_RECEIPT_RESPONSE_FIELDS),
                "summonReceipt": field_map(SUMMON_RECEIPT_RESPONSE_FIELDS),
            },
            "nested": {
                "summonReceiptEntry": field_map(SUMMON_RECEIPT_ENTRY_FIELDS),
            },
        },
        "peerRoutes": peer_listener::ROUTE_KEYS.as_slice(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{
        dispatch_inner, federation::peer_listener, turns::admission::tests::server_on_node,
    };
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        http::StatusCode,
    };
    use hrc_store::{AnnotationKey, AnnotationPut, EventWrite, MetadataWrite, append_event};
    use rusqlite::params;
    use std::{collections::BTreeSet, path::PathBuf};

    fn contract_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("contract/hrc-wire.json")
    }

    /// Part 4 test 1: regenerate `contract/hrc-wire.json` from the live
    /// constants/tables and compare. `HRC_WRITE_CONTRACT=1` writes the file.
    #[test]
    fn wire_contract_matches_checked_in_file() -> anyhow::Result<()> {
        let rendered = format!("{}\n", serde_json::to_string_pretty(&wire_contract())?);
        let path = contract_path();
        if std::env::var("HRC_WRITE_CONTRACT").as_deref() == Ok("1") {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, &rendered)?;
            return Ok(());
        }
        let existing = std::fs::read_to_string(&path).map_err(|e| {
            anyhow::anyhow!(
                "missing {}: {e}; run with HRC_WRITE_CONTRACT=1 cargo test wire_contract_matches_checked_in_file",
                path.display()
            )
        })?;
        assert_eq!(
            existing, rendered,
            "contract/hrc-wire.json is out of date; regenerate with HRC_WRITE_CONTRACT=1"
        );
        Ok(())
    }

    fn assert_object_matches_schema(label: &str, value: &Value, schema: &Value) {
        let obj = value
            .as_object()
            .unwrap_or_else(|| panic!("{label} must be an object, got {value}"));
        let spec = schema
            .as_object()
            .unwrap_or_else(|| panic!("{label} schema must be an object"));
        let actual: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        let allowed: BTreeSet<&str> = spec.keys().map(String::as_str).collect();
        let extra: Vec<&str> = actual.difference(&allowed).copied().collect();
        assert!(
            extra.is_empty(),
            "{label} has fields not named in contract/hrc-wire.json: {extra:?}"
        );
        let required: BTreeSet<&str> = spec
            .iter()
            .filter(|(_, ty)| !ty.as_str().unwrap_or("").ends_with('?'))
            .map(|(k, _)| k.as_str())
            .collect();
        let missing: Vec<&str> = required.difference(&actual).copied().collect();
        assert!(
            missing.is_empty(),
            "{label} is missing required fields named in contract/hrc-wire.json: {missing:?}"
        );
    }

    fn seed_fixture_seat(server: &crate::server::Shared, scope: &str) -> anyhow::Result<String> {
        let now = hrc_store::timestamp();
        server.write(|db| -> anyhow::Result<String> {
            let (session, _) = db.create_session(scope, "main")?;
            let host = session["hostSessionId"].as_str().unwrap().to_owned();
            let intent = json!({"placement":{"node":"fixture-node"}});
            db.sqlite.execute(
                "UPDATE sessions SET last_applied_intent_json=? WHERE host_session_id=?",
                params![intent.to_string(), host],
            )?;
            db.write_metadata(MetadataWrite {
                scope,
                lane: "main",
                source: "api",
                set: &json!({"title": "Fixture Seat"}),
                clear: &[],
                replace: false,
                updated_by: "agent:neon",
            })?;
            db.set_seat_work(scope, "main", &json!({"kind":"task","taskId":"T-18604"}), 1)?;
            db.put_annotation(AnnotationPut {
                key: AnnotationKey {
                    scope,
                    lane: "main",
                    subject: "seat",
                    generation: None,
                    ns: "hrc",
                    kind: "asks",
                    id: "open",
                },
                body: &json!({"v": 1, "questions": []}),
                expect: None,
                updated_by: "agent:neon",
            })?
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            db.create_seat_handoff(scope, "main", "Fixture handoff", "Carry forward")?;

            let rt_state = json!({
                "broker": {
                    "endpoint": {
                        "kind": "unix-jsonrpc-ndjson",
                        "socketPath": "/tmp/broker.sock",
                        "attachTokenRef": {"kind": "file", "path": "/tmp/tok"}
                    },
                    "substrate": {
                        "kind": "leased-hrcpty",
                        "socketPath": "/tmp/hrcpty.sock",
                        "pid": 4242,
                        "generation": 1
                    },
                    "presentation": {
                        "kind": "hrcpty",
                        "socketPath": "/tmp/hrcpty.sock",
                        "attachCommand": "hrc-pty attach --socket /tmp/hrcpty.sock"
                    }
                }
            });
            let exec = json!({"harness":"antigravity-hrcpty","model":"gemini-4-neon","reasoningEffort":null,"effortApplies":null});
            db.sqlite.execute(
                "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,harness,provider,status,status_changed_at,supports_inflight_input,active_run_id,last_activity_at,controller_kind,active_invocation_id,runtime_state_json,execution_json,created_at,updated_at)
                 VALUES('rt-live',?,?, 'main',1,'hrcpty','antigravity-hrcpty','google','busy',?,1,'run-active',?,'harness-broker','inv-1',?,?,?,?)",
                params![host, scope, now, now, rt_state.to_string(), exec.to_string(), now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,broker_protocol,broker_driver,invocation_state,capabilities_json,spec_hash,start_request_hash,selected_profile_hash,spec_projection_json,created_at,updated_at)
                 VALUES('inv-1','op-1','rt-live','harness-broker/0.2','antigravity','turn_active',?,'h','h','h','{}',?,?)",
                params![json!({"admission":{"classes":["steer","queue","exclusive"]}}).to_string(), now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO runs(run_id,host_session_id,runtime_id,scope_ref,lane_ref,generation,transport,status,accepted_at,started_at,updated_at,invocation_id)
                 VALUES('run-active',?,'rt-live',?,'main',1,'hrcpty','started',?,?,?,'inv-1')",
                params![host, scope, now, now, now],
            )?;
            db.sqlite.execute(
                "INSERT INTO broker_invocation_events(invocation_id,seq,type,time,runtime_id,broker_event_json,created_at)
                 VALUES('inv-1',1,'submission.executed',?,'rt-live',?,?)",
                params![now, json!({"submissionId":"sub-1","turnId":"turn-1"}).to_string(), now],
            )?;
            let ev = |kind: &'static str, payload: Value, run_id: Option<&'static str>| {
                append_event(
                    &db.sqlite,
                    &EventWrite {
                        ts: &now,
                        host_session_id: Some(&host),
                        scope_ref: Some(scope),
                        lane_ref: Some("main"),
                        generation: Some(1),
                        runtime_id: Some("rt-live"),
                        run_id,
                        category: if kind.starts_with("turn.") { "turn" } else { "runtime" },
                        event_kind: kind,
                        payload_json: &payload.to_string(),
                        ..Default::default()
                    },
                )
            };
            ev("turn.user_prompt", json!({"message":{"role":"user","content":"Hello world"}}), Some("run-1"))?;
            ev("turn.message", json!({"message":{"role":"assistant","content":"Done."}}), Some("run-1"))?;
            ev("turn.completed", json!({"success":true,"invocationId":"inv-1","turnId":"turn-1"}), Some("run-1"))?;
            ev("runtime.context.updated", json!({"turnId":"turn-1","usedTokens":1234,"windowTokens":100000,"model":{"id":"gemini-4-neon","source":"provider-response"}}), Some("run-1"))?;
            ev("turn.started", json!({"turnId":"turn-2"}), Some("run-active"))?;
            ev("turn.attention", json!({"lit":true,"state":"blocking","kind":"information","excerpt":"Need answer","text":"Full text"}), Some("run-active"))?;
            Ok(host)
        })
    }

    /// Part 4 test 2: read a rich fixture seat through both the Unix socket and
    /// peer listener, assert identical answers, and fail on any field not named
    /// in `contract/hrc-wire.json`.
    #[tokio::test]
    async fn fixture_seat_matches_wire_contract_fields() -> anyhow::Result<()> {
        let contract: Value = serde_json::from_str(&std::fs::read_to_string(contract_path())?)?;
        let (_scratch, server) = server_on_node("fixture-node")?;
        let scope = "agent:neon:project:hrc-runtime:task:T-18604";
        let host = seed_fixture_seat(&server, scope)?;
        assert!(!host.is_empty());

        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("scopeRef", scope)
            .append_pair("laneRef", "lane:main")
            .finish();
        let req_local = Request::builder()
            .uri(format!("/v1/seats/get?{query}"))
            .body(Body::empty())?;
        let req_peer = Request::builder()
            .uri(format!("/v1/seats/get?{query}"))
            .body(Body::empty())?;
        let resp_local = dispatch_inner(&server, req_local, false).await;
        let resp_peer = peer_listener::route_for_test(&server, "other", req_peer).await;
        assert_eq!(resp_local.status(), StatusCode::OK);
        assert_eq!(resp_peer.status(), StatusCode::OK);
        let local_body: Value =
            serde_json::from_slice(&to_bytes(resp_local.into_body(), usize::MAX).await?)?;
        let peer_body: Value =
            serde_json::from_slice(&to_bytes(resp_peer.into_body(), usize::MAX).await?)?;
        assert_eq!(
            local_body, peer_body,
            "socket and peer listener answers must be identical"
        );

        let sr = &contract["seatRecord"];
        assert_object_matches_schema(
            "seatsGetResponse",
            &local_body,
            &sr["responses"]["seatsGet"],
        );
        let seat = &local_body["seat"];
        assert_object_matches_schema("seat", seat, &sr["fields"]);
        assert_eq!(seat["laneRef"], "main");
        assert_eq!(seat["runtimeState"], "working");
        assert_eq!(seat["runtimeEndReason"], Value::Null);
        assert_eq!(seat["activeTurn"]["state"], "started");
        assert_eq!(seat["activeTurn"]["turnId"], "turn-2");
        assert_eq!(seat["lastTurn"]["outcome"], "completed");
        assert_eq!(seat["lastTurn"]["submissionIds"], json!(["sub-1"]));
        assert_eq!(seat["contextReading"]["usedTokens"], 1234);
        assert_eq!(seat["lastMessage"]["role"], "assistant");
        assert_eq!(seat["handoff"]["state"], "pending");
        assert_eq!(seat["handoff"]["expiresAt"], Value::Null);
        assert!(seat["openAsks"].is_object());
        assert_eq!(seat["capabilities"]["steer"], true);
        assert_eq!(seat["capabilities"]["queueInput"], true);
        assert_eq!(seat["capabilities"]["literalInput"], true);
        assert_eq!(seat["capabilities"]["imageInput"], true);
        assert_eq!(seat["capabilities"]["interrupt"], true);
        assert_eq!(seat["capabilities"]["canStartTurn"], false);

        for (field_name, schema_key) in [
            ("capabilities", "capabilities"),
            ("activeTurn", "activeTurn"),
            ("lastTurn", "lastTurn"),
            ("lastMessage", "lastMessage"),
            ("contextReading", "contextReading"),
            ("handoff", "handoff"),
            ("latestEvent", "latestEvent"),
            ("attach", "attach"),
            ("hrcpty", "hrcpty"),
        ] {
            assert_object_matches_schema(field_name, &seat[field_name], &sr["nested"][schema_key]);
        }
        for rt in seat["runtimes"].as_array().unwrap() {
            assert_object_matches_schema("seat.runtimes[]", rt, &sr["nested"]["runtime"]);
        }
        for generation in seat["generations"].as_array().unwrap() {
            assert_object_matches_schema(
                "seat.generations[]",
                generation,
                &sr["nested"]["generation"],
            );
        }

        // Also check POST /v1/seats/read and GET /v1/seats/page responses against contract.
        let read_req = Request::builder()
            .method("POST")
            .uri("/v1/seats/read")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"seats":[{"scopeRef":scope},{"scopeRef":"agent:ghost:project:x","laneRef":"lane:alt"}]}).to_string(),
            ))?;
        let read_resp = dispatch_inner(&server, read_req, false).await;
        assert_eq!(read_resp.status(), StatusCode::OK);
        let read_body: Value =
            serde_json::from_slice(&to_bytes(read_resp.into_body(), usize::MAX).await?)?;
        assert_object_matches_schema(
            "seatsReadResponse",
            &read_body,
            &sr["responses"]["seatsRead"],
        );
        assert_eq!(read_body["seats"].as_array().unwrap().len(), 1);
        assert_eq!(read_body["missing"].as_array().unwrap().len(), 1);
        assert_object_matches_schema(
            "seatsRead.missing[0]",
            &read_body["missing"][0],
            &sr["nested"]["missingSeat"],
        );

        let page_req = Request::builder()
            .uri("/v1/seats/page?limit=10")
            .body(Body::empty())?;
        let page_resp = dispatch_inner(&server, page_req, false).await;
        assert_eq!(page_resp.status(), StatusCode::OK);
        let page_body: Value =
            serde_json::from_slice(&to_bytes(page_resp.into_body(), usize::MAX).await?)?;
        assert_object_matches_schema(
            "seatsPageResponse",
            &page_body,
            &sr["responses"]["seatsPage"],
        );
        assert_eq!(page_body["seats"].as_array().unwrap().len(), 1);
        assert_eq!(page_body["nextCursor"], Value::Null);

        Ok(())
    }

    /// Part 4 test 2 (receiptLookup half): check receipt lookup responses
    /// (miss + found + both) and capabilities against `contract/hrc-wire.json`.
    #[tokio::test]
    async fn fixture_receipt_matches_wire_contract_fields() -> anyhow::Result<()> {
        let contract: Value = serde_json::from_str(&std::fs::read_to_string(contract_path())?)?;
        let (_scratch, server) = server_on_node("fixture-node")?;
        let scope = "agent:neon:project:hrc-runtime:task:T-18607";
        let host = seed_fixture_seat(&server, scope)?;

        let rl = &contract["receiptLookup"];
        let sub_miss_req = Request::builder()
            .uri(format!(
                "{}?scopeRef={scope}&laneRef=main&key=no-such-key",
                receipt::SUBMISSION_ROUTE
            ))
            .body(Body::empty())?;
        let sub_miss_resp = dispatch_inner(&server, sub_miss_req, false).await;
        assert_eq!(sub_miss_resp.status(), StatusCode::OK);
        let sub_miss_body: Value =
            serde_json::from_slice(&to_bytes(sub_miss_resp.into_body(), usize::MAX).await?)?;
        assert_object_matches_schema(
            "submissionReceipt(miss)",
            &sub_miss_body,
            &rl["responses"]["submissionReceipt"],
        );

        let sum_miss_req = Request::builder()
            .uri(format!("{}?key=no-such-key", receipt::SUMMON_ROUTE))
            .body(Body::empty())?;
        let sum_miss_resp = dispatch_inner(&server, sum_miss_req, false).await;
        assert_eq!(sum_miss_resp.status(), StatusCode::OK);
        let sum_miss_body: Value =
            serde_json::from_slice(&to_bytes(sum_miss_resp.into_body(), usize::MAX).await?)?;
        assert_object_matches_schema(
            "summonReceipt(miss)",
            &sum_miss_body,
            &rl["responses"]["summonReceipt"],
        );

        // Seed a keyed run and both plain + resume summon claims sharing a key.
        let now = hrc_store::timestamp();
        server.write(|db| -> anyhow::Result<()> {
            db.sqlite.execute(
                "UPDATE runs SET dispatch_idempotency_key='k-contract' WHERE run_id='run-active'",
                [],
            )?;
            db.sqlite.execute(
                "INSERT INTO roster_claims(idempotency_key,request_hash,base_scope,claimed_scope,successor_host_session_id,created_at)
                 VALUES('hrc-kernel-summon-k-both','h1',?,?,?,?),
                       ('hrc-resume-continuation:hrc-kernel-summon-resume-k-both','h2',?,?,?,?)",
                params![scope, scope, host, now, scope, scope, host, now],
            )?;
            Ok(())
        })?;
        let sub_hit_req = Request::builder()
            .uri(format!(
                "{}?scopeRef={scope}&laneRef=main&key=k-contract",
                receipt::SUBMISSION_ROUTE
            ))
            .body(Body::empty())?;
        let sub_hit_resp = dispatch_inner(&server, sub_hit_req, false).await;
        assert_eq!(sub_hit_resp.status(), StatusCode::OK);
        let sub_hit_body: Value =
            serde_json::from_slice(&to_bytes(sub_hit_resp.into_body(), usize::MAX).await?)?;
        assert_object_matches_schema(
            "submissionReceipt(found)",
            &sub_hit_body,
            &rl["responses"]["submissionReceipt"],
        );

        let sum_both_req = Request::builder()
            .uri(format!("{}?key=k-both", receipt::SUMMON_ROUTE))
            .body(Body::empty())?;
        let sum_both_resp = dispatch_inner(&server, sum_both_req, false).await;
        assert_eq!(sum_both_resp.status(), StatusCode::OK);
        let sum_both_body: Value =
            serde_json::from_slice(&to_bytes(sum_both_resp.into_body(), usize::MAX).await?)?;
        assert_object_matches_schema(
            "summonReceipt(both)",
            &sum_both_body,
            &rl["responses"]["summonReceipt"],
        );
        assert_object_matches_schema(
            "summonReceipt.receipt.summon",
            &sum_both_body["receipt"]["summon"],
            &rl["nested"]["summonReceiptEntry"],
        );
        assert_object_matches_schema(
            "summonReceipt.receipt.resume",
            &sum_both_body["receipt"]["resume"],
            &rl["nested"]["summonReceiptEntry"],
        );

        // Capabilities on /v1/status and /v1/federation/health advertise receiptLookup.
        let status_resp = dispatch_inner(
            &server,
            Request::builder().uri("/v1/status").body(Body::empty())?,
            false,
        )
        .await;
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_body: Value =
            serde_json::from_slice(&to_bytes(status_resp.into_body(), usize::MAX).await?)?;
        assert_eq!(status_body["capabilities"]["receiptLookup"], true);

        let health_resp = peer_listener::route_for_test(
            &server,
            "other",
            Request::builder()
                .uri("/v1/federation/health")
                .body(Body::empty())?,
        )
        .await;
        assert_eq!(health_resp.status(), StatusCode::OK);
        let health_body: Value =
            serde_json::from_slice(&to_bytes(health_resp.into_body(), usize::MAX).await?)?;
        assert_eq!(health_body["capabilities"]["receiptLookup"], true);

        Ok(())
    }
}
