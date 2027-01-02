"""Run `python scripts/preview-webui.py` for a local, read-only UI with sample data."""

import argparse
from datetime import date, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import time
from urllib.parse import parse_qs, urlsplit


SRC = Path(__file__).resolve().parents[1] / 'src'
PAGES = {'/': 'login.html', '/login': 'login.html', '/admin': 'admin.html'}
NOW = int(time.time())
TOPICS = ['周末读书会', '海边的灯塔', '胶片摄影', '旅行手记', '日落时刻', '山间骑行']
MEMORIES = [dict(id=i, kind=['fact', 'message', 'summary'][i % 3],
                 content=f'{topic} · 第 {i // 6 + 1} 次分享，收录在周末活动笔记。',
                 created_at=NOW-i*3600, last_seen_at=NOW-i*600, importance=.4+i/24,
                 reinforcement=1, revision=1)
            for i, topic in enumerate(TOPICS * 2)]
STATS = dict(namespace='本地预览 · 示例数据', memories=len(MEMORIES), facts=4, messages=4,
             summaries=4, characters=sum(len(m['content']) for m in MEMORIES), batches=0)


def sample(path, query):
    if path == '/api/dashboard':
        trend = [dict(day=str(date.today()-timedelta(days=13-i)), count=n)
                 for i, n in enumerate([2, 7, 1, 6, 5, 3, 6, 9, 7, 2, 3, 5, 1, 4])]
        return dict(stats=dict(STATS, memories=69, summaries=12, facts=33, messages=24,
                               characters=6821), base_memories=12, edges=18, trend=trend,
                    vectors=64, model_vectors=64, vector_enabled=True)
    if path == '/api/people/profile/learning':
        rows = [dict(label=name, target_id=f'a_{i}', status='learned' if i<3 else 'pending',
                     samples=16-i*4, learned_count=16-i*4 if i<3 else 0)
                for i, name in enumerate(['小雨', '林夕', '阿青', '木木'])]
        rows = [r for r in rows if query.get('q','') in r['label'] and
                (not query.get('status') or query['status']==r['status'])]
        progress = dict(total=4, learned=3, pending=1, waiting=0, retrying=0, in_flight=0,
                        automatic=4, manual=0, excluded=0, last_learned_at=NOW-120,
                        details=rows, details_total=len(rows), page=1, page_size=10)
        return dict(progress=progress, server_time=int(time.time()), paused='只读预览',
                    min_messages=1, max_messages=24, auto_create=True,
                    interval_seconds=60, refresh_minutes=0)
    if path == '/api/stats':
        return STATS
    if path in ('/api/memories', '/api/search'):
        rows = [m for m in MEMORIES if query.get('kind',m['kind']) == m['kind']
                and query.get('q','') in m['content']]
        if path.endswith('search'):
            return dict(hits=[dict(memory=m, matched_field='content') for m in rows],
                        used_chars=sum(len(m['content']) for m in rows))
        return dict(memories=rows, total=len(rows), page=1, page_size=20)
    if path.startswith('/api/memories/'):
        if path.endswith('/sources'):
            return []
        if path.endswith(('/related', '/versions')):
            return dict(items=[], page=1, page_size=20, total=0)
        return next((dict(memory=m, batch_count=0) for m in MEMORIES
                     if str(m['id'])==path.split('/')[-1]), None)
    if path in ('/api/graph', '/api/nebula'):
        nodes = [dict(id=i, memory_id=i, label=m['content'].split(' · ')[0], kind=m['kind'],
                      weight=m['importance'], x=i%4, y=i//4) for i,m in enumerate(MEMORIES)]
        edges = [{'from':i, 'to':(i+j)%12, 'weight':1, 'confidence':1, 'relation':'相关'}
                 for j in [1,6] for i in range(12 if j==1 else 6)]
        return dict(nodes=nodes, edges=edges, actor_scopes=[])
    return {
        '/api/graph/activity': dict(cursor='0', events=[]),
        '/api/reflection': dict(groups=[], scanned=12, limit=20),
        '/api/people': dict(people=[]),
        '/api/batches': dict(items=[], page=1, page_size=20, total=0),
        '/api/admin/logs': [],
        '/api/config': dict(namespace=STATS['namespace'], transport='http', settings={}),
    }.get(path)


# Only injected into the preview. No credentials are submitted, even on Enter.
PREVIEW = """<script>
const form = document.querySelector('#login-form');
if (form) {
  document.querySelector('.lead').textContent = '界面预览 · 无需填写账号密码，直接进入即可。';
  document.querySelector('.foot-note').textContent = '仅展示示例数据，不连接生产服务。';
  form.noValidate = true;
  form.addEventListener('submit', event => {
    event.preventDefault(); event.stopImmediatePropagation(); enterDashboard('/admin');
  }, true);
} else {
  const view = sessionStorage.getItem('preview-view');
  sessionStorage.removeItem('preview-view');
  if (view) document.querySelector(`[data-view="${view}"]`)?.click();
}
setInterval(async () => {
  if (document.hidden) return;
  try {
    const response = await fetch('/revision'+location.pathname);
    if (response.ok && await response.text() !== 'STAMP') {
      const active = document.querySelector('.nav button.active');
      if (active) sessionStorage.setItem('preview-view',active.dataset.view);
      location.reload();
    }
  } catch { /* Wait for the preview server to return. */ }
}, 1000);
</script>"""


class Preview(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send(self, body, mime='application/json', status=200):
        data = (json.dumps(body) if mime=='application/json' else body).encode()
        self.send_response(status)
        self.send_header('Content-Type', mime+'; charset=utf-8')
        self.send_header('Content-Length', str(len(data)))
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Content-Security-Policy', "connect-src 'self'; form-action 'none'; frame-ancestors 'none'")
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        url = urlsplit(self.path)
        route = url.path.removeprefix('/revision')
        if route in PAGES:
            file = SRC / PAGES[route]
            stamp = str(file.stat().st_mtime_ns)
            if route != url.path:
                return self.send(stamp, 'text/plain')
            html = file.read_text(encoding='utf-8')
            return self.send(html.replace('</body>', PREVIEW.replace('STAMP',stamp)+'</body>'), 'text/html')
        data = sample(url.path, {k:v[0] for k,v in parse_qs(url.query).items()})
        if data is None:
            return self.send({'error':'预览未提供此接口'}, status=404)
        self.send(data)

    def do_POST(self):
        if self.path == '/logout':
            return self.send({})
        self.send({'error':'只读预览，未保存任何更改'}, status=405)

    do_PUT = do_DELETE = do_POST


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--host', default='127.0.0.1')
    args = parser.parse_args()
    with ThreadingHTTPServer((args.host, 8766), Preview) as server:
        print(f'Engram preview http://{args.host}:8766/  http://{args.host}:8766/admin', flush=True)
        server.serve_forever()
