//! Small persisted fixtures through the same dispatcher as HTTP and kernel reads.
use super::*;
use crate::server::turns::admission::tests::server;

async fn get(server: &Shared, route: &str) -> Result<(u16, Value)> {
    let response = dispatch(
        State(server.clone()),
        Request::builder()
            .uri(route)
            .body(axum::body::Body::empty())?,
    )
    .await;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    assert_eq!(status, 200, "{route}: {}", String::from_utf8_lossy(&bytes));
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn owner_doctor_composes_node_placement_and_target_checks() -> Result<()> {
    let (_scratch, server) = server("off", false)?;
    let (_, checks) = get(&server, "/v1/doctor").await?;
    let checks = checks.as_array().expect("doctor check array");
    assert_eq!(
        checks
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "hrc-daemon",
            "node-identity",
            "federation-config",
            "placement-skew"
        ]
    );
    assert!(checks.iter().all(|c| c["status"] == "ok"), "{checks:?}");
    assert_eq!(checks[3]["detail"], "no placement bindings on this node");
    let (_, checks) = get(
        &server,
        "/v1/doctor?sessionRef=agent:test:project:fixture/lane:main",
    )
    .await?;
    assert_eq!(checks[4]["name"], "target-lookup");
    assert_eq!(checks[4]["status"], "fail");
    assert!(
        checks[4]["detail"]
            .as_str()
            .unwrap()
            .starts_with("[unknown_session]")
    );
    server.write(|db| db.create_session("agent:test:project:fixture", "main"))?;
    let (_, checks) = get(
        &server,
        "/v1/doctor?sessionRef=agent:test:project:fixture/lane:main",
    )
    .await?;
    assert_eq!(checks[4]["name"], "target-lookup");
    assert_eq!(checks[4]["status"], "ok");
    assert_eq!(checks[5]["name"], "target-health");
    assert_eq!(checks[6]["name"], "dm-capability");
    assert_eq!(checks[7]["name"], "runtime");
    Ok(())
}

#[tokio::test]
async fn owner_broker_stats_preserves_selection_and_counts() -> Result<()> {
    let (_scratch, server) = server("off", false)?;
    server.write(|db| -> Result<()> {
        let host = db.create_session("agent:test:project:fixture", "main")?.0["hostSessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        db.sqlite.execute("INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,active_invocation_id,created_at,updated_at) VALUES('rt',?,'agent:test:project:fixture','main',1,'headless','ready',0,'harness-broker','inv','now','now')", [&host])?;
        db.sqlite.execute("INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,broker_protocol,broker_driver,invocation_state,capabilities_json,spec_hash,start_request_hash,selected_profile_hash,spec_projection_json,created_at,updated_at) VALUES('inv','op','rt','harness-broker/0.2','test','running','{}','h','h','h','{}','now','now')", [])?;
        Ok(())
    })?;
    for (i, kind) in ["turn.started", "tool.call.started", "turn.completed"]
        .into_iter()
        .enumerate()
    {
        controller::apply_one(
            &server,
            &json!({"invocationId":"inv","seq":i+1,"type":kind,"turnId":"turn-1","time":"2026-11-05T19:00:00.000Z","payload":{}}),
        )?;
    }
    let (_, stats) = get(&server, "/v1/broker-stats?targetId=inv").await?;
    assert_eq!(stats["targetKind"], "invocation");
    assert_eq!(stats["runtimeIds"], json!(["rt"]));
    assert_eq!(stats["invocationIds"], json!(["inv"]));
    assert_eq!(
        stats["eventTypes"],
        json!({"tool.call.started":1,"turn.completed":1,"turn.started":1})
    );
    assert_eq!(stats["turnCount"], 1);
    assert_eq!(stats["toolCallCount"], 1);
    assert_eq!(
        stats["perTurn"],
        json!([{"turnId":"turn-1","toolCallCount":1}])
    );
    assert_eq!(stats["firstActivity"], "2026-11-05T19:00:00.000Z");
    assert_eq!(stats["lastActivity"], stats["firstActivity"]);
    let (_, empty) = get(&server, "/v1/broker-stats?sourceRef=absent").await?;
    assert_eq!(empty["turnCount"], 0);
    assert_eq!(empty["perTurn"], json!([]));
    assert!(empty["firstActivity"].is_null());
    for suffix in ["", "?targetId=missing", "?targetId=rt&sourceRef=source"] {
        let mut replies = vec![];
        for route in ["/v1/broker-forensics", "/v1/broker-stats"] {
            let response = dispatch(
                State(server.clone()),
                Request::builder()
                    .uri(format!("{route}{suffix}"))
                    .body(axum::body::Body::empty())?,
            )
            .await;
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await?;
            replies.push((status, serde_json::from_slice::<Value>(&bytes)?));
        }
        assert_eq!(replies[0], replies[1]);
        assert_eq!(replies[0].0, StatusCode::BAD_REQUEST);
    }
    Ok(())
}

