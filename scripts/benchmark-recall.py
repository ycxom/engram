# /// script
# requires-python = ">=3.10"
# dependencies = ["mcp==1.26.0", "httpx>=0.27,<1"]
# ///
"""Compare separate and joint AstrBot HTTP lookup using a fresh local SQLite database.

From the repository root: cargo build --locked && uv run scripts/benchmark-recall.py
Use --mode both for the legacy separate/joint comparison or --mode all to
also score the server's grouped ranking in full and compact form.

Each path gets the same per-branch limit and Unicode character budget. The unit
of relevance is a memory ID, including memories found via an original message.
Separate/joint interleave summary and source ranks (summary first on ties).
Ranked/compact use the server's ranked array directly. Macro recall@3 and @5
include budget-constrained positives and exclude queries without a relevant
memory. False returns count all non-gold IDs in the top five once per fixture.
First-correct positions are one-based within the top five. No-result rates
count empty top fives across all queries and across negative queries only.
Response bytes sum the HTTP response bodies for one logical lookup.
P95 is nearest-rank wall time per logical lookup, including sequential HTTP,
JSON decoding and merging. Setup and the first warm-up pass are excluded.
After timing, a separate lookup requests a two-character snippet, follows its
source locator, and verifies the complete original message and HTTP call count.
"""

import argparse
import asyncio
import json
import math
import os
import runpy
import secrets
from collections import Counter
from dataclasses import dataclass
from itertools import zip_longest
from pathlib import Path
from statistics import mean
from tempfile import TemporaryDirectory
from time import perf_counter_ns

import httpx

http_server = runpy.run_path(str(Path(__file__).with_name("mcp-smoke.py")))["http_server"]

# key, conversation, summary, verbatim source. Names and sender are deliberately
# reused across rooms, so a lookup missing its scope can return plausible hits.
RECORDS = [
    ("zh", "east", "蓝色指南针存放在二层", "我把它放到柜子里了。"),
    ("ja", "east", "折り紙の見本は緑の箱にあります", "折り紙を確認しました。"),
    ("fr", "east", "Le café préféré est le moka.", "Je prendrai un moka."),
    ("en", "east", "The gearbox requires graphite lubricant.", "Please use dry lubricant."),
    ("name-east", "east", "Mika borrows a telescope.", "Mika wants to see Saturn."),
    ("name-west", "west", "Mika borrows a violin.", "Mika rehearses this evening."),
    ("serial", "east", "收货时核对箱体标记", "出厂编号是 ＺＱ４８７２，请保管。"),
    (
        "budget",
        "east",
        "Frostline delivery requires refrigerated containers.",
        "Keep the vehicle cool.",
    ),
    ("lunar-1", "east", "Lunar telescope inspection", "Inspect lunar optics"),
    ("lunar-2", "east", "Lunar telescope itinerary", "Schedule for telescope calibration"),
    ("noise-1", "east", "Lunar food supplies", "Order bread."),
    ("noise-2", "east", "Lunar medical supplies", "Order bandages."),
    ("noise-3", "east", "Lunar sleeping quarters", "Check bedding."),
    ("noise-4", "east", "Lunar crew roster", "Check staffing."),
    ("repair", "east", "冷库除霜前请关闭铜阀。", "上次按这个顺序停机。"),
    ("cooler", "east", "冷库照明已修复。", "换过灯泡。"),
    ("valve", "east", "铜阀存放于工具架。", "盘点已结束。"),
    ("cold-noise", "east", "冷库容量和库存已经登记。", "冷库 冷库 冷库 冷库 冷库"),
    ("ticket", "east", "交接工单 FQ9K117 的封签要留存。", "由值班员签字。"),
    ("other-ticket", "east", "交接工单 FQ9K118 已签收。", "包裹到站了。"),
    ("trigger", "east", "手动关闭北侧电闸。", "切换前穿戴绝缘手套。"),
    ("dispatch", "east", "备件寄到仓库。", "交接工单编号为 NFC7325。"),
    ("dispatch-noise", "east", "交接工单统计更新了。", "交接工单总数增加。"),
    ("long", "east", "值班员已签字。" * 50 + "最后一页记录了云雀航线。", "请查看值班日志。"),
]

