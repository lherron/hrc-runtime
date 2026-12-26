#!/usr/bin/env python3
"""Mark-gated runtime prune (T-12855): prune contract gates 1 and 2, no-window,
deadline and the scheduled task, on copies of a real ledger (a `.backup` of a
node's state.sqlite; never the live file).

Every case starts from the same source bytes (APFS clone), relocates the
copy's absolute paths under its own scratch root (they name max3's live run
and state dirs, and the daemon has tmux kill-server paths), writes the case's
prune-mark.json, boots a private rusthrc, runs the prune and compares the copy
before and after. A node that prunes nightly keeps no deletable runtime for
long, so each outcome a case requires has a seeded control. The cases are
independent and run four at a time.

Usage: ledger_prune.py --binary <rusthrc> --source <state.sqlite> --out <dir>
       Add --copy-mark <prune-mark.json> to exercise the expanded prune.
"""
import argparse
import datetime as dt
import hashlib
import json
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
from pathlib import Path

CASCADE = ['transcript_turns', 'transcript_index_invocations', 'broker_invocation_events', 'hrc_events',
           'runtime_artifacts', 'broker_projection_dispositions', 'broker_invocations', 'runtime_first_turn_watch',
           'tool_result_blob_parts', 'tool_result_blobs', 'runtime_operations', 'payload_refs', 'runtime_buffers',
           'surface_bindings', 'runs', 'runtimes']
TERMINAL = ('terminated', 'dead', 'stale', 'crashed', 'detached')
LEDGER_TABLES = ('hrc_events', 'broker_invocation_events')
GUARD_REASONS = ('external_lifecycle_owner', 'offline_evidence_held', 'active_run', 'unsettled_absorbed_auxiliary',
                 'live_broker_lease', 'live_tmux', 'live_broker_pid', 'missing_hrcpty_substrate')
WORKERS = 4
LIVE_VAR = '/Users/lherron/praesidium/var/'
DAY = 86_400_000


class UnixHTTP(HTTPConnection):
    def __init__(self, path):
        super().__init__('localhost', timeout=600)
        self.sock_path = str(path)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.sock_path)


def iso(ms):
    return dt.datetime.fromtimestamp(ms / 1000, dt.timezone.utc).strftime('%Y-%m-%dT%H:%M:%S.') + f'{int(ms) % 1000:03d}Z'


def parse(ts):
    return dt.datetime.fromisoformat(ts.replace('Z', '+00:00')).timestamp() * 1000


def ro(path):
    db = sqlite3.connect(f'file:{path}?mode=ro', uri=True)
    db.row_factory = sqlite3.Row
    return db


def tables(db):
    return {r[0] for r in db.execute("SELECT name FROM sqlite_master WHERE type='table'")}


def snapshot(path):
    """Row counts of every cascade table, per runtime and in total, plus the
    session-level rows the prune must never touch."""
    db = ro(path)
    have = tables(db)
    out = {'totals': {}, 'runtimes': {}}
    for t in [*CASCADE, 'payloads']:
        # hrc_events rows with no runtime are counted apart: the owner itself
        # appends them (boot, shutdown) and the prune never touches them.
        where = ' WHERE runtime_id IS NOT NULL' if t == 'hrc_events' else ''
        out['totals'][t] = db.execute(f'SELECT COUNT(*) FROM {t}{where}').fetchone()[0] if t in have else None
    for r in db.execute('SELECT runtime_id,status,updated_at FROM runtimes'):
        out['runtimes'][r['runtime_id']] = dict(r)
    for t in ('hrc_events', 'broker_invocation_events', 'runs', 'broker_invocations'):
        for r in db.execute(f'SELECT runtime_id,COUNT(*) n FROM {t} WHERE runtime_id IS NOT NULL GROUP BY 1'):
            if r['runtime_id'] in out['runtimes']:
                out['runtimes'][r['runtime_id']][t] = r['n']
    out['session_level'] = {
        'hrc_events_no_runtime': db.execute('SELECT COUNT(*) FROM hrc_events WHERE runtime_id IS NULL').fetchone()[0],
        'sessions': db.execute('SELECT COUNT(*) FROM sessions').fetchone()[0],
        'events': db.execute('SELECT COUNT(*) FROM events').fetchone()[0] if 'events' in have else None,
        'seat_handoffs': db.execute('SELECT COUNT(*) FROM seat_handoffs').fetchone()[0] if 'seat_handoffs' in have else None,
    }
    out['incarnation'] = db.execute('SELECT ledger_incarnation_id FROM hrc_event_ledger_metadata').fetchone()[0]
    out['max'] = {'hrc_events': db.execute('SELECT MAX(hrc_seq) FROM hrc_events').fetchone()[0],
                  'broker_invocation_events': db.execute('SELECT MAX(id) FROM broker_invocation_events').fetchone()[0]}
    db.close()
    return out


def heads(path):
    db = ro(path)
    h = {}
    for r in db.execute('SELECT runtime_id,MAX(hrc_seq) m FROM hrc_events WHERE runtime_id IS NOT NULL GROUP BY 1'):
        h.setdefault(r['runtime_id'], [None, None])[0] = r['m']
    for r in db.execute('SELECT runtime_id,MAX(id) m FROM broker_invocation_events GROUP BY 1'):
        h.setdefault(r['runtime_id'], [None, None])[1] = r['m']
    db.close()
    return h


