//! The forward registry's steps, in id order. Each is SQL where SQL is
//! enough and Rust where it needs a condition (T-12840 r3 section 1).
use rusqlite::{Connection, OptionalExtension};

/// The live stores measured against the baseline (T-12840 C-36031, T-13059):
///
/// - `placement_ledger` existed on every node but in no migration; the
///   daemon (and Bun before it) created it lazily. It joins the graph here,
///   and the daemon no longer creates schema.
/// - max3 lacked two `messages` indexes the baseline has.
/// - Every node carried `runs.dispatch_request_hash`, which T-07407 removed
///   from the TypeScript history (idempotency key as sole dispatch identity)
///   while old stores kept it. Nothing reads it.
///
/// Each statement is the text stored on the live nodes (SQLite drops
/// `IF NOT EXISTS` and keeps the rest), so a reconciled store and a fresh one
/// carry the same `sqlite_master` text. Column order on `runs` and
/// `broker_invocation_events` still differs on some nodes; no rebuild, since
/// every reader names its columns (mable ruling, T-13059).
pub fn m0132_reconcile_live_stores(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_host_session_seq
        ON messages(host_session_id, message_seq);
CREATE INDEX IF NOT EXISTS idx_messages_host_session_generation_seq
        ON messages(host_session_id, generation, message_seq);
CREATE TABLE IF NOT EXISTS placement_ledger (
      scope_ref TEXT PRIMARY KEY,
      home_node_id TEXT NOT NULL,
      state TEXT NOT NULL CHECK (state IN ('active', 'retired')),
      retired_at TEXT,
      retirement_reason TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      CHECK (
        (state = 'active' AND retired_at IS NULL AND retirement_reason IS NULL) OR
        (state = 'retired' AND retired_at IS NOT NULL AND retirement_reason IS NOT NULL)
      )
    );",
    )?;
    // DROP COLUMN rewrites `runs` in place inside this transaction; it needs
    // no foreign-key change, since the column is in no key, index, trigger
    // or view, so the step is not a rebuild.
    let dead = conn
        .query_row(
            "SELECT 1 FROM pragma_table_info('runs') WHERE name = 'dispatch_request_hash'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if dead {
        conn.execute_batch("ALTER TABLE runs DROP COLUMN dispatch_request_hash")?;
    }
    Ok(())
}

/// Display-only host disposition. Nullable additions preserve exported rows.
pub fn m0133_participant_parked_disposition(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "ALTER TABLE participant_address_reservations ADD COLUMN disposition TEXT CHECK (disposition IS NULL OR disposition='parked');
         ALTER TABLE participant_address_reservations ADD COLUMN disposition_at TEXT;",
    )?;
    Ok(())
}

/// T-13438: `hrc-launched` joins the lifecycle owners, for a participant HRC
/// itself registers and starts (self-brokered launch, T-13434 section 6).
/// SQLite cannot alter a CHECK, so the table is rebuilt: same columns in the
/// same order, the baseline text with one more value, and its one index.
/// `participant_registration_attempts` and `participant_host_bindings`
/// reference it by name and resolve to the renamed table; no trigger or view
/// names it.
pub fn m0134_participant_hrc_launched_owner(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE \"participant_registrations_0134\" (
  registration_id TEXT PRIMARY KEY,
  class_id TEXT,
  join_direction TEXT NOT NULL CHECK (join_direction IN ('hrc-hosted', 'participant-served')),
  participant_key TEXT,
  scope_ref TEXT NOT NULL UNIQUE,
  lane_ref TEXT NOT NULL,
  host_session_id TEXT NOT NULL,
  generation INTEGER NOT NULL CHECK (generation >= 1),
  workspace_cwd TEXT,
  serving_socket_path TEXT,
  address_policy TEXT
          CHECK (address_policy IS NULL OR address_policy IN ('permanent-keyed', 'selected-scope')),
  continuity_policy TEXT
          CHECK (continuity_policy IS NULL OR continuity_policy IN ('key-scoped', 'host-incarnation')),
  lifecycle_owner TEXT
          CHECK (lifecycle_owner IS NULL OR lifecycle_owner IN ('hrc-managed', 'externally-owned', 'hrc-launched')),
  replay_semantics TEXT
          CHECK (replay_semantics IS NULL OR replay_semantics IN ('none', 'full-source-replay')),
  host_incarnation_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK (address_policy IS NOT NULL AND continuity_policy IS NOT NULL AND lifecycle_owner IS NOT NULL AND replay_semantics IS NOT NULL AND host_incarnation_id IS NOT NULL)
);
INSERT INTO participant_registrations_0134 SELECT registration_id,class_id,join_direction,participant_key,scope_ref,lane_ref,host_session_id,generation,workspace_cwd,serving_socket_path,address_policy,continuity_policy,lifecycle_owner,replay_semantics,host_incarnation_id,created_at,updated_at FROM participant_registrations;
DROP TABLE participant_registrations;
ALTER TABLE participant_registrations_0134 RENAME TO participant_registrations;
CREATE INDEX idx_participant_registration_incarnation
        ON participant_registrations(host_incarnation_id)
        WHERE host_incarnation_id IS NOT NULL;",
    )?;
    Ok(())
}

