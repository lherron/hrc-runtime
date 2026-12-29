//! Every seat is on prae (P-01214): mail hints and the stop gate print prae forms only.
use serde_json::json;
mod fixture {
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/test_support.rs"));
}

#[test]
fn stop_gate_prints_prae_forms() -> anyhow::Result<()> {
    let (_scratch, db) = fixture::ScratchStore::new()?;
    let scope = "agent:cody:project:p/lane:main";
    let blocking = [json!({
        "id":"EN-123", "roomKey":"p/inbox", "from":{"scopeRef":"mable@p:primary"}, "body":"Please\n reply."
    })];
    let result = db.mail_stop("rt-golden", scope, &blocking)?;
    assert_eq!(result["decision"], "block");
    assert_eq!(
        result["reason"],
        "Turn finish paused: 1 unanswered envelope remain (refusal 1/3).\n- p/inbox from mable@p:primary: Please reply.\nRun `prae room mail find --to me`, then read `prae room mail get <EN-id> --json` for the body, replyTo and etag. Reply (`prae room say <EN-id> --to <replyTo> - <<'EOF'`) or defer (`prae room mail defer <EN-id> --reason '<why>' --if-match <etag>`) every envelope before stopping. Replying IS the ack; deferred envelopes leave this gate."
    );
    db.mail_stop("rt-golden", scope, &blocking)?;
    assert_eq!(
        db.mail_stop("rt-golden", scope, &blocking)?["reason"],
        "refusal_cap"
    );
    assert_eq!(db.mail_stop("rt-golden", scope, &[])?["reason"], "clear");
    Ok(())
}

/// A brief marked `reportRequired` stays open for the whole task: the gate
/// blocks twice in every turn, and names the report, not a plain reply.
#[test]
fn a_report_required_brief_is_gated_again_each_turn() -> anyhow::Result<()> {
    let (_scratch, db) = fixture::ScratchStore::new()?;
    let scope = "agent:cody:project:p:task:T-14000/lane:main";
    let from = json!({"scopeRef":"mable@p:primary"});
    let plain = json!({"id":"EN-122", "roomKey":"T-14000", "from":from, "body":"One more thing."});
    let brief = json!({
        "id":"EN-123", "roomKey":"T-14000", "from":from, "replyTo":"mable@p:primary",
        "body":"Build it.", "reportRequired":true
    });
    let turn = |seq: i64| -> anyhow::Result<()> {
        std::thread::sleep(std::time::Duration::from_millis(3));
        db.sqlite.execute(
            "INSERT INTO hrc_events(stream_seq,ts,host_session_id,scope_ref,lane_ref,generation,runtime_id,category,event_kind,payload_json) VALUES(?,?,'hsid','agent:cody:project:p:task:T-14000','main',1,'rt-golden','turn','turn.started','{}')",
            rusqlite::params![seq, hrc_store::timestamp()],
        )?;
        std::thread::sleep(std::time::Duration::from_millis(3));
        Ok(())
    };
    let stops = |blocking: &[serde_json::Value]| -> anyhow::Result<Vec<serde_json::Value>> {
        (0..4)
            .map(|_| Ok(db.mail_stop("rt-golden", scope, blocking)?["decision"].take()))
            .collect()
    };
    let held = ["block", "block", "allow", "allow"];

    turn(1)?;
    let owed = "Turn finish paused: report owed on EN-123 (T-14000, from mable@p:primary).\n- Finished?  prae room say T-14000 --to mable@p:primary --discharges EN-123 - <<'EOF'\n- Already reported?  prae room say EN-123 --to mable@p:primary --note --discharges EN-123 -m 'reported in EN-…'\n- Waiting on someone, or on your own run?  prae room mail defer EN-123 --reason '…' --retry-after 30m";
    let both = db.mail_stop("rt-text", scope, &[plain.clone(), brief.clone()])?;
    let reason = both["reason"].as_str().unwrap();
    assert!(
        reason.starts_with(&format!(
            "{owed}\nTurn finish paused: 1 unanswered envelope remain (refusal 1/3).\n- T-14000 from mable@p:primary: One more thing.\nRun `prae room mail find"
        )),
        "{reason}"
    );
    assert_eq!(
        db.mail_stop("rt-alone", scope, std::slice::from_ref(&brief))?["reason"],
        owed
    );

    assert_eq!(stops(std::slice::from_ref(&brief))?, held);
    turn(2)?;
    assert_eq!(stops(&[brief])?, held);

    // Ordinary mail keeps one count across turns.
    let later = json!({"id":"EN-124", "roomKey":"T-14000", "from":from, "body":"Hello."});
    assert_eq!(stops(std::slice::from_ref(&later))?, held);
    turn(3)?;
    assert_eq!(stops(&[later])?, ["allow"; 4]);
    Ok(())
}

#[test]
fn native_mail_hint_golden() {
    assert_eq!(
        hrc_store::mail_hint_text(1),
        "Mail hint from HRC: 1 envelope is waiting for this seat. Run `prae room mail find --to me` to see them and `prae room mail get EN-xxxxx` to read one. Replying with `prae room say <EN-id> --to <replyTo> - <<'EOF'` answers it now; anything unanswered presents at turn end."
    );
    assert_eq!(
        hrc_store::mail_hint_text(2),
        "Mail hint from HRC: 2 envelopes are waiting for this seat. Run `prae room mail find --to me` to see them and `prae room mail get EN-xxxxx` to read one. Replying with `prae room say <EN-id> --to <replyTo> - <<'EOF'` answers it now; anything unanswered presents at turn end."
    );
}
