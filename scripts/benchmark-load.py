# /// script
# requires-python = ">=3.10"
# dependencies = ["mcp==1.26.0", "httpx>=0.27,<1"]
# ///
"""Benchmark scoped AstrBot lookups over loopback HTTP against private SQLite copies.

Run from the repository root with `cargo build --locked` and
`uv run scripts/benchmark-load.py`. Latencies are nearest-rank percentiles of
logical lookups through JSON decoding, excluding fixture checks. Byte counts
cover response bodies only. The concurrent workloads run synchronized waves;
read/write adds one new matching memory in another room per wave. All paths
start from the same seed, with equal read budgets and identical warm-up waves.
"""

import argparse
import asyncio
import json
import math
import os
import runpy
import secrets
import sqlite3
from contextlib import asynccontextmanager, closing
from pathlib import Path
from statistics import mean
from tempfile import TemporaryDirectory
from time import perf_counter

import httpx

http_server = runpy.run_path(str(Path(__file__).with_name("mcp-smoke.py")))["http_server"]
MODES = ("sequential", "parallel", "joint")
SCOPE = {"adapter": "eval", "conversation": "target", "persona": "default", "sender": "mika"}
QUERY = {"scope": SCOPE, "query": "Mika"}
BRANCH = {**QUERY, "limit": 5, "max_chars": 500}
JOINT = {**QUERY, "summary_limit": 5, "source_limit": 5, "summary_max_chars": 500, "source_max_chars": 500}


@asynccontextmanager
async def server(binary, db, readers):
    token = secrets.token_hex(24)
    async with http_server(binary, db, "load", secrets.token_hex(24), token,
                           settings={"search": {"freshness_decay": 0.0}}) as (url, _):
        connections = readers * 2 + 1
        async with httpx.AsyncClient(
            base_url=url + "/astrbot/", trust_env=False, timeout=60,
            headers={"Authorization": f"Bearer {token}", "Accept-Encoding": "identity"},
            limits=httpx.Limits(max_connections=connections, max_keepalive_connections=connections),
        ) as client:
            yield client


async def remember(client, room, key, summary_name="Mika", source_name="Mika"):
    response = await client.post("remember", json={
        "scope": {**SCOPE, "conversation": room}, "batch_id": key,
        "summary": f"{summary_name} recorded parcel {key}.",
        "messages": [{"id": key, "role": "user", "content": f"{source_name} received parcel {key}."}],
    })
    response.raise_for_status()
    result = response.json()
    if not result["created"]:
        raise ValueError(f"Fixture {key} was not created")
    return result["id"]


async def lookup(client, mode):
    start = perf_counter()
    if mode == "joint":
        response = await client.post("search", json=JOINT)
        response.raise_for_status()
        payload = response.json()
        branches = payload["summaries"], payload["sources"]
        size = len(response.content)
    else:
        if mode == "parallel":
            responses = await asyncio.gather(client.post("recall", json=BRANCH),
                                             client.post("search_sources", json=BRANCH))
        else:
            responses = [await client.post(endpoint, json=BRANCH) for endpoint in ("recall", "search_sources")]
        for response in responses:
            response.raise_for_status()
        branches = tuple(response.json() for response in responses)
        size = sum(len(response.content) for response in responses)
    return (perf_counter() - start) * 1000, size, branches


async def seed(client, args):
    shared = await remember(client, "target", "both")
    summary = await remember(client, "target", "summary", source_name="someone")
    source = await remember(client, "target", "source", summary_name="someone")
    for start in range(0, args.foreign_records, args.readers):
        await asyncio.gather(*(remember(client, f"other-{i % args.foreign_rooms}", f"seed-{i}")
                               for i in range(start, min(start + args.readers, args.foreign_records))))
    _, _, reference = await lookup(client, "sequential")
    actual = ([hit["memory"]["id"] for hit in reference[0]["hits"]],
              [hit["memory_id"] for hit in reference[1]["hits"]])
    if any(sorted(ids) != sorted(expected) for ids, expected in zip(actual, ([shared, summary], [shared, source]))):
        raise ValueError(f"Seed lookup failed expected scoped branch membership: {actual}")
    return reference


async def measure(client, mode, scenario, args, reference):
    readers = 1 if scenario == "single" else args.readers
    warmup = await asyncio.gather(*(lookup(client, mode) for _ in range(readers)))
    if any(branches != reference for _, _, branches in warmup):
        raise ValueError(f"{scenario}/{mode}: warm-up branch mismatch")
    times, sizes = [], []
    writes = 0
    for start in range(0, args.samples, readers):
        calls = [lookup(client, mode) for _ in range(min(readers, args.samples - start))]
        if scenario == "read_write":
            _, *results = await asyncio.gather(remember(client, "writer-room", f"write-{writes}"), *calls)
            writes += 1
        else:
            results = await asyncio.gather(*calls)
        for elapsed, size, branches in results:
            if branches != reference:
                raise ValueError(f"{scenario}/{mode}: ranked branch content or isolation changed at wave {start}")
            times.append(elapsed)
            sizes.append(size)
    times.sort()
    return {"scenario": scenario, "mode": mode, "readers": readers, "writes": writes, "samples": len(times),
            "p95_ms": round(times[math.ceil(len(times) * .95) - 1], 3),
            "p99_ms": round(times[math.ceil(len(times) * .99) - 1], 3),
            "mean_body_bytes": round(mean(sizes), 2), "http_reads_per_lookup": 1 if mode == "joint" else 2}


async def main(args):
    rows = []
    scratch = Path(__file__).resolve().parents[1] / "target"
    scratch.mkdir(exist_ok=True)
    with TemporaryDirectory(prefix="engram-load-", dir=scratch) as directory:
        initial = Path(directory) / "seed.db"
        async with server(args.binary, initial, args.readers) as client:
            reference = await seed(client, args)
        for index, scenario in enumerate(("single", "concurrent", "read_write")):
            for mode in MODES[index:] + MODES[:index]:
                db = initial.with_name(f"{scenario}-{mode}.db")
                with closing(sqlite3.connect(initial)) as source, closing(sqlite3.connect(db)) as target:
                    source.backup(target)
                async with server(args.binary, db, args.readers) as client:
                    rows.append(await measure(client, mode, scenario, args, reference))
    print(json.dumps({"binary": str(args.binary), "foreign_rooms": args.foreign_rooms,
                      "foreign_records": args.foreign_records, "target_records": 3,
                      "branch_mismatches": 0, "cross_room_hits": 0, "results": rows}, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    binary = "engram.exe" if os.name == "nt" else "engram"
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/debug" / binary)
    parser.add_argument("--samples", type=int, default=240, help="Logical lookups per mode and scenario")
    parser.add_argument("--readers", type=int, default=8)
    parser.add_argument("--foreign-records", type=int, default=2048)
    parser.add_argument("--foreign-rooms", type=int, default=128)
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if not args.binary.is_file() or min(args.samples, args.readers, args.foreign_records, args.foreign_rooms) < 1:
        parser.error("Supply an existing binary and positive counts")
    if args.foreign_rooms > args.foreign_records:
        parser.error("Each foreign room needs at least one foreign record")
    asyncio.run(main(args))