#[tokio::test]
async fn seat_record_has_run_survives_prune_and_revival_avoids_never_started() -> Result<()> {
    let (_scratch, server) = server("off", false)?;
    let scope = "agent:test:project:fixture:task:T-18578";
    let host = server.write(|db| -> Result<String> {
        let session = db.create_session(scope, "main")?.0;
        let host = session["hostSessionId"].as_str().unwrap().to_owned();
        db.sqlite.execute(
            "UPDATE sessions SET last_applied_intent_json=? WHERE host_session_id=?",
            [
                r#"{"placement":{"cwd":"/tmp"},"harness":{"interactive":true}}"#,
                &host,
            ],
        )?;
        Ok(host)
    })?;

    // Never started: hasRun=false, hasResumableContinuation=false, revival=never_started.
    let (_, seat) = get(
        &server,
        &format!("/v1/sessions/get?scopeRef={scope}&laneRef=main"),
    )
    .await?;
    assert_eq!(seat["hasRun"], false);
    assert_eq!(seat["hasResumableContinuation"], false);
    let (_, rev) = get(
        &server,
        &format!("/v1/sessions/revival?hostSessionId={host}&expectedGeneration=1"),
    )
    .await?;
    assert_eq!(rev["reason"], "never_started");

    // Runtime pruned with no conversation: continuities.has_run preserves hasRun=true,
    // and revival does not revert to never_started.
    server.write(|db| -> Result<()> {
        db.sqlite.execute(
            "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,created_at,updated_at) VALUES('rt-pruned',?,?,'main',1,'hrcpty','terminated',0,'harness-broker','now','now')",
            [&host, scope],
        )?;
        let (removed, _) = db.prune_runtime_batch(&["rt-pruned".into()])?;
        assert_eq!(removed, 1);
        Ok(())
    })?;
    let (_, seat) = get(
        &server,
        &format!("/v1/sessions/get?scopeRef={scope}&laneRef=main"),
    )
    .await?;
    assert_eq!(seat["hasRun"], true);
    assert_eq!(seat["hasResumableContinuation"], false);
    let (_, rev) = get(
        &server,
        &format!("/v1/sessions/revival?hostSessionId={host}&expectedGeneration=1"),
    )
    .await?;
    assert_eq!(rev["state"], "reaped");
    assert_eq!(rev["canContinue"], false);
    assert_eq!(rev["continueReason"], "no_resumable_continuation");
    assert_eq!(rev["canRecap"], false);
    assert_eq!(rev["recapReason"], "transcript_unavailable");
    assert!(rev.get("reason").is_none(), "{rev}");

    // Pruned seat with usable conversation: resumable and revival canContinue=true.
    server.write(|db| -> Result<()> {
        db.sqlite.execute(
            "UPDATE sessions SET continuation_json=? WHERE host_session_id=?",
            [
                r#"{"provider":"codex","kind":"thread","key":"thr-1"}"#,
                &host,
            ],
        )?;
        Ok(())
    })?;
    let (_, seat) = get(
        &server,
        &format!("/v1/sessions/get?scopeRef={scope}&laneRef=main"),
    )
    .await?;
    assert_eq!(seat["hasRun"], true);
    assert_eq!(seat["hasResumableContinuation"], true);
    let (_, rev) = get(
        &server,
        &format!("/v1/sessions/revival?hostSessionId={host}&expectedGeneration=1"),
    )
    .await?;
    assert_eq!(rev["state"], "reaped");
    assert_eq!(rev["canContinue"], true);
    assert_eq!(rev["canRecap"], false);
    assert_eq!(rev["recapReason"], "transcript_unavailable");

    // Dropped conversation: hasRun stays true, hasResumableContinuation=false, revival=continuation_dropped.
    server.write(|db| -> Result<()> {
        db.sqlite.execute(
            "UPDATE sessions SET continuation_reuse_disabled=1 WHERE host_session_id=?",
            [&host],
        )?;
        Ok(())
    })?;
    let (_, seat) = get(
        &server,
        &format!("/v1/sessions/get?scopeRef={scope}&laneRef=main"),
    )
    .await?;
    assert_eq!(seat["hasRun"], true);
    assert_eq!(seat["hasResumableContinuation"], false);
    let (_, rev) = get(
        &server,
        &format!("/v1/sessions/revival?hostSessionId={host}&expectedGeneration=1"),
    )
    .await?;
    assert_eq!(rev["canContinue"], false);
    assert_eq!(rev["continueReason"], "continuation_dropped");

    // Unknown provider is rejected by the shared usable-conversation check.
    server.write(|db| -> Result<()> {
        db.sqlite.execute(
            "UPDATE sessions SET continuation_reuse_disabled=0, continuation_json=? WHERE host_session_id=?",
            [r#"{"provider":"arris","kind":"host-incarnation","key":"inc-1"}"#, &host],
        )?;
        Ok(())
    })?;
    let (_, seat) = get(
        &server,
        &format!("/v1/sessions/get?scopeRef={scope}&laneRef=main"),
    )
    .await?;
    assert_eq!(seat["hasRun"], true);
    assert_eq!(seat["hasResumableContinuation"], false);
    let (_, rev) = get(
        &server,
        &format!("/v1/sessions/revival?hostSessionId={host}&expectedGeneration=1"),
    )
    .await?;
    assert_eq!(rev["canContinue"], false);
    assert_eq!(rev["continueReason"], "no_resumable_continuation");
    Ok(())
}

#[tokio::test]
async fn continuation_writes_announce_only_real_changes() -> Result<()> {
    let (_scratch, server) = server("off", false)?;
    let scope = "agent:test:project:fixture:task:T-18578-events";
    let host = server.write(|db| -> Result<String> {
        let session = db.create_session(scope, "main")?.0;
        let host = session["hostSessionId"].as_str().unwrap().to_owned();
        db.sqlite.execute(
            "INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,created_at,updated_at) VALUES('rt-ev',?,?,'main',1,'hrcpty','ready',0,'harness-broker','now','now')",
            [&host, scope],
        )?;
        Ok(host)
    })?;
    let count_changed = || -> Result<i64> {
        Ok(server.read()?.sqlite.query_row(
            "SELECT COUNT(*) FROM hrc_events WHERE scope_ref=? AND event_kind='session.continuation_changed'",
            [scope],
            |r| r.get(0),
        )?)
    };
    assert_eq!(count_changed()?, 0);

    // First usable conversation flips hasResumableContinuation false -> true: announces once.
    let emitted = server.write(|db| {
        sessions::write_continuation(
            &db.sqlite,
            &host,
            sessions::ContinuationWrite::Set(r#"{"provider":"codex","kind":"thread","key":"k1"}"#),
            "2027-01-02T00:00:01.000Z",
            true,
        )
    })?;
    assert!(emitted);
    assert_eq!(count_changed()?, 1);

    // Repeating a usable conversation keeps hasResumableContinuation true: silent.
    let emitted = server.write(|db| {
        sessions::write_continuation(
            &db.sqlite,
            &host,
            sessions::ContinuationWrite::Set(r#"{"provider":"codex","kind":"thread","key":"k2"}"#),
            "2027-01-02T00:00:02.000Z",
            true,
        )
    })?;
    assert!(!emitted);
    assert_eq!(count_changed()?, 1);

    // Disabling reuse flips true -> false: announces once.
    let emitted = server.write(|db| {
        sessions::write_continuation(
            &db.sqlite,
            &host,
            sessions::ContinuationWrite::DisableReuse,
            "2027-01-02T00:00:03.000Z",
            true,
        )
    })?;
    assert!(emitted);
    assert_eq!(count_changed()?, 2);

    // Repeating disable keeps false: silent.
    let emitted = server.write(|db| {
        sessions::write_continuation(
            &db.sqlite,
            &host,
            sessions::ContinuationWrite::DisableReuse,
            "2027-01-02T00:00:04.000Z",
            true,
        )
    })?;
    assert!(!emitted);
    assert_eq!(count_changed()?, 2);

    // Re-enabling reuse (resume::bind) flips false -> true: announces once.
    let emitted = server.write(|db| {
        sessions::write_continuation(
            &db.sqlite,
            &host,
            sessions::ContinuationWrite::EnableReuse,
            "2027-01-02T00:00:05.000Z",
            true,
        )
    })?;
    assert!(emitted);
    assert_eq!(count_changed()?, 3);

    // Caller that writes its own session.* event passes announce=false: no duplicate.
    let emitted = server.write(|db| {
        sessions::write_continuation(
            &db.sqlite,
            &host,
            sessions::ContinuationWrite::DisableReuse,
            "2027-01-02T00:00:06.000Z",
            false,
        )
    })?;
    assert!(!emitted);
    assert_eq!(count_changed()?, 3);
    Ok(())
}

#[tokio::test]
async fn releasing_an_address_announces_a_conversation_hrc_may_continue_again() -> Result<()> {
    let (_scratch, server) = server("off", false)?;
    for (task, continuation, disabled, announced) in [
        ("kept", r#"{"provider":"codex","key":"k1"}"#, 0, 1),
        ("dropped", r#"{"provider":"codex","key":"k1"}"#, 1, 0),
        ("unknown", r#"{"provider":"arris","key":"k1"}"#, 0, 0),
    ] {
        let scope = format!("agent:test:project:fixture:task:release-{task}");
        let count = server.write(|db| -> Result<i64> {
            let host = db.create_session(&scope, "main")?.0["hostSessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            db.sqlite.execute(
                "UPDATE sessions SET continuation_json=?,continuation_reuse_disabled=? WHERE host_session_id=?",
                rusqlite::params![continuation, disabled, host],
            )?;
            db.sqlite.execute(
                "INSERT INTO participant_address_reservations(reservation_id,class_id,scope_ref,lane_ref,home_node_id,state,created_at,updated_at) VALUES (?,'cls',?,'main','home','held','now','now')",
                [task, &scope],
            )?;
            let released =
                db.release_participant_address(&scope, "main", "home", "agent:mable", "test")?;
            assert!(matches!(
                released,
                hrc_store::ParticipantRelease::Released(_)
            ));
            Ok(db.sqlite.query_row(
                "SELECT COUNT(*) FROM hrc_events WHERE scope_ref=? AND event_kind='session.continuation_changed'",
                [&scope],
                |r| r.get(0),
            )?)
        })?;
        assert_eq!(count, announced, "{task}");
    }
    Ok(())
}
