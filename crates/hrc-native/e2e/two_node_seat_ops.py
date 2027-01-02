#!/usr/bin/env python3
"""Every seat operation, asked of one node and run on the seat's home (T-17513).

Two private `rusthrc` daemons: `away` is asked, and every seat lives on `home`.
The seats run hrcpty_stub_broker.py, so no model is used. The operations come
from the home's own `capabilities.seatOps`: an operation without a case here
fails the run. Two scripted peers stand for a home from before T-17513 and for
one whose answer is lost.

  --old-home <rusthrc>  run `home` on a binary from before T-17513 and check
                        only that every operation is refused and changes nothing

Never reaches a live daemon, aspd or wrkq: every root, port, store and socket
is fresh. There are no timing or load assertions.
"""
import argparse
import json
import os
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
from http.client import HTTPConnection
from pathlib import Path
from urllib.parse import quote, urlencode

from hrcpty_substrate import AGENT, HERE, LEAK, PROJECT, FakeAspd, Run
from n2_scratch import UnixHTTP, reap_root
from n4_federation import free_port, local_tailnet_address

RELEASE = {'releaseId': 'stub-broker-t17513', 'sourceCommit': '1' * 40, 'builtAt': '2026-12-26T00:00:00.000Z'}
DRIVERS = ['claude-code-hrcpty', 'codex-app-server']