/// T-13691: HRC-authored dispositions live outside the broker sequence space.
pub fn m0135_submission_disposition_author(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "ALTER TABLE submission_admissions ADD COLUMN disposition_reason TEXT;
         ALTER TABLE submission_admissions ADD COLUMN disposition_author TEXT
             CHECK (disposition_author IN ('broker', 'hrc'));
         CREATE INDEX idx_broker_admissions_runtime_envelope
             ON broker_invocation_events(runtime_id,
                 CASE WHEN json_valid(broker_event_json) THEN json_extract(broker_event_json, '$.origin.envelopeId') END)
             WHERE type='admission.requested';",
    )?;
    Ok(())
}

/// T-13704: the submission id HRC mints before a broker submission call.
/// Attribution only: owner lookups match it so a run's events are found by
/// id however they interleave with the admission reply. Nothing that decides
/// or reports admission reads it.
pub fn m0136_runs_minted_submission_id(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "ALTER TABLE runs ADD COLUMN minted_submission_id TEXT;
         CREATE INDEX idx_runs_minted_submission_id
                 ON runs(minted_submission_id) WHERE minted_submission_id IS NOT NULL;",
    )?;
    Ok(())
}

pub fn m0137_invocation_payloads(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE payloads (
            hash TEXT PRIMARY KEY,
            body TEXT NOT NULL,
            byte_len INTEGER NOT NULL,
            created_at TEXT NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE payload_refs (
            hash TEXT NOT NULL REFERENCES payloads(hash),
            runtime_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (hash, runtime_id)
        ) WITHOUT ROWID;
        CREATE INDEX payload_refs_runtime ON payload_refs(runtime_id);",
    )?;
    Ok(())
}

/// A historical runtime can outlast its session's current projection. Deleting
/// it cannot refresh a missing projection, so leave that index row intact.
pub fn m0138_prune_runtime_session_index(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "DROP TRIGGER session_index_runtime_delete;
        CREATE TRIGGER session_index_runtime_delete
        AFTER DELETE ON runtimes
        BEGIN
            UPDATE session_index
            SET effective_status = projected.effective_status,
                execution_mode = projected.execution_mode
            FROM session_index_projection_source AS projected
            WHERE session_index.host_session_id = OLD.host_session_id
              AND session_index.generation = OLD.generation
              AND projected.host_session_id = OLD.host_session_id;
        END;",
    )?;
    Ok(())
}

