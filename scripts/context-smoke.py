"""Local HTTP acceptance tests for conversational memory. No bot or LLM required."""
import argparse
import json
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from http.client import HTTPConnection
from pathlib import Path


def person(sender='7', room='group:42', **changes):
    scope = dict(adapter='demo:bot-1', conversation=room, persona='daily', sender=sender)
    scope.update(changes)
    return dict(scope=scope, actor=dict(provider='demo', account=sender))


def channel(*args, **changes):
    return dict(scope=person(*args, **changes)['scope'], channel=True)


@contextmanager
def server(binary, folder, tokens, **features):
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        bind = '127.0.0.1:' + str(sock.getsockname()[1])
    cfg = folder / 'context.json'
    cfg.write_text(json.dumps(dict(db='context.db', namespace='demo', transport='http',
                                   settings=dict(features=features),
                                   http=dict(bind=bind, adapter_tokens=tokens))))
    p = subprocess.Popen([binary, '--config', cfg], cwd=folder)

    def api(path, who, expected=200, token=0, **params):
        headers = {'Content-Type': 'application/json'}
        if token is not None:
            headers['Authorization'] = 'Bearer ' + tokens[token]['token']
        with closing(HTTPConnection(bind, timeout=5)) as conn:
            conn.request('POST', '/engram/' + path, json.dumps({**who, **params}), headers)
            res = conn.getresponse()
            raw = res.read()
            statuses = expected if isinstance(expected, tuple) else (expected,)
            assert res.status in statuses, (path, res.status, expected, raw[:300])
            return json.loads(raw) if raw else None

    try:
        for _ in range(100):
            try:
                with closing(HTTPConnection(bind, timeout=2)) as conn:
                    conn.request('GET', '/health')
                    assert conn.getresponse().status == 200
                    break
            except OSError:
                assert p.poll() is None, p.returncode
                time.sleep(.05)
        else:
            raise TimeoutError('Engram startup')
        yield api
    finally:
        p.terminate()
        p.wait(timeout=10)


def archive(api, who, batch, text):
    messages = [dict(id='m', role='user', content=text, occurred_at=1700000000),
                dict(id='reply', role='assistant', content='只属于机器人')]
    saved = api('remember', who, batch_id=batch, summary='相同的摘要', messages=messages)
    result = api('source/resolve', who, batch_id=batch, message_id='m')
    assert result['occurred_at'] == 1700000000 and 'content' not in result
    assert result['evidence']['memory_id'] == saved['id']
    return result['evidence']


