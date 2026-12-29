"""Exercise vector concurrency and archive permissions against a disposable HTTP server."""
import argparse
import json
import secrets
import socket
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


MEMORIES = '/api/v1/memories'
SEARCH = MEMORIES + '/search'
RECALL = '/engram/recall'
SCOPE = dict(adapter='demo', conversation='private:one', persona='demo', sender='one')

# Orthogonal vectors let a query match a document with no shared words.
GROUPS = [('compass', 'magnet', 'direction'), ('coffee', 'latte'), ('tea', 'oolong'),
          ('archiveprobe', 'nebula'), ('bicycle', 'pedal')]


def embedding(text):
    first = text.split()[0]
    return [int(first in group) for group in GROUPS] + [int(not any(first in g for g in GROUPS))]


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if self.path == '/v1/embeddings':
            texts = body['input']
            result = dict(data=[dict(index=i, embedding=embedding(t)) for i, t in enumerate(texts)])
        elif self.path == '/v1/chat/completions':
            texts = [body['messages'][-1]['content']]
            result = dict(choices=[dict(message=dict(content='[1,0]'))])
        else:
            self.send_error(404)
            return
        with self.server.lock:
            self.server.calls.extend((body['model'], text) for text in texts)
            gate = self.server.gate
        if gate and any(gate[0] in text for text in texts):
            gate[1].set()
            if not gate[2].wait(15):
                self.send_error(504)
                return
        if 'broken' in texts:
            self.send_error(503)
            return
        raw = json.dumps(result).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


class Fixture:
    def __init__(self, bind, model):
        self.bind = bind
        self.model = model
        self.admin = {'Origin': 'http://' + bind}
        self.token = secrets.token_urlsafe(32)
        self.adapter = secrets.token_urlsafe(32)

    def request(self, path, data=None, *, method=None, expected=200, sent=None):
        headers = self.admin
        if path.startswith(('/engram/', '/astrbot/')):
            headers = {'Authorization': 'Bearer ' + self.adapter}
        elif path.startswith(MEMORIES):
            headers = {'Authorization': 'Bearer ' + self.token}
        with closing(HTTPConnection(self.bind, timeout=20 if sent else 4)) as conn:
            conn.request(method or ('GET' if data is None else 'POST'), path,
                         json.dumps(data) if data is not None else None,
                         {**headers, 'Content-Type': 'application/json'})
            if sent:
                sent.wait(timeout=5)
            response = conn.getresponse()
            raw = response.read()
            assert response.status == expected, (path, response.status, raw[:500])
            if path == '/login':
                self.admin['Cookie'] = response.getheader('Set-Cookie').split(';')[0]
            if raw and path != '/health' and expected == 200:
                return json.loads(raw)

    @contextmanager
    def blocked(self, marker, path, data, *, count=1, expected=200):
        """Hold the provider until all clients sent their requests and the checks finished."""
        started, release = threading.Event(), threading.Event()
        sent = threading.Barrier(count + 1)
        with ThreadPoolExecutor(max_workers=count) as pool:
            with self.model.lock:
                self.model.gate = (marker, started, release)
            try:
                jobs = [pool.submit(self.request, path, data, expected=expected, sent=sent)
                        for _ in range(count)]
                sent.wait(timeout=5)
                assert started.wait(5), ('provider not called', marker, self.model.calls)
                yield jobs
            finally:
                with self.model.lock:
                    self.model.gate = None
                release.set()
            for job in jobs:
                job.result(timeout=5)

    def search(self, query, mode='semantic'):
        return self.request(SEARCH, dict(query=query, mode=mode))

    def write(self, content, **fields):
        record = self.request(MEMORIES, dict(content=content, **fields))
        assert record['vector_embedded'] is True and not record.get('vector_error'), record
        return record['id']


def ids(result):
    return {hit['memory']['id'] for hit in result['hits']}