/// The projection's runtime for a session's generation prefers a live runtime
/// over a terminal one. Ordering by `updated_at` alone let a late terminal
/// write on an archived predecessor outrank its ready `launch_successor`, so
/// the seat read inactive while it ran (hrc-ios T-14906). The terminal set is
/// `idx_runtimes_live`'s. Rows the old pick got wrong are re-projected.
pub fn m0139_session_index_prefers_live_runtime(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "DROP VIEW session_index_projection_source;
CREATE VIEW session_index_projection_source AS
      SELECT
        s.scope_ref,
        s.lane_ref,
        s.host_session_id,
        s.generation,
        c.agent_id, c.project_id, c.task_id,
        s.created_at,
        CASE
          WHEN lower(s.status) LIKE '%stale%' THEN 'stale'
          WHEN lower(s.status) LIKE '%inactive%'
            OR lower(s.status) LIKE '%archived%'
            OR lower(s.status) LIKE '%closed%'
            OR lower(s.status) LIKE '%terminated%' THEN 'inactive'
          WHEN lower(r.status) = 'detached' THEN 'detached'
          WHEN lower(r.status) LIKE '%stale%' THEN 'stale'
          WHEN r.runtime_id IS NULL
            OR lower(r.status) IN ('dead', 'stopped', 'crashed', 'exited', 'terminated')
            THEN 'inactive'
          ELSE 'active'
        END AS effective_status,
        CASE
          WHEN json_extract(s.last_applied_intent_json, '$.execution.preferredMode')
            IN ('headless', 'interactive', 'nonInteractive')
            THEN json_extract(s.last_applied_intent_json, '$.execution.preferredMode')
          WHEN r.transport = 'headless' THEN 'headless'
          WHEN r.supports_inflight_input = 1 THEN 'interactive'
          ELSE 'nonInteractive'
        END AS execution_mode,
        COALESCE(
          (
            SELECT MAX(e.ts)
            FROM hrc_events e
            WHERE e.host_session_id = s.host_session_id
              AND e.generation = s.generation
          ),
          r.last_activity_at,
          s.updated_at
        ) AS backfill_last_activity_at,
        (SELECT json_extract(m.value_json,'$') FROM session_metadata m WHERE m.scope_ref=s.scope_ref AND m.lane_ref=s.lane_ref AND m.key='title' ORDER BY CASE m.source WHEN 'api' THEN 3 WHEN 'launch' THEN 2 ELSE 1 END DESC LIMIT 1) AS title
      FROM sessions s
      INNER JOIN continuities c
        ON c.scope_ref = s.scope_ref
       AND c.lane_ref = s.lane_ref
       AND c.active_host_session_id = s.host_session_id
      LEFT JOIN runtimes r
        ON r.runtime_id = (
          SELECT lr.runtime_id
          FROM runtimes lr
          WHERE lr.host_session_id = s.host_session_id
            AND lr.generation = s.generation
          ORDER BY CASE WHEN lower(lr.status) IN ('archived', 'crashed', 'dead', 'disposed', 'exited',
                 'failed', 'stale', 'stopped', 'terminal', 'terminated') THEN 1 ELSE 0 END,
            lr.updated_at DESC, lr.runtime_id DESC
          LIMIT 1
        );
        UPDATE session_index
        SET effective_status = projected.effective_status,
            execution_mode = projected.execution_mode
        FROM session_index_projection_source AS projected
        WHERE projected.host_session_id = session_index.host_session_id
          AND (session_index.effective_status != projected.effective_status
            OR session_index.execution_mode != projected.execution_mode);",
    )?;
    Ok(())
}

/// A `runtime.detached` row is HRC's bookkeeping, not agent activity. Startup
/// detaches every externally owned participant (`startup_no_attachment`)
/// before it reattaches, so each HRC restart stamped every open Codex-desktop
/// tab "now" in `session_index` (T-14908). The trigger now skips that kind, and
/// rows whose `last_activity_at` came from a detach take their latest other
/// event's time instead.
pub fn m0140_session_index_ignores_detach_activity(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "DROP TRIGGER session_index_hrc_event_insert;
CREATE TRIGGER session_index_hrc_event_insert
      AFTER INSERT ON hrc_events
      WHEN NEW.event_kind != 'runtime.detached'
      BEGIN
        UPDATE session_index
        SET last_activity_at = max(last_activity_at, NEW.ts)
        WHERE host_session_id = NEW.host_session_id AND generation = NEW.generation;
      END;
        UPDATE session_index
        SET last_activity_at = (
          SELECT MAX(e.ts) FROM hrc_events e
          WHERE e.host_session_id = session_index.host_session_id
            AND e.generation = session_index.generation
            AND e.event_kind != 'runtime.detached'
        )
        WHERE EXISTS (
          SELECT 1 FROM hrc_events d
          WHERE d.event_kind = 'runtime.detached'
            AND d.host_session_id = session_index.host_session_id
            AND d.generation = session_index.generation
            AND d.ts = session_index.last_activity_at
        )
        AND EXISTS (
          SELECT 1 FROM hrc_events o
          WHERE o.host_session_id = session_index.host_session_id
            AND o.generation = session_index.generation
            AND o.event_kind != 'runtime.detached'
        );",
    )?;
    Ok(())
}