class Node(Run):
    """One private daemon with its own store, stub broker release and fake aspd."""
    def __init__(self, name, root, artifacts, binary, federation):
        (root / PROJECT).mkdir(parents=True)
        artifacts.mkdir(parents=True, exist_ok=True)
        super().__init__(root, artifacts, binary.resolve())
        self.name = name
        for d in ('run', 'state', 'release/bin'):
            (root / d).mkdir(parents=True)
        stub = root / 'release/bin/stub-broker'
        shutil.copy(HERE / 'hrcpty_stub_broker.py', stub)
        stub.chmod(0o755)
        (root / 'release/release.json').write_text(json.dumps({**RELEASE, 'protocol': 'harness-broker/0.2', 'hostedDrivers': DRIVERS}))
        self.aspd = FakeAspd(root / 'aspd.sock', {
            **RELEASE, 'releaseRoot': str(root / 'release'),
            'worker': {'protocol': 'harness-broker/0.2', 'executable': str(stub), 'argvPrefix': ['--ops-only', '1'],
                       'hostedDrivers': DRIVERS}}, artifacts / 'fake-aspd.ndjson')
        self.aspd.agent_root = str(root / PROJECT)
        config = root / 'federation.json'
        config.write_text(json.dumps(federation))
        config.chmod(0o600)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(LEAK)}
        self.env.update(
            HRC_RUNTIME_DIR=str(root / 'run'), HRC_STATE_DIR=str(root / 'state'), HRC_ASPD_SOCKET=str(root / 'aspd.sock'),
            ASP_PROJECT_ROOT_OVERRIDE=str(root / PROJECT), HRC_PROJECT_SEARCH_ROOTS=str(root / PROJECT),
            HRC_WRKQ_DB=str(root / 'wrkq.db'), WRKQ_DB=str(root / 'wrkq.db'), HRC_WRKQD_TOKEN_FILE='', WRKQD_TOKEN_FILE='',
            WRKQD_TOKEN='', HRC_PEER_CONFIG_FILE=str(config), HRC_EVENT_INGEST_SOCKET=str(root / 'run/ingest.sock'),
            HRC_ACP_WEBHOOK_URL='', HRC_BROKER_DURABLE_IPC_ENABLED='1', ASP_HOME=str(root / 'asp-home'), HRC_METRICS='0')
        subprocess.run(['git', 'init', '-q'], cwd=root / PROJECT, check=True, env=self.env)
        subprocess.run([str(self.binary), 'store', 'migrate', str(self.db_path)], check=True, capture_output=True, env=self.env)

    def seat(self, task, prompt='first turn CONT', agent=AGENT):
        """A seat born here. `codex-*` tasks end their turn; `pty-*` tasks have a screen."""
        scope = f'agent:{agent}:project:{PROJECT}:task:{task}'
        ref = scope + '/lane:main'
        here = str(self.root / PROJECT)
        intent = {'placement': {'agentRoot': here, 'projectRoot': here, 'cwd': here, 'runMode': 'task',
                                'bundle': {'kind': 'compose', 'compose': []}, 'dryRun': False},
                  'harness': {'provider': 'openai' if task.startswith('codex') else 'anthropic', 'interactive': True}}
        status, session = self.http('POST', '/v1/sessions/resolve', {'sessionRef': ref, 'create': True, 'summonIntent': 'explicit_local'})
        assert status == 200, (status, session)
        status, turn = self.http('POST', '/v1/turns', {'hostSessionId': session['hostSessionId'], 'prompt': prompt, 'runtimeIntent': intent})
        assert status in (200, 202), (status, turn)
        if task.startswith('codex'):
            self.wait(lambda: self.rows("SELECT 1 FROM runs WHERE run_id=? AND status='completed'", (turn['runId'],)), 60, 'first turn')
            self.idle(turn['runtimeId'])
        return {'scope': scope, 'ref': ref, 'host': turn['hostSessionId'], 'rt': turn['runtimeId']}

    def idle(self, rt):
        self.wait(lambda: self.runtime(rt)['status'] == 'ready', 30, 'idle seat')

    def credential(self, seat):
        path = self.root / 'run/lifecycle' / (seat['rt'] + '.credential')
        self.wait(path.is_file, 15, 'lifecycle credential')
        return {'x-hrc-lifecycle-runtime-id': seat['rt'], 'x-hrc-lifecycle-session-ref': seat['ref'],
                'x-hrc-lifecycle-credential': path.read_text().strip()}

    def session(self, host):
        return self.rows('SELECT * FROM sessions WHERE host_session_id=?', (host,))[0]

    def active(self, scope):
        return self.rows('SELECT active_host_session_id AS h FROM continuities WHERE scope_ref=?', (scope,))[0]['h']

    def event(self, kind, host):
        rows = self.rows('SELECT payload_json FROM hrc_events WHERE event_kind=? AND host_session_id=? ORDER BY hrc_seq', (kind, host))
        return [json.loads(r['payload_json']) for r in rows]

    def received(self, seat, text):
        """The requests that carried `text` to the seat's harness broker."""
        log = Path(self.runtime(seat['rt'])['state']['broker']['substrate']['socketPath']).parent / 'stub.ndjson'
        requests = [json.loads(line) for line in log.read_text().splitlines()]
        return [r['method'] for r in requests if r['kind'] == 'request' and r['method'].startswith('submission.') and text in json.dumps(r)]

    def facts(self, *seats):
        """Everything an operation could change about these idle seats."""
        out = []
        for seat in seats:
            for sql in ('SELECT host_session_id, generation, status, continuation_json, continuation_reuse_disabled FROM sessions WHERE scope_ref=?',
                        'SELECT runtime_id, status FROM runtimes WHERE scope_ref=?',
                        'SELECT run_id, status FROM runs WHERE runtime_id IN (SELECT runtime_id FROM runtimes WHERE scope_ref=?)',
                        'SELECT event_kind FROM hrc_events WHERE scope_ref=? ORDER BY hrc_seq'):
                out.append(self.rows(sql, (seat['scope'],)))
        assert all(out), out
        return out

    def close(self):
        for proc in self.owners:
            if proc.poll() is None:
                self.down(proc)
        self.aspd.close()
        for log in self.logs:
            log.close()
        reap_root(self.root, self.artifacts)


class Scripted:
    """A peer that answers its health check, and hangs up on everything else."""
    def __init__(self, host, capabilities):
        self.capabilities, self.asked = capabilities, []
        self.server = socket.socket()
        self.server.bind((host, 0))
        self.server.listen(16)
        self.endpoint = 'http://%s:%d' % self.server.getsockname()
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                conn, _ = self.server.accept()
            except OSError:
                return
            data = b''
            while b'\r\n\r\n' not in data and (chunk := conn.recv(65536)):
                data += chunk
            line = data.split(b'\r\n', 1)[0].decode()
            if line.startswith('GET /v1/federation/health'):
                body = json.dumps({'ok': True, 'capabilities': self.capabilities})
                conn.sendall(f'HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {len(body)}\r\nconnection: close\r\n\r\n{body}'.encode())
            else:
                self.asked.append(line)
            conn.close()


