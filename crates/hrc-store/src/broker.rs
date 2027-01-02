//! The canonical prepared/start graph for external broker provisioning.
use crate::{Store, timestamp};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
/// start_broker_graph's refusal when the identity's host session is retired.
pub const HOST_SESSION_RETIRED: &str = "host_session_retired";

/// HRC's receipt is committed with the run, independently of any broker reply.
pub struct SteerAdmission<'a> {
    pub submission_id: &'a str,
    pub owner_epoch: &'a str,
    pub request: &'a Value,
    pub receipt: &'a Value,
}

impl SteerAdmission<'_> {
    pub fn insert(
        &self,
        conn: &Connection,
        run: &str,
        invocation: &str,
        runtime: &str,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO steer_admissions
             (run_id, submission_id, invocation_id, runtime_id, owner_epoch, request_json, receipt_json)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                run, self.submission_id, invocation, runtime, self.owner_epoch,
                self.request.to_string(), self.receipt.to_string()
            ],
        )?;
        Ok(())
    }
}

/// The release a broker reports about itself in its `broker.hello` reply:
/// `{releaseId, sourceCommit, builtAt}`, or None when it reports none.
pub(crate) fn hello_release(hello: &Value) -> Option<Value> {
    let h = hello.get("release").filter(|h| h.is_object())?;
    Some(
        json!({"releaseId":h["releaseId"],"sourceCommit":h["sourceCommit"],"builtAt":h["builtAt"]}),
    )
}
fn s<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().with_context(|| format!("missing {k}"))
}
impl Store {
    pub fn prepare_broker(&mut self, record: &Value) -> Result<()> {
        let id = &record["admission"]["identity"];
        let execution = &record["admission"]["execution"];
        let plan = &record["admission"]["plan"];
        let now = s(record, "preparedAt")?;
        let tx = self.sqlite.transaction()?;
        let mut stored = record.clone();
        Self::externalize_payloads(&tx, s(id, "runtimeId")?, &mut stored)?;
        tx.execute("INSERT INTO runtime_operations(operation_id,runtime_id,run_id,host_session_id,generation,operation_kind,controller,compile_id,plan_hash,selected_profile_id,selected_profile_hash,startup_method,turn_delivery,status,route_decision_json,preparation_json,created_at,updated_at) VALUES (?,?,?,?,?,'broker_invocation','harness-broker',?,?,?,?,'broker.startInvocationFromRequest','invocation.input','prepared',?,?,?,?)",params![s(id,"operationId")?,s(id,"runtimeId")?,id["runId"].as_str(),s(id,"hostSessionId")?,id["generation"].as_i64(),s(plan,"compileId")?,s(plan,"planHash")?,s(&execution["profile"],"profileId")?,s(&execution["profile"],"profileHash")?,record["dispatch"]["routeDecision"].to_string(),stored.to_string(),now,now])?;
        if let Some(key) = record["revivalRequestId"].as_str() {
            let bound = tx.execute(
                "UPDATE session_revivals SET operation_id=? WHERE request_id=? AND successor_host_session_id=?
                 AND outcome='unknown' AND operation_id IS NULL",
                params![s(id, "operationId")?, key, s(id, "hostSessionId")?],
            )?;
            ensure!(bound == 1, "revival preparation has no active binding");
        }
        tx.commit()?;
        Ok(())
    }
    pub fn broker_preparation(&self, operation: &str) -> Result<Value> {
        let raw: String = self.sqlite.query_row("SELECT preparation_json FROM runtime_operations WHERE operation_id=? AND status='prepared'",[operation],|r|r.get(0))?;
        let mut record: Value = serde_json::from_str(&raw)?;
        self.resolve_payloads(&mut record)?;
        ensure!(
            record["schemaVersion"] == "hrc-aspd-preparation/v1"
                && record["operationId"] == operation,
            "aspd_preparation_invalid"
        );
        Ok(record)
    }
    pub fn operation_status(&self, operation: &str) -> Result<Option<String>> {
        Ok(self
            .sqlite
            .query_row(
                "SELECT status FROM runtime_operations WHERE operation_id=?",
                [operation],
                |r| r.get(0),
            )
            .optional()?)
    }
    /// markAspdStartOutcome: a failed start after invocation.start was sent is
    /// recorded on the preparation, never replayed.
    pub fn mark_start_outcome(
        &mut self,
        operation: &str,
        outcome: &str,
        error: &str,
    ) -> Result<()> {
        let tx = self.sqlite.transaction()?;
        let raw: Option<(String, String)> = tx
            .query_row(
                "SELECT runtime_id,preparation_json FROM runtime_operations WHERE operation_id=?",
                [operation],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        // Preserve existing stubs while adding the outcome fields.
        let Some((runtime_id, mut preparation)) = raw.and_then(|(runtime_id, raw)| {
            serde_json::from_str::<Value>(&raw)
                .ok()
                .map(|value| (runtime_id, value))
        }) else {
            return Ok(());
        };
        let now = timestamp();
        preparation["startOutcome"] = outcome.into();
        preparation["startOutcomeAt"] = now.clone().into();
        preparation["startOutcomeError"] = json!({"code":"broker_start_failed","message":error});
        Self::externalize_payloads(&tx, &runtime_id, &mut preparation)?;
        tx.execute(
            "UPDATE runtime_operations SET preparation_json=?,updated_at=? WHERE operation_id=?",
            params![preparation.to_string(), now, operation],
        )?;
        tx.commit()?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn start_broker_graph(
        &mut self,
        record: &Value,
        session: &Value,
        hello: &Value,
        allocation: &Value,
        origin: Option<&Value>,
        prompt_length: usize,
        steer: Option<&SteerAdmission<'_>>,
    ) -> Result<()> {
        let id = &record["admission"]["identity"];
        let execution = &record["admission"]["execution"];
        let plan = &record["admission"]["plan"];
        let start = &execution["dispatchRequest"]["startRequest"];
        let now = timestamp();
        let transport = if execution["hosting"]["terminalHost"] == "hrcpty" {
            "hrcpty"
        } else if execution["hosting"]["terminalRequired"] == true {
            "tmux"
        } else {
            "headless"
        };
        // An hrcpty run is broker-driven like a headless one; run recovery
        // keeps its sdk/tmux/headless families (T-12046).
        let run_transport = if transport == "hrcpty" {
            "headless"
        } else {
            transport
        };
        let tmux = broker_tmux(execution, allocation, &id["generation"], true);
        let state = json!({"schemaVersion":"runtime-state/v1","kind":"harness-broker","runtimeId":id["runtimeId"],"hostSessionId":id["hostSessionId"],"generation":id["generation"],"status":"starting","selection":plan["selection"],"hosting":hosting_state(execution),"hrcPolicy":{},"tmux":broker_tmux(execution, allocation, &id["generation"], false)});
        let tx = self.sqlite.transaction()?;
        let changed = tx.execute("UPDATE runtime_operations SET status='starting',started_at=?,updated_at=?,capability_resolution_json=? WHERE operation_id=? AND status='prepared'",params![now,now,json!({"brokerHello":hello["capabilities"],"drivers":hello["drivers"],"result":{"status":"admitted"}}).to_string(),s(id,"operationId")?])?;
        ensure!(changed == 1, "aspd_preparation_not_prepared");
        // T-12418: never birth on a host session a rotation already retired.
        let live_host: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions s JOIN continuities c ON c.scope_ref=s.scope_ref AND c.lane_ref=s.lane_ref AND c.active_host_session_id=s.host_session_id WHERE s.host_session_id=? AND s.status='active')",
            [s(id, "hostSessionId")?],
            |r| r.get(0),
        )?;
        ensure!(live_host, HOST_SESSION_RETIRED);
        tx.execute("INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,tmux_json,supports_inflight_input,active_run_id,created_at,updated_at,status_changed_at,controller_kind,active_operation_id,active_invocation_id,plan_hash,selected_profile_hash,runtime_state_json) VALUES (?,?,?,?,?,?,'starting',?,1,?,?,?,?,'harness-broker',?,?,?,?,?)",params![s(id,"runtimeId")?,s(id,"hostSessionId")?,s(session,"scopeRef")?,crate::storage_lane(s(session,"laneRef")?),id["generation"].as_i64(),transport,if tmux.is_object(){Some(tmux.to_string())}else{None},id["runId"].as_str(),now,now,now,s(id,"operationId")?,s(id,"invocationId")?,s(plan,"planHash")?,s(&execution["profile"],"profileHash")?,state.to_string()])?;
        let mut stored = start.clone();
        Self::externalize_payloads(&tx, s(id, "runtimeId")?, &mut stored)?;
        tx.execute("INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,run_id,broker_protocol,broker_driver,invocation_state,capabilities_json,spec_hash,start_request_hash,selected_profile_hash,spec_projection_json,start_request_projection_json,owner_server_instance_id,created_at,updated_at,lifecycle_policy_hash,execution_format) VALUES (?,?,?,?,?,?,'starting','{}',?,?,?,?,?,?,?,?,?,'format1')",params![s(id,"invocationId")?,s(id,"operationId")?,s(id,"runtimeId")?,id["runId"].as_str(),s(hello,"protocolVersion")?,s(execution,"driver")?,s(&record["admission"],"specHash")?,s(&execution["profile"],"startRequestHash")?,s(&execution["profile"],"profileHash")?,stored["spec"].to_string(),stored.to_string(),format!("hrc-server:{}",std::process::id()),now,now,record["dispatch"]["lifecyclePolicy"]["policyHash"].as_str()])?;
        // Creation is durable with the starting row, before invocation.start.
        // The existing post-commit wake exposes it to bounded-stream readers.
        event(
            &tx,
            session,
            id,
            Some(transport),
            "runtime",
            "runtime.created",
            &json!({"authority":"durable-start-graph"}),
        )?;
        if let Some(run) = id["runId"].as_str() {
            tx.execute("INSERT INTO runs(run_id,host_session_id,runtime_id,scope_ref,lane_ref,generation,transport,status,accepted_at,updated_at,operation_id,invocation_id,dispatch_idempotency_key,dispatched_input_id,broker_submission_id,origin_actor,origin_kind,origin_causation_ref,execution_format,correlation_json) VALUES (?,?,?,?,?,?,?,'accepted',?,?,?,?,?,?,?,?,?,?,'format1',?)",params![run,s(id,"hostSessionId")?,s(id,"runtimeId")?,s(session,"scopeRef")?,crate::storage_lane(s(session,"laneRef")?),id["generation"].as_i64(),run_transport,now,now,s(id,"operationId")?,s(id,"invocationId")?,record["dispatchIdempotencyKey"].as_str(),start["initialInput"]["inputId"].as_str(),start["initialInput"]["inputId"].as_str(),origin.and_then(|o|o["actor"].as_str()),origin.and_then(|o|o["kind"].as_str()),origin.and_then(|o|o["causationRef"].as_str()),if start.get("initialInput").is_none(){Some(json!({"kind":"launch_carried_invoke_turn"}).to_string())}else{None}])?;
            if let Some(steer) = steer {
                steer.insert(&tx, run, s(id, "invocationId")?, s(id, "runtimeId")?)?;
            }
            event(
                &tx,
                session,
                id,
                // broker-headless-start.ts stamps this durable acceptance headless.
                Some("headless"),
                "turn",
                "turn.accepted",
                &json!({"promptLength":prompt_length,"authority":"durable-start-graph"}),
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn finish_broker_start(
        &mut self,
        record: &Value,
        hello: &Value,
        allocation: &Value,
        started: &Value,
        snapshot: &Value,
        submission: Option<&str>,
        submission_door: Option<&str>,
        submission_class: Option<&str>,
        submission_origin: Option<&Value>,
        operator_attach_pending: bool,
        launch_execution: Option<&Value>,
    ) -> Result<()> {
        let id = &record["admission"]["identity"];
        let execution = &record["admission"]["execution"];
        let plan = &record["admission"]["plan"];
        let session = self
            .session(s(id, "hostSessionId")?)?
            .context("missing session")?;
        let now = timestamp();
        let status = if snapshot["state"] == "running" {
            "busy"
        } else {
            "ready"
        };
        // executionReleaseState: Bun's shape and key order, never the aspd
        // response verbatim (it also carries worker.hostedDrivers).
        let rel = &record["executionRelease"];
        let mut release = json!({"source":"aspd","operationId":id["operationId"],"releaseId":rel["releaseId"],"sourceCommit":rel["sourceCommit"],"builtAt":rel["builtAt"],"releaseRoot":rel["releaseRoot"],"worker":{"protocol":rel["worker"]["protocol"],"executable":record["hosting"]["executable"],"argvPrefix":rel["worker"]["argvPrefix"]}});
        if let Some(h) = hello_release(hello) {
            release["helloRelease"] = h;
        }
        let paths = &record["hosting"]["paths"];
        let mut broker = json!({"protocolVersion":hello["protocolVersion"],"multiInvocation":hello["capabilities"]["multiInvocation"],"startedAt":now,"ownerServerInstanceId":format!("hrc-server:{}",std::process::id()),"inspection":hello["capabilities"]["inspection"]});
        let driver_kind = &execution["driver"];
        if let Some(authority) = hello["drivers"]
            .as_array()
            .and_then(|d| d.iter().find(|d| &d["kind"] == driver_kind))
            .and_then(|d| d.get("evidenceAuthority"))
        {
            broker["evidenceAuthority"] = authority.clone();
        }
        for (k, v) in json!({"endpoint":{"kind":"unix-jsonrpc-ndjson","socketPath":paths["brokerIpcSocketPath"],"attachTokenRef":{"kind":"file","path":paths["attachTokenPath"],"redacted":true}},"generation":id["generation"],"brokerCommand":allocation["brokerCommand"],"brokerPid":allocation["brokerPid"],"brokerWindow":allocation["brokerWindow"]})
        .as_object()
        .into_iter()
        .flatten()
        {
            broker[k] = v.clone();
        }
        if let Some(observer) = paths.get("observerSocketPath") {
            broker["endpoint"]["observerSocketPath"] = observer.clone();
        }
        if let Some(tui) = allocation.get("tuiWindow") {
            broker["tuiWindow"] = tui.clone();
        }
        if let Some(observer) = allocation.get("observerWindow") {
            broker["observerWindow"] = observer.clone();
        }
        // T-12046 §5 step 5: an hrcpty seat records its supervisor in the
        // normalized hosting shape; it has no tmux windows.
        let hrcpty = allocation.get("hrcpty");
        if let Some(h) = hrcpty {
            broker["substrate"] = json!({"kind":"leased-hrcpty","socketPath":h["socketPath"],"pid":h["pid"],"generation":id["generation"],"eventLedgerPath":paths["eventLedgerPath"]});
            broker["presentation"] = json!({"kind":"hrcpty","socketPath":h["socketPath"],"operatorAttachTarget":true,"attachCommand":h["attachCommand"]});
        }
        let tmux = broker_tmux(execution, allocation, &id["generation"], false);
        let capabilities = started
            .get("capabilities")
            .or_else(|| snapshot.get("capabilities"))
            .cloned()
            .unwrap_or(json!({}));
        let mut state = json!({"schemaVersion":"runtime-state/v1","kind":"harness-broker","runtimeId":id["runtimeId"],"hostSessionId":id["hostSessionId"],"generation":id["generation"],"status":status,"executionRelease":release,"selection":plan["selection"],"hosting":hosting_state(execution),"hrcPolicy":{},"createdAt":now,"updatedAt":now,"compile":{"compileId":plan["compileId"],"planHash":plan["planHash"],"selectedProfileId":execution["profile"]["profileId"],"selectedProfileHash":execution["profile"]["profileHash"],"specHash":record["admission"]["specHash"],"startRequestHash":execution["profile"]["startRequestHash"],"selection":plan["selection"]},"broker":broker,"control":{"mode":"broker-ipc","brokerAttached":true},"tmux":tmux,"invocation":{"invocationId":id["invocationId"],"state":snapshot["state"],"driver":execution["driver"],"harnessRuntime":plan["selection"]["harness"],"capabilities":capabilities},"permission":{"negotiated":true,"pending":[]},"input":{"pendingDepth":0}});
        let sub_door = submission_door.unwrap_or("invoke");
        let sub_class = submission_class.unwrap_or(match sub_door {
            "steer" => "steer",
            "enqueue" => "queue",
            "preempt" => "preempt",
            _ => "exclusive",
        });
        if let Some(sub) = submission {
            state["brokerDispatchDiagnostics"] = json!({
                "submissions": [{
                    "submissionId": sub,
                    "runId": id["runId"],
                    "door": sub_door,
                    "admissionClass": sub_class,
                    "acceptedAt": now,
                    "handedToHarnessAt": Value::Null,
                    "turnStartedAt": Value::Null,
                    "turnId": Value::Null,
                    "absorbedAt": Value::Null,
                    "absorbedTurnId": Value::Null,
                    "lastMilestone": "accepted"
                }]
            });
        }
        // An operator attaching through the attached door needs no viewer window.
        let presentation = json!({"operatorAttachable":allocation.get("tuiWindow").is_some() || hrcpty.is_some(),"viewerRequested":plan["selection"]["presentation"] == true && !operator_attach_pending});
        let tx = self.sqlite.transaction()?;
        tx.execute("UPDATE runtimes SET status=?,status_changed_at=?,runtime_state_json=?,presentation_json=?,execution_json=?,updated_at=? WHERE runtime_id=?",params![status,now,state.to_string(),presentation.to_string(),launch_execution.map(Value::to_string),now,s(id,"runtimeId")?])?;
        tx.execute("UPDATE broker_invocations SET invocation_state=?,capabilities_json=?,broker_pid=?,updated_at=? WHERE invocation_id=?",params![snapshot["state"].as_str().unwrap_or("ready"),capabilities.to_string(),allocation["brokerPid"].as_i64(),now,s(id,"invocationId")?])?;
        tx.execute("UPDATE runtime_operations SET status='completed',completed_at=?,updated_at=?,capability_resolution_json=? WHERE operation_id=?",params![now,now,json!({"brokerHello":hello["capabilities"],"invocation":capabilities,"result":{"status":"started"}}).to_string(),s(id,"operationId")?])?;
        let mut announced = false;
        if let Some(submission) = submission {
            tx.execute(
                "UPDATE runs SET broker_submission_id=? WHERE run_id=?",
                params![submission, id["runId"].as_str()],
            )?;
            let envelope_id = submission_origin.and_then(|o| o["envelopeId"].as_str());
            let origin_json = submission_origin.map(Value::to_string);
            tx.execute(
                "INSERT INTO submission_admissions
                    (submission_id, run_id, runtime_id, invocation_id, door, envelope_id, admitted_at, input_id, admission_class, origin_json)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(submission_id) DO UPDATE SET
                    run_id = COALESCE(excluded.run_id, submission_admissions.run_id),
                    runtime_id = COALESCE(excluded.runtime_id, submission_admissions.runtime_id),
                    invocation_id = COALESCE(excluded.invocation_id, submission_admissions.invocation_id),
                    door = COALESCE(excluded.door, submission_admissions.door),
                    envelope_id = COALESCE(excluded.envelope_id, submission_admissions.envelope_id),
                    admitted_at = COALESCE(submission_admissions.admitted_at, excluded.admitted_at),
                    input_id = COALESCE(excluded.input_id, submission_admissions.input_id),
                    admission_class = COALESCE(excluded.admission_class, submission_admissions.admission_class),
                    origin_json = COALESCE(excluded.origin_json, submission_admissions.origin_json)",
                params![
                    submission,
                    id["runId"].as_str(),
                    s(id, "runtimeId")?,
                    s(id, "invocationId")?,
                    sub_door,
                    envelope_id,
                    now,
                    submission,
                    sub_class,
                    origin_json
                ],
            )?;
            let milestone_payload = json!({
                "runtimeId": id["runtimeId"],
                "invocationId": id["invocationId"],
                "submissionId": submission,
                "inputId": submission,
                "runId": id["runId"],
                "door": sub_door,
                "admissionClass": sub_class,
                "class": sub_class,
                "origin": submission_origin.cloned().unwrap_or(Value::Null),
                "milestone": "accepted",
                "observedAt": now
            });
            event(
                &tx,
                &session,
                id,
                None,
                "input",
                "broker.submission.milestone",
                &milestone_payload,
            )?;
            announced = true;
        }
        tx.execute(
            "UPDATE sessions SET last_applied_intent_json=?,updated_at=? WHERE host_session_id=?",
            params![
                crate::stored_intent(&record["intent"]),
                now,
                s(id, "hostSessionId")?
            ],
        )?;
        if allocation.get("tuiWindow").is_some() {
            // Bun appends the presentation decision with no run or transport.
            let mut runtime_only = id.clone();
            runtime_only["runId"] = Value::Null;
            event(
                &tx,
                &session,
                &runtime_only,
                None,
                "runtime",
                "runtime.presentation",
                &json!({"invocation":{"operatorAttachPending":operator_attach_pending},"presentation":presentation,"tmux":{"socketPath":paths["btmuxSocketPath"],"attachTarget":format!("{}:tui",s(paths,"sessionName")?)}}),
            )?;
            announced = true;
        } else if let Some(h) = hrcpty {
            let mut runtime_only = id.clone();
            runtime_only["runId"] = Value::Null;
            event(
                &tx,
                &session,
                &runtime_only,
                None,
                "runtime",
                "runtime.presentation",
                &json!({"invocation":{"operatorAttachPending":operator_attach_pending},"presentation":presentation,"hrcpty":{"socketPath":h["socketPath"],"attachCommand":h["attachCommand"]}}),
            )?;
            announced = true;
        }
        if !announced {
            let mut runtime_only = id.clone();
            runtime_only["runId"] = Value::Null;
            event(
                &tx,
                &session,
                &runtime_only,
                None,
                "session",
                "session.changed",
                &json!({"cause":"runtime_started","runtimeId":id["runtimeId"],"status":status}),
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
/// The compiled process shape a seat's liveness reads after birth (T-13961):
/// an executionTransport of `pty` means the pty child is the harness.
fn hosting_state(execution: &Value) -> Value {
    let hosting = &execution["hosting"];
    json!({"executionTransport":hosting["executionTransport"],"terminalHost":hosting["terminalHost"]})
}
fn event(
    db: &Connection,
    session: &Value,
    id: &Value,
    transport: Option<&str>,
    category: &str,
    kind: &str,
    payload: &Value,
) -> Result<()> {
    crate::append_event(
        db,
        &crate::EventWrite {
            ts: &timestamp(),
            host_session_id: Some(s(session, "hostSessionId")?),
            scope_ref: Some(s(session, "scopeRef")?),
            lane_ref: Some(crate::storage_lane(s(session, "laneRef")?)),
            generation: session["generation"].as_i64(),
            runtime_id: id["runtimeId"].as_str(),
            run_id: id["runId"].as_str(),
            category,
            event_kind: kind,
            transport,
            payload_json: &payload.to_string(),
            ..Default::default()
        },
    )?;
    Ok(())
}

/// toBrokerTmuxJson (with kind, the tmux_json column) / toRuntimeStateTmux:
/// Bun's key order, so the aspd allocation's own order never leaks through.
fn broker_tmux(execution: &Value, allocation: &Value, generation: &Value, kind: bool) -> Value {
    let Some(window) = allocation["tuiWindow"].as_object() else {
        return allocation["tuiWindow"].clone();
    };
    let mut tmux = serde_json::Map::new();
    if kind {
        tmux.insert("kind".into(), "broker-tmux-allocation".into());
    }
    tmux.insert("brokerDriver".into(), execution["driver"].clone());
    tmux.insert(
        "socketPath".into(),
        window.get("socketPath").cloned().unwrap_or(Value::Null),
    );
    tmux.insert("allocatedAt".into(), allocation["allocatedAt"].clone());
    for key in [
        "sessionId",
        "windowId",
        "paneId",
        "sessionName",
        "windowName",
    ] {
        if let Some(v) = window.get(key) {
            tmux.insert(key.into(), v.clone());
        }
    }
    tmux.insert("generation".into(), generation.clone());
    for (key, v) in window {
        if !tmux.contains_key(key) {
            tmux.insert(key.clone(), v.clone());
        }
    }
    Value::Object(tmux)
}
