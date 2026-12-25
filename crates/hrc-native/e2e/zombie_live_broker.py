#!/usr/bin/env python3
"""T-14981. Run against a native debug binary with hrc-pty beside it."""
from contextlib import closing
import json
from pathlib import Path
import socket
import subprocess
import sys

HERE = Path(__file__).resolve()
REPO = HERE.parents[3] if HERE.parent.name == 'e2e' else Path.cwd()
sys.path.insert(0, str(REPO / 'crates/hrc-cli/e2e'))

from native_seat import report, suite
from foundation import UnixHTTP


def credential_read(f, headers):
    # Resolve an absent handoff after authenticating the caller. This exercises
    # the actual credential verifier without arming or cancelling a restart.
    with closing(UnixHTTP(f.s.socket)) as conn:
        conn.request('POST', '/v1/runtimes/restart-self', '{"handoffId":"H-zombie-e2e-absent"}',
                     {**headers, 'Content-Type': 'application/json'})
        response = conn.getresponse()
        assert response.status == 403, response.status
        return json.loads(response.read())['error']['detail']['refusal']


def broker_probe(path, invocation):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(5)
        conn.connect(str(path))
        request = {'jsonrpc': '2.0', 'id': 1, 'method': 'seat.probe',
                   'params': {'invocationId': invocation}}
        conn.sendall((json.dumps(request) + '\n').encode())
        with conn.makefile() as replies:
            reply = json.loads(replies.readline())
    assert reply['result']['invocationId'] == invocation, reply
    return reply['result']['seat']


def start_kernel(f):
    socket_path = f.root / 'prae/kernel.sock'
    socket_path.parent.mkdir()
    log = (f.s.artifacts / 'praesidium-kernel.log').open('w')
    f.s.logs.append(log)
    owner = subprocess.Popen(
        [str(Path.home() / '.local/bin/praesidium-kernel'), 'serve',
         '--socket', str(socket_path), '--state', str(f.root / 'prae-state'),
         '--hrc-socket', str(f.s.socket), '--federation-config', str(f.root / 'federation.json'),
         '--aspd-socket', str(f.s.aspd_socket),
         '--wrkqd-endpoint', f"http://127.0.0.1:{f.s.authority['port']}/v1/rpc",
         '--wrkqd-token-file', f.env['HRC_WRKQD_TOKEN_FILE']],
        env=f.env, cwd=f.project, stdout=log, stderr=log)
    f.s.owners.append(owner)
    f.s.wait(socket_path.is_socket, 15, 'private Praesidium kernel')
    return socket_path


def prae_read(f, kernel, seat):
    env = {**f.env, 'HRC_RUNTIME_ID': seat['runtimeId'], 'HRC_SESSION_REF': seat['sessionRef'],
           'ASP_AGENT_ID': 'tabularasa'}
    out = subprocess.run([str(Path.home() / '.local/bin/prae'), 'room', 'mail', 'find', '--to', 'me',
                          '--socket', str(kernel), '--json'], env=env, cwd=f.project,
                         capture_output=True, text=True, timeout=10)
    return {'exit': out.returncode, 'stdout': out.stdout, 'stderr': out.stderr}