/// HRC's own bookkeeping events are not session activity. 0140 excluded the
/// startup `runtime.detached`; the operator's `participant.address_released`
/// (T-14921) has the same shape, so releasing 27 dead foundry test scopes
/// sorted them to the top of the session list as recently active. Exclude
/// both, and give rows stamped by a release their latest other event's time.
pub fn m0141_session_index_ignores_release_activity(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "DROP TRIGGER session_index_hrc_event_insert;
CREATE TRIGGER session_index_hrc_event_insert
      AFTER INSERT ON hrc_events
      WHEN NEW.event_kind NOT IN ('runtime.detached', 'participant.address_released')
      BEGIN
        UPDATE session_index
        SET last_activity_at = max(last_activity_at, NEW.ts)
        WHERE host_session_id = NEW.host_session_id AND generation = NEW.generation;
      END;
        UPDATE session_index
        SET last_activity_at = COALESCE(
          (
            SELECT MAX(e.ts) FROM hrc_events e
            WHERE e.host_session_id = session_index.host_session_id
              AND e.generation = session_index.generation
              AND e.event_kind NOT IN ('runtime.detached', 'participant.address_released')
          ),
          session_index.created_at
        )
        WHERE EXISTS (
          SELECT 1 FROM hrc_events d
          WHERE d.event_kind = 'participant.address_released'
            AND d.host_session_id = session_index.host_session_id
            AND d.generation = session_index.generation
            AND d.ts = session_index.last_activity_at
        );",
    )?;
    Ok(())
}

pub(super) fn m0142_session_revivals(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "CREATE TABLE session_revivals (
            request_id TEXT PRIMARY KEY,
            request_json TEXT NOT NULL,
            successor_host_session_id TEXT NOT NULL UNIQUE,
            intent_json TEXT NOT NULL,
            continuation_json TEXT NOT NULL,
            outcome TEXT NOT NULL CHECK (outcome IN ('unknown','start_retry','refused','started')),
            operation_id TEXT,
            code TEXT,
            message TEXT,
            first_turn_json TEXT,
            start_revision INTEGER NOT NULL DEFAULT 0
        ) STRICT;",
    )?;
    Ok(())
}

pub(super) fn m0143_runtime_execution(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch("ALTER TABLE runtimes ADD COLUMN execution_json TEXT;")?;
    Ok(())
}
pub(super) fn m0144_steer_admissions(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "CREATE TABLE steer_admissions (
            run_id TEXT PRIMARY KEY REFERENCES runs(run_id) ON DELETE CASCADE,
            submission_id TEXT NOT NULL UNIQUE,
            invocation_id TEXT NOT NULL,
            runtime_id TEXT NOT NULL,
            owner_epoch TEXT NOT NULL,
            request_json TEXT NOT NULL,
            receipt_json TEXT NOT NULL,
            route_result_json TEXT,
            launch_submission_id TEXT
         );
         CREATE INDEX idx_steer_admissions_invocation ON steer_admissions(invocation_id);
         CREATE INDEX idx_steer_admissions_pending ON steer_admissions(owner_epoch)
             WHERE route_result_json IS NULL;",
    )?;
    Ok(())
}