class Fleet:
    def __init__(self, root, artifacts, binary, home_binary):
        self.host = host = local_tailnet_address()
        ports = {name: free_port(host) for name in ('registry', 'home', 'away', 'down')}
        assert len(set(ports.values())) == len(ports), ports
        self.registry, self.peer = ports['registry'], ports['home']
        self.tokens = {name: secrets.token_hex(24) for name in ('home', 'old', 'lost', 'down')}
        self.old = Scripted(host, {'locate': True, 'fencedSteer': True, 'seatForward': True})
        self.lost = Scripted(host, {})
        at = lambda name: f'http://{host}:{ports[name]}'
        others = {'old': self.old.endpoint, 'lost': self.lost.endpoint, 'down': at('down')}
        gate = {'mode': 'enforce', 'registryHost': 'home'}
        peers = {name: {'endpoint': url, 'token': self.tokens[name]} for name, url in others.items()}
        self.home = Node('home', root / 'h', artifacts / 'home', home_binary, {
            'nodeId': 'home', 'gate': gate, 'registry': {'bind': at('registry')}, 'peerListener': {'bind': at('home')},
            'peers': {**peers, 'away': {'endpoint': at('away'), 'token': self.tokens['home']}}})
        self.away = Node('away', root / 'a', artifacts / 'away', binary, {
            'nodeId': 'away', 'gate': gate, 'peerListener': {'bind': at('away')},
            'peers': {**peers, 'home': {'endpoint': at('home'), 'token': self.tokens['home'], 'registryEndpoint': at('registry')}}})
        self.checks = []

    def check(self, name, ok, **evidence):
        self.checks.append({'check': name, 'pass': bool(ok), 'evidence': evidence})
        print(('PASS ' if ok else 'FAIL ') + name + ('' if ok else '  ' + json.dumps(evidence, default=str)[:1500]), flush=True)

    def call_peer(self, method, path, body=None, token=None, port=None):
        """Ask the home's peer listener directly, as the node `away`."""
        conn = HTTPConnection(self.host, port or self.peer, timeout=60)
        conn.request(method, path, json.dumps(body) if body is not None else None,
                     {'content-type': 'application/json', 'authorization': 'Bearer ' + (token or self.tokens['home'])})
        reply = conn.getresponse()
        value = json.loads(reply.read())
        conn.close()
        return reply.status, value

    def bind(self, node, scope):
        status, out = self.call_peer('POST', '/v1/federation/registry/establish', {'scopeRef': scope, 'homeNodeId': node},
                                     self.tokens[node], self.registry)
        assert status in (200, 201), (status, out)


def error(out):
    return out.get('error', {}).get('code') if isinstance(out, dict) else None


def detail(out):
    return (out.get('error') or {}).get('detail') or {}


def request(op, seat, **extra):
    """(method, path, body) of an operation, as a caller on any node sends it."""
    selector = {'selector': {'sessionRef': seat['ref']}}
    on_runtime = {'runtimeId': seat['rt'], 'scopeRef': seat['scope']}
    on_host = {'hostSessionId': seat['host'], 'scopeRef': seat['scope']}
    path, body = {
        'terminate': ('/v1/terminate', on_runtime),
        'clear-context': ('/v1/clear-context', on_host),
        'drop-continuation': ('/v1/sessions/drop-continuation', on_host),
        'capture': ('/v1/capture', on_runtime),
        'capture-by-selector': ('/v1/capture/by-selector', selector),
        'literal-input': ('/v1/literal-input/by-selector', {**selector, 'text': 'literal text', 'enter': True}),
        'steer': ('/v1/submissions/steer', {'target': seat['ref'], 'body': 'steer text', 'origin': {'principalRef': 'agent:e2e'}}),
    }[op]
    body = {**body, **extra}
    return ('GET', path + '?' + urlencode(body), None) if op == 'capture' else ('POST', path, body)


