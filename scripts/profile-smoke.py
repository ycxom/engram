"""Exercise the HTTP learning worker with an isolated database and a slow local model."""
import argparse
import json
import secrets
import socket
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == '/v1/chat/completions'
        messages = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        self.server.samples.append(json.loads(messages[-1]['content']))
        self.server.started.set()
        assert self.server.release.wait(10)
        if self.server.timed_out:
            return
        content = json.dumps(dict(personality='偏爱短句' + '🌿' * 2100, tone='先给结论' * 501))
        body = json.dumps(dict(choices=[dict(message=dict(content=content))])).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def check(binary, scenario):
    with tempfile.TemporaryDirectory() as folder, ThreadingHTTPServer(('127.0.0.1', 0), Model) as model:
        model.samples = []
        model.timed_out = scenario == 'timeout'
        model.started = threading.Event()
        model.release = threading.Event()
        threading.Thread(target=model.serve_forever, daemon=True).start()
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            bind = f'127.0.0.1:{sock.getsockname()[1]}'
        login = dict(username='tester', password=secrets.token_urlsafe(30))
        token = secrets.token_urlsafe(32)
        http = dict(bind=bind, admin_login=login, adapter_tokens=[dict(name='testbot', token=token)])
        rerank = dict(enabled=True, model='demo', base_url=f'http://127.0.0.1:{model.server_port}/v1')
        if model.timed_out:
            rerank['timeout_seconds'] = 1
        config = Path(folder) / 'test.json'
        config.write_text(json.dumps(dict(db='test.db', namespace='demo', transport='http',
                                          http=http, settings=dict(rerank=rerank))))
        admin = {'Origin': 'http://' + bind}

        def request(path, data=None, method=None):
            headers = {'Authorization': 'Bearer ' + token} if path.startswith('/engram/') else admin
            with closing(HTTPConnection(bind, timeout=3)) as connection:
                connection.request(method or ('GET' if data is None else 'POST'), path,
                                   json.dumps(data) if data is not None else None,
                                   dict(headers, **{'Content-Type': 'application/json'}))
                res = connection.getresponse()
                raw = res.read()
                assert res.status in (200, 204), (path, res.status)
                if path == '/login':
                    admin['Cookie'] = res.getheader('Set-Cookie').split(';')[0]
                return json.loads(raw) if raw and path != '/health' else None

        process = subprocess.Popen([binary, '--config', config], cwd=folder)
        try:
            for _ in range(80):
                try:
                    request('/health')
                    break
                except OSError:
                    assert process.poll() is None
                    time.sleep(.05)
            request('/login', login)
            scope = dict(adapter='demo', sender='u1', conversation='personal', persona='demo')
            who = dict(scope=scope, actor=dict(provider='demo', account='u1', display_name='甲'))
            # An ordinary attributed archive remains searchable and contributes older evidence.
            historical = '我希望先看到重点'
            ordinary = request('/engram/remember', dict(
                who, batch_id='ordinary', summary='ordinary',
                messages=[dict(id='other', role='user', content=historical)]))
            recalled = request('/engram/recall', dict(who, query='ordinary', mode='fast'))
            assert [hit['memory']['id'] for hit in recalled['hits']] == [ordinary['id']], recalled
            statements = ['我喜欢简短回答', '请先给一句结论', '细节放在后面']
            messages = [dict(id=str(i), role='user', content=s) for i, s in enumerate(statements)]
            messages.append(dict(id='3', role='assistant', content='助手回复不能参与学习'))
            request('/engram/remember', dict(who, batch_id='one', summary='本人发言', messages=messages,
                                             profile_sample=True))

            def current():
                person, = request('/api/people')['people']
                target, = person['profile_targets']
                return target['profile'], dict(person_id=person['id'], target_id=target['id'])

            _, target = current()
            edit = dict(target, personality='人工设定', tone='', learning=True)
            request('/api/people/profile', edit, 'PUT')
            assert model.started.wait(15), 'no background draft'
            assert model.samples == [statements[::-1] + [historical]]
            # The model is blocked until both retrieval and the optional edit have finished.
            query = dict(who, query='unmatched')
            assert 'profile_prompt' not in request('/engram/recall', query)
            query['include_profile'] = True
            before = request('/engram/recall', query)['profile_prompt']
            assert '人工设定' in before and '偏爱短句' not in before
            if model.timed_out:
                for _ in range(100):
                    saved, _ = current()
                    if '失败' in saved['learning_status']:
                        break
                    time.sleep(.04)
                assert '失败' in saved['learning_status'] and not saved['learned_count']
                assert request('/engram/recall', query)['profile_prompt'] == before
                print('PASS timeout keeps the manual profile')
                return
            cancel = scenario == 'cancel'
            if cancel:
                request('/api/people/profile', dict(edit, revision=current()[0]['revision'],
                                                    learning=False, personality='编辑后的人工设定'), 'PUT')
            model.release.set()
            for _ in range(50):
                if request('/api/people/profile/learning')['current'] is None:
                    break
                time.sleep(.04)
            else:
                raise TimeoutError('learning worker did not finish after model release')
            saved, _ = current()
            result = request('/engram/recall', query)
            if cancel:
                assert not saved['learning'] and not saved['learned_count'], saved
                assert saved['prompt'] == result['profile_prompt']
                assert '编辑后的人工设定' in saved['prompt'] and '偏爱短句' not in saved['prompt']
            else:
                assert saved['learning'] and saved['learned_count'] == 4
                assert saved['prompt'] == result['profile_prompt'] and len(saved['prompt']) <= 4600
                assert len(saved['learned_personality']) == len(saved['learned_tone']) == 2000
                compact = request('/engram/recall', dict(query, profile_max_chars=1200))['profile_prompt']
                assert len(compact) == 1200 and all(s in compact for s in ['人工设定', '偏爱短句', '先给结论'])
                assert all(s in saved['prompt'] for s in ['人工设定', '偏爱短句', '先给结论'])
                request('/engram/forget_batch', dict(scope=scope, batch_id='ordinary'))
                assert request('/engram/recall', query)['profile_prompt'] == before
            print('PASS', 'manual edit during inference' if cancel else 'learn then withdraw evidence')
        finally:
            model.release.set()
            process.terminate()
            process.wait(timeout=10)
            model.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    with ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(lambda scenario: check(args.binary.resolve(), scenario), ['learn', 'cancel', 'timeout']))