def relocate(path, root):
    """Point every non-ledger path at this scratch root instead of max3's live var/."""
    db = sqlite3.connect(path)
    # These are path substitutions in a private clone. Leave projections and
    # historical index rows as captured; the daemon opens with triggers enabled.
    db.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_TRIGGER, False)
    skip = set(LEDGER_TABLES) | {'sqlite_sequence', 'payloads'}
    changed = 0
    for (t,) in db.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall():
        if t in skip or t.startswith(('transcript_', 'tool_result_')):
            continue
        cols = [r[1] for r in db.execute(f'PRAGMA table_info("{t}")') if (r[2] or '').upper() in ('TEXT', '')]
        for c in cols:
            changed += db.execute(f'UPDATE "{t}" SET "{c}"=replace("{c}",?,?) WHERE instr("{c}",?)>0',
                                  (LIVE_VAR, str(root) + '/relocated-var/', LIVE_VAR)).rowcount
    settle(db)
    return changed


class Owner:
    def __init__(self, case, source, binary, out, mark, window, tz=None, *, prepared=False):
        self.root = Path(f'/tmp/t12855-{case}-{os.getpid()}')
        shutil.rmtree(self.root, ignore_errors=True)
        self.root.mkdir()
        self.data_root = None
        if prepared:
            # /tmp can be a different APFS volume than the backup. Keep the
            # clone beside its source and the socket path short.
            self.data_root = Path(tempfile.mkdtemp(prefix='prune-state-', dir=source.parent))
            (self.root / 'state').symlink_to(self.data_root, target_is_directory=True)
        else:
            (self.root / 'state').mkdir()
        self.run = self.root / 'run/hrc'
        self.run.mkdir(parents=True)
        self.db = self.root / 'state/state.sqlite'
        subprocess.run(['cp', '-c', str(source), str(self.db)], check=True)
        if not prepared:
            relocate(self.db, self.root)
        if mark is not None:
            (self.root / 'state/prune-mark.json').write_text(mark if isinstance(mark, str) else json.dumps(mark, indent=2))
        env = {k: v for k, v in os.environ.items() if not k.startswith(
            ('HRC_', 'HARNESS', 'ASP_', 'WRKQ', 'CODEX', 'CLAUDE', 'AGENT', 'TMUX', 'PRAE', 'XPC_SERVICE_NAME'))}
        env.update(HRC_RUNTIME_DIR=str(self.run), HRC_STATE_DIR=str(self.root / 'state'),
                   HRC_ACP_WEBHOOK_URL='', HRC_WRKQ_DB=str(self.root / 'private-wrkq.sqlite'),
                   HRC_TMUX_AGING_ENABLED='0', HRC_SESSION_RETENTION_SWEEP_ENABLED='0',
                   HRC_LAUNCHD_LABEL=f'hrc.prune-copy.{os.getpid()}')
        if window is not None:
            env['HRC_RUNTIME_PRUNE_WINDOW'] = window
        if tz:
            env['TZ'] = tz
        self.env = env
        self.binary = binary
        self.out = out / case
        self.out.mkdir(parents=True, exist_ok=True)
        self.log_path = self.out / 'owner.log'
        self.before = None
        self.proc = None

    def up(self, *, reboot=False):
        if reboot:
            self.log_path = self.out / 'reboot.log'
        log = self.log_path.open('w')
        bins = [str(Path.home() / '.local/bin')]
        env = {**self.env, 'PATH': os.pathsep.join([*bins, self.env.get('PATH', os.defpath)])}
        self.proc = subprocess.Popen([str(self.binary), 'server'], cwd=self.root, env=env, stdout=log, stderr=log)
        for _ in range(1800):
            assert self.proc.poll() is None, f'owner exited; see {self.log_path}'
            try:
                if self.http('GET', '/v1/health')[0] == 200:
                    time.sleep(2)  # let boot reconcile settle
                    if not reboot:
                        self.before = snapshot(self.db)
                    return
            except (OSError, ValueError):
                pass
            time.sleep(.1)
        raise AssertionError('owner did not become healthy')

    def http(self, method, path, body=None):
        c = UnixHTTP(self.run / 'hrc.sock')
        c.request(method, path, json.dumps(body) if body is not None else None, {'Content-Type': 'application/json'})
        r = c.getresponse()
        data = json.loads(r.read() or b'null')
        c.close()
        return r.status, data

    def cli(self, *argv):
        r = subprocess.run([str(self.binary), 'runtime', 'prune-window', *argv], env=self.env,
                           capture_output=True, text=True, timeout=900)
        (self.out / f"cli{'-'.join(a.strip('-') for a in argv)}.txt").write_text(
            f'argv: {argv}\nexit: {r.returncode}\n--- stdout\n{r.stdout}\n--- stderr\n{r.stderr}')
        assert r.returncode == 0, r.stderr
        return json.loads(r.stdout) if '--json' in argv else r.stdout

    def reports(self, event="prune.report"):
        lines = []
        for path in [self.log_path, *sorted(self.run.glob('logs/*'))]:
            if path.is_file():
                for line in path.read_text(errors='replace').splitlines():
                    if f'"{event}"' in line:
                        lines.append(json.loads(line))
        return lines

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            self.proc.wait(timeout=60)

    def down(self):
        self.stop()
        self.after = snapshot(self.db)
        return self.after

    def cleanup(self):
        shutil.rmtree(self.root, ignore_errors=True)
        if self.data_root is not None:
            shutil.rmtree(self.data_root, ignore_errors=True)