ENDS = ('terminate', 'clear-context', 'drop-continuation')
READS = ('capture', 'capture-by-selector')
LOCAL = {'kind': 'local'}


# -- one case per operation: the effect is on the home -----------------------
def terminate(f, ask):
    seat = f.home.seat('codex-end')
    status, out = ask('terminate', seat, reason='two-node e2e', dropContinuation=False)
    event = f.home.event('runtime.terminated', seat['host'])
    f.check('terminate.ends-it-on-the-home', status == 200 and out['runtimeId'] == seat['rt'] and out['droppedContinuation'] is False
            and f.home.runtime(seat['rt'])['status'] == 'terminated', status=status, answer=out)
    f.check('terminate.ledger-names-the-origin', len(event) == 1 and event[0]['originNode'] == 'away' and event[0]['caller'] == LOCAL
            and event[0]['reason'] == 'two-node e2e', event=event)


def clear_context(f, ask):
    seat = f.home.seat('codex-clear')
    status, out = ask('clear-context', seat, relaunch=True, dropContinuation=True)
    now = f.home.active(seat['scope'])
    event = f.home.event('context.cleared', seat['host'])
    f.check('clear.rotates-it-on-the-home', status == 200 and out['priorHostSessionId'] == seat['host'] and out['generation'] == 2
            and now == out['hostSessionId'] and f.home.session(now)['continuation_json'] is None
            and f.home.runtime(seat['rt'])['status'] == 'terminated', status=status, answer=out, active=now)
    f.check('clear.relaunches-from-the-home-intent', f.home.rows(
        "SELECT 1 FROM runtimes WHERE host_session_id=? AND status NOT IN ('terminated','dead')", (now,)))
    f.check('clear.ledger-names-the-origin', len(event) == 1 and event[0]['originNode'] == 'away' and event[0]['caller'] == LOCAL, event=event)


def drop_continuation(f, ask):
    seat = f.home.seat('codex-drop')
    before = f.home.session(seat['host'])
    status, out = ask('drop-continuation', seat, reason='two-node e2e')
    after = f.home.session(seat['host'])
    event = f.home.event('session.continuation_dropped', seat['host'])
    f.check('drop.turns-reuse-off-on-the-home', status == 200 and out['dropped'] is True and before['continuation_reuse_disabled'] == 0
            and after['continuation_reuse_disabled'] == 1 and after['continuation_json'] == before['continuation_json'],
            status=status, answer=out, before=before, after=after)
    f.check('drop.ledger-names-the-origin', len(event) == 1 and event[0]['originNode'] == 'away' and event[0]['caller'] == LOCAL, event=event)


def capture(f, ask):
    here = f.home.wait(lambda: (lambda r: r if r[0] == 200 and 'CHILD-READY' in r[1]['text'] else None)(
        f.home.http('GET', '/v1/capture?runtimeId=' + f.screen['rt'])), 30, 'screen')
    f.check('capture.same-screen', ask('capture', f.screen) == here, there=here)


def capture_by_selector(f, ask):
    body = {'selector': {'sessionRef': f.screen['ref']}}
    here = f.home.http('POST', '/v1/capture/by-selector', body)
    f.check('capture-by-selector.same-screen', here[0] == 200 and 'CHILD-READY' in here[1]['text']
            and ask('capture-by-selector', f.screen) == here, there=here)


def literal_input(f, ask):
    seat = f.home.seat('codex-type')
    first = ask('literal-input', seat, text='typed once', idempotencyKey='k1')
    f.check('literal.typed-into-the-harness', first[0] == 200 and first[1]['delivered'] is True and first[1]['runtimeId'] == seat['rt']
            and len(f.home.received(seat, 'typed once')) == 1, answer=first)
    again = ask('literal-input', seat, text='typed once', idempotencyKey='k1')
    f.check('literal.same-key-types-once', again[0] == 200 and again[1]['replayed'] is True and again[1]['runId'] == first[1]['runId']
            and len(f.home.received(seat, 'typed once')) == 1, answer=again)
    stale = ask('literal-input', seat, text='never typed', fences={'expectedHostSessionId': 'hsid-other', 'expectedGeneration': 1})
    f.check('literal.home-refusal-says-not-written', stale[0] == 409 and error(stale[1]) == 'stale_context'
            and detail(stale[1])['deliveryEvidence'] == 'not_written' and not f.home.received(seat, 'never typed'), answer=stale)