TRIGGERS = {"trigger": "机房出现琥珀警报时"}
# Six distinct messages exceed the source branch's hit limit. Repeating a term
# across turns in one memory should not crowd other relevant memories out.
EXTRA_MESSAGES = {"dispatch-noise": [f"第{i}次复核交接工单。" for i in range(1, 7)]}


@dataclass(frozen=True)
class Case:
    name: str
    query: str
    gold: tuple[str, ...]
    room: str = "east"
    budget: int = 500


CLIPPED_SERIAL = Case("clipped source", "zq4872", ("serial",), budget=2)

CASES = [
    Case("Chinese", "指南针", ("zh",)),
    Case("Japanese", "折り紙", ("ja",)),
    Case("French NFKC", "cafe\u0301", ("fr",)),
    Case("English", "gearbox", ("en",)),
    Case("same name east", "Mika", ("name-east",)),
    Case("same name west", "Mika", ("name-west",), room="west"),
    Case("source only", "zq4872", ("serial",)),
    Case("source in other room", "zq4872", (), room="west"),
    Case("full budget", "Frostline", ("budget",)),
    Case("insufficient summary budget", "Frostline", ("budget",), budget=3),
    CLIPPED_SERIAL,
    Case("rank cutoff", "lunar telescope", ("lunar-1", "lunar-2")),
    Case("Chinese multi-term", "冷库 铜阀 除霜", ("repair",)),
    Case("rare summary ID", "交接工单 FQ9K117", ("ticket",)),
    Case("unknown rare ID with common topic", "交接工单 FQ9K119", ()),
    Case("unknown multi-term combination", "冷库 琥珀警报", ()),
    Case("wholly absent topic", "黑曜石天文台", ()),
    Case("trigger only", "琥珀警报", ("trigger",)),
    Case("source ID versus repeated topic", "交接工单 NFC7325", ("dispatch",)),
    Case("long summary", "云雀航线", ("long",)),
    Case("long summary tight budget", "云雀航线", ("long",), budget=24),
]


def scope(room):
    return {"adapter": "eval", "conversation": room, "persona": "default", "sender": "mika"}


async def post(client, endpoint, body, response_sizes=None):
    response = await client.post(endpoint, json=body)
    response.raise_for_status()
    if response_sizes is not None:
        response_sizes.append(len(response.content))
    return response.json()


@dataclass
class Lookup:
    top: list
    summaries: dict
    sources: dict
    groups: list | None
    response_bytes: int


async def lookup(client, mode, case, calls):
    common = {"scope": scope(case.room), "query": case.query}
    sizes = []
    groups = None
    if mode != "separate":
        calls["search"] += 1
        result = await post(
            client,
            "search",
            {
                **common,
                **({"compact": True} if mode in ("compact", "strict") else {}),
                **({"strict": True} if mode == "strict" else {}),
                "summary_limit": 5,
                "source_limit": 5,
                "summary_max_chars": case.budget,
                "source_max_chars": case.budget,
            },
            sizes,
        )
        summaries, sources = result["summaries"], result["sources"]
        if mode in ("ranked", "compact", "strict"):
            groups = result["ranked"]
    else:
        args = {**common, "limit": 5, "max_chars": case.budget}
        calls["recall"] += 1
        summaries = await post(client, "recall", args, sizes)
        calls["search_sources"] += 1
        sources = await post(client, "search_sources", args, sizes)

    if groups is None:
        summary_ids = [hit["memory"]["id"] for hit in summaries["hits"]]
        source_ids = [hit["memory_id"] for hit in sources["hits"]]
        ranks = zip_longest(summary_ids, source_ids)
        top = list(dict.fromkeys(key for pair in ranks for key in pair if key is not None))[:5]
    else:
        top = [g["memory_id"] for g in groups][:5]
    return Lookup(top, summaries, sources, groups, sum(sizes))


