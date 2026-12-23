#!/usr/bin/env python3
"""GET /v1/broker-releases on a private native owner over seeded rows (T-15402).

ASP deletes installed releases this answer does not name, so the failures to
fence are: an old archived runtime whose reader must survive left out; a
release nobody needs listed (nothing is ever reclaimed); a torn tail or an
unattempted read taken for finished; a runtime past the revivable bound judged
by its status alone; an unfinished launch missed; and a partial answer when a
row cannot be read. No broker, aspd or model starts.
"""
import argparse
import json
import os
import sqlite3
import subprocess
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

from foundation import UnixHTTP, daemon_env

HOST = 'hsid-releases'
SCOPE = 'agent:cody:project:releases:task:primary'


def ago(days):
    return (datetime.now(timezone.utc) - timedelta(days=days)).strftime('%Y-%m-%dT%H:%M:%S.000Z')


def release(name):
    root = f'/nonexistent/releases/{name}'
    return {'source': 'aspd', 'releaseId': name, 'sourceCommit': 'c' * 40, 'builtAt': ago(60), 'releaseRoot': root,
            'worker': {'protocol': 'harness-broker/0.2', 'executable': f'{root}/libexec/broker', 'argvPrefix': []}}


# runtime -> (release, status, days since the status changed, latest outcomes per invocation)
RUNTIMES = {
    'archived-held': ('rel-reader-survives', 'terminated', 40, ['recovered', 'paused_needs_disposition']),
    'archived-held-beside': ('rel-reader-survives', 'terminated', 40, ['recovered']),
    'archived-torn': ('rel-torn', 'terminated', 40, ['recovered_torn_tail']),
    'archived-halted': ('rel-halted', 'terminated', 40, ['projection_halted']),
    'archived-done': ('rel-unneeded', 'terminated', 40, ['recovered', 'operator_disposed']),
    'archived-done-stale': ('rel-unneeded', 'stale', 8, ['recovered']),
    'archived-unbound': ('rel-unneeded', 'terminated', 40, ['offline_reader_unsupported_unbound_release']),
    'revivable': ('rel-revivable', 'stale', 2, ['recovered']),
    'launch-over': ('rel-launch-over', 'terminated', 3, ['recovered']),
    'launch-over-stale': ('rel-launch-over', 'stale', 30, ['recovered']),
}
# operation -> (runtime, release, status)
OPERATIONS = {
    'op-prepared': ('rt-not-recorded-yet', 'rel-prepared', 'prepared'),
    'op-over': ('launch-over', 'rel-launch-over', 'starting'),
    'op-over-stale': ('launch-over-stale', 'rel-launch-over', 'starting'),
    'op-completed': ('archived-done', 'rel-unneeded', 'completed'),
}
EXPECT = {
    'rel-reader-survives': {'paused_needs_disposition': 1},
    'rel-torn': {'recovered_torn_tail': 1},
    'rel-halted': {'projection_halted': 1},
    'rel-revivable': {'revivable': 1},
    'rel-prepared': {'prepared': 1},
}