def steer(f, ask):
    seat = f.home.seat('codex-steer')
    status, out = ask('steer', seat, body='steer from away', waitFor='admitted')
    f.check('steer.reaches-the-harness', status == 202 and out['hostSessionId'] == seat['host'] and out['runtimeId'] == seat['rt']
            and len(f.home.received(seat, 'steer from away')) == 1, status=status, answer=out)
    # An idle seat with no runtime starts, as it does for a caller on its node.
    f.home.http('POST', '/v1/terminate', {'runtimeId': seat['rt'], 'dropContinuation': False})
    status, out = ask('steer', seat, body='steer starts it', waitFor='admitted')
    f.check('steer.starts-an-idle-seat', status == 202 and out['hostSessionId'] == seat['host'] and out['runtimeId'] != seat['rt']
            and f.home.runtime(out['runtimeId'])['scope_ref'] == seat['scope'], status=status, answer=out)


CASES = {'terminate': terminate, 'clear-context': clear_context, 'drop-continuation': drop_continuation, 'capture': capture,
         'capture-by-selector': capture_by_selector, 'literal-input': literal_input, 'steer': steer}


def callers(f, ask):
    """Who may do what, as the home sees it."""
    worker = f.away.credential(f.away.seat('codex-worker'))
    operator = f.away.credential(f.away.seat('minisvc', agent='mable'))
    seat = f.home.seat('codex-callers')
    before = f.home.facts(seat)
    for op in ENDS:
        status, out = ask(op, seat, headers=worker)
        f.check(f'caller.worker-refused.{op}', status == 403 and error(out) == 'not_authorized', status=status, answer=out)
    forged = {**operator, 'x-hrc-lifecycle-credential': '0' * 64}
    for op in CASES:
        status, out = ask(op, seat, headers=forged)
        f.check(f'caller.unverified-refused.{op}', status == 403 and detail(out).get('refusal') == 'credential_unknown', status=status, answer=out)
    f.check('caller.refusals-change-nothing', f.home.facts(seat) == before)
    f.check('caller.worker-may-read-the-screen', ask('capture', f.screen, headers=worker)[0] == 200)
    status, out = ask('steer', seat, headers=worker, body='from a worker', waitFor='admitted')
    f.check('caller.worker-may-steer', status == 202, answer=out)
    f.home.wait(lambda: f.home.rows("SELECT 1 FROM runs WHERE run_id=? AND status='completed'", (out['runId'],)), 30, 'steered turn')

    # The seat's own identity, as its node sends it, and then an operator's.
    own = {'kind': 'seat', 'scopeRef': seat['scope']}
    status, out = f.peer_op('drop-continuation', seat, own)
    f.check('caller.the-seat-itself-accepted', status == 200 and out['dropped'] is True, status=status, answer=out)
    status, out = ask('clear-context', seat, headers=operator)
    event = f.home.event('context.cleared', seat['host'])
    f.check('caller.operator-accepted.clear-context', status == 200 and event[0]['caller'] == {
        'kind': 'seat', 'scopeRef': f'agent:mable:project:{PROJECT}:task:minisvc'}, answer=out, event=event)
    for op in ('drop-continuation', 'terminate'):
        other = f.home.seat('codex-op-' + op)
        status, out = ask(op, other, headers=operator)
        f.check(f'caller.operator-accepted.{op}', status == 200, status=status, answer=out)