def personal(api):
    who = person()
    first = archive(api, who, 'a', '在准备考试')
    e = archive(api, who, 'b', '下周考完试想聊聊')
    assert e['memory_id'] == first['memory_id'] and e['source_seq'] != first['source_seq']
    for other in [person('8'), person(room='private:42'), person(persona='other'),
                  person(adapter='demo:bot-2'), channel()]:
        api('source/resolve', other, 404, batch_id='b', message_id='m')
    api('source/resolve', who, 404, token=1, batch_id='b', message_id='m')
    api('source/resolve', who, 404, batch_id='b', message_id='reply')
    api('source/resolve', who, 400, channel=True, batch_id='b', message_id='m')
    api('source/resolve', who, 422, batch_id='b', message_id='m', owner='anything')
    print('PASS exact batch evidence, client, sender, channel, persona, bot and role isolation')

    api('relationship/upsert', who, expected_revision=0, familiarity=10, affinity=99, trust=50,
        recent_mood=-20, interaction_count=1, last_interaction_at=1700000000)
    event = dict(expected_revision=1, affinity_delta=3, trust_delta=-1, evidence=e)
    api('relationship/event', who, 422, **dict(event, trust_delta=60))
    api('relationship/event', who, 404, **dict(event, evidence=dict(e, revision=e['revision'] + 1)))
    api('relationship/event', who, 409, **dict(event, expected_revision=0))
    with ThreadPoolExecutor(6) as pool:
        replies = list(pool.map(lambda _: api('relationship/event', who, **event), range(6)))
    assert sum(x['applied'] for x in replies) == 1
    assert all(x['relationship']['trust'] == 49 and x['relationship']['affinity'] == 100
               and x['relationship']['interaction_count'] == 1 for x in replies)
    api('relationship/event', who, 409, **dict(event, affinity_delta=2))
    trend = api('relationship/trend', who, days=7)
    assert trend['samples'] == 2 and trend['daily'][-1]['mean']['recent_mood'] == -20
    assert api('relationship/trend', who, token=1)['samples'] == 0
    print('PASS one adjustment for six concurrent requests, bounded scores and daily trend')

    episode = dict(episode_id='exam', title='考试', participants=['7'], topics=['学习'],
                   started_at=1700000000, process='准备中', summary='考试之后再聊', status='planned',
                   memory_ids=[e['memory_id']], evidence=[e], expected_version=0)
    api('episodes/upsert', who, **episode)
    now = int(time.time())
    task = dict(episode_id='exam', episode_version=1, expected_revision=0, due_at=now-10, expires_at=now+300)
    topic = dict(episode_id='exam', expected_revision=1)
    old = dict(intent='proactive', relevant=True, busy=False, topic=topic)
    api('conversation/check', who, 404, **old)
    api('conversation/claim', who, 404, **old)
    api('followups/claim', who, 422, **old)
    defaults = api('conversation/get', who)
    assert defaults == dict(revision=0, allow_interjections=False, allow_proactive=False,
                            quiet_until=0, cooldown_seconds=3600)
    api('followups/upsert', who, 422, **dict(task, expires_at=now-1))
    api('followups/upsert', who, **task, proactive=True)
    due = api('followups/due', who)['items']
    assert due[0]['title'] == '考试' and due[0]['schedule']['proactive'] is True
    assert not api('followups/due', who, token=1)['items']
    assert not api('followups/due', person('8'))['items']
    api('followups/claim', who, 401, token=None, **topic)
    api('followups/claim', person(shared=True), 403, **topic)
    api('followups/claim', person(bot='g:shared'), 403, **topic)
    api('followups/claim', who, 404, token=1, **topic)
    api('followups/claim', person('8'), 404, **topic)
    api('followups/claim', channel(), 400, **topic)
    api('followups/claim', dict(who, actor=person('8')['actor']), 400, **topic)
    api('followups/claim', who, 422, **topic, busy=True)
    policy = dict(allow_interjections=True, allow_proactive=True, quiet_until=now+300, cooldown_seconds=90)
    api('conversation/upsert', who, **policy, expected_revision=0)
    api('conversation/upsert', who, 409, **policy, expected_revision=0)
    api('conversation/upsert', who, **dict(policy, allow_proactive=False), expected_revision=1)
    assert api('conversation/get', who) == dict(policy, allow_proactive=False, revision=2)
    assert api('conversation/get', who, token=1) == defaults
    assert api('conversation/get', person('8')) == defaults
    assert api('followups/due', who)['items'] == due
    api('followups/cancel', who, **topic)
    api('followups/claim', who, 422, episode_id='exam', expected_revision=2)
    assert not api('followups/due', who)['items']
    api('followups/upsert', who, **dict(task, expected_revision=2, due_at=now+120))
    assert not api('followups/due', who)['items']
    api('followups/claim', who, 422, episode_id='exam', expected_revision=3)
    api('followups/upsert', who, **dict(task, expected_revision=3))
    api('episodes/upsert', who, **dict(episode, expected_version=1, status='completed'))
    assert api('followups/due', who, episode_id='exam')['status'] == 'invalidated'
    api('followups/claim', who, 404, episode_id='exam', expected_revision=4)
    api('followups/upsert', who, 404, **dict(task, expected_revision=4, episode_version=2))
    print('PASS retired decisions, independent preferences, claim ownership, cancellation, window and episode version')

    api('episodes/upsert', who, **dict(episode, expected_version=2))
    api('followups/claim', who, 404, episode_id='exam', expected_revision=4)
    api('followups/upsert', who, **dict(task, episode_version=3, expected_revision=4, proactive=True))
    topic['expected_revision'] = 5
    with ThreadPoolExecutor(8) as pool:
        claims = list(pool.map(lambda _: api('followups/claim', who, (200, 409), **topic), range(8)))
    assert claims.count(dict(status='claimed', revision=6, title='考试')) == 1
    assert claims.count(dict(error='version_conflict')) == 7
    api('followups/claim', who, 422, episode_id='exam', expected_revision=6)
    assert not api('followups/due', who)['items']
    api('followups/upsert', who, **dict(task, episode_version=3, expected_revision=6))
    api('forget_batch', who, batch_id='b')
    assert not api('followups/due', who)['items']
    api('followups/claim', who, 404, episode_id='exam', expected_revision=7)
    api('relationship/event', who, 404, **event)
    assert api('source/resolve', who, batch_id='a', message_id='m')['evidence'] == first
    print('PASS single-use claim under contention despite quiet preference, withdrawal with surviving summary')
    return first


