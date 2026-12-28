"""Compare Flat, HNSW and INT8 HNSW through Engram's real search endpoint.

python scripts/benchmark-index.py --binary target/release/engram.exe --count 100000 --dimensions 128

Build and restore times run from the first query until the index is ready,
including the query and any background work. Percentiles measure warm HTTP
requests, including a local mock embedding call. Overlap is mean |hits & Flat|/K.
"""

import argparse
import json
import math
import os
import random
import secrets
import socket
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
from contextlib import closing, contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


MODEL = 'clustered'
STATS = '/api/vector/stats'
SEARCH = '/api/v1/memories/search'


def prepare(db, args):
    """Use distinct random streams for centers, stored rows and held-out queries."""
    centers, docs, queries = (random.Random(args.seed + i) for i in range(3))
    groups = [[centers.gauss(0, 1) for _ in range(args.dimensions)]
              for _ in range(math.isqrt(args.count))]

    def sample(rng):
        return [rng.gauss(x, 1) for x in rng.choice(groups)]

    pack = struct.Struct(f'<{args.dimensions}f').pack
    # mode=rw prevents accidentally creating a database if server startup failed.
    with closing(sqlite3.connect(db.as_uri() + '?mode=rw', uri=True)) as conn, conn:
        version = conn.execute('PRAGMA user_version').fetchone()[0]
        if version < 18 or conn.execute('SELECT 1 FROM memories LIMIT 1').fetchone():
            raise RuntimeError(f'expected an empty v18+ database, got v{version}')
        conn.execute('PRAGMA foreign_keys=ON')
        rows = range(1, args.count + 1)
        conn.executemany('''INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance)
                            VALUES(?1,'bench','fact',?2,?2,'document',0.5)''',
                         ((i, f'document {i}') for i in rows))
        conn.executemany('''INSERT INTO memory_vectors(memory_id,model,dimensions,vector,updated_at)
                            VALUES(?,?,?,?,unixepoch())''',
                         ((i, MODEL, args.dimensions, pack(*sample(docs))) for i in rows))
        if conn.execute('SELECT count(*) FROM vector_keys').fetchone()[0] != args.count:
            raise RuntimeError('v18 vector keys missing after seeding')
    # Query zero is reserved for startup and cache warmup in every process.
    return {f'probe {i}': json.dumps({'data': [{'index': 0, 'embedding': sample(queries)}]}).encode()
            for i in range(args.queries + 1)}