def limits(f, ask):
    """What the home refuses before anything changes."""
    seat, other = f.home.seat('codex-limits'), f.home.seat('codex-other')
    before = f.home.facts(seat, other)

    def refused(name, answer, code='invalid_input'):
        f.check(name, answer[0] in (400, 403, 409) and error(answer[1]) == code, answer=answer)
    refused('limit.steer-fresh-context', ask('steer', seat, freshContext=True))
    refused('limit.steer-response-format', ask('steer', seat, responseFormat={'kind': 'text'}))
    refused('limit.clear-runtime-intent', ask('clear-context', seat, runtimeIntent={'harness': {'provider': 'openai', 'interactive': True}}))
    for op, field in (('terminate', 'rt'), ('capture', 'rt'), ('clear-context', 'host'), ('drop-continuation', 'host')):
        refused(f'target.of-another-seat.{op}', ask(op, {**seat, field: other[field]}))
        refused(f'target.of-another-seat-padded.{op}', ask(op, {**seat, field: f' {other[field]} '}))
    refused('origin.must-be-the-peer', f.peer_op('terminate', seat, LOCAL, originNode='old'), 'not_authorized')
    refused('caller.must-be-named', f.peer_op('terminate', seat, None))
    refused('op.must-be-in-the-table', f.peer_op('terminate', seat, LOCAL, op='retire'))
    refused('scope.must-be-the-request-scope', f.peer_op('terminate', seat, LOCAL, scopeRef=other['scope']))
    lived = {'scope': f'agent:{AGENT}:project:{PROJECT}:task:codex-worker', 'host': 'hsid-x', 'rt': 'rt-x'}
    lived['ref'] = lived['scope'] + '/lane:main'
    for op in CASES:
        answer = f.peer_op(op, lived, LOCAL)
        f.check(f'home.elsewhere-is-refused.{op}', answer[0] == 409 and error(answer[1]) == 'stale_context'
                and detail(answer[1])['homeNodeId'] == 'away', answer=answer)
    f.check('limit.refusals-change-nothing', f.home.facts(seat, other) == before)
    # A request that names no seat is about this node, as before.
    f.check('unscoped.stays-local', error(f.away.http('POST', '/v1/terminate', {'runtimeId': seat['rt']})[1]) == 'unknown_runtime')


def reads(f):
    """Handoffs and runtimes of one named seat."""
    seat, other = f.home.seat('codex-reads'), f.home.seat('codex-reads-other')
    made = f.home.http('POST', '/v1/seat-handoffs', {'scopeRef': seat['scope'], 'title': 't', 'body': 'handoff body'})
    assert made[0] == 200, made
    f.home.http('POST', '/v1/terminate', {'runtimeId': seat['rt'], 'dropContinuation': False})
    status, out = f.home.http('POST', '/v1/submissions/steer', {'target': seat['ref'], 'body': 'again', 'waitFor': 'admitted',
                                                                'origin': {'principalRef': 'agent:e2e'}})
    assert status == 202, (status, out)
    scope = 'scopeRef=' + quote(seat['scope'])

    def same(name, path):
        here, there = f.home.http('GET', path), f.away.http('GET', path)
        f.check(name, here == there and here[0] == 200 and here[1], here=here, there=there)
    same('reads.handoff-list', '/v1/seat-handoffs?' + scope)
    same('reads.handoff-by-id', f'/v1/seat-handoffs/get?id={made[1]["id"]}&{scope}')
    # The second runtime is in its first turn, so only what is fixed can be compared.
    fixed = lambda reply: [(r['runtimeId'], r['hostSessionId'], r['scopeRef'], r['createdAt']) for r in reply[1]]
    here, there = (n.http('GET', f'/v1/runtimes?all=true&{scope}') for n in (f.home, f.away))
    f.check('reads.runtimes', here[0] == there[0] == 200 and len(fixed(here)) == 2 and fixed(here) == fixed(there), here=here, there=there)
    wrong = f.away.http('GET', f'/v1/seat-handoffs/get?id={made[1]["id"]}&scopeRef=' + quote(other['scope']))
    f.check('reads.handoff-of-another-seat', wrong[0] == 400 and error(wrong[1]) == 'invalid_input', answer=wrong)
    pages, cursor = [], None
    while cursor is not None or not pages:
        conn = UnixHTTP(f.away.socket)
        conn.request('GET', f'/v1/runtimes?all=true&limit=1&{scope}' + (f'&cursor={quote(cursor)}' if cursor else ''))
        reply = conn.getresponse()
        pages.append([r['runtimeId'] for r in json.loads(reply.read())])
        cursor = reply.getheader('x-hrc-next-cursor')
        conn.close()
        assert len(pages) < 10, pages
    f.check('reads.runtimes-page-by-cursor', [len(p) for p in pages] == [1, 1] and pages[0] != pages[1], pages=pages)
    f.check('reads.prefix-and-project-stay-local', f.away.http('GET', '/v1/runtimes?all=true&scope=' + quote(seat['scope'])) == (200, [])
            and f.away.http('GET', '/v1/seat-handoffs?project=' + PROJECT) == (200, {'handoffs': []}))
    for path in ('/v1/runtimes', '/v1/runtimes?scope=agent:', '/v1/seat-handoffs?project=' + PROJECT, '/v1/seat-handoffs/get?id=' + made[1]['id']):
        f.check('reads.peer-must-name-a-seat ' + path, f.call_peer('GET', path)[0] == 400)