def inspect(mode, case, result, labels, rooms):
    summaries, sources = result.summaries, result.sources
    ranked = [labels[key] for key in result.top]
    if result.groups is not None:
        if len(result.groups) > 5 or len(ranked) != len(set(ranked)):
            raise ValueError(f"{case.name}: invalid size or duplicate IDs in grouped hits")
        for group in result.groups:
            if not (group["summary"] or group["source"]):
                raise ValueError(f"{case.name}: grouped hit lacks evidence: {group}")
            if group["source"] and group["source"]["memory_id"] != group["memory_id"]:
                raise ValueError(f"{case.name}: source points to a different memory: {group}")
    if mode in ("compact", "strict"):
        if any("content" in hit["memory"] for hit in summaries["hits"]):
            raise ValueError(f"{case.name}: compact hits include a full memory body")
        summary_text = [hit["snippet"] for hit in summaries["hits"]]
    else:
        summary_text = [hit["memory"]["content"] for hit in summaries["hits"]]
    snippets = [hit["snippet"] for hit in sources["hits"]]
    for branch, texts in [(summaries, summary_text), (sources, snippets)]:
        if len(texts) > 5 or not (sum(map(len, texts)) == branch["used_chars"] <= case.budget):
            raise ValueError(
                f"{case.name}: incorrect branch character accounting or hit limit: {branch}"
            )
    gold = set(case.gold)
    return {
        "case": case.name,
        "gold": case.gold,
        "top5": ranked,
        "first_correct_rank": next((i for i, label in enumerate(ranked, 1) if label in gold), None),
        "no_result": not ranked,
        "recall_at_3": len(gold.intersection(ranked[:3])) / len(gold) if gold else None,
        "recall_at_5": len(gold.intersection(ranked)) / len(gold) if gold else None,
        "false_returns": len(set(ranked) - gold),
        "cross_room_returns": sum(rooms[label] != case.room for label in ranked),
        "summary_chars": summaries["used_chars"],
        "source_chars": sources["used_chars"],
        "response_bytes": result.response_bytes,
    }


async def verify_exact_source(client, mode, labels):
    calls = Counter()
    result = await lookup(client, mode, CLIPPED_SERIAL, calls)
    summaries, sources = result.summaries, result.sources
    if summaries["hits"] or len(sources["hits"]) != 1:
        raise ValueError(f"{mode}: expected the serial number only in the original message")
    if result.groups is None:
        hit = sources["hits"][0]
        memory_id = hit["memory_id"]
    else:
        group, = result.groups
        hit = group["source"]
        memory_id = group["memory_id"]
    if labels[memory_id] != "serial" or len(hit["snippet"]) != CLIPPED_SERIAL.budget:
        raise ValueError(f"{mode}: expected a clipped snippet for the serial number")
    calls["evidence"] += 1
    evidence = await post(
        client,
        "evidence",
        {
            "scope": scope(CLIPPED_SERIAL.room),
            "id": memory_id,
            "source_seq": hit["source_seq"],
        },
    )
    original = next(source for key, _, _, source in RECORDS if key == "serial")
    expected = {"batch_id": "serial", "id": "m-serial", "role": "user", "content": original}
    if evidence != {"id": memory_id, "messages": [expected], "next_after": None}:
        raise ValueError(f"{mode}: the exact source lookup did not return the full original")
    return {
        "http_calls": dict(calls),
        "total_calls": sum(calls.values()),
        "verified_message": expected,
    }


