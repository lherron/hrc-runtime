#!/usr/bin/env python3
"""Retire only disposable scopes on a private native store and registry.

Failure modes: retiring foreign/live scope; releasing registry before fencing;
losing continuation fences; duplicate retry changing reason/timestamps; registry
conflict reported as success. Store and registry must agree after each request.
"""
import json
from datetime import datetime
from pathlib import Path
import sqlite3
from n4_federation import LEDGER_ACTIVE,TAILNET,free_port
from routes import main

SCOPE=None
REGISTRY=None


def prepare(release, dbpath, scope, host, env):
    global SCOPE,REGISTRY
    SCOPE=scope
    REGISTRY=dbpath.parent.parent/'federation/binding-registry.sqlite'
    config=Path(env['HRC_PEER_CONFIG_FILE'])
    config.write_text(json.dumps({'nodeId':'operator-test','peers':{},'registry':{'bind':f'http://{TAILNET}:{free_port()}'},'gate':{'mode':'off','registryHost':'operator-test'}}))
    config.chmod(0o600)
    at='2026-10-01T00:00:00.000Z'
    with sqlite3.connect(dbpath) as db:
        for s,h in [(scope,'operator-test'),(scope+'-conflict','operator-test'),(scope+'-foreign','other'),(scope+'-live','operator-test'),(scope+'-fence-error','operator-test')]:
            db.execute(LEDGER_ACTIVE,(s,h,at,at))
        session=db.execute('SELECT lane_ref,generation,created_at,updated_at FROM sessions WHERE host_session_id=?',(host,)).fetchone()
        # A live externally owned (participant) runtime on the -live scope: the
        # columns hrc_store's runtime insert writes for a broker runtime.
        db.execute('INSERT INTO runtimes(runtime_id,host_session_id,scope_ref,lane_ref,generation,transport,status,supports_inflight_input,controller_kind,runtime_state_json,created_at,updated_at) '
                   "VALUES('retirement-live',?,?,?,?,'headless','ready',0,'harness-broker',?,?,?)",
                   (host,scope+'-live',session[0],session[1],json.dumps({'lifecycleOwner':'external'}),session[2],session[3]))
    with sqlite3.connect(dbpath) as db:
        db.row_factory=sqlite3.Row
        row=dict(db.execute('SELECT * FROM sessions WHERE host_session_id=?',(host,)).fetchone())
        row.update(host_session_id='hsid-retire-fault',scope_ref=scope+'-fence-error')
        db.execute('INSERT INTO sessions('+','.join(row)+') VALUES('+','.join('?' for _ in row)+')',list(row.values()))
        row=dict(db.execute("SELECT * FROM continuities WHERE scope_ref=? AND lane_ref='main'",(scope,)).fetchone())
        row.update(scope_ref=scope+'-fence-error',active_host_session_id='hsid-retire-fault',task_id=row['task_id']+'-fence-error')
        db.execute('INSERT INTO continuities('+','.join(row)+') VALUES('+','.join('?' for _ in row)+')',list(row.values()))
        db.execute("CREATE TRIGGER fail_fence BEFORE UPDATE OF continuation_reuse_disabled ON sessions WHEN NEW.host_session_id='hsid-retire-fault' BEGIN SELECT RAISE(ABORT,'injected fencer failure'); END")



def settle(dbpath,name):
    if name is not None:return
    # Boot reconciliation detaches the brokerless fixture runtime; make it live
    # again now that the daemon is up.
    with sqlite3.connect(dbpath) as db:
        db.execute("UPDATE runtimes SET status='ready' WHERE runtime_id='retirement-live'")
    with sqlite3.connect(REGISTRY) as db:
        db.execute('DELETE FROM binding_registry')
        db.execute('DELETE FROM binding_retirement_audit')
        for scope,home in [(SCOPE,'operator-test'),(SCOPE+'-conflict','other'),(SCOPE+'-fence-error','operator-test')]:
            db.execute('INSERT INTO binding_registry(scope_ref,home_node_id,created_at,updated_at) VALUES(?,?,?,?)',(scope,home,'2026-10-01T00:00:00.000Z','2026-10-01T00:00:00.000Z'))


