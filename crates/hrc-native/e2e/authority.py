#!/usr/bin/env python3
"""HRC refuses the callers it should, and a prune deletes only what it may.

One scratch owner, driven through its real routes. Every refusal is followed by
a readback that nothing changed. A rule whose silent break would lose history
or let the wrong caller act belongs here; other rules do not.
"""
import json
import re
import secrets
import sqlite3
from http.client import HTTPConnection
from urllib.parse import urlencode

from lifecycle_fixture import ROOT, LifecycleFixture
from foundation import UnixHTTP
from native_seat import arguments, isolated_suite
from n4_federation import local_tailnet_address, free_port
from ledger_prune import heads


SERVER = ROOT / 'crates/hrc-native/src/server'


def request(conn, path, body=None, headers=None, method=None):
    try:
        conn.request(method or ('GET' if body is None else 'POST'), '/v1/' + path,
                     None if body is None else json.dumps(body),
                     {'Content-Type': 'application/json', **(headers or {})})
        response = conn.getresponse()
        return response.status, json.loads(response.read())
    finally:
        conn.close()


def authority(f, target, primary):
    foreign = f.headers(target)
    victim = primary['runtimeId']
    host = primary['hostSessionId']
    scope = primary['sessionRef'].split('/')[0]
    tab = f.prefix + 'tab'
    f.call('/v1/participants/register', dict(registrationMode='direct', requestedSessionRef=tab,
                                            hostIncarnationId='tab'))
    release = dict(scopeRef=tab, reason='test')

    def state():
        return (f.facts(), f.call('/v1/status')['startedAt'],
                f.s.rows('SELECT runtime_id,status FROM runtimes ORDER BY runtime_id'),
                f.s.rows('SELECT host_session_id,generation,status FROM sessions ORDER BY host_session_id'),
                f.s.rows('SELECT reservation_id,state FROM participant_address_reservations'))

    before = state()
    assert before[0] and before[-1][0]['state'] == 'held'
    for headers, reason in (({}, 'credential_missing'), (foreign, 'not_authorized')):
        for path, body in [('server/lifecycle', dict(action='restart', reason='test')),
                           ('server/lifecycle', dict(action='stop', reason='test')),
                           ('participants/release', release)]:
            status, reply = request(UnixHTTP(f.s.socket), path, body, headers)
            assert status == 403 and reply['error']['code'] == 'server_lifecycle_refused', reply
            assert reply['error']['detail']['refusal'] == reason, reply
            assert state() == before, path

    status, reply = request(UnixHTTP(f.s.socket), 'runtimes/start',
                            dict(hostSessionId=host, intent=f.intent, restartStyle='fresh_pty'), foreign)
    assert status == 403 and reply['error']['detail']['refusal'] == 'not_authorized', reply
    assert state() == before
    f.broker(victim)

    fence = dict(hostSessionId=host, expectedGeneration=primary['generation'], onBehalfOf='agent:test')
    for path, body in [
        ('runtimes/retire', dict(runtimeId=victim, expectLastActivityAt='2026-01-01T00:00:00Z',
                                 trigger='test', rule='test', policyRevision='one')),
        ('seats/restart', dict(fence, when='now')),
        ('seats/force-new-session', dict(scopeRef=scope, mode='new_context', onBehalfOf='agent:test',
                                         idempotencyKey='force')),
        ('sessions/revival', dict(fence, requestId='revive', mode='recap', firstTurn='recap',
                                   transcriptRuntimeId=victim)),
    ]:
        status, reply = request(UnixHTTP(f.s.socket), path, body, f.headers(primary))
        assert status == 403 and reply['error']['code'] == 'not_authorized', (path, reply)
        assert state() == before, path
    status, reply = request(UnixHTTP(f.s.socket), 'participants/release', release, f.headers(primary))
    assert status == 200 and reply['state'] == 'released', reply