def seed(path, base):
    with sqlite3.connect(path) as db:
        db.execute("INSERT INTO sessions(host_session_id,scope_ref,lane_ref,generation,status,created_at,updated_at) "
                   "VALUES(?,?,'main',1,'active',?,?)", (HOST, SCOPE, ago(60), ago(60)))
        for rid, (name, status, days, outcomes) in RUNTIMES.items():
            state = {'executionRelease': release(name), 'broker': {'eventLedgerPath': str(base / rid / 'events.ndjson')}}
            db.execute("INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,status_changed_at,"
                       "supports_inflight_input,controller_kind,runtime_state_json,created_at,updated_at) "
                       "VALUES(?,?,?,'main',1,'headless',?,?,0,'harness-broker',?,?,?)",
                       (rid, HOST, SCOPE, status, ago(days), json.dumps(state), ago(60), ago(days)))
            for i, outcome in enumerate(outcomes):
                inv = f'{rid}-inv{i}'
                db.execute("INSERT INTO broker_invocations(invocation_id,operation_id,runtime_id,broker_protocol,broker_driver,invocation_state,"
                           "capabilities_json,spec_hash,start_request_hash,selected_profile_hash,created_at,updated_at) "
                           "VALUES(?,'op',?,'harness-broker/0.2','test','exited','{}','h','h','h',?,?)", (inv, rid, ago(60 - i), ago(days)))
                for at, value in ((days, 'reader_failed'), (days - 1, outcome)):  # only the latest counts
                    db.execute("INSERT INTO retained_evidence_outcomes(runtime_id,invocation_id,recorded_at,outcome,outcome_class,trigger,attempts,detail_json) "
                               "VALUES(?,?,?,?,'retryable','startup',1,'{}')", (rid, inv, ago(at), value))
        for op, (rid, name, status) in OPERATIONS.items():
            db.execute("INSERT INTO runtime_operations(operation_id,runtime_id,host_session_id,generation,operation_kind,controller,startup_method,"
                       "status,route_decision_json,preparation_json,created_at,updated_at) "
                       "VALUES(?,?,?,1,'broker_invocation','harness-broker','test',?,'{}',?,?,?)",
                       (op, rid, HOST, status, json.dumps({'executionRelease': release(name)}), ago(1), ago(1)))


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--artifacts', type=Path, required=True)
    args = p.parse_args()
    args.artifacts.mkdir(parents=True, exist_ok=True)
    binary = args.binary.resolve()
    observed = {}
    with tempfile.TemporaryDirectory(prefix='hrc-rel-', dir='/tmp') as tmp:
        root = Path(tmp).resolve()
        db_path = root / 'state/state.sqlite'
        db_path.parent.mkdir()
        subprocess.run([binary, 'store', 'migrate', db_path], capture_output=True, check=True)
        seed(db_path, root / 'ledgers')
        env = dict(os.environ, HRC_RUNTIME_DIR=str(root / 'run'), HRC_STATE_DIR=str(root / 'state'),
                   HRC_ASPD_SOCKET=str(root / 'no-aspd.sock'))
        for key in ('HRC_PEER_CONFIG_FILE', 'HRC_BROKER_HOLD_MAX_AGE_MS'):
            env.pop(key, None)
        sock = root / 'run/hrc.sock'

        def read():
            c = UnixHTTP(sock)
            c.request('GET', '/v1/broker-releases')
            response = c.getresponse()
            value = json.loads(response.read())
            c.close()
            return response.status, value

        with (args.artifacts / 'serve.log').open('w') as log:
            proc = subprocess.Popen([binary, 'server'], env=daemon_env(env), stdout=log, stderr=log)
            try:
                for _ in range(200):
                    assert proc.poll() is None, 'daemon exited'
                    if sock.exists():
                        break
                    time.sleep(.05)
                observed['answer'] = status, value = read()
                assert status == 200, value
                assert set(value) == {'nodeId', 'observedAt', 'releases'}, value
                got = {r['releaseId']: r['reasons'] for r in value['releases']}
                assert got == EXPECT, (got, EXPECT)
                assert [r['releaseId'] for r in value['releases']] == sorted(got), value

                # An archived runtime nobody attempted yet holds its release too.
                with sqlite3.connect(db_path, timeout=30) as db:
                    db.execute("DELETE FROM retained_evidence_outcomes WHERE runtime_id='archived-done'")
                observed['unattempted'] = status, value = read()
                reasons = {r['releaseId']: r['reasons'] for r in value['releases']}
                assert reasons.get('rel-unneeded') == {'not_attempted': 1}, value

                # Unreadable rows refuse the whole answer.
                for name, sql in (('state', "UPDATE runtimes SET runtime_state_json='[1]' WHERE runtime_id='archived-done'"),
                                  ('release', "UPDATE runtimes SET runtime_state_json='{\"executionRelease\":{\"source\":\"aspd\"}}' WHERE runtime_id='archived-done'"),
                                  ('preparation', "UPDATE runtime_operations SET preparation_json='{' WHERE operation_id='op-prepared'")):
                    with sqlite3.connect(db_path, timeout=30) as db:
                        before = db.execute("SELECT runtime_state_json FROM runtimes WHERE runtime_id='archived-done'").fetchone()[0]
                        db.execute(sql)
                    observed[f'unreadable-{name}'] = status, value = read()
                    assert status == 500 and 'releases' not in value, (name, status, value)
                    with sqlite3.connect(db_path, timeout=30) as db:
                        db.execute("UPDATE runtimes SET runtime_state_json=? WHERE runtime_id='archived-done'", (before,))
            finally:
                proc.terminate()
                proc.wait(timeout=15)
                (args.artifacts / 'observed.json').write_text(json.dumps(observed, indent=2) + '\n')
    print(json.dumps({'pass': len(observed), 'artifacts': str(args.artifacts)}))


if __name__ == '__main__':
    main()