@suite
def main(f, args):
    kernel = start_kernel(f)
    # A private fixture fault allows the idle control to answer idle without
    # emitting a terminal event that would remove it from the sweep candidates.
    stub = f.root / 'release/bin/stub-broker'
    source = stub.read_text()
    marker = "seat = {'state': 'turn-active', 'turnId': current['turn']} if current['turn'] else {'state': 'idle'}"
    assert source.count(marker) == 1
    stub.write_text(source.replace("if current['turn'] else {'state': 'idle'}",
                                  "if current['turn'] and not (broker.IPC / 'probe-idle').exists() else {'state': 'idle'}"))

    cases = {}
    for mode in ('active', 'idle'):
        seat = f.birth('zombie-' + mode)
        rid = seat['runtimeId']
        turn = f.call('/v1/turns', {'hostSessionId': seat['hostSessionId'], 'prompt': 'HOLD',
                                    'runtimeIntent': f.intent})
        run = turn['runId']
        started = f.s.wait(lambda: f.s.rows(
            "SELECT * FROM runs WHERE run_id=? AND status IN ('started','running')", (run,)),
            15, 'projected start of held turn')[0]
        runtime = f.s.rows('SELECT * FROM runtimes WHERE runtime_id=?', (rid,))[0]
        assert runtime['status'] == 'busy' and runtime['active_run_id'] == run, runtime
        invocation = started['invocation_id']
        assert invocation and runtime['active_invocation_id'] == invocation, started
        broker = json.loads(runtime['runtime_state_json'])['broker']
        broker_socket = Path(broker['endpoint']['socketPath'])
        if mode == 'idle':
            (broker_socket.parent / 'probe-idle').touch()
        seat_state = broker_probe(broker_socket, invocation)
        assert seat_state['state'] == ('turn-active' if mode == 'active' else 'idle'), seat_state
        path = f.root / 'run/lifecycle' / (rid + '.credential')
        token = path.read_text().strip()
        headers = {'x-hrc-lifecycle-runtime-id': rid, 'x-hrc-lifecycle-credential': token,
                   'x-hrc-lifecycle-session-ref': seat['sessionRef']}
        assert credential_read(f, headers) == 'handoff_not_found'
        f.s.wait(lambda: prae_read(f, kernel, seat)['exit'] == 0, 15, 'prae caller admission')
        cases[mode] = (run, rid, path, token, headers, seat_state, seat)

    route = '/v1/runs/sweep-zombies'
    older = {'olderThan': '200ms'}
    expected = {case[0] for case in cases.values()}

    def dry_matches():
        reply = f.call(route, {**older, 'dryRun': True})
        return {r['runId'] for r in reply['results'] if r['status'] == 'matched'} == expected

    f.s.wait(dry_matches, 10, 'both silent runs offered to the sweep')
    sweep = f.call(route, older)
    decisions = {r['runId']: r for r in sweep['results']}
    assert set(decisions) == expected, sweep
    log = f.s.artifacts / 'native-cli.log'

    results = []
    for mode, (run, rid, path, token, headers, seat_state, seat) in cases.items():
        run_status = f.s.rows('SELECT status FROM runs WHERE run_id=?', (run,))[0]['status']
        runtime = f.s.rows('SELECT status, active_run_id FROM runtimes WHERE runtime_id=?', (rid,))[0]
        zombied = len(f.s.rows(
            "SELECT 1 FROM hrc_events WHERE run_id=? AND event_kind='turn.zombied'", (run,)))
        decision = decisions[run]
        credential_unchanged = path.exists() and path.read_text().strip() == token
        read = credential_read(f, headers)
        # Prae reads admit the projected caller. HRC verifies the credential
        # separately against the current runtime, including before the feed catches up.
        mail = prae_read(f, kernel, seat)
        positive = [row['data'] for line in log.read_text().splitlines()
                    if '"run.zombie_skipped_live_broker"' in line
                    and (row := json.loads(line))['data']['runId'] == run]
        if mode == 'active':
            passed = (decision['status'] == 'skipped' and not decision['runtimeOwnershipCleared']
                      and run_status in ('started', 'running') and runtime == {'status': 'busy', 'active_run_id': run}
                      and zombied == 0 and credential_unchanged and read == 'handoff_not_found'
                      and mail['exit'] == 0 and json.loads(mail['stdout'])['ok']
                      and len(positive) == 1 and positive[0]['runtimeId'] == rid and positive[0]['silenceSeconds'] >= .2)
        else:
            passed = (decision['status'] == 'zombied' and decision['runtimeOwnershipCleared']
                      and run_status == 'zombie' and runtime == {'status': 'ready', 'active_run_id': None}
                      and zombied == 1 and credential_unchanged and read == 'handoff_not_found'
                      and mail['exit'] == 0 and not positive)
            # The sweep must leave the live seat reachable: the next turn lands
            # on the same runtime instead of being refused as a second birth.
            again = f.call('/v1/turns', {'hostSessionId': seat['hostSessionId'], 'prompt': 'after sweep',
                                         'runtimeIntent': f.intent})
            passed = passed and again['runtimeId'] == rid
        results.append({'case': mode, 'pass': passed, 'brokerSeat': seat_state, 'decision': decision,
                        'runStatus': run_status, 'runtime': runtime, 'zombieEvents': zombied,
                        'credentialUnchanged': credential_unchanged, 'authenticatedRead': read,
                        'praeMailFind': mail, 'positiveLog': positive})
    return report(args, results, sweep=sweep)


if __name__ == '__main__':
    raise SystemExit(main())