def interrupt(f, actor):
    turn = f.call('/v1/turns', dict(hostSessionId=actor['hostSessionId'], prompt='HOLD', runtimeIntent=f.intent))
    def busy():
        return f.s.rows("SELECT 1 FROM runtimes WHERE runtime_id=? AND active_run_id=? AND status='busy'",
                        (actor['runtimeId'], turn['runId']))
    f.s.wait(busy, 10, 'held turn')
    response = f.call('/v1/submissions/preempt', dict(target=actor['sessionRef'], body='other',
                      origin=dict(principalRef='agent:other', envelopeId='EN-1')))
    assert response['admission'] == 'rejected' and response['reason'] == 'authority-denied', response
    assert busy()
    def cancel(input_id):
        return f.call('/v1/interrupt', dict(runtimeId=actor['runtimeId'], inputId=input_id))
    assert cancel(actor['submissionId'])['warning'] == 'input is not in the executing turn; interrupt skipped'
    assert busy()
    cancel(turn['submissionId'])
    f.s.wait(lambda: not busy(), 10, 'interrupt')


def prune(f, live):
    dead = []
    for task in ('delete', 'held', 'anchor'):
        rid = f.actor('tabularasa', task)['runtimeId']
        f.call('/v1/terminate', dict(runtimeId=rid))
        dead.append(rid)
    selected, held, anchor = dead
    old = '2024-01-01T00:00:00.000Z'
    with sqlite3.connect(f.s.db_path) as db:
        db.execute('UPDATE runtimes SET updated_at=?', (old,))
        db.execute("""INSERT OR IGNORE INTO transcript_turns
            (invocation_id,runtime_id,seq_from,seq_to,started_at,completed_at,terminal_status,
             message_count,user_text,final_text,mid_text)
            SELECT invocation_id,runtime_id,1,2,?,?,'completed',2,'short','answer',''
            FROM broker_invocations WHERE runtime_id=?""", (old, old, selected))
        hk, bk = heads(f.s.db_path)[anchor]
        mark = dict(version=1, reconciled_at='2025-01-01T00:00:00.000Z',
                    hrc_ledger_incarnation_id=db.execute('SELECT ledger_incarnation_id FROM hrc_event_ledger_metadata').fetchone()[0],
                    anchors=dict(hrc_events=dict(key=hk, created=db.execute('SELECT ts FROM hrc_events WHERE hrc_seq=?',(hk,)).fetchone()[0]),
                                 broker_invocation_events=dict(key=bk, created=db.execute('SELECT time FROM broker_invocation_events WHERE id=?',(bk,)).fetchone()[0])))
    def history(rid):
        return [f.s.rows(f'SELECT * FROM {table} WHERE runtime_id=? ORDER BY rowid', (rid,))
                for table in ('runtimes','hrc_events','broker_invocation_events')]
    before = {rid: history(rid) for rid in dead + live}
    assert all(all(rows) for rows in before.values())
    short = f.s.rows('SELECT * FROM transcript_turns WHERE runtime_id=?', (selected,))
    assert short
    path = '/v1/runtimes/prune'
    # Every ended runtime here still holds broker evidence. Letting go of it
    # takes a reason and an ended runtime; only `selected` is let go.
    settle = dict(disposeRetainedEvidence=True, yes=True)
    status, reply = f.s.http('POST', path, dict(settle, runtimeIds=[selected]))
    assert status == 400 and reply['error']['code'] == 'disposition_reason_required', reply
    reply = f.call(path, dict(settle, runtimeIds=[live[0]], reason='test'))
    assert reply['results'][0]['status'] == 'skipped', reply
    reply = f.call(path, dict(settle, runtimeIds=[selected], reason='test'))
    assert reply['results'][0]['status'] == 'disposed', reply
    body = dict(yes=True, window='1d')
    status, reply = f.s.http('POST', path, body)
    assert status == 400 and reply['error']['code'] == 'malformed_request', reply
    assert all(history(rid) == rows for rid, rows in before.items())
    file = f.s.db_path.parent / 'prune-mark.json'
    body['markGated'] = True
    for reason, value in [('no_mark', None), ('incarnation_mismatch', dict(mark, hrc_ledger_incarnation_id='other'))]:
        if value:
            file.write_text(json.dumps(value))
        result = f.call(path, body)
        assert result['stopReason'] == reason and result['deleted'] == 0, result
        assert all(history(rid) == rows for rid, rows in before.items())
    file.write_text(json.dumps(mark))
    result = f.call(path, body)
    assert result['deletedRuntimeIds'] == [selected], result
    assert not any(history(selected))
    assert all(history(rid) == before[rid] for rid in [held, anchor] + live)
    assert f.s.rows('SELECT * FROM transcript_turns WHERE runtime_id=?', (selected,)) == short