def real_mark(source):
    """A mark from the copy's own incarnation and two real ledger rows, chosen
    for gate 2: reconciled_at 20 days ago, anchors at the newest rows of a
    middle runtime among the old ones, so the ledgers continue above them."""
    db = ro(source)
    now = time.time() * 1000
    reconciled = now - 20 * DAY
    h = heads(source)
    old = [r['runtime_id'] for r in db.execute(
        f"SELECT runtime_id,updated_at FROM runtimes WHERE status IN {TERMINAL} ORDER BY runtime_id")
        if parse(r['updated_at']) < reconciled]
    both = sorted((h[r][0], r) for r in old if r in h and h[r][0] is not None and h[r][1] is not None)
    assert both, 'the source has no terminal runtime older than 20 days with rows in both ledgers to anchor on'
    owner = both[len(both) // 2][1]
    hk, bk = h[owner]
    mark = {
        'version': 1, 'node': 'hrcdev',
        'hrc_ledger_incarnation_id': db.execute('SELECT ledger_incarnation_id FROM hrc_event_ledger_metadata').fetchone()[0],
        'reconciled_at': iso(reconciled),
        'anchors': {
            'hrc_events': {'key': hk, 'created': db.execute('SELECT ts FROM hrc_events WHERE hrc_seq=?', (hk,)).fetchone()[0]},
            'broker_invocation_events': {'key': bk, 'created': db.execute('SELECT time FROM broker_invocation_events WHERE id=?', (bk,)).fetchone()[0]},
        },
    }
    db.close()
    return mark, owner


def expected(source, mark, window_ms):
    """Independent 4(b)-(e): the runtimes the daemon may delete, and why each
    other old terminal runtime may not."""
    db = ro(source)
    h = heads(source)
    now = time.time() * 1000
    rec = parse(mark['reconciled_at'])
    ak, bk = mark['anchors']['hrc_events']['key'], mark['anchors']['broker_invocation_events']['key']
    allowed, refused = set(), {}
    for r in db.execute('SELECT runtime_id,status,updated_at FROM runtimes'):
        rid, u = r['runtime_id'], parse(r['updated_at'])
        if r['status'] not in TERMINAL or u >= now - window_ms:
            continue
        mh, mb = h.get(rid, [None, None])
        if u >= rec:
            refused[rid] = 'changed_after_mark'
        elif (mh is not None and mh >= ak) or (mb is not None and mb >= bk):
            refused[rid] = 'at_or_above_anchor'
        else:
            allowed.add(rid)
    db.close()
    return allowed, refused


def session_level_kept(o):
    b, a = o.before['session_level'], o.after['session_level']
    return all(a[k] == b[k] for k in ('sessions', 'events', 'seat_handoffs')) and a['hrc_events_no_runtime'] >= b['hrc_events_no_runtime']


def unchanged(o):
    return o.before['totals'] == o.after['totals'] and o.before['runtimes'] == o.after['runtimes'] and session_level_kept(o)



def prepared_source(source, root):
    """Relocate once; all owners clone the same isolated input."""
    path = root / 'prepared.sqlite'
    subprocess.run(['cp', '-c', str(source), str(path)], check=True)
    # Preserve sign-of-existence for real frozen manifests, without letting any
    # owner execute a worker from the live release trees.
    with sqlite3.connect(path) as db:
        db.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_TRIGGER, False)
        for rid, state_json in db.execute("""
            SELECT runtime_id, runtime_state_json FROM runtimes
            WHERE json_valid(runtime_state_json)
              AND json_extract(runtime_state_json, '$.executionRelease.source')='aspd'
        """).fetchall():
            state = json.loads(state_json)
            release = state['executionRelease']
            original = release.get('releaseRoot')
            if not isinstance(original, str):
                continue
            new = root / 'manifests' / hashlib.sha256(original.encode()).hexdigest()
            manifest = Path(original) / 'release.json'
            if manifest.is_file() and not new.exists():
                new.mkdir(parents=True)
                shutil.copyfile(manifest, new / 'release.json')
            release['releaseRoot'] = str(new)
            if isinstance(release.get('worker', {}).get('executable'), str):
                release['worker']['executable'] = str(new / 'absent-worker')
            db.execute('UPDATE runtimes SET runtime_state_json=? WHERE runtime_id=?', (json.dumps(state), rid))
    db.close()
    relocate(path, root)
    return path


def direct_orphan_ids(db):
    result = set()
    for table in CASCADE:
        if table in ('runtimes', 'runtime_artifacts', 'broker_projection_dispositions'):
            continue
        # A kept turn (T-16753) outlives its runtime and makes no orphan.
        prunable = 'length(user_text)+length(final_text)>=65536' if table == 'transcript_turns' else 'TRUE'
        result.update(r[0] for r in db.execute(f"""
            SELECT DISTINCT runtime_id FROM {table} WHERE runtime_id IS NOT NULL AND {prunable}
            EXCEPT SELECT runtime_id FROM runtimes
        """))
    return result


def fixture_rows(db, rid):
    """Hash every cascade row for the protected runtime or orphan."""
    digests = {}
    for table in CASCADE:
        predicate = 'runtime_id=?'
        if table == 'runtime_artifacts':
            predicate = 'operation_id IN (SELECT operation_id FROM runtime_operations WHERE runtime_id=?)'
        elif table == 'broker_projection_dispositions':
            predicate = 'invocation_id IN (SELECT invocation_id FROM broker_invocations WHERE runtime_id=?)'
        rows = db.execute(f'SELECT * FROM {table} WHERE {predicate}', (rid,)).fetchall()
        if rows:
            digests[table] = [len(rows), hashlib.sha256(repr(sorted(map(repr, map(tuple, rows)))).encode()).hexdigest()]
    return digests