class Model(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    disable_nagle_algorithm = True

    def log_message(self, *args):
        pass

    def handle(self):
        try:
            super().handle()
        except ConnectionResetError:
            pass  # Windows may reset pooled connections on process termination.

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if self.path != '/v1/embeddings' or body['model'] != MODEL or len(body['input']) != 1:
            self.send_error(400)
            return
        raw = self.server.responses.get(body['input'][0])
        if raw is None:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


class Client(HTTPConnection):
    def call(self, path, data=None):
        headers = {'Content-Type': 'application/json'}
        if path == SEARCH:
            headers['Authorization'] = 'Bearer ' + self.token
        elif path in (STATS, '/login'):
            headers['Origin'] = f'http://{self.host}:{self.port}'
            if path == STATS:
                headers['Cookie'] = self.cookie
        self.request('GET' if data is None else 'POST', path,
                     None if data is None else json.dumps(data), headers)
        response = self.getresponse()
        raw = response.read()
        if response.status != (204 if path == '/login' else 200):
            raise RuntimeError(f'{path} HTTP {response.status} {raw[:500]}')
        if path == '/login':
            self.cookie = response.getheader('Set-Cookie').split(';')[0]
        elif path != '/health':
            return json.loads(raw)

    def search(self, query, k):
        start = time.perf_counter()
        result = self.call(SEARCH, dict(query=query, mode='semantic', limit=k, max_chars=16000))
        elapsed = (time.perf_counter() - start) * 1000
        ids = {row['memory']['id'] for row in result['hits']}
        if not result['vector_used'] or result.get('degraded') or len(ids) != k:
            raise RuntimeError(f'{query} expected {k} vector hits, got {len(ids)}, '
                               f"degraded={result.get('degraded')}, stats={self.call(STATS)}")
        return ids, elapsed


@contextmanager
def server(args, db, url, hnsw=False, quantize=False):
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    login = dict(username='tester', password=secrets.token_urlsafe(32))
    token = secrets.token_urlsafe(32)
    http = dict(bind=f'127.0.0.1:{port}', admin_login=login, mcp_token=token)
    vector = dict(enabled=True, model=MODEL, base_url=url, dimensions=args.dimensions,
                  min_cosine=0, top_k=args.k, hnsw_threshold=1 if hnsw else 0,
                  hnsw_ef=args.ef, quantize=quantize, cache_mb=args.cache_mb,
                  route_weights=dict(lexical=0, coverage=0, vector=1))
    search = dict(weight_relevance=1, weight_importance=0, weight_freshness=0, freshness_decay=0)
    settings = dict(vector=vector, search=search, lifecycle=dict(enabled=False), limits=dict(search_limit=100))
    config = db.with_suffix('.json')
    config.write_text(json.dumps(dict(db=str(db), namespace='bench', transport='http',
                                      http=http, settings=settings)), encoding='utf-8')
    process = subprocess.Popen([args.binary, '--config', config], cwd=db.parent)
    try:
        with closing(Client('127.0.0.1', port, timeout=args.timeout)) as api:
            api.token = token
            deadline = time.monotonic() + 20
            while True:
                try:
                    api.call('/health')
                    break
                except OSError:
                    api.close()
                    if process.poll() is not None or time.monotonic() >= deadline:
                        raise
                    time.sleep(.05)
            api.call('/login', login)
            yield api
    finally:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def warmup(api, args, counter):
    start = time.perf_counter()
    api.search('probe 0', args.k)
    stats = api.call(STATS)
    # builds/restores can increment before INT8 quantization finishes. Verify the
    # actual route, and keep the first HNSW recall sample outside the timed run.
    while counter and not stats['hnsw_queries']:
        if (stats['builds'] + stats['restores'] != stats[counter] or stats['stream_queries']
                or time.perf_counter() - start > args.timeout):
            raise RuntimeError(f'expected {counter}, got {stats}')
        if stats[counter]:
            api.search('probe 0', args.k)
        else:
            time.sleep(.02 if time.perf_counter() - start < 1 else .1)
        stats = api.call(STATS)
    if counter and not stats[counter]:
        raise RuntimeError(f'expected {counter}, got {stats}')
    return (time.perf_counter() - start) * 1000, stats


def benchmark(args, db, url, queries, flat=None, quantize=False):
    hnsw = flat is not None
    with server(args, db, url, hnsw, quantize) as api:
        ready_ms, before = warmup(api, args, 'builds' if hnsw else None)
        hits, times = zip(*(api.search(q, args.k) for q in queries))
        stats = api.call(STATS)
        route = 'hnsw_queries' if hnsw else 'flat_queries'
        if stats[route] - before[route] != len(queries) or stats['stream_queries']:
            raise RuntimeError(f'expected warm {route} only, got {before} -> {stats}')
    restore_ms = None
    restores = stats['restores']
    if hnsw:
        with server(args, db, url, hnsw, quantize) as api:
            restore_ms, restored = warmup(api, args, 'restores')
            if not restored['hnsw_queries'] or restored['builds']:
                raise RuntimeError(f'expected HNSW snapshot reuse, got {restored}')
            restores += restored['restores']
    baseline = flat if hnsw else hits
    overlap = sum(len(a & b) for a, b in zip(hits, baseline)) / (args.k * len(hits))
    ordered = sorted(times)
    p50, p95 = (ordered[math.ceil(len(times) * q) - 1] for q in (.5, .95))
    cold = f'build_ms={ready_ms:.2f} restore_ms={restore_ms:.2f}' if hnsw else f'load_ms={ready_ms:.2f}'
    print(f'{db.stem:10} overlap@{args.k}={overlap:.4f} p50_ms={p50:.2f} p95_ms={p95:.2f} '
          f"{cold} builds={stats['builds']} restores={restores} hnsw_queries={stats['hnsw_queries']} "
          f"flat_queries={stats['flat_queries']} cache_bytes={stats['cache_bytes']}", flush=True)
    return hits


def main():
    exe = 'engram.exe' if os.name == 'nt' else 'engram'
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--binary', type=Path, default=Path(__file__).resolve().parents[1] / 'target/release' / exe)
    parser.add_argument('--count', type=int, default=3000)
    parser.add_argument('--dimensions', type=int, default=64)
    parser.add_argument('--queries', type=int, default=50)
    parser.add_argument('--k', type=int, default=10)
    parser.add_argument('--ef', type=int, default=128)
    parser.add_argument('--seed', type=int, default=7)
    parser.add_argument('--cache-mb', type=int, default=256)
    parser.add_argument('--timeout', type=int, default=1200, help='index build timeout in seconds')
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if not args.binary.is_file():
        parser.error(f'no executable at {args.binary}')
    if not (1 <= args.k <= min(100, args.count) and 1 <= args.dimensions <= 8192
            and 1 <= args.ef <= 4096 and 1 <= args.cache_mb <= 8192 and args.queries > 0 and args.timeout > 0):
        parser.error('check count, dimensions, queries, k, ef, cache budget and timeout')
    # Both graph variants must fit. Each keeps a key and either f32 or i8 + scale.
    row_bytes = 16 + 176 + max(args.dimensions * 4, args.dimensions + 4)
    if args.count * row_bytes + 1024 + args.dimensions * 4 > args.cache_mb * 1024 ** 2:
        parser.error('increase --cache-mb to hold the HNSW index')
    with tempfile.TemporaryDirectory(prefix='engram-index-') as folder, \
            ThreadingHTTPServer(('127.0.0.1', 0), Model) as model:
        root = Path(folder).resolve()
        db = root / 'Flat.db'
        url = f'http://127.0.0.1:{model.server_port}/v1'
        with server(args, db, url):
            pass  # Let Engram initialize the schema, then stop it before the bulk insert.
        model.responses = prepare(db, args)
        queries = list(model.responses)[1:]
        # Separate DB names also isolate the persistent HNSW sidecars.
        with closing(sqlite3.connect(db.as_uri() + '?mode=ro', uri=True)) as src:
            for name in ('HNSW.db', 'INT8-HNSW.db'):
                with closing(sqlite3.connect(root / name)) as dst:
                    src.backup(dst)
        print(f'count={args.count} dimensions={args.dimensions} queries={args.queries} k={args.k} '
              f'ef={args.ef} seed={args.seed} cache_mb={args.cache_mb}', flush=True)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        try:
            flat = benchmark(args, db, url, queries)
            benchmark(args, root / 'HNSW.db', url, queries, flat)
            benchmark(args, root / 'INT8-HNSW.db', url, queries, flat, quantize=True)
        finally:
            model.shutdown()


if __name__ == '__main__':
    main()