def peers(f):
    """What another node may do, through the real listeners with a real token."""
    host, token, third = local_tailnet_address(), secrets.token_hex(24), secrets.token_hex(24)
    peer, registry = free_port(host), free_port(host)
    f.configure(dict(nodeId='scratch', gate=dict(mode='off'),
                     peers={name: dict(endpoint=f'http://{host}:{free_port(host)}', token=value)
                            for name, value in (('other', token), ('third', third))},
                     peerListener=dict(bind=f'http://{host}:{peer}'),
                     registry=dict(bind=f'http://{host}:{registry}')))
    f.ready()

    def call(port, path, body=None, auth=token, method=None):
        headers = {'Authorization': 'Bearer ' + auth} if auth else {}
        return request(HTTPConnection(host, port, timeout=10), path, body, headers, method)

    for port, path in ((peer, 'federation/health'), (registry, 'federation/registry/consult?scopeRef=agent:test')):
        for auth in (None, secrets.token_hex(24)):
            assert call(port, path, auth=auth)[0] == 401, path
    assert call(peer, 'federation/health')[0] == 200

    # A peer reads one named seat's kept turns, exactly as this node answers.
    seats = {row['scope_ref'] for row in f.s.rows('SELECT scope_ref FROM transcript_turns') if row['scope_ref']}
    kept = {}
    for seat in seats:
        path = 'transcript-turns?' + urlencode(dict(scopeRef=seat))
        kept[seat] = f.s.http('GET', '/v1/' + path)
        assert call(peer, path) == kept[seat], seat
        assert call(peer, path, auth=None)[0] == 401
    assert any(reply['turns'] for _, reply in kept.values()), kept
    assert call(peer, 'transcript-turns')[0] == 400

    # Every route of the main socket that peers are not served, and none of
    # them can be reached beside the seat operations table. A new arm in
    # the peer listener's `match` fails here until ROUTE_KEYS names it too.
    main = set(re.findall(r'row\("([A-Z]+)", "/v1/([^"]+)"', (SERVER / 'placement/federation/seat_ops.rs').read_text()))
    listener = (SERVER / 'placement/federation/peer_listener.rs').read_text()
    served = set(re.findall(r'"([A-Z]+) /v1/([^"]+)"', listener.split('ROUTE_KEYS', 1)[1].split('];', 1)[0]))
    refused = main - served
    assert ('POST', 'terminate') in refused and len(refused) > 50, len(refused)
    for method, path in sorted(refused):
        status, reply = call(peer, path, {}, method=method)
        assert status == 404, (method, path, status, reply)

    # A node writes bindings only for itself, and never moves another's.
    scope = f.prefix + 'bound'
    retired = '2026-01-01T00:00:00.000Z'

    def write(path, auth=token, **body):
        return call(registry, 'federation/registry/' + path, dict(scopeRef=scope, **body), auth)

    def bound():
        status, reply = call(registry, 'federation/registry/consult?scopeRef=' + scope)
        return status, reply.get('binding')

    status, reply = write('establish', homeNodeId='third')
    assert status == 403 and reply['error'] == 'authenticated_node_mismatch', reply
    assert bound()[0] == 404
    assert write('establish', third, homeNodeId='third')[0] == 200
    before = bound()
    assert before[1]['homeNodeId'] == 'third'
    status, reply = write('delete', expectedHomeNodeId='third', retiredAt=retired)
    assert status == 403 and reply['error'] == 'authenticated_node_mismatch', reply
    assert bound() == before
    write('establish', homeNodeId='other')
    assert bound() == before, 'a second home took an existing binding'
    status, reply = write('delete', expectedHomeNodeId='other', retiredAt=retired)
    assert status == 409 and reply['outcome'] == 'conflict', reply
    assert bound() == before


@isolated_suite
def main():
    with LifecycleFixture(arguments().parse_args()) as f:
        actor = f.actor('tabularasa')
        primary = f.actor('mable')
        authority(f, actor, primary)
        interrupt(f, actor)
        prune(f, [actor['runtimeId'], primary['runtimeId']])
        peers(f)


if __name__ == '__main__':
    main()
