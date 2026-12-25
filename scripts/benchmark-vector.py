# /// script
# requires-python = ">=3.10"
# dependencies = ["httpx>=0.27,<1"]
# ///
"""Measure search latency with the vector route on and off on a disposable database.

Seeds N memories through the REST API (which also embeds them through a local
deterministic embeddings service), then runs C concurrent queries for a number of
rounds in both modes and reports P50/P95/max.
"""

import argparse
import asyncio
import json
import os
import random
import secrets
import socket
import sqlite3
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory

import httpx

SYNONYMS = {"单车": "bicycle", "自行车": "bicycle", "咖啡": "coffee", "拿铁": "coffee"}
DIMENSIONS = 384


def fake_embedding(text):
    normalized = text.lower()
    for term, canonical in SYNONYMS.items():
        normalized = normalized.replace(term, canonical)
    vector = [0.0] * DIMENSIONS
    for index in range(len(normalized)):
        token = normalized[index:index + 2]
        digest = 2166136261
        for character in token:
            digest = ((digest ^ ord(character)) * 16777619) & 0xFFFFFFFF
        vector[digest % DIMENSIONS] += 1.0
    norm = sum(value * value for value in vector) ** 0.5
    return [value / norm for value in vector]


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path.rstrip("/") != "/v1/embeddings":
            self.send_error(404)
            return
        length = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(length) or b"{}")
        inputs = body.get("input") or []
        if isinstance(inputs, str):
            inputs = [inputs]
        payload = {
            "object": "list",
            "model": body.get("model", "fake-embed"),
            "data": [
                {"object": "embedding", "index": i, "embedding": fake_embedding(text)}
                for i, text in enumerate(inputs)
            ],
            "usage": {"prompt_tokens": len(inputs), "total_tokens": len(inputs)},
        }
        encoded = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def log_message(self, *_args):
        pass


class FakeEmbeddings:
    def __init__(self):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server.server_address[1]}/v1"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_exc):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


class Engram:
    def __init__(self, binary, directory, namespace, token, settings):
        self.directory = directory
        self.namespace = namespace
        self.token = token
        port = free_port()
        self.base_url = f"http://127.0.0.1:{port}"
        config = directory / f"{namespace}-bench.json"
        config.write_text(json.dumps({
            "db": str(directory / "bench.sqlite3"),
            "namespace": namespace,
            "transport": "http",
            "http": {"bind": f"127.0.0.1:{port}", "mcp_token": token},
            "settings": settings,
        }), encoding="utf-8")
        self.log = (directory / f"{namespace}.log").open("wb")
        self.process = subprocess.Popen([str(binary), "--config", str(config)], stdout=self.log, stderr=self.log)

    async def start(self):
        deadline = time.monotonic() + 20
        async with httpx.AsyncClient(trust_env=False, timeout=1) as client:
            while time.monotonic() < deadline:
                if self.process.poll() is not None:
                    raise RuntimeError(f"engram exited: {self.log.name}")
                try:
                    response = await client.get(self.base_url + "/health")
                    if response.status_code == 200:
                        return self
                except httpx.RequestError:
                    pass
                await asyncio.sleep(0.05)
        raise RuntimeError("engram did not start")

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)
        self.log.close()


def percentile(values, fraction):
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, round(fraction * (len(ordered) - 1))))
    return ordered[index]


async def seed(base_url, token, count, concurrency):
    origin = {"Origin": base_url, "Sec-Fetch-Site": "same-origin"}
    headers = {"Authorization": f"Bearer {token}", **origin}
    semaphore = asyncio.Semaphore(concurrency)
    async with httpx.AsyncClient(headers=headers, trust_env=False, timeout=60) as client:
        async def write(index):
            async with semaphore:
                content = f"记忆 {index} 主题 {index % 23} 内容 编号 {index}"
                response = await client.post(
                    base_url + "/api/v1/memories",
                    json={"content": content, "importance": 0.5 + (index % 5) / 10},
                )
                response.raise_for_status()
                return response.json()["id"]
        return await asyncio.gather(*(write(index) for index in range(count)))