def insert_runtime(db, seat, rid, at, state=None, status='terminated'):
    db.execute("""
        INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,
         status,supports_inflight_input,created_at,updated_at,status_changed_at,controller_kind,runtime_state_json)
        VALUES (?,?,?,?,?,'headless',?,0,?,?,?,'harness-broker',?)
    """, (rid, *seat, status, at, at, at, json.dumps(state or {})))
    db.execute("""
        INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,broker_protocol,
         broker_driver,invocation_state,capabilities_json,spec_hash,start_request_hash,selected_profile_hash,created_at,updated_at)
        VALUES (?,?,?,'test','test','disposed','{}','test','test','test',?,?)
    """, (f'inv-{rid}', f'op-{rid}', rid, at, at))


def insert_events(db, seat, rid, at, key=None):
    """One row in each ledger. A negative key is free in any ledger and below
    every anchor; without one the rows go on the end, above every anchor."""
    stream = key if key is not None else db.execute(
        'UPDATE event_stream_cursor SET next_seq=next_seq+1 WHERE id=1 RETURNING next_seq-1').fetchone()[0]
    db.execute("""
        INSERT INTO hrc_events(hrc_seq,stream_seq,ts,host_session_id,scope_ref,lane_ref,generation,runtime_id,category,event_kind,payload_json)
        VALUES (?,?,?,?,?,?,?,?,'runtime','test.held','{}')
    """, (key, stream, at, *seat, rid))
    db.execute("""
        INSERT INTO broker_invocation_events(id,invocation_id,seq,time,type,runtime_id,broker_event_json,projection_status,created_at)
        VALUES (?,?,1,?,'test.held',?,'{}','projected',?)
    """, (key, f'inv-{rid}', at, rid, at))


def seed_gate2(path, mark):
    """Two runtimes the mark lets go and one for each reason it holds."""
    rec = parse(mark['reconciled_at'])
    old, changed = iso(rec - 2 * DAY), iso(rec + DAY)
    controls = {'deletable_a': (old, -1), 'deletable_b': (old, -2),
                'above_anchor': (old, None), 'changed_after_mark': (changed, -3)}
    db = sqlite3.connect(path)
    db.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_TRIGGER, False)
    seat = db.execute('SELECT host_session_id,scope_ref,lane_ref,generation FROM sessions LIMIT 1').fetchone()
    for name, (at, key) in controls.items():
        insert_runtime(db, seat, f't12855-{name}', at)
        insert_events(db, seat, f't12855-{name}', at, key)
    settle(db)
    return {name: f't12855-{name}' for name in controls}


def settle(db):
    """Commit and close with every page in the main file: owners clone only that."""
    db.commit()
    assert db.execute('PRAGMA wal_checkpoint(TRUNCATE)').fetchone()[0] == 0, 'the copy is still open elsewhere'
    db.close()


def seed_external(owner, at, name):
    """An ended external participant: the real door makes its session,
    registration and attempt; the rows then say it attached and ended."""
    scope = f'agent:prune-control:project:hrc-runtime:task:{name}'
    status, joined = owner.http('POST', '/v1/participants/register', {
        'registrationMode': 'direct', 'requestedSessionRef': scope, 'hostIncarnationId': f't14823-{name}'})
    assert status == 200 and joined['created'], joined
    rid = joined['identity']['runtimeId']
    with sqlite3.connect(owner.db, timeout=30) as db:
        seat = db.execute('SELECT host_session_id,scope_ref,lane_ref,generation FROM participant_registrations WHERE scope_ref=?',
                          (scope,)).fetchone()
        status = 'detached' if name == 'detached_external' else 'terminated'
        insert_runtime(db, seat, rid, at, {'status': status, 'lifecycleOwner': 'external'}, status)
        # An ACTIVE attempt still holds even if its retry budget is spent. It
        # stays out of the reboot's automatic reconnect.
        db.execute("""
            UPDATE participant_registration_attempts
            SET state=?, establishment_work_state=?, broker_identity_json='{"installed":true}', updated_at=? WHERE runtime_id=?
        """, (*(('ACTIVE', 'exhausted') if name == 'active_attempt' else ('TERMINAL', 'completed')), at, rid))
    return rid, seat


