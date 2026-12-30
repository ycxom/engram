"""Exercise the actual adapter endpoint with an isolated local vision provider."""
import base64
import http.server
import json
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='


class Provider(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert self.path == '/v1/chat/completions'
        assert self.headers['Authorization'] == 'Bearer vision-test'
        assert body['model'] == 'test-vision'
        content = body['messages'][0]['content']
        assert content[1]['image_url']['url'] == 'data:image/png;base64,' + PNG
        self.server.calls += 1
        self.send_response(self.server.status)
        self.end_headers()
        self.wfile.write(json.dumps({'choices': [{'message': {'content': self.server.caption}}]}).encode())


def run(provider, enabled):
    with tempfile.TemporaryDirectory() as d, socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        address = '127.0.0.1:%d' % sock.getsockname()[1]
        sock.close()
        cfg = Path(d) / 'config.json'
        cfg.write_text(json.dumps({'db': str(Path(d) / 'test.db'), 'transport': 'http',
            'http': {'bind': address, 'adapter_tokens': [{'name': 'vision', 'token': 'adapter-test'}]},
            'settings': {'vision': {'enabled': enabled, 'base_url': 'http://127.0.0.1:%d/v1/' % provider.server_port,
                                    'model': 'test-vision', 'api_key': 'vision-test'}}}))
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        url = 'http://' + address

        def check(status, image=PNG, token='adapter-test'):
            request = urllib.request.Request(url + '/engram/describe-image', json.dumps({'image_base64': image}).encode(),
                {'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'})
            try:
                with client.open(request, timeout=5) as response:
                    assert response.status == status
                    assert json.load(response) == {'description': '黑色像素'}
            except urllib.error.HTTPError as exc:
                assert exc.code == status, (exc.code, status)
                assert b'private' not in exc.read()

        proc = subprocess.Popen([sys.argv[1], '--config', str(cfg)])
        try:
            for _ in range(50):
                assert proc.poll() is None
                try:
                    with client.open(url + '/health', timeout=1) as response:
                        assert response.read() == b'ok'
                    break
                except OSError:
                    time.sleep(.1)
            else:
                raise TimeoutError('startup')
            check(401, token='wrong')
            if not enabled:
                check(503)
                assert provider.calls == 0
                return
            check(400, 'not base64!')
            check(415, 'YWJj')
            check(413, base64.b64encode(bytes(5242881)).decode())
            assert provider.calls == 0
            check(200)
            provider.caption = '  '
            check(502)
            provider.status = 500
            provider.caption = 'private'
            check(502)
            assert provider.calls == 3
        finally:
            proc.terminate()
            proc.wait(timeout=10)


if __name__ == '__main__':
    with http.server.HTTPServer(('127.0.0.1', 0), Provider) as server:
        server.calls, server.status, server.caption = 0, 200, ' 黑色像素 '
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(server, False)
            run(server, True)
        finally:
            server.shutdown()
    print('Vision smoke passed')