def cli(f):
    """`hrc` on `away`, given the seat's name."""
    def hrc(*argv):
        run = subprocess.run([str(f.away.binary), *argv], env=f.away.env, cwd=f.away.root / PROJECT, capture_output=True, text=True, timeout=60)
        return run.returncode, run.stdout, run.stderr
    seat = f.home.seat('codex-cli')
    code, out, err = hrc('runtime', 'capture', 'scope:' + f.screen['scope'])
    f.check('cli.runtime-capture', code == 0 and 'CHILD-READY' in out, exit=code, out=out, err=err)
    code, out, err = hrc('session', 'drop-continuation', 'scope:' + seat['scope'])
    f.check('cli.session-drop-continuation', code == 0 and f.home.session(seat['host'])['continuation_reuse_disabled'] == 1, exit=code, out=out, err=err)
    code, out, err = hrc('runtime', 'terminate', 'scope:' + seat['scope'], '--no-drop-continuation')
    f.check('cli.runtime-terminate', code == 0 and f.home.runtime(seat['rt'])['status'] == 'terminated', exit=code, out=out, err=err)
    code, out, err = hrc('session', 'rotate', 'scope:' + seat['scope'])
    f.check('cli.session-rotate', code == 0 and f.home.active(seat['scope']) != seat['host'], exit=code, out=out, err=err)


def participant(f):
    """A desktop host that registers on a node gives its scope that home (T-17597)."""
    scope = f'agent:{AGENT}:project:{PROJECT}:task:desktop'
    ask = {'registrationMode': 'direct', 'requestedSessionRef': scope, 'hostIncarnationId': 'desktop'}
    status, out = f.away.http('POST', '/v1/participants/register', ask)
    ledger = [r['home_node_id'] for r in f.away.rows('SELECT home_node_id FROM placement_ledger WHERE scope_ref=?', (scope,))]
    f.check('participant.registering-claims-its-home', status == 200 and ledger == ['away'], status=status, answer=out, ledger=ledger)
    status, out = f.home.http('POST', '/v1/participants/register', {**ask, 'hostIncarnationId': 'other'})
    f.check('participant.refused-on-another-node', status == 409 and error(out) == 'foreign_scope'
            and detail(out) == {'homeNodeId': 'away'}, status=status, answer=out)