def seed_expanded_case(owner, mark):
    """Put isolated controls behind and across the real mark."""
    old = iso(min(parse(mark['reconciled_at']), time.time() * 1000 - 14 * DAY) - 2 * DAY)
    controls = {}
    controls['detached_external'], _ = seed_external(owner, old, 'detached_external')
    controls['active_attempt'], _ = seed_external(owner, old, 'active_attempt')
    ended_external, seat = seed_external(owner, old, 'ended_external')
    deletable = {'ended_external': ended_external, 'missing_release': 't14823-missing_release',
                 'stale_index': 't14823-stale_index'}
    with sqlite3.connect(owner.db, timeout=30) as db:
        # A session that lost its seat to a newer one can keep an index row the
        # projection no longer yields; deleting its runtime must not fail there.
        stale_seat = ('t14823-stale-session', 'agent:prune-control:project:hrc-runtime:task:stale', 'main', 1)
        db.execute("INSERT INTO sessions(host_session_id,scope_ref,lane_ref,generation,status,created_at,updated_at) VALUES (?,?,?,?,'archived',?,?)",
                   (*stale_seat, old, old))
        db.execute("""
            INSERT INTO session_index(host_session_id,scope_ref,lane_ref,generation,agent_id,created_at,effective_status,execution_mode,last_activity_at)
            VALUES (?,?,?,?,'prune-control',?,'inactive','headless',?)
        """, (*stale_seat, old, old))
        assert not db.execute('SELECT 1 FROM session_index_projection_source WHERE host_session_id=?', stale_seat[:1]).fetchone()
        db.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_TRIGGER, False)
        insert_runtime(db, stale_seat, deletable['stale_index'], old)
        db.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_TRIGGER, True)
        release = owner.root / 'present-release'
        release.mkdir()
        (release / 'release.json').write_text('{"releaseId":"test-release","sourceCommit":"copy"}')
        for name in ('release_present', 'paused_missing_release', 'missing_release'):
            rid = f't14823-{name}'
            if name != 'missing_release':
                controls[name] = rid
            root = release if name == 'release_present' else owner.root / 'missing-release'
            insert_runtime(db, seat, rid, old, {
                'executionRelease': {'source': 'aspd', 'releaseId': 'test-release', 'sourceCommit': 'copy',
                                     'builtAt': old, 'releaseRoot': str(root),
                                     'worker': {'protocol': 'test', 'executable': str(root / 'worker'), 'argvPrefix': []}},
                'broker': {'eventLedgerPath': str(owner.root / 'missing-ledger' / 'events.jsonl')}})
            if name == 'paused_missing_release':
                db.execute("""
                    INSERT INTO retained_evidence_outcomes(runtime_id,invocation_id,recorded_at,outcome,outcome_class,trigger,detail_json)
                    VALUES (?,?,?,'paused_needs_disposition','paused','test','{}')
                """, (rid, f'inv-{rid}', old))
        controls['above_anchor_orphan'] = 't14823-above-anchor'
        controls['changed_orphan'] = 't14823-after-mark'
        controls['shared_payload'] = 't14823-shared'
        orphan = 't14823-old-orphan'
        insert_events(db, seat, controls['above_anchor_orphan'], old)
        head = db.execute('SELECT MAX(hrc_seq) FROM hrc_events WHERE runtime_id=?', (controls['above_anchor_orphan'],)).fetchone()[0]
        assert head >= mark['anchors']['hrc_events']['key']
        for key in ('t14823-exclusive', controls['shared_payload'], 't14823-too-new', 't14823-above'):
            db.execute('INSERT INTO payloads VALUES (?,?,?,?)', (key, key, len(key), old))
        db.executemany('INSERT INTO payload_refs VALUES (?,?,?)', [
            ('t14823-exclusive', orphan, old),
            (controls['shared_payload'], orphan, old),
            (controls['shared_payload'], controls['active_attempt'], old),
            ('t14823-too-new', controls['changed_orphan'], iso(parse(mark['reconciled_at']) + 1_000)),
            ('t14823-above', controls['above_anchor_orphan'], old),
        ])
    return controls, orphan, deletable