def check_queries(api):
    docs = {api.write('compass red'), api.write('compass blue')}
    for query, mode, marker, count in [('magnet', 'semantic', 'magnet', 4),
                                       ('direction', 'deep', 'Query: direction', 1)]:
        with api.blocked(marker, SEARCH, dict(query=query, mode=mode), count=count) as jobs:
            assert ids(api.search('compass', 'fast')) == docs
            written = api.write('parallel ' + mode)
            assert written in ids(api.search('parallel', 'fast'))
            assert not any(job.done() for job in jobs), 'search finished before provider release'
        for job in jobs:
            result = job.result()
            assert ids(result) == docs and result['vector_used'], result
            assert result['reranked'] == (mode == 'deep'), result
        calls = api.model.calls
        assert calls.count(('embed', query)) == 1, calls
        assert ('embed', 'compass') not in calls and ('embed', 'parallel') not in calls, calls
    print('PASS concurrent query coalescing, fast search and writes during embedding and rerank')


def check_writes(api, db):
    failed = api.request(MEMORIES, dict(content='broken'))
    assert failed['vector_embedded'] is False and failed['vector_error'], failed
    assert ids(api.search('broken', 'fast')) == {failed['id']}
    with api.blocked('coffee', MEMORIES, dict(content='coffee')) as (old,):
        hit, = api.search('coffee', 'fast')['hits']
        before = hit['memory']
        assert before['content'] == 'coffee', before
        path = f"{MEMORIES}/{before['id']}"
        new = api.request(path, dict(content='tea', expected_revision=before['revision']), method='PATCH')
        assert new['vector_embedded'] and new['revision'] == before['revision'] + 1, new
        assert not old.done(), 'default write returned before embedding finished'
    assert old.result()['id'] == new['id']
    assert api.request(path)['content'] == 'tea'
    # Inspect the stored float32 payload as well, in case a cache masks a stale write.
    with closing(sqlite3.connect(db.as_uri() + '?mode=ro', uri=True)) as connection:
        row = connection.execute('SELECT vector FROM memory_vectors WHERE memory_id=? AND model=?',
                                 (new['id'], 'embed')).fetchone()
        vector = embedding('tea')
        assert row == (struct.pack(f'<{len(vector)}f', *vector),), row
    assert not ids(api.search('latte')) and ids(api.search('oolong')) == {new['id']}
    print('PASS synchronous write status, visible pending text and stale revision protection')

    config = api.request('/api/config')
    config['settings']['vector']['async_write'] = True
    api.request('/api/config', config, method='PUT')
    with api.blocked('bicycle', MEMORIES, dict(content='bicycle')) as (pending,):
        receipt = pending.result(timeout=4)
        assert receipt['vector_pending'] is True and not receipt.get('vector_embedded'), receipt
        assert ids(api.search('bicycle', 'fast')) == {receipt['id']}
    deadline = time.monotonic() + 5
    while ids(api.search('pedal')) != {receipt['id']}:
        assert time.monotonic() < deadline, 'asynchronous embedding never became searchable'
        time.sleep(.05)
    print('PASS asynchronous write returns early and becomes searchable by vector')


def check_history(api):
    def archive(name, **fields):
        return api.write('archiveprobe ' + name, key='livingmemory/Archive[*]/' + name,
                         expected_revision=0, **fields)

    fact = archive('fact', kind='fact', mem_type='preference')
    message = archive('message', kind='message')
    past = archive('past', kind='summary', valid_from='2010-01-01', valid_until='2011-01-01')
    hidden = api.write('archiveprobe hidden', key='livingmemory/Archive*/other', expected_revision=0)
    api.write('archiveprobe private', key='ordinary/private', expected_revision=0)
    allowed = {fact, message}
    config = api.request('/api/config')
    grant, = config['http']['adapter_tokens']

    def configure(**changes):
        grant.update(changes)
        api.request('/api/config', config, method='PUT')

    def recall(query, **options):
        return api.request(RECALL, dict(scope=SCOPE, query=query, **options))

    calls = api.model.calls
    start = len(calls)
    assert ids(recall('archiveprobe', mode='deep')) == allowed
    assert not ids(recall('nebula denied', mode='semantic'))
    configure(history_semantic=True)
    assert not ids(recall('nebula implicit'))
    assert not ids(recall('nebula fast', mode='fast'))
    assert not calls[start:], calls[start:]
    for mode in ('semantic', 'deep'):
        query = 'nebula ' + mode
        result = recall(query, mode=mode)
        assert ids(result) == allowed and result['vector_used'] and not result['reranked'], result
        assert calls[start:] == [('embed', query)], calls[start:]
        start = len(calls)
    assert ids(recall('nebula kind', mode='semantic', kinds=['message'])) == {message}
    assert ids(recall('nebula type', mode='semantic', mem_type='preference')) == {fact}
    assert ids(recall('nebula date', mode='semantic', kinds=['summary'], as_of='2010-05-01')) == {past}
    assert not ids(recall('nebula strict', mode='semantic', strict=True))
    api.request('/engram/get', dict(scope=SCOPE, id=hidden), expected=404)
    configure(linked_history_only=True)
    assert not ids(recall('nebula unlinked', mode='semantic'))
    configure(linked_history_only=False)

    query = 'nebula revoked'
    with api.blocked(query, RECALL, dict(scope=SCOPE, query=query, mode='deep'), expected=403) as (job,):
        configure(history_sources=['Archive*'])
        assert not job.done(), 'request completed before the blocked embedding returned'
    assert ids(recall(query, mode='semantic')) == {hidden}
    api.request('/engram/get', dict(scope=SCOPE, id=fact), expected=404)
    assert all(model == 'embed' and text.startswith('nebula ') for model, text in calls[start:]), calls[start:]
    configure(history_semantic=False)
    start = len(calls)
    assert not ids(recall('nebula disabled', mode='deep'))
    assert not calls[start:], calls[start:]
    configure(history_sources=[])
    assert not ids(recall('archiveprobe', mode='semantic'))
    api.request('/engram/get', dict(scope=SCOPE, id=hidden), expected=404)
    print('PASS explicit archive opt-in, query-only disclosure, filters and in-flight revocation')