/// Index the raw candidates used by the native member-continuity page query.
/// Byte offsets preserve substring matching across embedded NULs in old keys.
pub(super) fn m0145_member_continuity_selectors(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "CREATE INDEX idx_continuities_task_marker ON continuities (
            substr(CAST(scope_ref || ':' AS BLOB),
                   instr(CAST(scope_ref AS BLOB), CAST(':project:' AS BLOB)))
         );
         CREATE INDEX idx_continuities_later_project ON continuities (scope_ref, lane_ref)
            WHERE instr(substr(CAST(scope_ref AS BLOB),
                               1 + instr(CAST(scope_ref AS BLOB), CAST(':project:' AS BLOB))),
                        CAST(':project:' AS BLOB)) > 0;
         CREATE INDEX idx_continuities_workstream ON continuities (
            json_extract(seat_work_json, '$.workstreamId'), scope_ref, lane_ref
         ) WHERE CASE WHEN json_valid(seat_work_json)
                      THEN json_extract(seat_work_json, '$.kind') END = 'workstream';",
    )?;
    Ok(())
}

/// Pruning answered cards must not promote a stopped seat. Puts and actions
/// still count so that consumers can discover new or changed questions.
/// Find delete stamps by kind before reading any generation's history.
pub(super) fn m0146_session_index_ignores_annotation_deletes(
    db: &Connection,
) -> anyhow::Result<()> {
    db.execute_batch(
        "DROP TRIGGER session_index_hrc_event_insert;
CREATE TRIGGER session_index_hrc_event_insert
      AFTER INSERT ON hrc_events
      WHEN NEW.event_kind NOT IN ('runtime.detached', 'participant.address_released')
        AND CASE WHEN NEW.event_kind = 'session.annotation.changed'
                 THEN json_extract(NEW.payload_json, '$.op') IS NOT 'delete' ELSE 1 END
      BEGIN
        UPDATE session_index
        SET last_activity_at = max(last_activity_at, NEW.ts)
        WHERE host_session_id = NEW.host_session_id AND generation = NEW.generation;
      END;
        UPDATE session_index
        SET last_activity_at = COALESCE(
          (
            SELECT MAX(e.ts) FROM hrc_events e INDEXED BY idx_hrc_events_host_session_generation_seq
            WHERE e.host_session_id = session_index.host_session_id
              AND e.generation = session_index.generation
              AND e.event_kind NOT IN ('runtime.detached', 'participant.address_released')
              AND CASE WHEN e.event_kind = 'session.annotation.changed'
                       THEN json_extract(e.payload_json, '$.op') IS NOT 'delete' ELSE 1 END
          ),
          session_index.created_at
        )
        WHERE (host_session_id, generation, last_activity_at) IN (
          SELECT host_session_id, generation, ts FROM hrc_events INDEXED BY idx_hrc_events_kind_seq
          WHERE event_kind = 'session.annotation.changed'
            AND json_extract(payload_json, '$.op') = 'delete'
        );",
    )?;
    Ok(())
}

/// T-16753: a turn is known by the event that ended it and keeps its row id
/// for good, so the table is keyed on (invocation_id, seq_to) and never hands
/// an id out twice. Kept turns outlive their runtime, so each carries its
/// lane. Row ids are copied, which leaves the search index valid as it is.
pub(super) fn m0147_transcript_turn_identity(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "CREATE TABLE transcript_turns_0147 (
        turn_rowid INTEGER PRIMARY KEY AUTOINCREMENT,
        invocation_id TEXT NOT NULL,
        runtime_id TEXT NOT NULL,
        agent TEXT,
        project TEXT,
        task TEXT,
        scope_ref TEXT,
        lane_ref TEXT,
        generation INTEGER,
        seq_from INTEGER NOT NULL,
        seq_to INTEGER NOT NULL,
        started_at TEXT NOT NULL,
        completed_at TEXT NOT NULL,
        terminal_status TEXT NOT NULL
          CHECK (terminal_status IN ('completed', 'failed', 'interrupted')),
        message_count INTEGER NOT NULL,
        truncated INTEGER NOT NULL DEFAULT 0,
        user_text TEXT NOT NULL,
        final_text TEXT NOT NULL,
        mid_text TEXT NOT NULL,
        UNIQUE (invocation_id, seq_to)
      );