def expanded_case(o, mark, record):
    o.up()
    controls, old_orphan, deletable = seed_expanded_case(o, mark)
    protected = {k: rid for k, rid in controls.items() if k != 'shared_payload'}
    with ro(o.db) as db:
        before = {k: fixture_rows(db, rid) for k, rid in protected.items()}
        orphans_before = direct_orphan_ids(db)
        external_before = {
            rid for rid, in db.execute("""
                SELECT runtime_id FROM runtimes r
                WHERE status IN ('terminated','dead','crashed')
                  AND julianday(updated_at)<julianday('now','-14 days')
                  AND julianday(updated_at)<julianday(?)
                  AND (json_extract(runtime_state_json,'$.lifecycleOwner')='external'
                    OR json_extract(runtime_state_json,'$.participant.lifecycleOwner')='externally-owned')
                  AND NOT EXISTS (SELECT 1 FROM participant_registration_attempts a
                    WHERE a.runtime_id=r.runtime_id AND (a.state='ACTIVE' OR a.establishment_work_state IN ('pending','retry_wait')))
            """, (mark['reconciled_at'],))
        }
    dry = o.cli('--dry-run', '--json')
    applied = o.cli('--yes', '--json')
    skipped = {s['runtimeId']: s['reason'] for s in applied['skippedRuntimes']}
    deleted = set(applied['deletedRuntimeIds'])
    o.stop()
    with ro(o.db) as db:
        preserved = {k: bool(before[k]) and before[k] == fixture_rows(db, rid) for k, rid in protected.items()}
        orphans_after = direct_orphan_ids(db)
        registration = db.execute("""
            SELECT p.*,a.attempt_id,a.attach_epoch,a.runtime_id FROM participant_registrations p
            JOIN participant_registration_attempts a USING (registration_id) WHERE a.runtime_id=?
        """, (deletable['ended_external'],)).fetchone()
        payload = {h for h, in db.execute("SELECT hash FROM payloads WHERE hash LIKE 't14823-%'")}
        old_orphan_gone = not fixture_rows(db, old_orphan)
        below_anchor_counts = {
            table: db.execute(f"""
                SELECT COUNT(*) FROM {table} WHERE runtime_id IN
                 (SELECT value FROM json_each(?)) AND {key}<?
            """, (json.dumps(sorted(orphans_after - set(protected.values()))), mark['anchors'][table]['key'])).fetchone()[0]
            for table, key in (('hrc_events', 'hrc_seq'), ('broker_invocation_events', 'id'))
        }
    unpruned_external = {rid: skipped.get(rid) for rid in external_before - deleted}
    clean_external = all(reason in ('live_broker_pid', 'live_broker_lease', 'live_tmux', 'active_run',
                                    'unsettled_absorbed_auxiliary', 'at_or_above_anchor')
                         for reason in unpruned_external.values())
    dry_counts = {
        'external': dry['wouldDeleteExternalTerminal'],
        'evidence': dry['wouldDeleteAfterEvidenceSettled'],
        'orphans': dry['orphanRuntimesWouldDelete'],
    }
    actual_counts = {
        'external': applied['deletedExternalTerminal'],
        'evidence': applied['deletedAfterEvidenceSettled'],
        'orphans': applied['orphanRuntimesDeleted'],
    }
    payload_ok = payload == {controls['shared_payload'], 't14823-too-new', 't14823-above'}
    rows_match = dry['orphanRowsWouldDelete'] == {t: n for t, n in applied['orphanRowsDeleted'].items() if t != 'payloads'}
    summary = lambda r: {k: v for k, v in r.items() if k not in ('deletedRuntimeIds', 'skippedRuntimes')}
    record('expanded-copy-run',
           dry['stopReason'] == applied['stopReason'] == 'complete'
           and actual_counts == dry_counts and all(n > 0 for n in actual_counts.values())
           and actual_counts['external'] == len(external_before & deleted) and clean_external
           and actual_counts['orphans'] == len(orphans_before - orphans_after) and rows_match
           and not any(below_anchor_counts.values()) and old_orphan_gone and payload_ok and set(deletable.values()) <= deleted,
           dryRun=summary(dry), report=summary(applied), externalBefore=len(external_before),
           unprunedExternal=unpruned_external, orphanIdsBefore=len(orphans_before), orphanIdsAfter=sorted(orphans_after),
           remainingUnprotectedBelowAnchorRows=below_anchor_counts, sharedPayloadKept=payload_ok,
           deletableControls={k: 'deleted' if rid in deleted else skipped.get(rid) for k, rid in deletable.items()})
    record('expanded-holds', all(preserved.values()), preserved=preserved, copies=before,
           skipReasons={k: skipped.get(rid) for k, rid in protected.items()})

    o.up(reboot=True)
    status, rebound = o.http('POST', '/v1/participants/register', {
        'registrationMode': 'direct', 'requestedSessionRef': registration['scope_ref'],
        'hostIncarnationId': registration['host_incarnation_id'], 'laneRef': registration['lane_ref'],
    })
    phases, issues = [], []
    kernel_serving = False
    for line in o.log_path.read_text().splitlines():
        if not line.startswith('{'):
            continue
        event = json.loads(line)
        if event.get('event') == 'server.startup.phase':
            phases.append(event['data']['phase'])
        elif event.get('event') == 'kernel.serving':
            kernel_serving = True
        elif event.get('component') == 'startup' or event.get('event') in ('server.panic', 'kernel.start_failed'):
            issues.append(event)
    identity = rebound.get('identity', {})
    attach_status, attach = o.http('POST', '/v1/participants/attach', {
        'registrationId': registration['registration_id'], 'attemptId': registration['attempt_id'],
        'attachEpoch': registration['attach_epoch'], 'resumeUnsupported': True, 'reason': 'prune acceptance probe',
    })
    record('expanded-boot',
           'startup_sweeps' in phases and 'owner_background_services' in phases and kernel_serving and not issues
           and status == 200 and rebound.get('created') is False
           and identity.get('registrationId') == registration['registration_id']
           and identity.get('runtimeId') == registration['runtime_id']
           and attach_status == 409 and attach.get('reason') == 'participant_runtime_unavailable',
           phases=phases, startupIssues=issues, kernelServing=kernel_serving,
           registrationStatus=status, attachStatus=attach_status,
           attachReason=attach.get('reason'),
           registrationReplay={'status': rebound.get('status'), 'created': rebound.get('created'), 'runtimeId': identity.get('runtimeId')})


def tz_for(target_local='03:58:30'):
    now = dt.datetime.now(dt.timezone.utc)
    hh, mm, ss = map(int, target_local.split(':'))
    want = now.replace(hour=hh, minute=mm, second=ss, microsecond=0)
    d = (want - now).total_seconds() % 86400
    if d > 43200:
        d -= 86400
    o = -int(round(d))  # POSIX: local = UTC - offset
    sign = '-' if o < 0 else '+'
    o = abs(o)
    return f'PRU{sign}{o // 3600:02d}:{o % 3600 // 60:02d}:{o % 60:02d}'



def wait_scheduled(o, wait_for_retention=False):
    o.up()
    deadline = time.monotonic() + 240
    while time.monotonic() < deadline:
        if o.reports() and (not wait_for_retention or o.reports('retention.report')):
            break
        time.sleep(2)
    o.down()
    prune_reports = o.reports()
    return prune_reports, o.reports('retention.report')


def no_window_scheduled(o, record):
    reports, retention = wait_scheduled(o, wait_for_retention=True)
    prune = reports[0]['data'] if len(reports) == 1 else {}
    cleanup = retention[0]['data'] if len(retention) == 1 else {}
    expected = dict(cleanup.get('rowsDeleted', {}))
    bundles = cleanup.get('firstTurnBundles') or {}
    expected['runtime_artifacts'] = bundles.get('deletedArtifactRows', 0)
    totals_match = all(
        o.before['totals'][t] - expected.get(t, 0) == o.after['totals'][t]
        for t in o.before['totals']
    )
    record('no-window-scheduled',
           prune.get('trigger') == 'schedule' and prune.get('stopReason') == 'no_window'
           and prune.get('deleted') == 0 and prune.get('orphanRuntimesDeleted') == 0
           and bool(cleanup) and totals_match and o.before['runtimes'] == o.after['runtimes']
           and session_level_kept(o),
           report=reports, independentRetention=retention, totalsMatchRetention=totals_match,
           totalsBefore=o.before['totals'], totalsAfter=o.after['totals'])