def cases(scope,host):
    retire=[(name,'POST','/v1/federation/retire',{'scopeRef':s,'reason':reason}) for name,s,reason in [
        ('unknown',scope+'-unknown','test'),('foreign',scope+'-foreign','test'),('live',scope+'-live','test'),
        ('retire',scope,' first reason '),('retry',scope,'different reason'),('registry-conflict',scope+'-conflict','conflict'),('fencer-failure',scope+'-fence-error','fault'),
    ]]
    # The kernel drops a retired seat by re-reading it here and getting 404;
    # mail delivery reads the target by session ref and must get 404 too.
    return retire[:5]+[('get-after-retire','GET',f'/v1/sessions/get?scopeRef={scope}&laneRef=main&localOnly=true',None),
                       ('target-after-retire','GET',f'/v1/targets/by-session-ref?sessionRef={scope}/lane:main',None)]+retire[5:]


def observe(dbpath):
    with sqlite3.connect(dbpath) as db:
        ledger=list(db.execute('SELECT scope_ref,state,retirement_reason FROM placement_ledger ORDER BY scope_ref'))
        continuities=list(db.execute('SELECT scope_ref,lane_ref FROM continuities ORDER BY scope_ref,lane_ref'))
        sessions=list(db.execute('SELECT host_session_id,continuation_reuse_disabled FROM sessions ORDER BY host_session_id'))
        statuses=list(db.execute('SELECT scope_ref,status FROM sessions ORDER BY scope_ref,host_session_id'))
        retired=list(db.execute("SELECT scope_ref,host_session_id FROM hrc_events WHERE event_kind='session.retired' ORDER BY hrc_seq"))
    with sqlite3.connect(REGISTRY) as db:
        registry=list(db.execute('SELECT scope_ref,home_node_id FROM binding_registry ORDER BY scope_ref'))
    return {'ledger':ledger,'continuities':continuities,'sessions':sessions,'statuses':statuses,'retired':retired,'registry':registry}


def compare(results):
    by_case={r['case']:r for r in results['native']}
    for case in ('retire','registry-conflict'):
        row=by_case[case]
        stamp=row['response']['body']['ledger']['record']['updatedAt']
        assert row['before']-.001 <= datetime.fromisoformat(stamp.replace('Z','+00:00')).timestamp() <= row['after']+.001
    # A duplicate retry changes neither reason nor timestamps.
    assert by_case['retire']['response']['body']['ledger']==by_case['retry']['response']['body']['ledger']
    rows={r['case']:r for r in results['native']}
    for case in ('unknown','foreign'):
        body=rows[case]['response']['body']
        assert (body['ok'],body['outcome'],body['state'])==(False,'refused','unchanged'),(case,body)
    assert [r[1] for r in rows['foreign']['ledger'] if r[0]==SCOPE+'-foreign']==['active']
    assert [r[1:] for r in rows['retry']['ledger'] if r[0]==SCOPE]==[('retired','first reason')]
    assert rows['retire']['response']['body']['outcome']=='retired'
    assert rows['retry']['response']['body']['outcome']=='idempotent'
    assert rows['registry-conflict']['response']['body']['state']=='fenced-registry-pending'
    assert rows['fencer-failure']['response']['status']==500
    assert [r[1] for r in rows['fencer-failure']['ledger'] if r[0]==SCOPE+'-fence-error']==['retired']
    assert [r[1] for r in rows['fencer-failure']['registry'] if r[0]==SCOPE+'-fence-error']==['operator-test']
    assert rows['live']['response']['body']['outcome']=='live-runtime-present'
    assert len(rows['retire']['continuities'])==len(rows['unknown']['continuities'])-2
    assert sum(x[1] for x in rows['retire']['sessions'])==2
    # The old home archives the retired scope's sessions and says so on its own
    # stream, once: the kernel drops the seat from that event (T-13505).
    assert [s for sc,s in rows['retire']['statuses'] if sc==SCOPE] and all(s=='archived' for sc,s in rows['retire']['statuses'] if sc==SCOPE)
    assert [sc for sc,_ in rows['retire']['retired']].count(SCOPE)==len([1 for sc,_ in rows['retire']['statuses'] if sc==SCOPE])
    assert rows['retry']['retired']==rows['retire']['retired']
    assert rows['get-after-retire']['response']['status']==404,rows['get-after-retire']['response']
    assert rows['target-after-retire']['response']['status']==404,rows['target-after-retire']['response']
    assert rows['target-after-retire']['response']['body']['error']['code']=='unknown_session',rows['target-after-retire']['response']
    # A fencer failure rolls the archive back with the fence.
    assert [s for sc,s in rows['fencer-failure']['statuses'] if sc==SCOPE+'-fence-error']==['active']
    assert SCOPE+'-fence-error' not in [sc for sc,_ in rows['fencer-failure']['retired']]


if __name__=='__main__':main(prepare=prepare,case_factory=cases,settle=settle,observe=observe,compare=compare,suite='retirement-parity',owners=('native',))