def failures(f, ask, ops):
    """An old home, an unreachable one, and one whose answer is lost."""
    f.lost.capabilities = {'seatOps': ops}
    seats = {}
    for node in ('old', 'down', 'lost'):
        scope = f'agent:{AGENT}:project:{PROJECT}:task:on-{node}'
        f.bind(node, scope)
        seats[node] = {'scope': scope, 'ref': scope + '/lane:main', 'host': 'hsid-x', 'rt': 'rt-x'}
    for op in ops:
        evidence = 'not_written' if op in ('literal-input', 'steer') else None
        status, out = ask(op, seats['old'])
        f.check(f'old-home.upgrade-required.{op}', status == 409 and error(out) == 'peer_upgrade_required' and detail(out)['homeNodeId'] == 'old'
                and detail(out).get('deliveryEvidence') == evidence, status=status, answer=out)
        status, out = ask(op, seats['down'])
        f.check(f'down-home.refused-naming-it.{op}', status == 503 and error(out) == 'runtime_unavailable' and detail(out)['homeNodeId'] == 'down'
                and detail(out).get('deliveryEvidence') == evidence, status=status, answer=out)
        status, out = ask(op, seats['lost'])
        code = 'runtime_unavailable' if op in READS else 'steer_outcome_unknown' if op == 'steer' else 'home_outcome_unknown'
        f.check(f'lost-answer.{op}', status == 503 and error(out) == code and detail(out)['homeNodeId'] == 'lost' and 'deliveryEvidence' not in detail(out)
                and (op in READS or 'read the seat' in out['error']['message']), status=status, answer=out)
    f.check('old-home.never-asked', f.old.asked == [], asked=f.old.asked)
    f.check('lost-answer.asked-once-each', f.lost.asked == ['POST /v1/federation/seat-op HTTP/1.1'] * len(ops), asked=f.lost.asked)


def old_home(f, ask):
    """Every operation against a real home from before T-17513."""
    seat = f.home.seat('codex-old')
    before = f.home.facts(seat)
    for op in CASES:
        status, out = ask(op, seat)
        f.check(f'old-home.upgrade-required.{op}', status == 409 and error(out) == 'peer_upgrade_required', status=status, answer=out)
    scope = 'scopeRef=' + quote(seat['scope'])
    for path in ('/v1/runtimes?', '/v1/seat-handoffs?', '/v1/seat-handoffs/get?id=H-1&'):
        status, out = f.away.http('GET', path + scope)
        f.check(f'old-home.upgrade-required.read {path}', status == 409 and error(out) == 'peer_upgrade_required', status=status, answer=out)
    f.check('old-home.nothing-changed', f.home.facts(seat) == before)


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--artifacts', type=Path, required=True)
    p.add_argument('--old-home', type=Path)
    args = p.parse_args()
    args.artifacts.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix='2n-', dir='/tmp'))
    f = Fleet(root, args.artifacts.resolve(), args.binary, args.old_home or args.binary)

    def ask(op, seat, headers=None, **extra):
        method, path, body = request(op, seat, **extra)
        return f.away.http(method, path, body, headers=headers)

    def peer_op(op, seat, caller, /, **envelope):
        method, path, body = request(op, seat)
        body = body or {'runtimeId': seat['rt'], 'scopeRef': seat['scope']}
        value = {'originNode': 'away', 'op': op, 'scopeRef': seat['scope'], 'caller': caller, 'request': body, **envelope}
        return f.call_peer('POST', '/v1/federation/seat-op', value)
    f.peer_op = peer_op
    done = False
    try:
        f.home.up('1')
        f.away.up('1')
        if args.old_home:
            old_home(f, ask)
        else:
            status, health = f.call_peer('GET', '/v1/federation/health')
            ops = health['capabilities']['seatOps']
            f.check('table.every-operation-has-a-case', sorted(ops) == sorted(CASES), served=ops, cases=sorted(CASES))
            f.screen = f.home.seat('pty-screen')
            for op in ops:
                if op in CASES:
                    CASES[op](f, ask)
            reads(f)
            cli(f)
            f.check('away.has-no-trace-of-the-seats', f.away.rows('SELECT 1 FROM runtimes') == [] and f.away.rows('SELECT 1 FROM sessions') == [])
            participant(f)
            callers(f, ask)
            limits(f, ask)
            failures(f, ask, ops)
        done = True
    finally:
        for node in (f.away, f.home):
            node.close()
        ok = done and all(c['pass'] for c in f.checks)
        (args.artifacts / 'summary.json').write_text(json.dumps({'pass': ok, 'checks': f.checks}, indent=1, default=str) + '\n')
        shutil.rmtree(root, ignore_errors=True)
    print(json.dumps({'pass': ok, 'checks': len(f.checks), 'failed': [c['check'] for c in f.checks if not c['pass']]}))
    return 0 if ok else 1


if __name__ == '__main__':
    sys.exit(main())
