"""Exercise automatic profile creation, learning and live grants with a local model."""
import argparse
import json
import secrets
import socket
import subprocess
import tempfile
import threading
import time
from contextlib import closing
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


SAMPLES = {
    'existing': ['我喜欢简短回答', '请先给一句结论', '细节放在后面'],
    'new': ['我喜欢详细的解释', '可以一步步来', '最好再举个例子'],
}
DRAFTS = {'existing': ('偏爱短句', '先给结论'), 'new': ('重视细节', '分步说明')}


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        samples = json.loads(body['messages'][-1]['content'])
        account = next((a for a, texts in SAMPLES.items() if sorted(texts) == sorted(samples)), None)
        if (self.path != '/v1/chat/completions' or body['model'] != 'profile-test'
                or self.headers.get('Authorization') != 'Bearer ' + self.server.key or not account):
            self.server.error = ('unexpected model request', self.path, body['model'], samples)
            self.send_error(400)
            return
        self.server.calls.append(account)
        if not self.server.release.wait(timeout=12):
            self.server.error = 'test model timed out waiting for release'
            return
        if self.server.fail:
            self.send_error(503, 'private provider details')
            return
        personality, tone = DRAFTS[account]
        content = json.dumps(dict(personality=personality, tone=tone))
        raw = json.dumps(dict(choices=[dict(message=dict(content=content))])).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def check(binary):
    with tempfile.TemporaryDirectory() as folder, ThreadingHTTPServer(('127.0.0.1', 0), Model) as model:
        model.key = secrets.token_urlsafe(32)
        model.calls = []
        model.error = None
        model.release = threading.Event()
        model.release.set()
        model.fail = False
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            bind = f'127.0.0.1:{sock.getsockname()[1]}'
        login = dict(username='tester', password=secrets.token_urlsafe(30))
        admin = {'Origin': 'http://' + bind}
        allowed, denied, mcp = (secrets.token_urlsafe(32) for _ in range(3))
        http = dict(bind=bind, admin_login=login, mcp_token=mcp, adapter_tokens=[
            dict(name='testbot', token=allowed), dict(name='otherbot', token=denied)])
        rerank = dict(enabled=False, model='profile-test', api_key=model.key,
                      base_url=f'http://127.0.0.1:{model.server_port}/v1')
        profiles = dict(auto_create=False, model_enabled=True, interval_seconds=5,
                        auto_clients=['testbot'], auto_mcp=True, inject_clients=True, inject_mcp=True)
        config = Path(folder) / 'test.json'
        config.write_text(json.dumps(dict(db='test.db', namespace='demo', transport='http',
                                          http=http, settings=dict(rerank=rerank, profiles=profiles))))

        def request(path, data=None, *, token=None, method=None, origin=None, expected=None):
            headers = {'Authorization': 'Bearer ' + token} if token else admin
            if origin is not None:
                headers = {**headers, 'Origin': origin}
            with closing(HTTPConnection(bind, timeout=4)) as conn:
                conn.request(method or ('GET' if data is None else 'POST'), path,
                             json.dumps(data) if data is not None else None,
                             {**headers, 'Content-Type': 'application/json'})
                res = conn.getresponse()
                raw = res.read()
                if expected is not None:
                    assert res.status == expected, (path, res.status, expected)
                    if expected >= 400:
                        return
                else:
                    assert res.status in (200, 204), (path, res.status, raw[:500])
                if path == '/login':
                    admin['Cookie'] = res.getheader('Set-Cookie').split(';')[0]
                if raw and path != '/health':
                    return json.loads(raw)

        def configure(**changes):
            document = request('/api/config')
            document['settings']['profiles'].update(changes)
            saved = request('/api/config', document, method='PUT')
            assert saved['settings']['rerank']['enabled'] is False

        def who(account):
            scope = dict(adapter='demo', sender=account, conversation='personal', persona='demo')
            name = '甲' if account == 'existing' else '乙'
            return dict(scope=scope, actor=dict(provider='demo', account=account, display_name=name))

        def remember(account, batch, texts):
            messages = [dict(id=f'{batch}-{i}', role='user', content=s) for i, s in enumerate(texts)]
            messages.append(dict(id=batch + '-reply', role='assistant', content='助手回复不能参与学习'))
            request('/engram/remember', dict(who(account), batch_id=batch, summary='个人发言 ' + batch,
                                             messages=messages), token=allowed)

        def current(account):
            person, = [p for p in request('/api/people')['people']
                       if dict(provider='demo', account=account) in p['accounts']]
            target, = person['profile_targets']
            return target['profile'], dict(person_id=person['id'], target_id=target['id'])

        def learned(account):
            deadline = time.monotonic() + 20
            while True:
                saved, target = current(account)
                assert not model.error, model.error
                if saved and saved['learned_count']:
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError('No learned profile', account, saved, model.calls)
                time.sleep(.2)
            assert saved['automatic'] is True and saved['learned_count'] == 3, saved
            assert (saved['learned_personality'], saved['learned_tone']) == DRAFTS[account], saved
            assert all(text in saved['prompt'] for text in DRAFTS[account]), saved
            return saved, target

        def grants(account, target, client_prompt, mcp_prompt):
            query = dict(who(account), query='unmatched')
            for token, expected in [(allowed, client_prompt), (denied, None)]:
                result = request('/engram/recall', query, token=token)
                assert result.get('profile_prompt') == expected, result
            # The REST search endpoint calls the MCP memory_search tool with the MCP token.
            args = dict(query='unmatched', profile_id=target['target_id'])
            result = request('/api/v1/memories/search', args, token=mcp)
            assert result.get('profile_prompt') == mcp_prompt, result

        def wait_ready():
            for _ in range(100):
                try:
                    request('/health')
                    return
                except OSError:
                    assert process.poll() is None, process.returncode
                    time.sleep(.05)
            raise TimeoutError('Engram did not become ready')

        def scene_checks():
            from concurrent.futures import ThreadPoolExecutor

            request('/login', login)
            path = '/api/people/profile/learning'
            room = dict(adapter='demo', bot='demo:bot', conversation='opaque-room',
                        persona='demo', sender='existing', sender_account='demo:existing')
            messages, authors = [], {}
            # A shared window includes two speakers, a bot reply and an unknown sender.
            for account, texts in SAMPLES.items():
                for i, content in enumerate(texts):
                    if account == 'existing' and i == 0:
                        continue  # supplied by a separate single-sender group below
                    key = account + str(i)
                    messages.append(dict(id=key, role='user', content=content))
                    authors[key] = who(account)['actor']
            messages.extend([dict(id='unknown', role='user', content='没有身份'),
                             dict(id='reply', role='assistant', content='助手的回答')])
            body = dict(scope=room, channel=True, batch_id='mixed', summary='群里讨论了回答方式',
                        profile_group='42', profile_authors=authors, messages=messages)
            for invalid in [dict(profile_authors={'reply': authors['new0']}),
                            dict(profile_authors={'missing': authors['new0']}),
                            dict(profile_authors={'new0': dict(provider='demo', account='bot')}),
                            dict(profile_group=None), dict(actor=authors['new0']),
                            dict(scope=dict(room, conversation='group:777'))]:
                request('/engram/remember', {**body, **invalid}, token=allowed, expected=400)
            # Disabled group learning preserves ordinary memories and cannot be bypassed by retries.
            before = dict(body, batch_id='before', messages=[dict(m, content='旧的未授权消息') for m in messages])
            request('/engram/remember', before, token=allowed)
            assert not request('/api/people')['people']
            rules = [dict(conversation='group:42', learn=True, inject=True),
                     dict(conversation='group:42', adapter='demo', inject=False),
                     dict(conversation='group:43', adapter='demo', learn=True)]
            configure(learn_private=False, scene_rules=rules)
            request('/engram/remember', before, token=allowed)
            assert not request('/api/people')['people']
            # A bot account replaces the adapter in storage, but not in policy matching.
            request('/engram/remember', dict(scope=dict(room, conversation='group:43'),
                    actor=who('existing')['actor'], batch_id='one', summary='单人群窗口',
                    messages=[dict(id='one', role='user', content=SAMPLES['existing'][0])]), token=allowed)
            remember('existing', 'private', ['禁用私聊采样'])
            request('/engram/remember', body, token=allowed)
            assert request(path)['progress']['pending'] == 2
            for account in ('existing', 'new'):
                request(path, method='POST', expected=202)
                learned(account)
            assert model.calls == ['existing', 'new']
            assert request(path)['progress']['learned'] == 2
            print('PASS mixed speaker attribution, group-only automatic profiles, disabled history and bot alias')

            def check_room(account, expected, *, adapter='demo', token=allowed, speaker=None, group='42'):
                scope = dict(room, adapter=adapter, sender=account, sender_account='demo:' + account)
                query = dict(scope=scope, channel=True, profile_group=group, query='unmatched',
                             profile_actor=who(speaker or account)['actor'])
                for route in ['search', 'recall']:
                    response = request('/engram/' + route, query, token=token)
                    assert response.get('profile_prompt') == expected, (route, response)

            first, target = current('existing')
            second = current('new')[0]
            check_room('existing', None)
            check_room('existing', first['prompt'], adapter='second')
            check_room('new', second['prompt'], adapter='second')
            check_room('new', None, adapter='second', speaker='existing')
            check_room('new', None, adapter='second', token=denied)
            check_room('new', None, group='44')
            grants('existing', target, first['prompt'], first['prompt'])
            configure(inject_private=False, inject_group=True)
            grants('existing', target, None, first['prompt'])
            check_room('new', None)
            check_room('new', second['prompt'], group='44')
            configure(inject_clients=False)
            check_room('new', None, group='44')
            configure(inject_clients=True, inject_private=True, scene_rules=rules[:1])
            grants('existing', target, None, None)
            check_room('new', second['prompt'])
            print('PASS global and per-adapter overrides, per-sender search and recall, token and MCP boundaries')

            model.release.clear()
            with ThreadPoolExecutor(max_workers=1) as pool:
                draft = pool.submit(request, '/api/people/profile/draft', current('new')[1], expected=400)
                try:
                    deadline = time.monotonic() + 4
                    while len(model.calls) < 3:
                        assert not model.error and time.monotonic() < deadline, model.error
                        time.sleep(.025)
                    configure(scene_rules=[])
                finally:
                    model.release.set()
                draft.result()
            check_room('new', None)
            configure(learn_group=True)
            check_room('new', second['prompt'])
            request('/engram/forget_batch', dict(scope=room, channel=True, batch_id='mixed'), token=allowed)
            check_room('new', None)
            grants('existing', target, None, None)
            assert request(path)['progress']['learned'] == 0
            print('PASS in-flight draft revocation, live evidence checks and withdrawal of shared sources')

        def dashboard_checks():
            path = '/api/people/profile/learning'

            def run():
                assert request(path, method='POST', expected=202) == {'accepted': True}

            def wait_for(phase):
                deadline = time.monotonic() + 8
                while True:
                    data = request(path)
                    assert not model.error, model.error
                    if (data['current'] or data['last'] or {}).get('phase') == phase:
                        return data
                    assert time.monotonic() < deadline, (phase, data, model.calls)
                    time.sleep(.05)

            request('/api/dashboard', expected=401)
            request(path, token=mcp, expected=401)
            request(path, method='POST', expected=401)
            request('/login', login)
            request(path, method='POST', origin='https://other.invalid', expected=403)
            request('/api/dashboard?offset_minutes=841', expected=400)
            assert request(path)['progress']['total'] == 0
            run()
            idle = wait_for('idle')
            assert idle['last']['manual'] and idle['next_at'] > idle['server_time'] + 3500
            remember('existing', 'first', SAMPLES['existing'])
            assert request(path)['progress']['pending'] == 1
            model.release.clear()
            run()
            active = wait_for('generating')
            assert active['current']['manual'] and active['next_at'] is None
            assert active['progress']['running'] == active['progress']['total'] == 1
            request(path, method='POST', expected=409)
            request('/api/people/profile/draft', current('existing')[1], expected=429)
            remember('new', 'second', SAMPLES['new'])
            summary = request('/api/dashboard?offset_minutes=480')
            assert summary['stats']['memories'] == summary['stats']['batches'] == 2
            assert summary['base_memories'] == 0 and len(summary['trend']) == 14
            assert sum(day['count'] for day in summary['trend']) == 2
            model.release.set()
            p = wait_for('updated')['progress']
            assert p['learned'] == p['pending'] == 1 and p['total'] == 2
            model.fail = True
            run()
            error = wait_for('error')
            p = error['progress']
            assert p['failed'] == p['retrying'] == 1 and p['next_retry_at'] > error['server_time']
            for sensitive in ['private provider details', model.key, *SAMPLES['new'], *DRAFTS['existing']]:
                assert sensitive not in json.dumps([summary, error], ensure_ascii=False)
            run()
            assert wait_for('idle')['progress']['retrying'] == 1
            assert model.calls == ['existing', 'new'], model.calls
            configure(learning_enabled=False)
            assert request(path)['paused'] and request(path)['next_at'] is None
            request(path, method='POST', expected=409)
            configure(learning_enabled=True, model_enabled=False)
            request(path, method='POST', expected=409)
            print('PASS dashboard, access, manual run, shared permit, live progress and retry delay')

        process = subprocess.Popen([binary, '--config', config], cwd=folder)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        try:
            wait_ready()
            request('/login', login)
            remember('existing', 'before', SAMPLES['existing'])
            assert current('existing')[0] is None
            configure(auto_create=True)
            saved, target = learned('existing')
            prompt = saved['prompt']
            grants('existing', target, prompt, prompt)
            configure(inject_mcp=False)
            grants('existing', target, prompt, None)
            configure(inject_mcp=True, inject_clients=False)
            grants('existing', target, None, prompt)
            configure(inject_clients=True)
            grants('existing', target, prompt, prompt)
            configure(auto_create=False)
            grants('existing', target, None, None)
            configure(auto_create=True, learning_enabled=False, auto_clients=[], auto_mcp=False)
            grants('existing', target, None, None)
            configure(auto_clients=['testbot'], auto_mcp=True)
            grants('existing', target, prompt, prompt)
            configure(learning_enabled=True)
            print('PASS existing actor, isolated model input, grants and live injection switches')

            revision = current('existing')[0]['revision']
            request('/api/people/profile', dict(target, revision=revision), method='DELETE')
            assert current('existing')[0] is None
            remember('existing', 'after', ['请用短句', '我想看重点', '省略背景即可'])
            # A successful second draft proves the worker ran again after deletion.
            remember('new', 'later', SAMPLES['new'])
            new, other = learned('new')
            grants('new', other, new['prompt'], new['prompt'])
            assert current('existing')[0] is None
            grants('existing', target, None, None)
            assert not model.error and model.calls == ['existing', 'new'], (model.error, model.calls)
            print('PASS new actor learns while the deleted profile stays absent after new messages')

            # Exercise startup with an explicit opt-in and no admin routes.
            process.terminate()
            process.wait(timeout=10)
            http.pop('admin_login')
            profiles['auto_create'] = True
            config.write_text(json.dumps(dict(db='headless.db', namespace='demo', transport='http',
                                              http=http, settings=dict(rerank=rerank, profiles=profiles))))
            process = subprocess.Popen([binary, '--config', config], cwd=folder)
            wait_ready()
            remember('new', 'headless', SAMPLES['new'])
            deadline = time.monotonic() + 20
            while True:
                reply = request('/engram/search', dict(who('new'), query='unmatched'), token=allowed)
                if reply.get('profile_prompt') == new['prompt']:
                    break
                assert not model.error and time.monotonic() < deadline, (model.error, model.calls)
                time.sleep(.2)
            assert model.calls == ['existing', 'new', 'new']
            print('PASS explicit opt-in on a headless HTTP server')

            process.terminate()
            process.wait(timeout=10)
            admin.pop('Cookie')
            model.calls.clear()
            http['admin_login'] = login
            profiles['interval_seconds'] = 3600
            config.write_text(json.dumps(dict(db='dashboard.db', namespace='demo', transport='http',
                                              http=http, settings=dict(rerank=rerank, profiles=profiles))))
            process = subprocess.Popen([binary, '--config', config], cwd=folder)
            wait_ready()
            dashboard_checks()

            process.terminate()
            process.wait(timeout=10)
            admin.pop('Cookie')
            model.calls.clear()
            model.fail = False
            config.write_text(json.dumps(dict(db='scenes.db', namespace='demo', transport='http',
                                              http=http, settings=dict(rerank=rerank, profiles=profiles))))
            process = subprocess.Popen([binary, '--config', config], cwd=folder)
            wait_ready()
            scene_checks()
        finally:
            model.release.set()
            process.terminate()
            process.wait(timeout=10)
            model.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    check(parser.parse_args().binary.resolve())