def check_account_revocation(api):
    path = '/api/admin/accounts'
    original = api.request(path)
    bots = ['demo:one', 'demo:two']
    shared = dict(enabled=True, groups=[dict(name='shared', members=bots, share_across_chats=False)])
    source, peer = (dict(SCOPE, bot=bot) for bot in bots)
    api.request(path, shared, method='PUT')
    saved = api.request('/engram/memorize', dict(scope=source, content='compass shared'))
    for endpoint in [RECALL, '/engram/search', '/astrbot/recall', '/astrbot/search']:
        api.request(path, shared, method='PUT')
        query = dict(scope=peer, query='magnet shared', mode='semantic')
        if endpoint.endswith('/recall'):
            query['kinds'] = ['fact']

        def results():
            reply = api.request(endpoint, query)
            return ids(reply) if endpoint.endswith('/recall') else {hit['memory_id'] for hit in reply['ranked']}

        assert results() == {saved['id']}
        with api.blocked(query['query'], endpoint, query, expected=403):
            api.request(path, original, method='PUT')
        assert not results()
    print('PASS account sharing revocation during recall and joint search')


def check(binary):
    with tempfile.TemporaryDirectory() as folder, ThreadingHTTPServer(('127.0.0.1', 0), Model) as model:
        model.calls, model.gate, model.lock = [], None, threading.Lock()
        url = f'http://127.0.0.1:{model.server_port}/v1'
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            bind = f'127.0.0.1:{sock.getsockname()[1]}'
        api = Fixture(bind, model)
        login = dict(username='tester', password=secrets.token_urlsafe(32))
        adapter = dict(name='testbot', token=api.adapter, history_sources=['Archive[*]'])
        http = dict(bind=bind, mcp_token=api.token, admin_login=login, adapter_tokens=[adapter])
        vector = dict(enabled=True, model='embed', dimensions=len(GROUPS) + 1, base_url=url)
        rerank = dict(enabled=True, model='rerank', base_url=url)
        config = Path(folder) / 'test.json'
        config.write_text(json.dumps(dict(db='test.db', namespace='demo', transport='http', http=http,
                                          settings=dict(vector=vector, rerank=rerank))), encoding='utf-8')
        process = subprocess.Popen([binary, '--config', config], cwd=folder)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        try:
            deadline = time.monotonic() + 10
            while True:
                try:
                    api.request('/health')
                    break
                except OSError:
                    if process.poll() is not None or time.monotonic() >= deadline:
                        raise
                    time.sleep(.05)
            api.request('/login', login, expected=204)
            check_queries(api)
            check_history(api)
            check_account_revocation(api)
            check_writes(api, config.parent / 'test.db')
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
            model.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    if not __debug__:
        parser.error('assertions must be enabled')
    check(parser.parse_args().binary.resolve())