async def measure(base_url, token, queries, concurrency, rounds):
    headers = {"Authorization": f"Bearer {token}"}
    latencies = []
    indicators = set()
    async with httpx.AsyncClient(headers=headers, trust_env=False, timeout=60) as client:
        async def once(query):
            started = time.perf_counter()
            response = await client.post(
                base_url + "/api/v1/memories/search", json={"query": query, "limit": 10}
            )
            latency = (time.perf_counter() - started) * 1000
            if response.status_code != 200:
                raise RuntimeError(f"{response.status_code}: {response.text[:500]}")
            body = response.json()
            indicators.add((body.get("vector_used"), body.get("degraded")))
            return latency
        for _ in range(2):
            await asyncio.gather(*(once(query) for query in queries))
        for _ in range(rounds):
            latencies.extend(await asyncio.gather(*(once(query) for query in queries)))
    return latencies, indicators


async def run(args):
    random.seed(7)
    binary = args.binary.resolve()
    scratch = binary.parent.parent.parent
    scratch.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix="engram-bench-", dir=scratch) as directory_name:
        directory = Path(directory_name)
        try:
            return await _run(args, binary, directory)
        except Exception:
            for log in directory.glob("*.log"):
                print(f"--- {log.name} ---\n{log.read_text(errors='replace')[-6000:]}", flush=True)
            raise


async def _run(args, binary, directory):
    token = secrets.token_urlsafe(32)
    vector_settings = {
        "vector": {
            "enabled": True, "base_url": "PLACEHOLDER", "model": "fake-embed",
            "dimensions": DIMENSIONS, "min_cosine": 0.35, "top_k": 30,
            "candidate_limit": 5000, "timeout_seconds": 30, "batch_size": 32,
            "embed_on_write": True,
        },
    }
    queries = [f"主题 {index % 23} 记忆" for index in range(args.concurrency)]
    with FakeEmbeddings() as fake:
        vector_settings["vector"]["base_url"] = fake.url
        started = time.perf_counter()
        server = Engram(binary, directory, "bench", token, vector_settings)
        try:
            await server.start()
            ids = await seed(server.base_url, token, args.count, args.write_concurrency)
            seeded = time.perf_counter() - started
            vector_rows = sqlite3.connect(directory / "bench.sqlite3").execute(
                "SELECT count(*) FROM memory_vectors"
            ).fetchone()[0]
            on, on_indicators = await measure(server.base_url, token, queries, args.concurrency, args.rounds)
        finally:
            server.stop()
        print(f"seeded {len(ids)} memories in {seeded:.1f}s, vectors={vector_rows}", flush=True)

    lexical_settings = {"vector": {"enabled": False}}
    server = Engram(binary, directory, "bench", token, lexical_settings)
    try:
        await server.start()
        off, off_indicators = await measure(server.base_url, token, queries, args.concurrency, args.rounds)
    finally:
        server.stop()

    for label, values, indicators in (("vector", on, on_indicators), ("lexical", off, off_indicators)):
        print(
            f"{label:8s} n={len(values):4d} p50={percentile(values, 0.5):7.2f}ms "
            f"p95={percentile(values, 0.95):7.2f}ms max={max(values):7.2f}ms "
            f"mean={sum(values) / len(values):7.2f}ms indicators={sorted(indicators, key=str)}",
            flush=True,
        )


def main():
    project_root = Path(__file__).resolve().parent.parent
    binary_name = "engram.exe" if os.name == "nt" else "engram"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=project_root / "target" / "debug" / binary_name)
    parser.add_argument("--count", type=int, default=2048)
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--concurrency", type=int, default=8)
    parser.add_argument("--write-concurrency", type=int, default=8)
    args = parser.parse_args()
    asyncio.run(run(args))


if __name__ == "__main__":
    main()