def shared(api, private):
    room = channel()
    e = archive(api, room, 'c', '今天开月球车')
    word = dict(term='月球车', meaning='大家一起调试', evidence=e, expected_revision=0)
    api('room_terms/upsert', room, 404, **dict(word, evidence=private, term='考试'))
    api('room_terms/upsert', room, 404, **dict(word, term='火星车'))
    api('room_terms/upsert', room, 404, token=1, **word)
    api('room_terms/upsert', person(), 400, **word)
    api('room_terms/upsert', room, **word)
    query = '一起开月球车吧'
    assert api('room_terms/search', channel('8'), query=query)['hits'][0]['meaning'] == word['meaning']
    for other in [channel(room='group:8'), channel(persona='other'), channel(adapter='alt')]:
        assert not api('room_terms/search', other, query=query)['hits']
    assert not api('room_terms/search', room, token=1, query=query)['hits']
    api('room_terms/upsert', room, term=word['term'], expected_revision=1, remove=True)
    assert not api('room_terms/search', room, query=query)['hits']
    api('room_terms/upsert', room, 409, **word)
    api('room_terms/upsert', room, **dict(word, expected_revision=2))
    api('forget_batch', room, batch_id='c')
    assert api('room_terms/search', room, term=word['term']) == dict(hits=[], revision=3)
    state = dict(mood='平静', interests=['天文'], topics=['探月'])
    api('persona/upsert', room, state=state, ttl_seconds=600, expected_revision=0)
    assert api('persona/get', channel('8'))['state'] == state
    for other in [person(), channel(room='group:8')]:
        assert api('persona/get', other)['state'] is None
    api('persona/upsert', room, 409, clear=True, expected_revision=0)
    api('persona/upsert', room, clear=True, expected_revision=1)
    assert api('persona/get', room)['state'] is None
    api('persona/upsert', person(), state=state, ttl_seconds=600, expected_revision=0)
    print('PASS channel quote, exact term, revocation, tombstone and persona isolation')


def run(binary):
    tokens = [dict(name=n, token=secrets.token_urlsafe(32)) for n in ('a', 'b')]
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        with server(binary, folder, tokens) as api:
            shared(api, personal(api))
            reply = dict(scope=person('bot-1')['scope'], event_id='sent', occurred_at=1700000001)
            assert api('activity/record', reply) == dict(created=True)
            assert api('activity/record', reply) == dict(created=False)
            copy = folder / 'snapshot.db'
            subprocess.run([binary, '--config', folder/'context.json', 'backup', '--output', copy],
                           cwd=folder, check=True)
            subprocess.run([binary, 'restore', '--input', copy, '--to', folder/'restored'],
                           cwd=folder, check=True)
            with closing(sqlite3.connect(folder/'restored'/'engram.sqlite3')) as restored:
                assert restored.execute('PRAGMA user_version').fetchone() == (30,)
                assert restored.execute('SELECT client,adapter,conversation,occurred_at FROM reply_activity').fetchall() == [
                    ('a', 'demo:bot-1', 'group:42', 1700000001)]
                assert restored.execute('SELECT sum(samples) FROM relationship_daily').fetchone() == (2,)
                assert restored.execute('SELECT count(*) FROM conversation_policy').fetchone() == (1,)
                assert restored.execute('SELECT count(*) FROM conversation_cooldowns').fetchone() == (0,)
                assert restored.execute('SELECT revision FROM episode_followups').fetchone() == (7,)
                batch = restored.execute('''SELECT namespace, count(*) FROM memory_batches
                                            JOIN memory_sources USING (namespace, batch_id)
                                            WHERE batch_id='a' GROUP BY namespace''').fetchall()
                assert batch == [('\0engram:["demo","demo:bot-1","group:42","daily","7"]', 2)], batch
                assert not restored.execute('PRAGMA foreign_key_check').fetchall()
            print('PASS online backup and restore of scoped messages, policy, topic and trend')
        with closing(sqlite3.connect(folder/'context.db')) as db:
            assert db.execute('PRAGMA user_version').fetchone() == (30,)
            assert not db.execute('PRAGMA foreign_key_check').fetchall()
            assert db.execute('PRAGMA integrity_check').fetchone() == ('ok',)
            assert db.execute('SELECT term,meaning FROM room_terms').fetchone() == (None, None)
            db.execute('UPDATE persona_states SET expires_at=1')
            db.execute('UPDATE episode_followups SET due_at=0, expires_at=1')
            db.execute('UPDATE memory_batches SET origin=NULL')
            db.commit()
        with server(binary, folder, tokens) as api:
            api('followups/claim', person(), 422, episode_id='exam', expected_revision=7)
        with server(binary, folder, tokens, conversation_policy=False) as api:
            api('conversation/get', person(), 403)
            api('followups/claim', person(), 403, episode_id='exam', expected_revision=7)
        with server(binary, folder, tokens, room_terms=False, followups=False,
                    relationship_events=False, relationship_trends=False) as api:
            assert api('persona/get', person()) == dict(state=None, expires_at=1, revision=1)
            assert api('conversation/get', person())['revision'] == 2
            api('room_terms/search', channel(), 403, query='测试')
            api('relationship/trend', person(), 403)
            api('followups/due', person(), 403)
            api('followups/claim', person(), 403, episode_id='exam', expected_revision=7)
            api('relationship/event', person(), 403, expected_revision=2, trust_delta=1, affinity_delta=0,
                evidence=dict(memory_id=1, revision=1, source_seq=1))
            api('remember', person(), batch_id='a', summary='重试', messages=[dict(id='m', role='user', content='重试')])
            api('source/resolve', person(), 404, batch_id='a', message_id='m')
        print('PASS integrity, restart, expiry, global controls, no attribution on legacy replay')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('binary', type=Path)
    run(parser.parse_args().binary.resolve())