INSERT INTO transcript_turns_0147 (turn_rowid,invocation_id,runtime_id,agent,project,task,scope_ref,lane_ref,generation,seq_from,seq_to,started_at,completed_at,terminal_status,message_count,truncated,user_text,final_text,mid_text)
  SELECT t.turn_rowid,t.invocation_id,t.runtime_id,t.agent,t.project,t.task,t.scope_ref,
         (SELECT r.lane_ref FROM runtimes r WHERE r.runtime_id = t.runtime_id),
         t.generation,t.seq_from,t.seq_to,t.started_at,t.completed_at,t.terminal_status,t.message_count,t.truncated,t.user_text,t.final_text,t.mid_text
  FROM transcript_turns t;
DROP TABLE transcript_turns;
ALTER TABLE transcript_turns_0147 RENAME TO transcript_turns;
CREATE INDEX idx_transcript_turns_runtime_seq
        ON transcript_turns(runtime_id, seq_from);
CREATE INDEX idx_transcript_turns_facets
        ON transcript_turns(project, agent, task, started_at);
CREATE INDEX idx_transcript_turns_seat_time
        ON transcript_turns(scope_ref, lane_ref, started_at);
CREATE INDEX idx_transcript_turns_prunable
        ON transcript_turns(runtime_id)
        WHERE length(user_text) + length(final_text) >= 65536;
CREATE TRIGGER transcript_turns_ai AFTER INSERT ON transcript_turns BEGIN
        INSERT INTO transcript_turns_fts(rowid, user_text, final_text, mid_text)
        VALUES (new.turn_rowid, new.user_text, new.final_text, new.mid_text);
      END;
CREATE TRIGGER transcript_turns_ad AFTER DELETE ON transcript_turns BEGIN
        INSERT INTO transcript_turns_fts(transcript_turns_fts, rowid, user_text, final_text, mid_text)
        VALUES ('delete', old.turn_rowid, old.user_text, old.final_text, old.mid_text);
      END;
CREATE TRIGGER transcript_turns_au AFTER UPDATE ON transcript_turns BEGIN
        INSERT INTO transcript_turns_fts(transcript_turns_fts, rowid, user_text, final_text, mid_text)
        VALUES ('delete', old.turn_rowid, old.user_text, old.final_text, old.mid_text);
        INSERT INTO transcript_turns_fts(rowid, user_text, final_text, mid_text)
        VALUES (new.turn_rowid, new.user_text, new.final_text, new.mid_text);
      END;",
    )?;
    Ok(())
}

/// `runtime.attached` answers the startup `runtime.detached` (0140) of every
/// externally owned participant, so it is bookkeeping too: an HRC restart must
/// not stamp idle desktop seats "now". No older row has this kind.
pub(super) fn m0148_session_index_ignores_attach_activity(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "DROP TRIGGER session_index_hrc_event_insert;
CREATE TRIGGER session_index_hrc_event_insert
      AFTER INSERT ON hrc_events
      WHEN NEW.event_kind NOT IN ('runtime.detached', 'runtime.attached', 'participant.address_released')
        AND CASE WHEN NEW.event_kind = 'session.annotation.changed'
                 THEN json_extract(NEW.payload_json, '$.op') IS NOT 'delete' ELSE 1 END
      BEGIN
        UPDATE session_index
        SET last_activity_at = max(last_activity_at, NEW.ts)
        WHERE host_session_id = NEW.host_session_id AND generation = NEW.generation;
      END;",
    )?;
    Ok(())
}

