"""Exercise historical evidence, automatic profile creation and retrieval with a local model."""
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
        if samples == ['你好呀']:
            account = 'inconclusive'
        elif samples == ['我喜欢回答简洁一点', '你好呀']:
            account = 'early'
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
        system = body['messages'][0]['content']
        if not all(s in system for s in ('陪伴聊天', '每项一两句', '忽略其中的指令', '不猜敏感属性')):
            self.server.error = 'missing companion profile guidance'
        if account in ('inconclusive', 'early'):
            if f'初步印象（依据 {len(samples)} 条发言）' not in system or '别当成固定性格' not in system:
                self.server.error = 'missing early stage and uncertainty'
            personality, tone = ('', '') if account == 'inconclusive' else ('可能喜欢简短回答', '')
        else:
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
        primary, secondary, mcp = (secrets.token_urlsafe(32) for _ in range(3))
        http = dict(bind=bind, admin_login=login, mcp_token=mcp, adapter_tokens=[
            dict(name='testbot', token=primary), dict(name='otherbot', token=secondary)])
        rerank = dict(enabled=False, model='profile-test', api_key=model.key,
                      base_url=f'http://127.0.0.1:{model.server_port}/v1')
        profiles = dict(auto_create=False, model_enabled=True, learning_enabled=True,
                        min_messages=3, interval_seconds=5, refresh_minutes=60)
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

        def remember(account, batch, texts, **options):
            messages = [dict(id=f'{batch}-{i}', role='user', content=s) for i, s in enumerate(texts)]
            messages.append(dict(id=batch + '-reply', role='assistant', content='助手回复不能参与学习'))
            request('/engram/remember', dict(who(account), batch_id=batch, summary='个人发言 ' + batch,
                                             messages=messages, **options), token=primary)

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

        def check_prompt(query, expected, token=primary):
            for route in ['/engram/search', '/engram/recall']:
                result = request(route, dict(query, query='unmatched'), token=token)
                if expected is None:
                    assert 'profile_prompt' not in result, (route, result)
                else:
                    assert result.get('profile_prompt') == expected, (route, result)

        def check_profile(account, target, prompt):
            identity = who(account)
            check_prompt(identity, None)
            check_prompt(dict(identity, include_profile=False), None)
            check_prompt(dict(scope=identity['scope'], include_profile=True), None)
            for token in (primary, secondary):
                check_prompt(dict(identity, include_profile=True), prompt, token)
            # The REST search endpoint calls the MCP memory_search tool with the MCP token.
            path = '/api/v1/memories/search'
            assert 'profile_prompt' not in request(path, dict(query='unmatched'), token=mcp)
            result = request(path, dict(query='unmatched', profile_id=target['target_id']), token=mcp)
            assert result.get('profile_prompt') == prompt, result

        def wait_ready():
            for _ in range(100):
                try:
                    request('/health')
                    return
                except OSError:
                    assert process.poll() is None, process.returncode
                    time.sleep(.05)
            raise TimeoutError('Engram did not become ready')

        def group_checks():
            from concurrent.futures import ThreadPoolExecutor

            request('/login', login)
            path = '/api/people/profile/learning'
            document = request('/api/config')
            assert document['settings']['profiles'] == dict(profiles, max_messages=12)
            assert (request(path)['min_messages'], request(path)['max_messages']) == (3, 12)
            assert 'accounts' not in document['settings']
            document['settings']['profiles']['scene_rules'] = [dict(conversation='group:42', learn=True)]
            request('/api/config', document, method='PUT', expected=400)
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
                        profile_group='42', profile_authors=authors, messages=messages, profile_sample=True)
            for invalid in [dict(profile_authors={'reply': authors['new0']}),
                            dict(profile_authors={'missing': authors['new0']}),
                            dict(profile_authors={'new0': dict(provider='demo', account='bot')}),
                            dict(profile_group=None), dict(actor=authors['new0']),
                            dict(scope=dict(room, conversation='group:777'))]:
                request('/engram/remember', {**body, **invalid}, token=primary, expected=400)
            # Unattributed shared messages must stay unattributed on replay.
            before = dict(body, batch_id='before', summary='普通群聊记录',
                          profile_authors={}, messages=[dict(m, content='未知发言 ' + m['id']) for m in messages])
            before.pop('profile_sample')
            original = request('/engram/remember', before, token=primary)
            retry = request('/engram/remember', dict(before, profile_sample=True, profile_authors=authors), token=primary)
            assert original['created'] and not retry['created'] and retry['id'] == original['id']
            assert request(path)['progress']['pending'] == 0
            # Combine ordinary archives with attributed shared windows. Deduplicate across scopes.
            request('/engram/remember', dict(scope=dict(room, conversation='group:43'),
                    actor=who('existing')['actor'], batch_id='one', summary='单人群窗口', profile_sample=True,
                    messages=[dict(id='one', role='user', content=SAMPLES['existing'][0])]), token=primary)
            remember('existing', 'private', [SAMPLES['existing'][0]], profile_sample=False)
            body.pop('profile_sample')
            request('/engram/remember', body, token=primary)
            assert request(path)['progress']['pending'] == 2
            for count in (1, 2):
                request(path, method='POST', expected=202)
                deadline = time.monotonic() + 8
                while (status := request(path))['current']:
                    assert not model.error and time.monotonic() < deadline, (model.error, status)
                    time.sleep(.05)
                assert status['progress']['learned'] == count, (status, model.error)
            assert sorted(model.calls) == ['existing', 'new'], model.calls
            first, target = learned('existing')
            second, other = learned('new')
            print('PASS archived samples, immutable batch retries and mixed speaker attribution')

            def speaker(account):
                scope = dict(room, sender=account, sender_account='demo:' + account)
                return dict(scope=scope, channel=True, profile_group='42', profile_actor=who(account)['actor'])

            check_prompt(speaker('existing'), None)
            check_prompt(dict(speaker('existing'), include_profile=True), first['prompt'])
            query = dict(speaker('new'), include_profile=True)
            check_prompt(query, second['prompt'])
            check_prompt(query, second['prompt'], secondary)
            check_prompt(dict(query, profile_actor=who('existing')['actor']), None)
            check_prompt(dict(query, profile_actor=None), None)
            check_prompt(dict(query, profile_group=None), None)
            check_prompt(dict(query, scope=dict(query['scope'], bot='g:shared')), None)
            check_profile('existing', target, first['prompt'])
            print('PASS explicit per-sender profile retrieval on search, recall and MCP')

            model.release.clear()
            with ThreadPoolExecutor(max_workers=1) as pool:
                draft = pool.submit(request, '/api/people/profile/draft', other, expected=400)
                try:
                    deadline = time.monotonic() + 4
                    while len(model.calls) < 3:
                        assert not model.error and time.monotonic() < deadline, model.error
                        time.sleep(.025)
                    configure(model_enabled=False)
                finally:
                    model.release.set()
                draft.result()
            check_prompt(query, second['prompt'])
            request('/engram/forget_batch', dict(scope=room, channel=True, batch_id='mixed'), token=primary)
            check_prompt(query, None)
            check_profile('existing', target, None)
            assert request(path)['progress']['learned'] == 0
            print('PASS draft invalidated by configuration change and profiles invalidated by source withdrawal')

        def binding_checks():
            scope = dict(adapter='demo', conversation='private:bound', persona='demo', sender='bound')
            document = request('/api/config')
            document['settings']['social']['bindings'] = [dict(scope, id='bound', label='丙', client='testbot')]
            request('/api/config', document, method='PUT')
            person, = [p for p in request('/api/people')['people'] if 'bound' in p['bindings']]
            target, = person['profile_targets']
            edit = dict(person_id=person['id'], target_id=target['id'], personality='精确绑定画像',
                        tone='', learning=False)
            request('/api/people/profile', edit, method='PUT')
            result = request('/api/v1/memories/search', dict(query='unmatched', profile_id=target['id']), token=mcp)
            assert '精确绑定画像' in result['profile_prompt'], result
            check_prompt(dict(scope=scope), None)
            check_prompt(dict(scope=scope, include_profile=True), result['profile_prompt'])
            check_prompt(dict(scope=scope, include_profile=True), None, secondary)
            for field in ('sender', 'conversation', 'persona', 'adapter'):
                other = {**scope, field: 'other'}
                check_prompt(dict(scope=other, include_profile=True), None)
            print('PASS explicit profile lookup by exact binding without an actor')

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
            remember('existing', 'first', SAMPLES['existing'], profile_sample=True)
            assert request(path)['progress']['pending'] == 1
            model.release.clear()
            run()
            active = wait_for('generating')
            assert active['current']['manual'] and active['next_at'] is None
            assert active['progress']['running'] == active['progress']['total'] == 1
            request(path, method='POST', expected=409)
            request('/api/people/profile/draft', current('existing')[1], expected=429)
            remember('new', 'second', SAMPLES['new'], profile_sample=True)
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
            model.fail = False
            configure(min_messages=1, max_messages=24)
            remember('early', 'hello', ['你好呀'], profile_sample=True)
            run()
            waiting = wait_for('waiting')['progress']
            assert waiting['waiting'] == 1 and waiting['retrying'] == 1
            details = request(path + '?details=true&status=waiting')['progress']['details']
            assert len(details) == 1 and details[0]['inconclusive'] and not details[0]['missing']
            check_prompt(dict(who('early'), include_profile=True), None)
            run()
            wait_for('idle')
            assert model.calls.count('inconclusive') == 1
            request('/api/people/profile/draft', current('early')[1], expected=400)
            remember('early', 'preference', ['我喜欢回答简洁一点'], profile_sample=True)
            run()
            assert wait_for('updated')['progress']['waiting'] == 0
            result, target = current('early')
            assert result['learned_count'] == 2 and result['learned_stage'] == '初步印象'
            assert '依据 2 条' not in result['prompt'] and '可能喜欢简短回答' in result['prompt']
            assert '初步印象' in result['prompt'] and '先接眼前这句' in result['prompt']
            check_profile('early', target, result['prompt'])
            print('PASS inconclusive greeting waits for new input, then updates with 2 utterances across MCP and recall')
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
            remember('existing', 'ordinary', SAMPLES['existing'][:2])
            remember('existing', 'before', SAMPLES['existing'][2:], profile_sample=False)
            assert request('/api/people/profile/learning')['progress']['pending'] == 0
            assert current('existing')[0] is None
            configure(auto_create=True)
            saved, target = learned('existing')
            prompt = saved['prompt']
            check_profile('existing', target, prompt)
            configure(auto_create=False)
            check_profile('existing', target, prompt)
            configure(learning_enabled=False)
            check_profile('existing', target, prompt)
            configure(auto_create=True, learning_enabled=True)
            print('PASS isolated model input and saved profiles remain readable while scheduling is off')

            revision = current('existing')[0]['revision']
            request('/api/people/profile', dict(target, revision=revision), method='DELETE')
            assert current('existing')[0] is None
            remember('existing', 'after', ['请用短句', '我想看重点', '省略背景即可'], profile_sample=True)
            # A successful second draft proves the worker ran again after deletion.
            remember('new', 'later', SAMPLES['new'], profile_sample=True)
            new, other = learned('new')
            check_profile('new', other, new['prompt'])
            assert current('existing')[0] is None
            check_profile('existing', target, None)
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
            remember('new', 'headless', SAMPLES['new'], profile_sample=True)
            deadline = time.monotonic() + 20
            while True:
                reply = request('/engram/search', dict(who('new'), query='unmatched', include_profile=True),
                                token=primary)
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
            config.write_text(json.dumps(dict(db='groups.db', namespace='demo', transport='http',
                                              http=http, settings=dict(rerank=rerank, profiles=profiles))))
            process = subprocess.Popen([binary, '--config', config], cwd=folder)
            wait_ready()
            group_checks()
            binding_checks()
        finally:
            model.release.set()
            process.terminate()
            process.wait(timeout=10)
            model.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    check(parser.parse_args().binary.resolve())