def main():
    p = argparse.ArgumentParser()
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--source', type=Path, required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--keep', action='store_true')
    p.add_argument('--copy-mark', type=Path, help='the analytics mark captured beside the source')
    p.add_argument('--scratch', type=Path, help='directory for a relocated source copy')
    p.add_argument('--expanded-only', action='store_true', help='run only the expanded prune case')
    p.add_argument('--prepared-source', type=Path, help='reuse a relocated copy prepared by this rig')
    a = p.parse_args()
    a.binary = a.binary.resolve(strict=True)
    a.source = a.source.resolve(strict=True)
    if a.expanded_only and a.copy_mark is None:
        p.error('--expanded-only requires --copy-mark')
    a.out.mkdir(parents=True, exist_ok=True)
    mark, anchor_owner = (None, None) if a.expanded_only else real_mark(a.source)
    copy_mark = json.loads(a.copy_mark.read_text()) if a.copy_mark else None
    results = {'source': str(a.source), 'binary': str(a.binary), 'mark': mark, 'anchorOwner': anchor_owner,
               'copyMark': copy_mark, 'cases': {}}
    scratch = tempfile.TemporaryDirectory(prefix='t14823-source-', dir=a.scratch)
    source = a.prepared_source or prepared_source(a.source, Path(scratch.name))
    controls = {}
    if mark is not None:
        seeded = Path(scratch.name) / 'seeded.sqlite'
        subprocess.run(['cp', '-c', str(source), str(seeded)], check=True)
        source, controls = seeded, seed_gate2(seeded, mark)
    failures = []
    recording = threading.Lock()

    def record(name, ok, **facts):
        with recording:
            results['cases'][name] = {'pass': ok, **facts}
            print(f"{'PASS' if ok else 'FAIL'} {name}", flush=True)
            if not ok:
                failures.append(name)
            (a.out / 'result.json').write_text(json.dumps(results, indent=2, default=str) + '\n')

    def new_owner(name, case_mark, window, tz=None):
        return Owner(name, source, a.binary, a.out, case_mark, window, tz=tz, prepared=True)

    def expanded():
        o = new_owner('expanded', copy_mark, '14d')
        try:
            expanded_case(o, copy_mark, record)
        finally:
            o.stop()
            a.keep or o.cleanup()

    def finish(cases):
        def guarded(name, case, args):
            try:
                case(*args)
            except Exception as e:
                record(name, False, error=repr(e), traceback=traceback.format_exc())
        with ThreadPoolExecutor(WORKERS) as pool:
            for name, case, *args in cases:
                pool.submit(guarded, name, case, args)
        results['pass'] = not failures
        (a.out / 'result.json').write_text(json.dumps(results, indent=2, default=str) + '\n')
        print(json.dumps({'pass': not failures, 'failures': failures}))
        scratch.cleanup()
        sys.exit(1 if failures else 0)

    if a.expanded_only:
        finish([('expanded', expanded)])

    def refusal(name, case_mark, stop):
        o = new_owner(name, case_mark, '14d')
        try:
            o.up()
            rep = o.cli('--yes', '--json')
            o.down()
            ok = rep['stopReason'] == stop and rep['deleted'] == 0 and rep['orphanRuntimesDeleted'] == 0 and unchanged(o)
            record(name, ok, stopReason=rep['stopReason'], deleted=rep['deleted'], detail=rep.get('detail'),
                   totalsBefore=o.before['totals'], totalsAfter=o.after['totals'], logged=o.reports())
        finally:
            o.down() if o.proc and o.proc.poll() is None else None
            a.keep or o.cleanup()

    # Gate 1: nothing without a true mark.
    gone = json.loads(json.dumps(mark))
    gone['anchors']['hrc_events']['key'] = snapshot(source)['max']['hrc_events'] + 1000
    moved = json.loads(json.dumps(mark))
    c = moved['anchors']['broker_invocation_events']['created']
    moved['anchors']['broker_invocation_events']['created'] = iso(parse(c) + 1)
    refusals = [
        ('g1-no-file', None, 'no_mark'),
        ('g1-unreadable', '{"version": 1, "anchors": ', 'mark_unreadable'),
        ('g1-version-unknown', dict(mark, version=2), 'mark_version_unknown'),
        ('g1-incarnation', dict(mark, hrc_ledger_incarnation_id='0' * 32), 'incarnation_mismatch'),
        ('g1-anchor-key-absent', gone, 'anchor_mismatch'),
        ('g1-anchor-created-differs', moved, 'anchor_mismatch'),
    ]

    # No window: the scheduled task (local clock put at 03:58:30 through TZ)
    # reports no_window and deletes nothing, with a true mark on disk.
    def no_window():
        o = new_owner('no-window-scheduled', mark, None, tz_for())
        try:
            no_window_scheduled(o, record)
        finally:
            o.stop()
            a.keep or o.cleanup()

    # Gate 2: only behind the mark, by hand; then the same through the schedule.
    allowed, refused = expected(source, mark, 14 * DAY)
    results['expected'] = {'allowed': len(allowed), 'refused': refused}

    def g2_operator():
        o = new_owner('g2-operator', mark, None)
        try:
            o.up()
            dry = o.cli('--window', '14d', '--dry-run', '--json')
            human = o.cli('--window', '14d', '--dry-run')
            rep = o.cli('--window', '14d', '--yes', '--json')
            o.down()
            deleted = set(rep['deletedRuntimeIds'])
            skipped = {s['runtimeId']: s['reason'] for s in rep['skippedRuntimes']}
            gone_after = set(o.before['runtimes']) - set(o.after['runtimes'])
            protected = {
                'anchor_owner': anchor_owner,
                'above_anchor': controls['above_anchor'],
                'changed_after_mark': controls['changed_after_mark'],
            }
            survivors = {k: (v is not None and v in o.after['runtimes']) for k, v in protected.items()}
            guard_only = all(skipped.get(r, '').split(':')[0] in GUARD_REASONS for r in allowed - deleted)
            cascade_gone = True
            db = ro(o.db)
            for t in ('hrc_events', 'broker_invocation_events', 'runs', 'broker_invocations', 'runtimes', 'surface_bindings', 'runtime_buffers'):
                n = db.execute(f"SELECT COUNT(*) FROM {t} WHERE runtime_id IN (SELECT value FROM json_each(?))", (json.dumps(sorted(deleted)),)).fetchone()[0]
                cascade_gone &= n == 0
            db.close()
            totals_add_up = all(
                o.before['totals'][t] is None or o.before['totals'][t] - rep['rowsDeleted'].get(t, 0) - rep['orphanRowsDeleted'].get(t, 0) == o.after['totals'][t]
                for t in [*CASCADE, 'payloads'])
            kept_rows_intact = all(o.before['runtimes'][r] == o.after['runtimes'][r] for r in o.after['runtimes']
                                   if r in o.before['runtimes'] and o.before['runtimes'][r]['status'] in TERMINAL)
            ok = (rep['stopReason'] == 'complete' and {controls['deletable_a'], controls['deletable_b']} <= deleted <= allowed and deleted == gone_after
                  and all(survivors.values()) and guard_only and cascade_gone and totals_add_up and kept_rows_intact
                  and dry['eligible'] == rep['eligible'] and dry['deleted'] == 0
                  and dry['wouldDelete'] == {t: n for t, n in rep['rowsDeleted'].items() if t != 'payloads'}
                  and session_level_kept(o))
            record('g2-operator', ok, protected=protected, survivors=survivors, deleted=sorted(deleted), allowedByMark=len(allowed),
                   allowedButGuarded={r: skipped.get(r) for r in sorted(allowed - deleted)}, skippedByReason=rep['skipped'],
                   guardOnly=guard_only, cascadeGone=cascade_gone, totalsAddUp=totals_add_up, keptRowsIntact=kept_rows_intact,
                   dryRunReport={k: v for k, v in dry.items() if k not in ('deletedRuntimeIds', 'skippedRuntimes')},
                   dryRunHuman=human,
                   report={k: v for k, v in rep.items() if k not in ('deletedRuntimeIds', 'skippedRuntimes')},
                   totalsBefore=o.before['totals'], totalsAfter=o.after['totals'],
                   sessionLevelBefore=o.before['session_level'], sessionLevelAfter=o.after['session_level'],
                   logged=[l['data']['stopReason'] for l in o.reports()])
        finally:
            o.down() if o.proc and o.proc.poll() is None else None
            a.keep or o.cleanup()

    def g2_scheduled():
        o = new_owner('g2-scheduled', mark, '14d', tz_for())
        try:
            reps, _ = wait_scheduled(o)
            rep = reps[0]['data'] if len(reps) == 1 else {}
        finally:
            o.stop()
            a.keep or o.cleanup()
        # The guards probe the copy's recorded pids on this host, so which of the
        # mark-allowed runtimes a guard holds can differ run to run; every allowed
        # runtime is either deleted or guard-skipped.
        guarded = sum(n for why, n in rep.get('skipped', {}).items() if why.split(':')[0] in GUARD_REASONS)
        record('g2-scheduled', len(reps) == 1 and rep.get('trigger') == 'schedule' and rep.get('stopReason') == 'complete'
               and rep.get('deleted', 0) > 0 and rep.get('deleted', 0) + guarded == len(allowed), report=reps)

    # Deadline: a run whose budget is already spent deletes nothing more and says so.
    def deadline():
        o = new_owner('deadline', mark, '14d')
        try:
            o.up()
            rep = o.cli('--max-minutes', '0.0001', '--yes', '--json')
            o.down()
            record('deadline', rep['stopReason'] == 'deadline' and rep['remaining'] > 0 and rep['deleted'] == 0 and rep['orphanRuntimesDeleted'] == 0 and unchanged(o),
                   report={k: v for k, v in rep.items() if k not in ('deletedRuntimeIds', 'skippedRuntimes')})
        finally:
            o.down() if o.proc and o.proc.poll() is None else None
            a.keep or o.cleanup()

    # The scheduled cases wait on the clock, so they start first.
    finish([('no-window-scheduled', no_window), ('g2-scheduled', g2_scheduled), ('g2-operator', g2_operator),
            *([('expanded', expanded)] if copy_mark is not None else []),
            ('deadline', deadline), *((case[0], refusal, *case) for case in refusals)])


if __name__ == '__main__':
    main()