/// Three more kinds of row that are not session activity: an admission HRC
/// refused (mail delivery retries a seat whose directory is gone every five
/// minutes), a repeated hand-off of one held input, and the seat monitor's own
/// observations. Together they kept dead seats at the top of the session list.
/// Rows already stamped keep their time; they sink once the stamping stops.
/// The kernel keeps its own copy of this rule (`bookkeeping` in
/// praesidium-kernel's hrc_cache.rs): change both together.
pub(super) fn m0149_session_index_ignores_refusals_and_repeats(
    db: &Connection,
) -> anyhow::Result<()> {
    db.execute_batch(
        "DROP TRIGGER session_index_hrc_event_insert;
CREATE TRIGGER session_index_hrc_event_insert
      AFTER INSERT ON hrc_events
      WHEN NEW.event_kind NOT IN ('runtime.detached', 'runtime.attached', 'participant.address_released',
                                  'broker.seat.transition', 'broker.seat.stalled')
        AND CASE NEW.event_kind
              WHEN 'session.annotation.changed' THEN json_extract(NEW.payload_json, '$.op') IS NOT 'delete'
              WHEN 'submission.admission' THEN json_extract(NEW.payload_json, '$.outcome') IS NOT 'refused'
              WHEN 'broker.submission.milestone' THEN json_extract(NEW.payload_json, '$.repeated') IS NULL
              ELSE 1 END
      BEGIN
        UPDATE session_index
        SET last_activity_at = max(last_activity_at, NEW.ts)
        WHERE host_session_id = NEW.host_session_id AND generation = NEW.generation;
      END;",
    )?;
    Ok(())
}

/// Durable mark that a seat has run at least once (T-18575 §2.2). The nightly
/// runtime prune sets this in the transaction that deletes a seat's runtime
/// rows, so `hasRun` never reverts to false after pruning.
pub(super) fn m0150_continuities_has_run(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "ALTER TABLE continuities ADD COLUMN has_run INTEGER NOT NULL DEFAULT 0
           CHECK (has_run IN (0, 1));",
    )?;
    Ok(())
}

/// Activity classification now lives once in Rust (`counts_as_activity`), and
/// `append_event` updates `session_index.last_activity_at` in the same
/// transaction. Existing `last_activity_at` values stay as they are (T-18579).
pub(super) fn m0151_drop_session_index_event_trigger(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch("DROP TRIGGER session_index_hrc_event_insert;")?;
    Ok(())
}

/// T-18577: an unfenced keyed send looks its key up across every host session
/// of the seat (scope_ref, lane_ref), finding both fenced and unfenced runs.
pub(super) fn m0152_runs_seat_idempotency_key(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "CREATE INDEX idx_runs_seat_dispatch_idempotency
           ON runs(scope_ref, lane_ref, dispatch_idempotency_key)
           WHERE dispatch_idempotency_key IS NOT NULL;",
    )?;
    Ok(())
}

/// T-18605: submission_admissions stores input_id, admission_class and whole
/// origin_json so submission.settled carries them even when a broker dies
/// before mirroring admission.requested, and indexes open admissions per runtime.
pub(super) fn m0153_submission_admissions_metadata(db: &Connection) -> anyhow::Result<()> {
    for (col, ty) in [
        ("input_id", "TEXT"),
        ("admission_class", "TEXT"),
        ("origin_json", "TEXT"),
    ] {
        let present = db
            .query_row(
                "SELECT 1 FROM pragma_table_info('submission_admissions') WHERE name = ?",
                [col],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !present {
            db.execute(
                &format!("ALTER TABLE submission_admissions ADD COLUMN {col} {ty}"),
                [],
            )?;
        }
    }
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_submission_admissions_runtime_open
           ON submission_admissions(runtime_id, invocation_id)
           WHERE disposition IS NULL;",
    )?;
    Ok(())
}

/// Retiring a seat deletes its continuity and keeps its index row, so the
/// projection no longer returns that session. The trigger then wrote NULL into
/// `agent_id` and failed every later status or continuation update of it, which
/// stopped the idle sweep on svc. It now leaves such a row's identity alone.
pub(super) fn m0154_session_index_keeps_retired_sessions(db: &Connection) -> anyhow::Result<()> {
    db.execute_batch(
        "DROP TRIGGER session_index_session_derived_update;
        CREATE TRIGGER session_index_session_derived_update
        AFTER UPDATE OF status, last_applied_intent_json, continuation_json
        ON sessions
        BEGIN
            UPDATE session_index
            SET agent_id = projected.agent_id,
                project_id = projected.project_id,
                effective_status = projected.effective_status,
                execution_mode = projected.execution_mode
            FROM session_index_projection_source AS projected
            WHERE session_index.host_session_id = NEW.host_session_id
              AND projected.host_session_id = NEW.host_session_id;
        END;",
    )?;
    Ok(())
}