async def evaluate(client, repeats, modes):
    labels = {}
    rooms = {}
    for key, room, summary, source in RECORDS:
        messages = [{"id": "m-" + key, "role": "user", "content": source}]
        for index, text in enumerate(EXTRA_MESSAGES.get(key, []), 1):
            messages.append({"id": f"m-{key}-{index}", "role": "user", "content": text})
        saved = await post(
            client,
            "remember",
            {
                "scope": scope(room),
                "batch_id": key,
                "summary": summary,
                "when_to_read": TRIGGERS.get(key),
                "messages": messages,
            },
        )
        if not saved["created"] or saved["id"] in labels:
            raise ValueError(f"Fixture memory was not uniquely created: {key}")
        labels[saved["id"]] = key
        rooms[key] = room

    references = {}
    branch_references = {}
    rows = {mode: [] for mode in modes}
    times = {mode: [] for mode in modes}
    counts = {mode: Counter() for mode in modes}
    for iteration in range(repeats + 1):
        for index, case in enumerate(CASES):
            for mode in modes if (index + iteration) % 2 == 0 else reversed(modes):
                calls = counts[mode] if iteration else Counter()
                start = perf_counter_ns()
                result = await lookup(client, mode, case, calls)
                elapsed = (perf_counter_ns() - start) / 1e6
                if iteration:
                    times[mode].append(elapsed)
                else:
                    rows[mode].append(inspect(mode, case, result, labels, rooms))
                # Compare full ranked branches, including the exact source locator
                # and snippet. Equal top-five IDs alone can mask a missing source.
                if mode not in ("compact", "strict"):
                    branches = (result.summaries, result.sources)
                    if branches != branch_references.setdefault(case.name, branches):
                        raise ValueError(f"{case.name}: full branches differ between paths")
                if result != references.setdefault((case.name, mode), result):
                    raise ValueError(f"{case.name}: {mode} differs between repetitions")

    report = {}
    for mode in modes:
        data = rows[mode]
        samples = sorted(times[mode])
        recalls = [r["recall_at_5"] for r in data if r["recall_at_5"] is not None]
        first_ranks = [r["first_correct_rank"] for r in data if r["first_correct_rank"] is not None]
        negatives = [r for r in data if not r["gold"]]
        report[mode] = {
            "cases": data,
            "macro_recall_at_3": mean(r["recall_at_3"] for r in data if r["gold"]),
            "macro_recall_at_5": mean(recalls),
            "positive_queries": len(recalls),
            "no_result_rate": mean(r["no_result"] for r in data),
            "negative_queries": len(negatives),
            "negative_no_result_rate": mean(r["no_result"] for r in negatives),
            "mean_first_correct_rank_when_found": mean(first_ranks) if first_ranks else None,
            "mean_response_bytes": round(mean(r["response_bytes"] for r in data), 1),
            "false_returns": sum(r["false_returns"] for r in data),
            "cross_room_returns": sum(r["cross_room_returns"] for r in data),
            "timed_queries": len(samples),
            "http_calls": dict(counts[mode]),
            "calls_per_query": sum(counts[mode].values()) / len(samples),
            "p95_ms": round(samples[math.ceil(0.95 * len(samples)) - 1], 3),
            "exact_source_lookup": await verify_exact_source(client, mode, labels),
        }
    return report


async def main(args):
    modes = {"both": ["separate", "joint"], "all": ["separate", "joint", "ranked", "compact", "strict"]}.get(
        args.mode, [args.mode]
    )
    token = secrets.token_hex(24)
    # Keep scores deterministic across second boundaries, including typed memories.
    settings = {"lifecycle": {"enabled": False}, "search": {"freshness_decay": 0.0}}
    scratch = Path(__file__).resolve().parents[1] / "target"
    scratch.mkdir(exist_ok=True)
    with TemporaryDirectory(prefix="engram-recall-", dir=scratch) as directory:
        db = Path(directory) / "recall.db"
        async with http_server(
            args.binary.resolve(), db, "eval", secrets.token_hex(24), token, settings=settings
        ) as (url, _):
            async with httpx.AsyncClient(
                base_url=url + "/astrbot/",
                trust_env=False,
                headers={"Authorization": f"Bearer {token}"},
            ) as client:
                report = await evaluate(client, args.repeats, modes)
    print(json.dumps(report, indent=2, ensure_ascii=True))
    if any(row["cross_room_returns"] for row in report.values()):
        raise SystemExit("A search returned memories from another conversation")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    binary = "engram.exe" if os.name == "nt" else "engram"
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path(__file__).resolve().parents[1] / "target" / "debug" / binary,
    )
    parser.add_argument(
        "--repeats", type=int, default=10, help="Timed passes after one warm-up (default 10)"
    )
    parser.add_argument("--mode", choices=["both", "separate", "joint", "ranked", "compact", "strict", "all"], default="both",
                        help="strict uses the same compact ranked response as compact, with all terms required")
    args = parser.parse_args()
    if args.repeats < 1 or not args.binary.is_file():
        parser.error(
            "Use a positive repeat count and build Engram with cargo build --locked or supply --binary"
        )
    asyncio.run(main(args))
