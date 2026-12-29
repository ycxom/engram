# /// script
# requires-python = ">=3.10"
# dependencies = ["mcp==1.26.0", "httpx>=0.27,<1"]
# ///
"""Exercise Engram with the official MCP SDK and a disposable database."""

import argparse
import asyncio
import json
import os
import secrets
import socket
import sqlite3
import subprocess
import threading
from contextlib import asynccontextmanager
from datetime import timedelta
from functools import partial
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory

import httpx
from mcp import ClientSession, StdioServerParameters
from mcp.client.sse import sse_client
from mcp.client.stdio import stdio_client
from mcp.client.streamable_http import streamable_http_client
from mcp.shared.exceptions import McpError
from mcp.types import TextContent

TOOLS = {"memory_write", "memory_get", "memory_update", "memory_versions", "memory_search", "memory_list", "memory_delete", "memory_related", "person_profile"}
CALL_TIMEOUT = timedelta(seconds=10)

# 少量同义词先归一成同一个词，再按字符二元组哈希累加到固定维度向量里，
# 这样「拿铁」和「咖啡 需要 手冲」词面完全不重叠、向量却几乎一致，可以确定性地验证向量路由。
EMBEDDING_SYNONYMS = {
    "单车": "bicycle", "自行车": "bicycle",
    "咖啡": "coffee", "拿铁": "coffee",
    "合同": "contract", "协议": "contract",
    "海边": "beach", "沙滩": "beach",
}
EMBEDDING_DIMENSIONS = 64


def fake_embedding(text):
    normalized = text.lower()
    for term, canonical in EMBEDDING_SYNONYMS.items():
        normalized = normalized.replace(term, canonical)
    vector = [0.0] * EMBEDDING_DIMENSIONS
    for index in range(len(normalized)):
        token = normalized[index:index + 2]
        digest = 2166136261
        for character in token:
            digest = ((digest ^ ord(character)) * 16777619) & 0xFFFFFFFF
        vector[digest % EMBEDDING_DIMENSIONS] += 1.0
    norm = sum(value * value for value in vector) ** 0.5
    return [value / norm for value in vector]


class _EmbeddingHandler(BaseHTTPRequestHandler):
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
                {"object": "embedding", "index": index, "embedding": fake_embedding(text)}
                for index, text in enumerate(inputs)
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
    """确定性 OpenAI 兼容 embeddings 服务，随上下文退出清理。"""

    def __init__(self):
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), _EmbeddingHandler)
        self._server.daemon_threads = True
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def url(self):
        return f"http://127.0.0.1:{self._server.server_address[1]}/v1"

    def __enter__(self):
        self._thread.start()
        return self

    def stop(self):
        if self._thread.is_alive():
            self._server.shutdown()
            self._server.server_close()
            self._thread.join(timeout=5)

    def __exit__(self, *_exc):
        self.stop()


def config_args(db, namespace, *, http=None, settings=None):
    config = {"db": db.name, "namespace": namespace}
    if http is not None:
        config.update(transport="http", http=http)
    if settings is not None:
        config["settings"] = settings
    path = db.parent / f"{namespace}-config.json"
    path.write_text(json.dumps(config), encoding="utf-8")
    return ["--config", str(path)]


@asynccontextmanager
async def connect(transport):
    async with transport as streams:
        async with ClientSession(*streams[:2], read_timeout_seconds=CALL_TIMEOUT) as session:
            await session.initialize()
            yield session


async def call(session, tool, **arguments):
    result = await session.call_tool(tool, arguments)
    assert not result.isError, (tool, result)
    if result.structuredContent is not None:
        return result.structuredContent
    assert len(result.content) == 1 and isinstance(result.content[0], TextContent), result
    return json.loads(result.content[0].text)


async def exercise(session, label):
    tools = await session.list_tools()
    names = {tool.name for tool in tools.tools}
    assert TOOLS <= names, (label, TOOLS - names)
    assert await call(session, "person_profile", profile_id="unknown") == {}

    query = f"蓝色指南针 {label}"
    content = f"{query} 放在二层"
    trigger = f"contexttrigger {label}"
    first = await call(session, "memory_write", content=content, importance=0.4, when_to_read=trigger)
    assert first["content"] == content and first["kind"] == "fact", first
    assert first["reinforcement"] == 1, first
    equivalent = content.upper().replace(" ", "  ")
    repeated = await call(session, "memory_write", content=equivalent, kind="fact", importance=0.8)
    memory_id = first["id"]
    assert repeated["id"] == memory_id and repeated["reinforcement"] == 2, repeated
    saved = await call(session, "memory_get", id=memory_id)
    assert saved["content"] == content and saved["importance"] == 0.8, saved

    search = await call(session, "memory_search", query=query, limit=1, max_chars=500, kind="fact")
    assert [hit["memory"]["id"] for hit in search["hits"]] == [memory_id], search
    assert search["used_chars"] == len(content), search
    tight = await call(session, "memory_search", query=query, max_chars=1, kind="fact")
    assert tight["budget_truncated"] and tight["hits"] == [], tight
    compact = await call(session, "memory_search", query=query, max_chars=1, limit=1, kind="fact", compact=True)
    brief = compact["hits"][0]
    assert brief["memory"]["id"] == memory_id and brief["truncated"], brief
    assert "content" not in brief["memory"] and compact["used_chars"] == len(brief["snippet"]) == 1, brief
    assert (await call(session, "memory_get", id=brief["memory"]["id"]))["content"] == content
    contextual = (await call(session, "memory_search", query="contexttrigger", limit=20))["hits"]
    matched = next(hit for hit in contextual if hit["memory"]["id"] == memory_id)
    assert matched["matched_field"] == "when_to_read" and matched["snippet"] == trigger, matched

    temporary = await call(session, "memory_write", content=f"待删除 {label}", kind="fact", importance=0.4)
    listing = await call(session, "memory_list", limit=1, kind="fact")
    assert [memory["id"] for memory in listing["memories"]] == [temporary["id"]], listing
    cursor = listing["next_before_id"]
    assert isinstance(cursor, int), listing
    previous = await call(session, "memory_list", limit=1, before_id=cursor, kind="fact")
    assert [memory["id"] for memory in previous["memories"]] == [memory_id], previous

    for memory in (first, temporary, temporary):
        await call(session, "memory_get", id=memory["id"], session_id=label)
    related = (await call(session, "memory_related", id=memory_id))["items"]
    assert related == [{"id": temporary["id"], "kind": "fact", "content": temporary["content"], "weight": 0.8, "manual": False}], related
    deleted = await call(session, "memory_delete", id=temporary["id"])
    assert deleted["deleted"] is True, deleted
    missing = await session.call_tool("memory_get", {"id": temporary["id"]})
    assert missing.isError, missing
    key = "preferred_language"
    preference = await call(session, "memory_write", key=key, content="中文")
    same = await call(session, "memory_write", key=key, content="中文")
    assert same["id"] == preference["id"] and same["revision"] == preference["revision"]
    reader = await call(session, "memory_get", key=key)
    changed = await call(session, "memory_update", key=key, expected_revision=reader["revision"], content="English")
    assert changed["id"] == preference["id"] and changed["revision"] == reader["revision"] + 1
    stale = await session.call_tool("memory_update", {"key": key, "expected_revision": reader["revision"], "content": "Deutsch"})
    assert stale.isError and 'revision_conflict' in str(stale.content), stale
    history = await call(session, "memory_versions", id=changed["id"])
    assert history["items"][0]["content"] == "中文", history
    assert (await call(session, "memory_get", key=key))["content"] == "English"
    await call(session, "memory_delete", id=changed["id"])
    strict_query = {"query": "contexttrigger 指南针", "strict": True, "limit": 20}
    hits = (await call(session, "memory_search", **strict_query))["hits"]
    explanation = next(hit for hit in hits if hit["memory"]["id"] == memory_id)["matched_terms"]
    assert "contexttrigger" in explanation["when_to_read"] and explanation["content"], explanation
    partial = await call(session, "memory_search", query="contexttrigger fixtureabsent", strict=True)
    assert partial["hits"] == [], partial
    old = await call(session, "memory_write", content=f"historicalrota night {label}", valid_from="2019-01-01")
    new = await call(session, "memory_write", content=f"historicalrota day {label}", valid_from="2020-01-01",
                     valid_until="2021-01-01", supersedes_id=old["id"])
    for date, expected in [("2018-12-31", []), ("2019-12-31", [old["id"]]), ("2020-01-01", [new["id"]]), ("2021-01-01", [])]:
        result = await call(session, "memory_search", query="historicalrota", strict=True, as_of=date)
        assert [hit["memory"]["id"] for hit in result["hits"]] == expected, result
    for record in (new, old):
        await call(session, "memory_delete", id=record["id"])
    print(f"PASS {label}: tools, deduplication, contextual search, explicit-read links, pagination, deletion", flush=True)
    return memory_id, content


async def exercise_mem_type(session, label):
    """记忆类型契约：返回值带 mem_type、默认 factual、Planned 过期默认隐藏、非法值报错。"""
    token = f"typecheck{label}"
    planned = await call(session, "memory_write", content=f"{token} 计划", mem_type="planned",
                         valid_from="2000-01-01", valid_until="2000-01-02")
    assert planned["mem_type"] == "planned", planned
    defaulted = await call(session, "memory_write", content=f"{token} 默认")
    assert defaulted["mem_type"] == "factual", defaulted
    episodic = await call(session, "memory_write", content=f"{token} 事件", mem_type="episodic")
    assert episodic["mem_type"] == "episodic", episodic
    visible = [hit["memory"]["id"] for hit in (await call(session, "memory_search", query=token))["hits"]]
    assert planned["id"] not in visible and episodic["id"] in visible, visible
    expired = [hit["memory"]["id"] for hit in
               (await call(session, "memory_search", query=token, include_expired=True))["hits"]]
    assert planned["id"] in expired, expired
    listing = await call(session, "memory_list", include_expired=True)
    assert planned["id"] in [memory["id"] for memory in listing["memories"]], listing
    changed = await call(session, "memory_update", id=defaulted["id"], content=f"{token} 改名",
                         expected_revision=defaulted["revision"], mem_type="preference")
    assert changed["mem_type"] == "preference", changed
    rejected = await session.call_tool("memory_write", {"content": token, "mem_type": "someday"})
    assert rejected.isError and "invalid mem_type" in str(rejected.content), rejected
    for memory in (planned, episodic, defaulted):
        await call(session, "memory_delete", id=memory["id"])
    print(f"PASS {label}: memory types, per-type defaults and expired-plan filtering", flush=True)


@asynccontextmanager
async def http_server(binary, db, namespace, token, adapter_token=None, admin_login=None, settings=None):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    base_url = f"http://127.0.0.1:{port}"
    http = {"bind": f"127.0.0.1:{port}", "mcp_token": token, "astrbot_token": adapter_token, "admin_login": admin_login}
    config_path = db.parent / f"{namespace}-config.json"
    command = [str(binary), *config_args(db, namespace, http=http, settings=settings)]
    log_path = db.parent / "http.log"
    with log_path.open("wb") as log:
        process = subprocess.Popen(command, stdout=log, stderr=log)
    try:
        deadline = asyncio.get_running_loop().time() + 10
        async with httpx.AsyncClient(trust_env=False, timeout=1) as client:
            while process.poll() is None and asyncio.get_running_loop().time() < deadline:
                try:
                    response = await client.get(f"{base_url}/health")
                    if response.status_code == 200:
                        break
                except httpx.RequestError:
                    pass
                await asyncio.sleep(0.1)
            else:
                raise RuntimeError(f"Engram HTTP startup failed at {base_url}:\n{log_path.read_text(errors='replace')}")
        yield base_url, config_path
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)


def local_stdio(binary, db, namespace):
    return stdio_client(StdioServerParameters(command=str(binary), args=config_args(db, namespace)))


async def verify_auth(client, base_url):
    for path in ("/mcp", "/sse"):
        for credentials in ({}, {"Authorization": "Bearer wrong-token"}):
            headers = {"Accept": "text/event-stream", **credentials}
            async with client.stream("GET", base_url + path, headers=headers) as response:
                assert response.status_code == 401, (path, response.status_code)
    print("PASS HTTP bearer authentication and public health endpoint", flush=True)


async def exercise_bot_api(client, base_url, token, adapter_token):
    scope = {"adapter": "test-platform", "conversation": "group:17", "persona": "test-persona", "sender": "alice"}
    other_scopes = [{**scope, key: "unrelated"} for key in scope]
    query = "海蓝指南针 AstrBot"
    summary = f"{query} 放在二层"
    messages = [
        {"id": f"turn-{i}", "role": "user" if i % 2 == 0 else "assistant", "content": f"原始消息 {i}"}
        for i in range(6)
    ]
    source_query = "ＺＱ４８７２"
    messages[0]["content"] += " 冷库"
    messages[1]["content"] += " 琥珀警报"
    messages[2]["content"] += " ﬃ" * 150 + f"\n设备编号 {source_query}\n  保留空格。" + " 尾" * 160
    window = {"scope": scope, "batch_id": "window-a", "summary": summary, "messages": messages, "when_to_read": "privateastrbottrigger"}

    async def post(path, body):
        response = await client.post(
            f"{base_url}/engram/{path}", json=body,
            headers={"Authorization": f"Bearer {adapter_token}"},
        )
        return response

    auth = {"Authorization": f"Bearer {adapter_token}"}
    for prefix in ("engram", "astrbot"):
        url = f"{base_url}/{prefix}/remember"
        for headers in ({}, {"Authorization": f"Bearer {token}"}):
            response = await client.post(url, json=window, headers=headers)
            assert response.status_code == 401, response.text
        for forbidden in ({"Origin": base_url}, {"Host": "elsewhere.invalid"}):
            response = await client.post(url, json=window, headers={**auth, **forbidden})
            assert response.status_code == 403, response.text
    response = await client.get(f"{base_url}/mcp", headers={"Authorization": f"Bearer {adapter_token}"})
    assert response.status_code == 401, response.text
    bad = await post("remember", {**window, "messages": [messages[0], messages[0]]})
    assert bad.status_code == 400, bad.text
    attempts = await asyncio.gather(
        post("remember", window),
        client.post(f"{base_url}/astrbot/remember", json=window, headers=auth),
    )
    assert all(item.is_success for item in attempts), [item.text for item in attempts]
    results = [item.json() for item in attempts]
    assert sorted(item["created"] for item in results) == [False, True], results
    memory_id = results[0]["id"]
    assert results[1]["id"] == memory_id, results
    own = (await post("recall", {"scope": scope, "query": query})).json()
    assert [hit["memory"]["id"] for hit in own["hits"]] == [memory_id], own
    assert own["hits"][0]["memory"]["reinforcement"] == 1, own
    minimal = (await post("recall", {"scope": scope, "query": query, "max_chars": 2, "compact": True})).json()
    locator = minimal["hits"][0]
    assert locator["truncated"] and locator["memory"]["id"] == memory_id and minimal["used_chars"] <= 2, minimal
    readback = await post("get", {"scope": scope, "id": locator["memory"]["id"]})
    assert readback.is_success and readback.json()["content"] == summary, readback.text
    recent = await post("recent", {"scope": scope, "limit": 5})
    assert recent.is_success and [item["id"] for item in recent.json()] == [memory_id], recent.text
    assert [item["id"] for item in (await post("recent", {"scope": scope, "kind": "summary"})).json()] == [memory_id]
    assert (await post("recent", {"scope": scope, "kind": "fact"})).json() == []
    assert (await post("recent", {"scope": other_scopes[0]})).json() == []
    assert (await post("recent", {"scope": scope, "kind": "bogus"})).status_code == 400
    assert (await post("recent", {"scope": scope, "limit": 0})).status_code == 400
    assert (await post("get", {"scope": scope, "channel": True, "id": memory_id})).status_code == 404
    tight = (await post("search", {"scope": scope, "query": query, "summary_max_chars": 2})).json()
    assert tight["summaries"]["budget_truncated"] and not tight["summaries"]["hits"], tight
    absent = (await post("recall", {"scope": scope, "query": "fixtureabsent"})).json()
    assert not absent["hits"] and not absent.get("budget_truncated", False), absent
    contextual = (await post("recall", {"scope": scope, "query": "privateastrbottrigger"})).json()
    assert contextual["hits"][0]["matched_field"] == "when_to_read", contextual
    for other in other_scopes:
        hidden_trigger = (await post("recall", {"scope": other, "query": "privateastrbottrigger"})).json()
        assert hidden_trigger["hits"] == [], hidden_trigger
        hidden = (await post("recall", {"scope": other, "query": query, "channel": True})).json()
        assert hidden["hits"] == [], hidden
        assert (await post("evidence", {"scope": other, "id": memory_id, "channel": True})).status_code == 404
        assert (await post("forget", {"scope": other, "id": memory_id})).json() == {"deleted": False}
    body = {"scope": scope, "id": memory_id}
    source_search = {"scope": scope, "query": "zq4872"}
    assert (await client.post(f"{base_url}/engram/search_sources", json=source_search)).status_code == 401
    assert (await post("recall", source_search)).json()["hits"] == []
    found = (await post("search_sources", {**source_search, "id": memory_id})).json()
    assert len(found["hits"]) == 1, found
    hit = found["hits"][0]
    assert hit["memory_id"] == memory_id and hit["message_id"] == "turn-2", hit
    assert source_query in hit["snippet"], hit
    combined = (await post("search", {**source_search, "compact": True})).json()
    best = combined["ranked"][0]
    assert best["memory_id"] == memory_id and best["source"]["source_seq"] == hit["source_seq"], best
    split_terms = {"scope": scope, "query": "冷库 琥珀警报"}
    assert (await post("search", split_terms)).json()["ranked"]
    strict = (await post("search", {**split_terms, "strict": True})).json()
    assert not strict["ranked"] and not strict["sources"]["hits"] and not strict["summaries"]["hits"], strict
    strict_source = (await post("search", {**source_search, "strict": True})).json()["ranked"][0]
    assert strict_source["source"]["source_seq"] == hit["source_seq"], strict_source
    assert "zq4872" in strict_source["source"]["matched_terms"]["source"], strict_source
    assert not (await post("search", {**source_search, "scope": other_scopes[0], "compact": True})).json()["ranked"]
    exact = {**body, "source_seq": hit["source_seq"]}
    assert (await post("evidence", exact)).json() == {
        "id": memory_id, "messages": [{"batch_id": "window-a", **messages[2]}], "next_after": None,
    }
    assert (await post("evidence", {**exact, "after": 1})).status_code == 400
    clipped = (await post("search_sources", {**source_search, "max_chars": 2})).json()
    assert len(clipped["hits"]) == 1 and clipped["used_chars"] == len(clipped["hits"][0]["snippet"]) == 2
    for other in other_scopes:
        assert (await post("search_sources", {**source_search, "scope": other})).json()["hits"] == []
        assert (await post("evidence", {**exact, "scope": other})).status_code == 404
    first = (await post("evidence", body)).json()
    assert len(first["messages"]) == 4 and first["next_after"], first
    second = (await post("evidence", {**body, "after": first["next_after"]})).json()
    assert second["next_after"] is None, second
    assert first["messages"] + second["messages"] == [
        {"batch_id": "window-a", **message} for message in messages
    ]
    shared = (await post("remember", {**window, "channel": True, "summary": f"频道公共 {query}"})).json()
    own_channel = (await post("recall", {"scope": scope, "query": query, "channel": True})).json()
    assert [hit["memory"]["id"] for hit in own_channel["hits"]] == [shared["id"]], own_channel
    assert (await post("evidence", {**body, "channel": True})).status_code == 404
    other_sender = other_scopes[-1]
    hidden = (await post("recall", {"scope": other_sender, "query": query})).json()
    assert hidden["hits"] == [], hidden
    visible = (await post("recall", {"scope": other_sender, "query": query, "channel": True})).json()
    assert [hit["memory"]["id"] for hit in visible["hits"]] == [shared["id"]], visible
    assert (await post("search_sources", {**source_search, "scope": other_sender, "channel": True})).json()["hits"][0]["memory_id"] == shared["id"]
    assert (await post("evidence", {**exact, "id": shared["id"], "channel": True})).status_code == 404
    second_window = {**window, "batch_id": "window-b", "messages": [{"role": "user", "id": "only-b", "content": "B-only fixturemarker"}]}
    assert (await post("remember", second_window)).json() == {"id": memory_id, "created": True, "mem_type": "factual"}
    withdrawal = {"scope": scope, "batch_id": "window-b"}
    assert not (await post("forget_batch", {**withdrawal, "scope": other_sender})).json()["deleted"]
    results = await asyncio.gather(post("forget_batch", withdrawal), post("forget_batch", withdrawal))
    receipts = [response.json() for response in results]
    assert sorted(r["deleted"] for r in receipts) == [False, True], receipts
    assert all(not r["summary_deleted"] for r in receipts), receipts
    assert (await post("search_sources", {"scope": scope, "query": "fixturemarker"})).json()["hits"] == []
    assert (await post("evidence", exact)).json()["messages"][0]["content"] == messages[2]["content"]
    assert (await post("forget", body)).json() == {"deleted": True}
    assert (await post("evidence", body)).status_code == 404
    assert (await post("evidence", exact)).status_code == 404
    assert (await post("search_sources", source_search)).json()["hits"] == []
    historical = {**window, "batch_id": "historical", "summary": "旧班次 rosterarchive",
                  "valid_from": "2020-03-01", "valid_until": "2020-04-01"}
    saved = await post("remember", historical)
    saved.raise_for_status()
    historical_id = saved.json()["id"]
    historical_search = {**source_search, "as_of": "2020-03-31", "strict": True}
    found = (await post("search", historical_search)).json()["ranked"]
    assert [row["memory_id"] for row in found] == [historical_id], found
    pointer = {"scope": scope, "id": historical_id, "source_seq": found[0]["source"]["source_seq"]}
    assert (await post("evidence", {**pointer, "as_of": "2020-03-31"})).json()["messages"][0]["id"] == "turn-2"
    assert (await post("evidence", {**pointer, "as_of": "2020-04-01"})).status_code == 404
    assert (await post("search", {**historical_search, "as_of": "2020-04-01"})).json()["ranked"] == []
    assert (await post("get", {"scope": scope, "id": historical_id})).status_code == 404
    assert (await post("forget", {"scope": scope, "id": historical_id})).json()["deleted"]
    print("PASS Engram bot API auth, isolation, cross-prefix deduplication, budget feedback, Unicode snippets, exact evidence, recent listing and scoped concurrent withdrawal", flush=True)
    return scope, query, shared["id"]


async def exercise_memorize(client, base_url, token, adapter_token):
    """主动记忆写入：/engram/memorize 的鉴权、校验、幂等、召回与跨范围隔离。"""
    scope = {"adapter": "memo-platform", "conversation": "dm:7", "persona": "memo-persona", "sender": "memo-sender"}
    headers = {"Authorization": f"Bearer {adapter_token}"}

    async def post(path, body):
        return await client.post(f"{base_url}/engram/{path}", json=body, headers=headers)

    anonymous = await client.post(f"{base_url}/engram/memorize", json={"scope": scope, "content": "无鉴权"})
    assert anonymous.status_code == 401, anonymous.text
    assert (await post("memorize", {"scope": scope, "content": ""})).status_code == 400
    assert (await post("memorize", {"scope": scope, "content": "x", "mem_type": "someday"})).status_code == 400

    marker = secrets.token_hex(4)
    body = {
        "scope": scope,
        "content": f"memorizecheck{marker} 生日 三月十四",
        "when_to_read": "memorizetrigger",
        "mem_type": "episodic",
        "valid_from": "2024-01-01",
        "valid_until": "2030-01-01",
        "dedupe_key": f"smoke-memo-{marker}",
    }
    first = await post("memorize", body)
    assert first.status_code == 200, first.text
    created = first.json()
    assert created["created"] is True and created["mem_type"] == "episodic", created

    # 同一 dedupe_key 重复提交：返回同一 id、created=false。
    again = (await post("memorize", body)).json()
    assert again["id"] == created["id"] and again["created"] is False, again

    full = (await post("get", {"scope": scope, "id": created["id"]})).json()
    assert full["kind"] == "fact" and full["content"] == body["content"], full
    assert (await post("get", {"scope": scope, "id": created["id"], "as_of": "2030-01-01"})).status_code == 404
    trigger = (await post("search", {"scope": scope, "query": "memorizetrigger"})).json()
    assert trigger["ranked"][0]["memory_id"] == created["id"], trigger
    assert trigger["ranked"][0]["summary"]["matched_field"] == "when_to_read", trigger
    brief = trigger["ranked"][0]
    assert brief["truncated"] and brief["content_chars"] == len(full["content"])
    assert all(brief[key] == full[key] for key in ("revision", "kind", "mem_type"))
    probe = {"scope": scope, "query": "memorizetrigger", "mode": "fast", "compact": True, "max_chars": 3}
    assert not (await post("recall", probe)).json()["hits"]
    assert (await post("recall", {**probe, "kinds": ["fact","summary"]})).json()["hits"][0]["memory"]["id"] == full["id"]
    for mem_type, expected in [("episodic", [full["id"]]), ("preference", [])]:
        typed = {**probe, "kinds": ["fact"], "mem_type": mem_type}
        assert [h["memory"]["id"] for h in (await post("recall", typed)).json()["hits"]] == expected
    for kinds in ([], ["bogus"], ["fact", "fact"]):
        assert (await post("recall", {**probe, "kinds": kinds})).status_code == 400
    body_text = f"memorizecheck{marker}"
    hit = next(row for row in (await post("search", {"scope": scope, "query": body_text})).json()["ranked"]
               if row["memory_id"] == created["id"])
    assert "生日" in hit["summary"]["snippet"], hit
    found = (await post("search", {"scope": scope, "query": f"memorizecheck{marker}"})).json()
    assert any(row["memory_id"] == created["id"] for row in found["ranked"]), found
    other = {**scope, "conversation": "dm:8"}
    assert (await post("search", {"scope": other, "query": f"memorizecheck{marker}"})).json()["ranked"] == []
    assert (await post("get", {"scope": other, "id": created["id"]})).status_code == 404

    # 统计：本作用域看到这条事实，别的作用域看不到；不带 scope 时汇总实例内全部作用域。
    scoped = (await post("stats", {"scope": scope})).json()
    assert scoped["memories"] >= 1 and scoped["facts"] >= 1, scoped
    assert {item["mem_type"] for item in scoped["mem_types"]} == {
        "episodic", "planned", "factual", "relational", "preference"
    }, scoped
    episodic = next(item for item in scoped["mem_types"] if item["mem_type"] == "episodic")
    assert episodic["count"] >= 1, scoped
    assert (await post("stats", {"scope": other})).json()["memories"] == 0
    whole = (await post("stats", {})).json()
    assert whole["memories"] >= scoped["memories"], whole

    assert (await post("forget", {"scope": scope, "id": created["id"]})).json() == {"deleted": True}
    after = (await post("stats", {"scope": scope})).json()
    assert after["memories"] == scoped["memories"] - 1, after
    print("PASS Engram proactive memorize, idempotent dedupe, typed recall, scoped stats and scope isolation", flush=True)


async def exercise_personal_records(client, base, adapter_token):
    headers = {"Authorization": f"Bearer {adapter_token}"}
    scope = {"adapter": "bot-a", "conversation": "room-a", "persona": "main", "sender": "7"}
    actor = {"provider": "demo", "account": "7"}

    async def post(endpoint, expected=200, **fields):
        body = {"scope": scope, "actor": actor, **fields}
        if endpoint in ("timeline", "graph/search"):
            del body["actor"]
        response = await client.post(f"{base}/engram/{endpoint}", headers=headers, json=body)
        assert response.status_code == expected, (endpoint, response.status_code, response.text)
        return response.json() if expected == 200 else None

    now = 1767225600
    batch = {"batch_id": "tea-01", "summary": "选好了聚会饮料 #Orion", "messages": [
        {"role": "user", "id": "1", "content": "我喜欢绿茶，不喝咖啡", "occurred_at": now},
        {"role": "assistant", "id": "2", "content": "好，准备绿茶。", "occurred_at": now},
    ]}
    mid = (await post("remember", **batch))["id"]
    window = {"occurred_from": now, "occurred_until": now+1, "order": "time_asc", "limit": 1}
    page = await post("timeline", **window)
    source = page["hits"][0]
    assert source["role"] == "user" and source["occurred_at"] == now
    proof = {"memory_id": mid, "source_seq": source["source_seq"]}
    second = (await post("timeline", **window, cursor=page["next_cursor"]))["hits"][0]
    assert second["role"] == "assistant"
    hit = (await post("search", query="咖啡", mode="fast", compact=True))["ranked"][0]
    assert hit["summary"] is None and hit["source"]["source_seq"] == proof["source_seq"]
    assert hit["kind"] == "summary" and hit["truncated"] and hit["content_chars"] == len(batch["summary"])
    for mem_type, expected in [("factual", [mid]), ("planned", [])]:
        typed = dict(query="咖啡", mode="fast", mem_type=mem_type)
        found = await post("search", **typed)
        assert [row["memory_id"] for row in found["ranked"]] == expected
        assert [row["memory_id"] for row in (await post("search_sources", **typed))["hits"]] == expected
    assert (await post("graph/search", query="聚会饮料"))["hits"][0]["memory_id"] == mid
    record = dict(fact_key="drink/tea", category="preference", value="喜欢绿茶", attribution="self_report",
                  confidence=0.95, status="confirmed", evidence=[proof], expected_version=0)
    fact = (await post("person_fact_upsert", **record))["fact"]
    assert fact["evidence"][0]["revision"] == hit["revision"]
    await post("person_fact_upsert", 409, **record)
    episode = dict(episode_id="tea-01", title="选茶", participants=["7"], topics=["茶"], started_at=now,
                   process="商量聚会饮料", summary="选了绿茶", status="resolved", memory_ids=[mid],
                   evidence=[proof], expected_version=0)
    assert (await post("episodes/upsert", **episode))["episode"]["version"] == 1
    assert (await post("episodes/search", topic="茶"))["episodes"][0]["episode_id"] == "tea-01"
    relationship = dict(familiarity=20.5, affinity=-10.25, trust=50, recent_mood=8.5, interaction_count=3,
                        last_interaction_at=now, expected_revision=0)
    assert (await post("relationship/upsert", **relationship))["revision"] == 1
    await post("relationship/upsert", 409, **relationship)

    old = (await post("memorize", content="喜欢咖啡", mem_type="preference"))["id"]
    action = dict(memory_id=old, expected_revision=(await post("get", id=old))["revision"])
    for key, val in [("conversation", "room-b"), ("conversation", "private:7"), ("persona", "other"),
                     ("adapter", "bot-b"), ("sender", "8")]:
        other = dict(scope={**scope, key: val}, actor={**actor, "account": val if key == "sender" else "7"})
        assert not (await post("person_facts", **other))["facts"]
        assert not (await post("timeline", **other, **window))["hits"]
        assert not (await post("graph/search", **other, query="聚会饮料"))["hits"]
        await post("episodes/get", 404, **other, episode_id="tea-01")
        await post("relationship/get", 404, **other)
        await post("feedback", 404, **other, **action, action="contradicted", evidence=proof)
        await post("get", 404, **other, id=mid)
    for label in ("helpful", "irrelevant", "uncertain"):
        assert not (await post("feedback", **action, action=label))["retired"]
    await post("feedback", 400, **action, action="contradicted")
    await post("feedback", 400, memory_id=mid, expected_revision=hit["revision"], action="contradicted", evidence=proof)
    await post("feedback", 409, **action, action="contradicted", evidence={**proof, "revision": hit["revision"]+1})
    await post("feedback", 404, **action, action="confirmed", evidence={**proof, "source_seq": second["source_seq"]})
    corrected = await post("feedback", **action, action="contradicted", evidence=proof, reason="本人纠正")
    assert corrected["retired"] and corrected["revision"] == action["expected_revision"]+1
    await post("feedback", 409, **action, action="helpful")
    await post("get", 404, id=old)
    assert not (await post("recall", kinds=["fact"], mode="fast", query="咖啡"))["hits"]
    history = await post("feedback/history", memory_id=old, limit=1)
    assert history["items"][0]["evidence"]["source_seq"] == proof["source_seq"]
    assert len((await post("feedback/history", memory_id=old, before=history["next_before"]))["items"]) == 3
    newer = (await post("memorize", content="喜欢绿茶"))["id"]
    latest = dict(memory_id=newer, expected_revision=(await post("get", id=newer))["revision"], evidence=proof)
    assert not (await post("feedback", **latest, action="confirmed"))["retired"]
    await post("feedback", 404, **latest, action="superseded", replacement_id=old)
    assert (await post("feedback", **latest, action="superseded", replacement_id=mid))["retired"]
    assert (await post("forget_batch", batch_id=batch["batch_id"]))["deleted"]
    assert not (await post("person_facts"))["facts"]
    assert not (await post("timeline", **window))["hits"]
    await post("episodes/get", 404, episode_id="tea-01", include_history=True)
    entry = (await post("feedback/history", memory_id=old))["items"][0]
    assert entry["evidence_unavailable"] and entry["reason"] is None and entry["evidence"] is None
    await post("get", 404, id=old)
    for ident in (newer, old):
        await post("forget", id=ident)
    print("PASS scoped person facts, timeline, episodes, graph, relationships, feedback and evidence withdrawal", flush=True)


async def exercise_accounts(client, base_url, config_path, admin_login, adapter_token):
    """多账号共享组：不同 adapter 的同组 bot 共享记忆，管理接口热更新后立即生效。"""
    initial = {
        "enabled": True,
        "groups": [
            {"name": "main-bot", "members": ["qq:10001", "telegram:10001"], "share_across_chats": False},
        ],
    }
    headers = {"Authorization": f"Bearer {adapter_token}"}
    ui = {"Origin": base_url}
    login = await client.post(f"{base_url}/login", headers=ui, json=admin_login)
    assert login.status_code == 204, login.text
    admin = {**ui, "Cookie": login.headers["set-cookie"].split(";", 1)[0]}

    current = await client.get(f"{base_url}/api/admin/accounts", headers=admin)
    assert current.status_code == 200 and current.json() == initial, current.text

    marker = secrets.token_hex(4)
    content = f"accountcheck{marker} 同组共享"
    bot_scope = {"adapter": "qq-adapter", "conversation": "group:5", "persona": "p", "sender": "s", "bot": "qq:10001"}

    async def search(scope):
        response = await client.post(f"{base_url}/engram/search", json={"scope": scope, "query": f"accountcheck{marker}"}, headers=headers)
        response.raise_for_status()
        return [row["memory_id"] for row in response.json()["ranked"]]

    stored = await client.post(f"{base_url}/engram/memorize", json={"scope": bot_scope, "content": content}, headers=headers)
    assert stored.status_code == 200, stored.text
    memory_id = stored.json()["id"]
    # 同组账号换一个 adapter（模拟另一个平台）依然共享同一命名空间。
    assert await search({**bot_scope, "adapter": "telegram-adapter", "bot": "telegram:10001"}) == [memory_id]
    # 未加入任何组的账号保持独立。
    assert await search({**bot_scope, "bot": "qq:99999"}) == []

    # 热更新：把 wechat:10001 加进组，保存后立刻生效，不需要重启。
    updated = {
        "enabled": True,
        "groups": [
            {"name": "main-bot", "members": ["qq:10001", "telegram:10001", "wechat:10001"], "share_across_chats": False},
        ],
    }
    saved = await client.put(f"{base_url}/api/admin/accounts", headers=admin, json=updated)
    assert saved.status_code == 200 and saved.json() == updated, saved.text
    assert json.loads(config_path.read_text(encoding="utf-8"))["settings"]["accounts"] == updated
    assert await search({**bot_scope, "adapter": "wechat-adapter", "bot": "wechat:10001"}) == [memory_id]
    assert (await client.get(f"{base_url}/api/admin/accounts", headers=admin)).json() == updated

    # 非法配置（同一成员出现在两个组）被拒绝，磁盘上的配置文件保持不变。
    before = config_path.read_bytes()
    invalid = {
        "enabled": True,
        "groups": [
            {"name": "left", "members": ["qq:10001"], "share_across_chats": False},
            {"name": "right", "members": ["qq:10001"], "share_across_chats": True},
        ],
    }
    rejected = await client.put(f"{base_url}/api/admin/accounts", headers=admin, json=invalid)
    assert rejected.status_code == 400 and "qq:10001" in rejected.json()["error"], rejected.text
    assert config_path.read_bytes() == before
    print("PASS shared account groups across adapters plus validated hot reload", flush=True)


async def exercise_admin(client, base_url, mcp_token, adapter_token, admin_login, shared_id, config_path, keys):
    ui = {"Origin": base_url}

    async def get_json(path, headers):
        return await client.get(base_url + path, headers=headers)

    # A logged-out browser sees the login screen, and the API requires a session.
    page = await client.get(f"{base_url}/")
    assert page.status_code == 200 and "Engram" in page.text and page.headers["cache-control"] == "no-store", page.text[:200]
    assert 'id="login-form"' in page.text and 'id="view-memories"' not in page.text
    assert admin_login["password"] not in page.text and mcp_token not in page.text
    for origin in ({}, {"Origin": "https://elsewhere.invalid"}):
        denied = await client.post(f"{base_url}/login", headers=origin, json=admin_login)
        assert denied.status_code == 403 and "set-cookie" not in denied.headers
    wrong = await client.post(f"{base_url}/login", headers=ui, json={**admin_login, "password": "invalid password"})
    assert wrong.status_code == 401 and "set-cookie" not in wrong.headers
    for path in ("/api/stats", "/api/memories", "/api/batches", "/api/config", "/api/nebula", "/api/graph"):
        for headers in ({}, {"Authorization": f"Bearer {mcp_token}"}, {"Authorization": f"Bearer {adapter_token}"}):
            response = await client.get(base_url + path, headers=headers)
            assert response.status_code == 401, (path, headers, response.status_code)
    login = await client.post(f"{base_url}/login", headers=ui, json=admin_login)
    assert login.status_code == 204, login.text
    cookie = login.headers["set-cookie"]
    assert all(flag in cookie for flag in ("HttpOnly", "SameSite=Strict", "Max-Age=28800")), cookie
    page = await client.get(f"{base_url}/")
    assert 'id="view-memories"' in page.text and 'id="logout"' in page.text
    assert admin_login["password"] not in page.text
    assert 'id="cfg-show-tokens"' in page.text and 'id="cfg-show-keys"' in page.text
    # Both client generations must appear under the public Engram route in the admin log.
    for prefix in ("engram", "astrbot"):
        response = await client.post(
            f"{base_url}/{prefix}/recent?probe=omit-this", headers={"Authorization": f"Bearer {adapter_token}"},
            json={"scope": {"adapter": "demo", "conversation": "log", "persona": "demo", "sender": "tester"}},
        )
        assert response.status_code == 200 and not response.history
    logs = (await get_json("/api/admin/logs", ui)).json()
    assert all(entry["area"] == "机器人接入" and entry["message"].startswith("/engram/recent · HTTP 200 · ")
               for entry in logs[:2]) and len(logs) >= 2
    assert all("/astrbot/" not in entry["message"] and "omit-this" not in entry["message"] for entry in logs)
    cross_origin = await client.post(f"{base_url}/logout", headers={"Origin": "https://elsewhere.invalid"})
    assert cross_origin.status_code == 403
    stats = await get_json("/api/stats", ui)
    assert stats.status_code == 200, stats.text
    before = stats.json()
    assert before["namespace"] == "smoke-primary" and before["memories"] >= 1, before

    # Create, edit, read, search and delete through the admin API.
    content = f"管理页写入的记忆 {secrets.token_hex(4)} @graph-smoke #smoke-topic"
    created = await client.post(f"{base_url}/api/memories", headers=ui, json={"content": content, "kind": "fact", "importance": 0.6})
    assert created.status_code == 200, created.text
    memory = created.json()
    assert memory["content"] == content and memory["kind"] == "fact" and memory["importance"] == 0.6, memory
    duplicate = await client.post(f"{base_url}/api/memories", headers=ui, json={"content": content, "kind": "fact", "importance": 0.1})
    assert duplicate.status_code == 200 and duplicate.json()["id"] == memory["id"] and duplicate.json()["reinforcement"] == 2, duplicate.text
    edited = content + "（已修改）"
    updated = await client.put(f"{base_url}/api/memories/{memory['id']}", headers=ui, json={"content": edited})
    assert updated.status_code == 200 and updated.json()["content"] == edited, updated.text
    shown = await get_json(f"/api/memories/{memory['id']}", ui)
    assert shown.status_code == 200 and shown.json()["content"] == edited, shown.text
    found = await get_json("/api/search?q=" + edited[:12], ui)
    assert [hit["memory"]["id"] for hit in found.json()["hits"]] == [memory["id"]], found.text
    sources = await get_json(f"/api/memories/{memory['id']}/sources", ui)
    assert sources.status_code == 200 and sources.json() == [], sources.text
    path = f"{base_url}/api/memories/{memory['id']}"
    trigger = "admincontexttrigger"
    previous_revision = shown.json()["revision"]
    added = await client.put(path, headers=ui, json={"content": edited, "when_to_read": trigger, "expected_revision": previous_revision})
    assert added.json()["when_to_read"] == trigger, added.text
    stale = await client.put(path, headers=ui, json={"content": content, "expected_revision": previous_revision})
    assert stale.status_code == 409 and stale.json()["current_revision"] == added.json()["revision"], stale.text
    retained = await client.put(path, headers=ui, json={"content": edited + "!"})
    assert retained.json()["when_to_read"] == trigger, retained.text
    cleared = await client.put(path, headers=ui, json={"content": edited + "!", "when_to_read": None})
    assert cleared.json()["when_to_read"] is None, cleared.text
    empty = await get_json(f"/api/search?q={trigger}", ui)
    assert empty.json()["hits"] == [], empty.text
    newest = (await client.get(path + "/versions?limit=1", headers=ui)).json()
    assert newest["items"][0]["when_to_read"] == trigger and newest["next_before_id"], newest
    older = (await client.get(path + "/versions", headers=ui, params={"before_id": newest["next_before_id"]})).json()
    assert all(item["id"] < newest["items"][0]["id"] for item in older["items"]) and older["items"][-1]["content"] == content, older
    restore = {"version_id": newest["items"][0]["id"], "expected_revision": previous_revision}
    stale = await client.post(path + "/restore", headers=ui, json=restore)
    assert stale.status_code == 409 and stale.json()["code"] == "revision_conflict", stale.text
    restore["expected_revision"] = cleared.json()["revision"]
    restored = await client.post(path + "/restore", headers=ui, json=restore)
    assert restored.json()["when_to_read"] == trigger, restored.text
    recalled = await get_json(f"/api/search?q={trigger}", ui)
    target_id = next(hit["memory"]["id"] for hit in recalled.json()["hits"])
    assert target_id == memory["id"], recalled.text
    assert (await client.get(f"{base_url}/api/memories/{shared_id}/versions", headers=ui)).status_code == 404
    primary_ids = (await get_json("/api/memories", ui)).json()["memories"]
    other_id = next(row["id"] for row in primary_ids if row["id"] != memory["id"])
    link = f"{path}/related/{other_id}"
    assert (await client.put(link, headers=ui)).is_success
    numbered = [(await get_json(f"/api/memories?page={n}&page_size=1", ui)).json() for n in (1, 2)]
    assert [p["memories"][0]["id"] for p in numbered] == [r["id"] for r in primary_ids[:2]]
    assert numbered[0]["total"] == numbered[1]["total"] >= 2
    for invalid in ("memories?page=0", "batches?page_size=201", "nebula?limit=4001", "graph?limit=2001", "graph?kind=invalid"):
        assert (await get_json("/api/" + invalid, ui)).status_code == 400
    graph = (await get_json("/api/nebula", ui)).json()
    assert shared_id not in {node["id"] for node in graph["nodes"]}
    assert any(e["manual"] and {e["from"], e["to"]} == {memory["id"], other_id} for e in graph["edges"])
    knowledge = (await get_json("/api/graph", ui)).json()
    assert shared_id not in {n["memory_id"] for n in knowledge["nodes"]}
    assert any(e["relation"] == "manual" and {e["from"], e["to"]} == {memory["id"], other_id} for e in knowledge["edges"])
    person = (await get_json("/api/graph?kind=person&q=graph-smoke", ui)).json()
    assert any(n["label"] == "graph-smoke" and n["kind"] == "person" for n in person["nodes"])
    assert any(e["relation"] == "mentioned_in" and e["memory_id"] == memory["id"] for e in person["edges"])
    assert (await client.get(path + "/related", headers=ui)).json()["items"][0]["manual"] is True
    assert (await client.delete(link, headers=ui)).is_success
    assert (await client.get(path + "/related", headers=ui)).json()["items"] == []
    for item in (memory["id"], other_id):
        read = await client.post(f"{base_url}/api/memories/{item}/read", headers=ui, json={"session_id": "admin-smoke-read"})
        assert read.json() == {"recorded": True}, read.text
    learned = (await client.get(path + "/related", headers=ui)).json()["items"]
    assert learned[0]["id"] == other_id and learned[0]["manual"] is False, learned
    for path, body in (
        ("/api/memories", {"content": "", "kind": "fact"}),
        ("/api/memories", {"content": "x", "kind": "bogus"}),
        ("/api/memories", {"content": "x", "kind": "fact", "importance": 2}),
    ):
        response = await client.post(base_url + path, headers=ui, json=body)
        assert response.status_code == 400, (path, response.text)
    assert (await get_json("/api/memories/999999", ui)).status_code == 404
    deleted = await client.delete(f"{base_url}/api/memories/{memory['id']}", headers=ui)
    assert deleted.status_code == 200 and deleted.json() == {"deleted": True}, deleted.text
    assert (await client.delete(f"{base_url}/api/memories/{memory['id']}", headers=ui)).status_code == 404
    batches = await get_json("/api/batches", ui)
    assert batches.status_code == 200 and any(b["memory"]["id"] == shared_id for b in batches.json()), batches.text
    batch = next(b for b in batches.json() if b["memory"]["id"] == shared_id)
    paged = (await get_json("/api/batches?page=1&page_size=1&q=window-a", ui)).json()
    assert paged["total"] >= 1 and paged["items"][0]["batch_id"] == "window-a"
    assert batch["sources"] == 6, batch
    evidence = await get_json(f"/api/memories/{shared_id}/sources", ui)
    assert evidence.status_code == 200 and len(evidence.json()) == 6 and evidence.json()[0]["batch_id"] == "window-a", evidence.text
    batch_url = f"{base_url}/api/batches/{shared_id}"
    denied = await client.delete(batch_url, params={"batch_id": "window-a"}, headers={"Origin": "https://elsewhere.invalid"})
    assert denied.status_code == 403, denied.text
    changed = await client.delete(batch_url + "/summary", params={"expected_batches": 2}, headers=ui)
    assert changed.status_code == 409, changed.text
    assert len((await get_json(f"/api/memories/{shared_id}/sources", ui)).json()) == 6
    after = (await get_json("/api/stats", ui)).json()
    assert after["memories"] == before["memories"] and after["batches"] >= 1, (before, after)

    # Configuration round-trip: the file is rewritten only when valid.
    config = await get_json("/api/config", ui)
    assert config.status_code == 200, config.text
    document = config.json()
    assert "admin_login" not in document["http"] and document["namespace"] == "smoke-primary", document
    assert admin_login["password"] not in config.text
    for name, key in keys.items():
        assert document["settings"][name]["api_key"] == key, name
    changes_login = await client.put(f"{base_url}/api/config", headers=ui, json={**document, "http": {**document["http"], "admin_login": admin_login}})
    assert changes_login.status_code == 400
    invalid = await client.put(f"{base_url}/api/config", headers=ui, json={**document, "http": {**document["http"], "mcp_token": adapter_token}})
    assert invalid.status_code == 400 and "differ" in invalid.json()["error"], invalid.text
    invalid_settings = await client.put(
        f"{base_url}/api/config", headers=ui,
        json={**document, "settings": {"search": {"candidate_limit": 0}}},
    )
    assert invalid_settings.status_code == 400 and "settings.search.candidate_limit" in invalid_settings.json()["error"], invalid_settings.text
    assert (await get_json("/api/config", ui)).json() == document
    rotated = secrets.token_urlsafe(32)
    settings = document["settings"]
    staged = {
        **document,
        "namespace": "renamed",
        "http": {**document["http"], "mcp_token": rotated, "allowed_hosts": ["engram.test"]},
        "settings": {
            **settings,
            "limits": {**settings["limits"], "query_chars": 4},
            "body": {**settings["body"], "astrbot_bytes": 16},
        },
    }
    saved = await client.put(f"{base_url}/api/config", headers=ui, json=staged)
    assert saved.status_code == 200 and saved.json()["namespace"] == "renamed", saved.text
    assert saved.headers["x-engram-restart-required"] == "namespace"
    assert (await get_json("/api/config", ui)).headers["x-engram-restart-required"] == "namespace"
    assert (await get_json("/api/stats", ui)).json()["namespace"] == document["namespace"]
    assert (await get_json("/api/search?q=longer", ui)).status_code == 400
    rest_path = "/api/v1/memories?limit=1"
    assert (await get_json(rest_path, {"Authorization": f"Bearer {mcp_token}"})).status_code == 401
    assert (await get_json(rest_path, {"Authorization": f"Bearer {rotated}", "Host": "engram.test"})).status_code == 200
    adapter = await client.post(f"{base_url}/engram/stats", headers={"Authorization": f"Bearer {adapter_token}"}, json={"scope": {"adapter": "astrbot"}})
    assert adapter.status_code == 413, adapter.text
    on_disk = json.loads(config_path.read_text(encoding="utf-8"))
    assert on_disk["namespace"] == "renamed" and on_disk["http"]["admin_login"] == admin_login, on_disk
    assert not config_path.with_suffix(".json.tmp").exists(), "temporary config file must be renamed away"
    restored = await client.put(f"{base_url}/api/config", headers=ui, json=document)
    assert restored.status_code == 200, restored.text
    assert not restored.headers["x-engram-restart-required"]
    assert (await get_json(rest_path, {"Authorization": f"Bearer {mcp_token}"})).status_code == 200
    assert restored.json() == document
    on_disk = json.loads(config_path.read_text(encoding="utf-8"))
    assert on_disk["http"].pop("admin_login") == admin_login
    assert on_disk == document, "config must round-trip unchanged"
    await exercise_history_access(client, base_url, ui, document, mcp_token, adapter_token)
    logout = await client.post(f"{base_url}/logout", headers=ui)
    assert logout.status_code == 204 and "Max-Age=0" in logout.headers["set-cookie"]
    revoked = await client.get(f"{base_url}/api/stats", headers={"Cookie": cookie.split(";", 1)[0]})
    assert revoked.status_code == 401
    assert 'id="login-form"' in (await client.get(f"{base_url}/")).text
    print("PASS admin sessions, CRUD, trigger updates, version pagination and restore, memory links, config", flush=True)


async def exercise_history_access(client, base, ui, document, mcp_token, adapter_token):
    key = secrets.token_urlsafe(32)
    other_key = secrets.token_urlsafe(32)
    first = {"Authorization": f"Bearer {key}"}
    second = {"Authorization": f"Bearer {other_key}"}
    standard = {"Authorization": f"Bearer {adapter_token}"}
    mcp = {"Authorization": f"Bearer {mcp_token}"}
    records = {}
    source_endpoint = base + "/api/admin/history-sources"
    initial = (await client.get(source_endpoint, headers=ui)).json()
    custom = "新来源[*]"
    for source, kind in (("AstrBot-current", "fact"), (custom, "message"), ("新来源*", "summary")):
        record = await client.post(base + "/api/v1/memories", headers=mcp, json={
            "key": f"livingmemory/{source}/fixture", "kind": kind,
            "content": f"archiveprobe fixture {source}", "expected_revision": 0,
        })
        record.raise_for_status()
        records[source] = record.json()["id"]
    assert set((await client.get(source_endpoint, headers=ui)).json()) == set(initial) | set(records)
    async with httpx.AsyncClient(trust_env=False) as anonymous:
        assert (await anonymous.get(source_endpoint, headers=standard)).status_code == 401
    recall_body = {
        "scope": {"adapter": "tyxo:qq:fixture", "conversation": "private:fixture", "persona": "fixture", "sender": "fixture"},
        "query": "archiveprobe", "history": {"astrbot_current": True, "napcat_legacy": True},
    }

    old = await client.put(base + "/api/config", headers=ui, json={
        **document, "http": {**document["http"], "tyxo_token": key,
                             "tyxo_history": {"astrbot_current": True, "napcat_legacy": False}},
    })
    old.raise_for_status()
    saved_http = old.json()["http"]
    assert "tyxo_token" not in saved_http and "tyxo_history" not in saved_http
    assert saved_http["adapter_tokens"][-1]["token"] == key
    assert saved_http["adapter_tokens"][-1]["history_sources"] == ["AstrBot-current"]

    async def set_access(current, legacy, *, all_sources=False):
        sources = [source for source, granted in (("AstrBot-current", current), (custom, legacy)) if granted]
        entries = [*document["http"]["adapter_tokens"],
                   {"name": "First bot", "token": key, "history_sources": sources, "all_history_sources": all_sources},
                   {"name": "Second bot", "token": other_key, "history_sources": [custom]}]
        response = await client.put(base + "/api/config", headers=ui, json={
            **document, "http": {**document["http"], "adapter_tokens": entries},
        })
        response.raise_for_status()

    async def recall(headers):
        response = await client.post(base + "/engram/recall", headers=headers, json=recall_body)
        response.raise_for_status()
        return {hit["memory"]["id"] for hit in response.json()["hits"]}

    async def expand(headers, source):
        return await client.post(base + "/engram/get", headers=headers,
                                 json={"scope": recall_body["scope"], "id": records[source]})

    assert await recall(first) == {records["AstrBot-current"]}
    await set_access(True, False)
    assert await recall(first) == {records["AstrBot-current"]}
    assert await recall(second) == {records[custom]}
    assert not await recall(standard)
    assert (await expand(first, "AstrBot-current")).json()["kind"] == "fact"
    assert (await expand(second, custom)).json()["kind"] == "message"
    assert (await expand(first, custom)).status_code == 404
    assert (await expand(standard, custom)).status_code == 404
    assert (await client.get(base + "/api/v1/memories", headers=first)).status_code == 401
    await set_access(True, True)
    assert await recall(first) == {records["AstrBot-current"], records[custom]}
    archived = records[custom]
    await client.post(base + "/engram/forget", headers=first, json={"scope": recall_body["scope"], "id": archived})
    assert (await client.get(f"{base}/api/v1/memories/{archived}", headers=mcp)).status_code == 200
    await set_access(True, False, all_sources=True)
    assert await recall(first) == set(records.values())
    for source, memory_key in (("Future", "livingmemory/Future/fixture"), ("Private", "normal/fixture")):
        record = await client.post(base + "/api/v1/memories", headers=mcp, json={
            "key": memory_key, "content": f"archiveprobe {source} fixture", "expected_revision": 0,
        })
        record.raise_for_status()
        records[source] = record.json()["id"]
    assert await recall(first) == {ident for name, ident in records.items() if name != "Private"}
    assert (await expand(first, "Private")).status_code == 404
    filtered = await client.post(base + "/engram/recall", headers=first, json={**recall_body,"kinds":["message"]})
    assert [h["memory"]["id"] for h in filtered.json()["hits"]] == [archived]
    filtered = await client.post(base + "/engram/recall", headers=first, json={**recall_body,"mem_type":"preference"})
    assert not filtered.json()["hits"]
    assert await recall(second) == {records[custom]}
    await set_access(True, False)
    assert await recall(first) == {records["AstrBot-current"]}
    await set_access(False, False)
    assert not await recall(first)
    assert (await expand(first, "AstrBot-current")).status_code == 404
    assert await recall(second) == {records[custom]}
    (await client.put(base + "/api/config", headers=ui, json=document)).raise_for_status()
    assert (await client.post(base + "/engram/recall", headers=first, json=recall_body)).status_code == 401
    assert (await client.post(base + "/engram/recall", headers=second, json=recall_body)).status_code == 401
    for ident in records.values():
        (await client.delete(f"{base}/api/v1/memories/{ident}", headers=mcp)).raise_for_status()
    assert (await client.get(source_endpoint, headers=ui)).json() == initial
    print("PASS dynamic history discovery, literal source grants, hot revocation, and adapter write isolation", flush=True)


async def exercise_social(client, base, admin_login, adapter_token, mcp_token):
    ui = {"Origin": base}
    endpoint = base + "/api/admin/social/"
    secret = secrets.token_urlsafe(32)
    qq = {"Authorization": f"Bearer {adapter_token}"}
    pet = {"Authorization": f"Bearer {secret}"}
    mcp = {"Authorization": f"Bearer {mcp_token}"}
    owner = dict(adapter="tyxo:onebot:test", conversation="private:user", persona="test", sender="user")
    desktop = dict(adapter="vpetllm", conversation="fixture", persona="overflow-summary", sender="local-user")
    group = dict(owner, conversation="group:100", sender="speaker")
    audience = dict(owner, conversation="group:200", sender="listener")

    async def post(auth, path, scope, status=200, **kwargs):
        result = await client.post(base + "/engram/" + path, json=dict(scope=scope, **kwargs), headers=auth)
        assert result.status_code == status, (path, result.status_code, result.text)
        if status == 200:
            return result.json()

    assert (await client.get(endpoint + "scopes", headers=qq)).status_code == 401
    assert (await client.get(base + '/api/people', headers=qq)).status_code == 401
    assert (await client.get(base + '/api/reflection', headers=qq)).status_code == 401
    await post(mcp, "social", owner, 401, query="你好")
    assert not (await post(qq, "social", owner, query="共享记忆：未授权"))["action"]
    (await client.post(base + "/login", headers=ui, json=admin_login)).raise_for_status()
    report = (await client.get(base + '/api/reflection', headers=ui)).raise_for_status().json()
    assert 0 <= report['scanned'] <= report['limit'] and isinstance(report['groups'], list)
    cfg = (await client.get(base + "/api/config", headers=ui)).json()
    first = cfg["http"]["adapter_tokens"][0]["name"]
    tokens = [*cfg["http"]["adapter_tokens"], {"name": "VPet", "token": secret}]
    tokens[0]['recognition_providers'] = ['fixture']
    data = {"enabled": True, "bindings": [
        dict(owner, id="qq", label="手机", client=first, person="fixture", owner=True),
        dict(desktop, id="desktop", label="桌宠", client="VPet", person="fixture", owner=True),
        dict(group, id="speaker", label="游戏群小雨", client=first, conversation_kind="group",
             related_adapters=["tyxo-social:v1:onebot:test"]),
        dict(audience, id="audience", label="读书群", client=first)],
        "grants": [{"from": "qq", "to": "desktop", "memories": True, "mood": True},
                   {"from": "desktop", "to": "qq", "memories": True},
                   {"from": "speaker", "to": "desktop", "report": True, "quotes": True},
                   {"from": "speaker", "to": "audience", "gossip": True}]}

    async def save(social, status=200, *, profiles=None):
        settings = {**cfg['settings'], 'social': social}
        if profiles is not None:
            settings['profiles'] = profiles
        result = await client.put(base + "/api/config", headers=ui, json={
            **cfg, "settings": settings,
            "http": {**cfg["http"], "adapter_tokens": tokens}})
        assert result.status_code == status, (result.status_code, result.text)

    for invalid in ({"from": "speaker", "to": "audience", "report": True},
                    {"from": "qq", "to": "audience", "gossip": True},
                    {"from": "speaker", "to": "desktop", "memories": True},
                    {"from": "qq", "to": "desktop", "mood": True, "quotes": True}):
        await save(dict(data, grants=[invalid]), 400)
    for update in (dict(client="missing"), dict(sender="*"), dict(person="someone-else")):
        await save(dict(data, bindings=[dict(data["bindings"][0], **update), *data["bindings"][1:]]), 400)
    await save(data)
    await post(pet, "social", owner, 403, query="你好")
    await post(qq, "social", dict(owner, persona="other"), 403, query="你好")
    await post(qq, "social", owner, 400, query="hello", mood=101)
    await post(qq, "social", owner, 400, query="共享记忆：" + "字" * 1024)
    assert (await post(qq, "social", owner, query="共享记忆：喜欢柚子茶", mood=90))["action"] == "shared"
    assert (await post(qq, "social", owner, query="共享记忆：" + "字" * 301))["action"] == "invalid"
    assert (await post(pet, "social", desktop, query="共享记忆：周六野餐"))["action"] == "shared"
    assert "周六野餐" in (await post(qq, "social", owner, query="周六有什么安排"))["context"]
    peek = await client.post(endpoint + "preview", headers=ui, json={"binding": "qq", "query": "撤回共享记忆：喜欢柚子茶"})
    assert peek.status_code == 200 and not peek.json()["action"]
    await post(qq, "social", owner, query="撤回共享记忆：喜欢柚子茶", intent="context", mood=-90)
    seen = (await post(pet, "social", desktop, query="喜欢什么"))["context"]
    assert "柚子茶" in seen and "+90/100" in seen and "未授权" not in seen
    assert not (await post(qq, "social", audience, query="喜欢什么"))["context"]
    assert (await post(qq, "social", owner, query="撤回共享记忆：喜欢柚子茶"))["action"] == "withdrawn"
    assert "柚子茶" not in (await post(pet, "social", desktop, query="喜欢什么"))["context"]

    window = dict(batch_id="game", summary="不可转述的摘要", messages=[
        {"id": "g1", "role": "user", "content": "排位连跪，明天再开黑"},
        {"id": "g2", "role": "user", "content": "笨蛋，你把奶茶喝光了"},
        {"id": "g3", "role": "assistant", "content": "笨蛋，助手的回复"},
        {"id": "g4", "role": "user", "content": "笨蛋，验证码 123456"},
        {"id": "g5", "role": "user", "content": "告状，谁说你是笨蛋？"},
        {"id": "g6", "role": "user", "content": "撤回共享记忆：笨蛋"}])
    mid = (await post(qq, "remember", group, **window))["id"]
    scopes = (await client.get(endpoint + "scopes", headers=ui)).json()["scopes"]
    assert len(scopes) == 1 and scopes[0]["messages"] == 5 and scopes[0]["sender"] == "speaker", scopes
    assert "不可转述" not in json.dumps(scopes, ensure_ascii=False)
    await post(qq, "social", audience, 403, query="谁欺负你了？")
    await post(pet, "social", desktop, 403, query="八卦")
    for auth, scope, text in [(qq, audience, "其他群的事别八卦"), (pet, desktop, "别告状"),
                              (pet, desktop, "不要聊别的群，来杯奶茶")]:
        no_chat = await post(auth, "social", scope, query=text)
        assert no_chat["mode"] == "context" and "原文#" not in no_chat["context"]
        assert not no_chat["permissions"]["report"] and not no_chat["permissions"]["gossip"]
    gossip = await post(qq, "social", audience, query="其他群的游戏八卦")
    assert gossip["mode"] == "gossip" and "游戏与战绩" in gossip["context"] and "连跪" not in gossip["context"], gossip
    report = await post(pet, "social", desktop, query="谁欺负你了？")
    assert report["mode"] == "report" and "笨蛋，你把奶茶喝光了" in report["context"]
    assert not any(v in report["context"] for v in ["助手", "123456", "不可转述", "连跪", "周六野餐"])
    assert f"记忆#{mid}/原文#" in report["context"]
    for path, body in [("evidence", dict(id=mid)), ("get", dict(id=mid)), ("forget", dict(id=mid)),
                       ("forget_batch", dict(batch_id="game")), ("remember", window), ("memorize", dict(content="test")),
                       ("search", dict(query="奶茶")), ("recall", dict(query="奶茶")), ("search_sources", dict(query="奶茶")),
                       ("recent", {}), ("stats", {})]:
        await post(pet, path, group, 403, **body)
    alias = dict(group, adapter="test", sender="fake", bot=group["adapter"], sender_account=group["sender"])
    await post(pet, "evidence", alias, 403, id=mid)
    await post(pet, "recent", dict(group, adapter="tyxo-social:v1:onebot:test"), 403)
    await save(dict(data, enabled=False))
    await post(pet, "evidence", group, 403, id=mid)
    assert not (await post(pet, "social", desktop, query="告状"))["context"]
    await save(data)
    alice = dict(group, sender="11001001")
    bob = dict(group, sender="11001002")
    actor = dict(provider="fixture",account=alice['sender'],display_name="青苹果",alias="primary")
    incoming = dict(batch_id="author1",summary="雨天带了伞",messages=[dict(id="one",role="user",content="有伞")])
    await post(qq,"remember",bob,400,actor=actor,**incoming)
    await post(qq,"remember",alice,400,actor=actor,channel=True,**incoming)
    first_id = (await post(qq,"remember",alice,actor=actor,**incoming))["id"]
    await post(qq,"remember",bob,actor=dict(actor,account=bob['sender'],alias=""),**incoming)
    second_id = (await post(qq,"remember",alice,actor=dict(actor,display_name="薄荷糖"),
                              **dict(incoming,batch_id="author2",summary="早餐吃面")))["id"]
    for key in ("青苹果","薄荷糖","primary",alice['sender']):
        found = await post(qq,"recall",alice,query=key)
        assert {h['memory']['id'] for h in found['hits']} == {first_id,second_id},found
    assert not (await post(qq,"recall",bob,query="primary"))['hits']
    scopes=(await client.get(base+'/api/graph',headers=ui)).json()['actor_scopes']
    node, = [s['id'] for s in scopes if s['sender']==alice['sender']]
    view=(await client.get(base+f'/api/graph?actor={node}&q=青苹果',headers=ui)).json()
    assert len(view['edges'])==2 and any(n['label']=='primary' for n in view['nodes']),view
    elsewhere = dict(alice, conversation='group:elsewhere')
    query = dict(query='雨天带了伞',actor=actor)
    recognized = await post(qq,'recall',elsewhere,**query)
    assert recognized['familiar'] and recognized['known'] and not recognized['hits']
    assert '青苹果' not in str(recognized)
    await post(qq,'get',elsewhere,404,id=first_id)
    await post(qq,'recall',bob,400,**query)
    assert 'known' not in await post(pet,'recall',elsewhere,**query)
    stranger = dict(elsewhere,sender='11001999')
    unknown = await post(qq,'recall',stranger,query='你好',actor=dict(actor,account=stranger['sender']))
    assert not unknown['known'] and not unknown['familiar']
    async def directory():
        return (await client.get(base+'/api/people',headers=ui)).raise_for_status().json()['people']
    profiles = await directory()
    person, = [p for p in profiles if node in p['nodes']]
    other, = [p for p in profiles if 'desktop' in p['bindings']]
    assert {'青苹果','薄荷糖'} <= set(person['aliases']) and len(person['accounts']) == 1
    endpoint_profile = base + '/api/people/profile'
    target_id = person['profile_targets'][0]['id']
    target = dict(person_id=person['id'],target_id=target_id)
    edit = dict(target, revision=None, personality='喜欢直说', tone='先给结论', clients=[first], mcp=False)
    assert (await client.put(endpoint_profile, headers=ui, json=dict(edit,tone='字'*301))).status_code == 400
    (await client.put(endpoint_profile, headers=ui, json=edit)).raise_for_status()
    saved = next(t['profile'] for p in await directory() for t in p['profile_targets'] if t['id'] == target_id)
    assert saved['learning'] is False and saved['learned_count'] == 0
    assert (await client.put(endpoint_profile, headers=ui, json=edit)).status_code == 409
    assert 'profile_prompt' not in await post(qq,'recall',elsewhere,**query)
    rule = dict(adapter=elsewhere['adapter'], conversation=elsewhere['conversation'], inject=True)
    await save(data, profiles={**cfg['settings']['profiles'], 'scene_rules': [rule]})
    assert 'profile_prompt' not in await post(qq,'recall',alice,**query)
    assert 'profile_prompt' not in await post(qq,'search',dict(elsewhere, adapter='different'),**query)
    profile = (await post(qq,'recall',elsewhere,**query))['profile_prompt']
    assert '喜欢直说' in profile and '先给结论' in profile and alice['sender'] not in profile
    assert (await post(qq,'search',elsewhere,**query))['profile_prompt'] == profile
    assert 'profile_prompt' not in await post(pet,'recall',elsewhere,**query)
    assert 'profile_prompt' not in await post(qq,'search',elsewhere,channel=True,**query)
    assert 'profile_prompt' not in await post(qq,'search',bob,**query)
    assert 'profile_prompt' not in await post(qq,'search',alice,query='primary')
    wrong = dict(alice, sender_account='other:' + alice['sender'])
    await post(qq,'remember',wrong,400,actor=actor,**incoming)
    await post(qq,'recall',wrong,400,**query)
    assert 'profile_prompt' not in await post(qq,'search',wrong,**query)
    scoped = dict(elsewhere, sender_account='fixture:' + alice['sender'], bot='fixture:bot')
    assert (await post(qq,'search',scoped,**query))['profile_prompt'] == profile
    for key, share in [('sender_account', False), ('bot', True)]:
        accounts = dict(enabled=True,groups=[dict(name='shared',members=[scoped[key],'other:peer'],share_across_chats=share)])
        (await client.put(base+'/api/admin/accounts',headers=ui,json=accounts)).raise_for_status()
        assert 'profile_prompt' not in await post(qq,'search',scoped,**query)
    (await client.put(base+'/api/admin/accounts',headers=ui,json=cfg['settings']['accounts'])).raise_for_status()
    assert (await post(qq,'recall',scoped,**query))['profile_prompt'] == profile
    rest_url = base + '/api/v1/memories/search'
    args = dict(query='uniquemissingtoken',profile_id=target_id)
    assert 'profile_prompt' not in (await client.post(rest_url,headers=mcp,json=args)).raise_for_status().json()
    async def revision():
        return next(t['profile']['revision'] for p in await directory() for t in p['profile_targets'] if t['id']==target_id)
    old_rev = await revision()
    (await client.put(endpoint_profile,headers=ui,json=dict(edit,revision=old_rev,mcp=True))).raise_for_status()
    assert (await client.post(rest_url,headers=mcp,json=args)).raise_for_status().json()['profile_prompt'] == profile
    async with httpx.AsyncClient(trust_env=False,headers=mcp) as transport:
        async with connect(streamable_http_client(base+'/mcp',http_client=transport)) as session:
            assert await call(session,'person_profile',profile_id=target_id) == {'profile_prompt':profile}
            result = await call(session,'memory_search',**args)
            assert result['hits']==[] and result['profile_prompt']==profile
    pair = dict(left=person['id'],right=other['id'])
    (await client.post(base+'/api/people/link',headers=ui,json=pair)).raise_for_status()
    assert (await client.post(base+'/api/people/link',headers=ui,json=pair)).status_code == 409
    merged, = [p for p in await directory() if node in p['nodes']]
    assert 'desktop' in merged['bindings']
    assert 'profile_prompt' not in await post(pet,'search',desktop,query='你好')
    assert sum(bool(t['profile']) for t in merged['profile_targets']) == 1
    context = (await post(pet,'social',desktop,query='你好'))['context']
    assert '熟人' in context and '带了伞' not in context and '青苹果' not in context
    await post(pet,'get',desktop,404,id=first_id)
    link = dict(id=merged['links'][0]['id'])
    (await client.post(base+'/api/people/unlink',headers=ui,json=link)).raise_for_status()
    assert (await client.post(base+'/api/people/unlink',headers=ui,json=link)).status_code == 409
    assert '熟人' not in (await post(pet,'social',desktop,query='你好'))['context']
    assert (await client.request('DELETE',endpoint_profile,headers=ui,json=dict(target,revision=old_rev))).status_code == 409
    (await client.request('DELETE',endpoint_profile,headers=ui,json=dict(target,revision=await revision()))).raise_for_status()
    assert 'profile_prompt' not in await post(qq,'recall',elsewhere,**query)
    assert 'profile_prompt' not in (await client.post(rest_url,headers=mcp,json=args)).raise_for_status().json()
    binding, = [t for t in other['profile_targets'] if t['clients']==['VPet']]
    bound = dict(person_id=other['id'],target_id=binding['id'])
    bound_edit = dict(bound,revision=None,personality='',tone='轻松地聊天',clients=['VPet'],mcp=False)
    assert (await client.put(endpoint_profile,headers=ui,json=dict(bound_edit,clients=[first]))).status_code == 409
    (await client.put(endpoint_profile,headers=ui,json=bound_edit)).raise_for_status()
    assert '轻松地聊天' in (await post(pet,'search',desktop,query='你好'))['profile_prompt']
    assert 'profile_prompt' not in await post(qq,'recall',owner,query='你好')
    assert 'profile_prompt' not in await post(pet,'search',dict(desktop,persona='other'),query='你好')
    assert 'profile_prompt' not in await post(pet,'search',desktop,channel=True,query='你好')
    bound_rev = next(t['profile']['revision'] for p in await directory() for t in p['profile_targets'] if t['id']==binding['id'])
    (await client.put(endpoint_profile,headers=ui,json=dict(bound_edit,clients=[],revision=bound_rev))).raise_for_status()
    assert 'profile_prompt' not in await post(pet,'search',desktop,query='你好')
    print('PASS profile editing, grants, zero-hit MCP/REST and scoped prompt isolation',flush=True)
    remote = dict(group, adapter='other', sender='opaque-a')
    peer = dict(provider='other', account='opaque-a', display_name='薄荷糖')
    await post(qq,'remember',remote,actor=peer,**incoming)
    await post(qq,'identity',alice,403,actor=actor,action='list')
    tokens[0].update(recognition_providers=['fixture','other'],identity_inference=True)
    await save(data)
    await post(pet,'identity',remote,403,actor=peer,action='list')
    await post(qq,'identity',alice,400,actor=peer,action='list')
    await post(qq,'identity',remote,403,actor=dict(peer,provider='unknown'),action='list')
    async def identity(action, **kwargs):
        return await post(qq,'identity',remote,actor=peer,action=action,**kwargs)
    candidate, = (await identity('list'))['candidates']
    assert not candidate['linked'] and 'account' not in candidate and candidate['provider']=='fixture'
    assert (await identity('link',id=candidate['id']))['changed']
    inferred, = [p for p in await directory() if node in p['nodes']]
    assert len(inferred['accounts'])==2 and inferred['links'][0]['id']<0
    await post(qq,'get',remote,404,id=first_id)
    assert (await identity('deny'))['changed']
    assert not (await identity('list'))['candidates']
    assert not (await identity('link',id=candidate['id']))['changed']
    await post(qq,'forget_batch',remote,batch_id='author1')
    for scope,batch in [(alice,'author1'),(alice,'author2'),(bob,'author1')]:
        await post(qq,'forget_batch',scope,batch_id=batch)
    await post(qq, "forget_batch", group, batch_id="game")
    assert not (await post(qq,'recall',elsewhere,**query))['known']
    assert "奶茶" not in (await post(pet, "social", desktop, query="告状"))["context"]
    await save(dict(data, grants=[]))
    await post(pet, "social", desktop, 403, query="告状")
    assert not (await post(qq, "social", owner, query="周六"))["context"]
    for binding, expected in [("qq", {"facts": 0, "moods": 1}), ("desktop", {"facts": 1, "moods": 0})]:
        reset = await client.post(endpoint + "reset", headers=ui, json={"binding": binding})
        assert reset.json() == expected, reset.text
    (await client.put(base + "/api/config", headers=ui, json=cfg)).raise_for_status()
    (await client.post(base + "/logout", headers=ui)).raise_for_status()
    print("PASS two-client social grants, private reports, quotes, evidence, withdrawal, and hot revocation", flush=True)


async def smoke(binary, db):
    token = secrets.token_urlsafe(32)
    headers = {"Authorization": f"Bearer {token}"}
    primary = "smoke-primary"

    async with connect(local_stdio(binary, db, primary)) as session:
        records = [await exercise(session, "stdio")]
        await exercise_mem_type(session, "stdio")

    async with http_server(binary, db, primary, token) as (base_url, _config_path):
        async with httpx.AsyncClient(trust_env=False) as client:
            for prefix in ("engram", "astrbot"):
                disabled = await client.post(f"{base_url}/{prefix}/recall", headers=headers, json={})
                assert disabled.status_code == 404, disabled.text
            assert (await client.get(f"{base_url}/")).status_code == 404

    adapter_token = secrets.token_urlsafe(32)
    admin_login = {"username": "smoke-admin", "password": secrets.token_urlsafe(32)}
    keys = {"vector": secrets.token_urlsafe(24), "rerank": secrets.token_urlsafe(24), "vision": secrets.token_urlsafe(24)}
    admin_settings = {name: {"api_key": key} for name, key in keys.items()}
    async with http_server(binary, db, primary, token, adapter_token, admin_login, settings=admin_settings) as (base_url, config_path):
        async with httpx.AsyncClient(trust_env=False, timeout=10) as client:
            await verify_auth(client, base_url)
            scope, query, shared_id = await exercise_bot_api(client, base_url, token, adapter_token)
            await exercise_memorize(client, base_url, token, adapter_token)
            await exercise_personal_records(client, base_url, adapter_token)
            await exercise_admin(client, base_url, token, adapter_token, admin_login, shared_id, config_path, keys)
            client.headers.update(headers)
            # AstrBot's WebUI tests Streamable HTTP before opening its SDK session.
            probe = await client.post(
                f"{base_url}/mcp",
                headers={"Accept": "application/json, text/event-stream"},
                json={
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "test-client", "version": "1.2.3"},
                    },
                },
            )
            assert probe.status_code == 200 and "result" in probe.json(), probe.text
            print("PASS AstrBot WebUI-style initialize probe", flush=True)
            async with connect(streamable_http_client(f"{base_url}/mcp", http_client=client)) as session:
                hits = (await call(session, "memory_search", query=query))["hits"]
                assert all(hit["memory"]["id"] != shared_id for hit in hits), hits
                assert (await session.call_tool("memory_get", {"id": shared_id})).isError
                records.append(await exercise(session, "streamable-http"))
        sse = sse_client(
            f"{base_url}/sse", headers=headers, sse_read_timeout=10,
            httpx_client_factory=partial(httpx.AsyncClient, trust_env=False),
        )
        async with connect(sse) as session:
            async with httpx.AsyncClient(trust_env=False, headers={"Origin": base_url}) as admin:
                login = await admin.post(f"{base_url}/login", json=admin_login)
                assert login.status_code == 204
                document = (await admin.get(f"{base_url}/api/config")).json()
                settings = document["settings"]
                updated = {**document, "settings": {**settings, "limits": {**settings["limits"], "query_chars": 4}}}
                saved = await admin.put(f"{base_url}/api/config", json=updated)
                assert saved.status_code == 200, saved.text
                try:
                    await session.call_tool("memory_search", {"query": "over-limit"})
                except McpError as error:
                    assert "configured limit" in str(error), error
                else:
                    raise AssertionError("existing SSE session ignored the new query limit")
                saved = await admin.put(f"{base_url}/api/config", json=document)
                assert saved.status_code == 200, saved.text
            records.append(await exercise(session, "legacy-sse"))

    async with http_server(binary, db, primary, token, adapter_token, admin_login) as (base_url, config_path):
        async with httpx.AsyncClient(trust_env=False) as client:
            evidence = await client.post(
                f"{base_url}/engram/evidence", json={"scope": scope, "id": shared_id, "channel": True},
                headers={"Authorization": f"Bearer {adapter_token}"},
            )
            evidence.raise_for_status()
            assert evidence.json()["messages"][0]["id"] == "turn-0", evidence.text
            await verify_snapshot(binary, db, primary, config_path, scope, shared_id, token, adapter_token, client, base_url)

    accounts = {
        "enabled": True,
        "groups": [
            {"name": "main-bot", "members": ["qq:10001", "telegram:10001"], "share_across_chats": False},
        ],
    }
    async with http_server(binary, db, "smoke-accounts", token, adapter_token, admin_login, settings={"accounts": accounts}) as (base_url, config_path):
        async with httpx.AsyncClient(trust_env=False, timeout=10) as client:
            await exercise_accounts(client, base_url, config_path, admin_login, adapter_token)

    async with http_server(binary, db, "smoke-social", token, adapter_token, admin_login) as (base_url, _):
        async with httpx.AsyncClient(trust_env=False, timeout=10) as client:
            await exercise_social(client, base_url, admin_login, adapter_token, token)

    async with connect(local_stdio(binary, db, "smoke-isolated")) as session:
        memory_id, content = records[0]
        result = await session.call_tool("memory_get", {"id": memory_id})
        assert result.isError, result
        assert (await call(session, "memory_search", query=content))["hits"] == []
        assert (await call(session, "memory_list"))["memories"] == []
        assert (await call(session, "memory_delete", id=memory_id))["deleted"] is False
        await call(session, "memory_write", content=content)

    async with connect(local_stdio(binary, db, primary)) as session:
        listing = await call(session, "memory_list")
        assert {memory["id"] for memory in listing["memories"]} == {item[0] for item in records}, listing
        for memory_id, content in records:
            memory = await call(session, "memory_get", id=memory_id)
            assert memory["content"] == content and memory["reinforcement"] == 2, memory
    print("PASS persistence across restarts and namespace isolation in the same database", flush=True)
    await verify_settings(binary, db)
    await exercise_vector(binary, db.parent)


async def verify_snapshot(binary, db, namespace, config_path, scope, shared_id, token, adapter_token, client, url):
    headers = {"Authorization": f"Bearer {adapter_token}"}
    body = {"scope": scope, "channel": True, "query": "zq4872"}
    async def locate(base):
        result = await client.post(base + "/engram/search_sources", headers=headers, json=body)
        result.raise_for_status()
        return result.json()["hits"][0]["source_seq"]

    seq = await locate(url)
    async with httpx.AsyncClient(headers={"Authorization": f"Bearer {token}"}, trust_env=False) as mcp_client:
        async with connect(streamable_http_client(url + "/mcp", http_client=mcp_client)) as session:
            first = await call(session, "memory_write", key="backup.preference", content="version one")
            second = await call(session, "memory_update", key=first["key"], expected_revision=first["revision"], content="version two")
    snapshot = db.parent / "snapshot.sqlite3"
    directory = db.parent / "restored"
    directory.mkdir()
    for args in (["--config", str(config_path), "backup", "--output", str(snapshot)],
                 ["restore", "--input", str(snapshot), "--to", str(directory)]):
        await asyncio.to_thread(subprocess.run, [str(binary), *args], check=True, capture_output=True, timeout=20)

    restored = directory / "engram.sqlite3"
    assert restored.is_file()
    async with http_server(binary, restored, namespace, token, adapter_token) as (base, _):
        assert await locate(base) == seq
        request = {"scope": scope, "channel": True, "id": shared_id, "source_seq": seq}
        exact = await client.post(base + "/engram/evidence", headers=headers, json=request)
        assert exact.json()["messages"][0]["id"] == "turn-2", exact.text
        hidden = await client.post(base + "/engram/evidence", headers=headers, json={**request, "channel": False})
        assert hidden.status_code == 404, hidden.text
        async with httpx.AsyncClient(headers={"Authorization": f"Bearer {token}"}, trust_env=False) as mcp_client:
            async with connect(streamable_http_client(base + "/mcp", http_client=mcp_client)) as session:
                assert (await call(session, "memory_get", key=first["key"])) == second
                versions = (await call(session, "memory_versions", id=first["id"]))["items"]
                assert versions[0]["content"] == first["content"] and versions[0]["revision"] == first["revision"]
    async with httpx.AsyncClient(headers={"Authorization": f"Bearer {token}"}, trust_env=False) as mcp_client:
        async with connect(streamable_http_client(url + "/mcp", http_client=mcp_client)) as session:
            assert (await call(session, "memory_delete", id=first["id"]))["deleted"]
    print("PASS online backup and restored source IDs, evidence and scope", flush=True)


async def verify_rest(base_url, client, session):
    base = base_url + '/api/v1/memories'
    async with httpx.AsyncClient(trust_env=False) as public:
        assert (await public.get(base)).status_code == 401
        assert (await public.get(base_url + '/docs')).status_code == 200
        spec = (await public.get(base_url + '/openapi.json')).json()
        assert spec['openapi'].startswith('3.1.')
        assert {'get', 'patch', 'delete'} <= spec['paths']['/api/v1/memories/{id}'].keys()
    assert (await client.post(base, json={'content': 'x'}, headers={'Origin': 'https://example.org'})).status_code == 403
    assert (await client.post(base, json={'content': 'x' * 3000})).status_code == 413
    assert (await client.post(base, json={'content': ''})).status_code == 422
    response = await client.post(base, headers={'Origin': base_url, 'Sec-Fetch-Site': 'same-origin'},
                                 json={'key': 'rest.check', 'content': 'restneedle', 'expected_revision': 0})
    response.raise_for_status()
    memory = response.json()
    record = f"{base}/{memory['id']}"
    assert (await call(session, 'memory_get', key='rest.check')) == memory
    assert (await client.get(record)).json() == memory
    assert memory['mem_type'] == 'factual'
    assert memory in (await client.get(base)).json()['memories']
    assert (await client.post(base + '/search', json={'query': 'restneedle'})).json()['hits'][0]['memory'] == memory
    planned = (await client.post(base, json={
        'content': 'restplan', 'mem_type': 'planned',
        'valid_from': '2000-01-01', 'valid_until': '2000-01-02',
    })).json()
    assert planned['mem_type'] == 'planned', planned
    assert (await client.post(base + '/search', json={'query': 'restplan'})).json()['hits'] == []
    expired = (await client.post(base + '/search', json={'query': 'restplan', 'include_expired': True})).json()['hits']
    assert [hit['memory']['id'] for hit in expired] == [planned['id']], expired
    listed = (await client.get(base, params={'include_expired': True})).json()['memories']
    assert planned['id'] in [item['id'] for item in listed], listed
    assert (await client.post(base, json={'content': 'someday', 'mem_type': 'someday'})).status_code == 422
    assert (await client.delete(f"{base}/{planned['id']}")).json()['deleted']
    edit = {'content': 'changed', 'expected_revision': memory['revision']}
    assert (await client.patch(record, json=edit)).json()['content'] == 'changed'
    assert (await client.patch(record, json=edit)).status_code == 409
    assert (await client.delete(record)).json()['deleted']
    assert (await client.get(record)).status_code == 404
    print('PASS OpenAPI discovery, REST CRUD/search, memory types, auth, limits, revision conflict and MCP interoperability', flush=True)


async def verify_settings(binary, db):
    """Configured settings must cap tool arguments, drive adapter defaults and be validated at startup."""
    settings = {
        "search": {"weight_relevance": 0, "weight_importance": 1, "weight_freshness": 0},
        "limits": {"search_limit": 1, "list_limit": 2, "search_max_chars": 10},
        "astrbot": {"recall_limit": 1, "evidence_page_size": 2, "batch_messages": 2},
        "body": {"mcp_bytes": 2048},
    }
    async with http_server(binary, db, "settings", "settings-token", settings=settings) as (base_url, _):
        headers = {"Authorization": "Bearer settings-token"}
        async with httpx.AsyncClient(headers=headers, trust_env=False) as client:
            async with connect(streamable_http_client(f"{base_url}/mcp", http_client=client)) as session:
                await verify_rest(base_url, client, session)
                await call(session, "memory_write", content="重要 记录 甲", importance=0.9)
                await call(session, "memory_write", content="重要 记录 乙", importance=0.1)
                await call(session, "memory_write", content="重要 记录 丙", importance=0.2)
                listing = await call(session, "memory_list", limit=99)
                assert len(listing["memories"]) == 2 and listing["next_before_id"], listing
                hits = (await call(session, "memory_search", query="重要", limit=99, max_chars=99))["hits"]
                assert [hit["memory"]["content"] for hit in hits] == ["重要 记录 甲"], hits
            response = await client.post(
                f"{base_url}/mcp", headers={"Accept": "application/json, text/event-stream"},
                json={"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"padding": "x" * 3000}},
            )
            assert response.status_code == 413, response.text
    async with http_server(binary, db, "settings", "settings-token", adapter_token="adapter", settings=settings) as (base_url, _):
        async with httpx.AsyncClient(trust_env=False) as client:
            adapter = {"Authorization": "Bearer adapter"}
            messages = [{"id": f"m{i}", "role": "user", "content": f"原文 {i}"} for i in range(3)]
            window = {"scope": {"adapter": "a", "conversation": "c", "persona": "p", "sender": "s"}, "batch_id": "b", "summary": "摘要 关键词", "messages": messages}
            too_many = await client.post(f"{base_url}/engram/remember", json=window, headers=adapter)
            assert too_many.status_code == 400 and "configured limit" in too_many.json()["error"], too_many.text
            window["messages"] = messages[:2]
            stored = (await client.post(f"{base_url}/engram/remember", json=window, headers=adapter)).json()
            recalled = (await client.post(f"{base_url}/engram/recall", json={"scope": {"adapter": "a", "conversation": "c", "persona": "p", "sender": "s"}, "query": "关键词"}, headers=adapter)).json()
            assert [hit["memory"]["id"] for hit in recalled["hits"]] == [stored["id"]], recalled
            first = (await client.post(f"{base_url}/engram/evidence", json={"scope": {"adapter": "a", "conversation": "c", "persona": "p", "sender": "s"}, "id": stored["id"]}, headers=adapter)).json()
            assert len(first["messages"]) == 2 and first["next_after"] is None, first
            body = await client.post(f"{base_url}/engram/remember", json={**window, "summary": "长" * 100, "messages": [{"id": "m", "role": "user", "content": "z" * 5000}]}, headers=adapter)
            assert body.status_code == 400, body.text
    for invalid, message in (
        ({"search": {"freshness_decay": 5}}, "settings.search.freshness_decay must be between 0 and 1"),
        ({"limits": {"search_limit": 0}}, "settings.limits.search_limit must be between 1 and 100"),
        ({"vector": {"enabled": True}}, "settings.vector.base_url is required when vector.enabled is true"),
        ({"rerank": {"enabled": True, "base_url": "https://example.com/v1", "model": "m", "top_n": 0}},
         "settings.rerank.top_n must be between 1 and 100"),
        ({"unknown": True}, "at line 1, column"),
    ):
        config = db.parent / "settings-invalid-config.json"
        config.write_text(json.dumps({"db": str(db), "namespace": "invalid", "settings": invalid}), encoding="utf-8")
        result = await asyncio.to_thread(subprocess.run, [str(binary), "--config", str(config)], capture_output=True, text=True, timeout=20, encoding="utf-8", errors="replace")
        assert result.returncode != 0 and message in result.stderr, (message, result.stderr)
    print("PASS advanced settings: caps, ranking, adapter limits, body limit, startup validation", flush=True)


def vector_rows(db, memory_id=None):
    connection = sqlite3.connect(db)
    try:
        if memory_id is None:
            return connection.execute("SELECT count(*) FROM memory_vectors").fetchone()[0]
        return connection.execute(
            "SELECT count(*) FROM memory_vectors WHERE memory_id = ?", (memory_id,)
        ).fetchone()[0]
    finally:
        connection.close()


async def exercise_vector(binary, scratch):
    """本地假 embeddings 服务上的端到端语义召回、降级、写后向量与 strict 语义。"""
    with FakeEmbeddings() as fake:
        settings = {
            "vector": {
                "enabled": True, "base_url": fake.url, "model": "fake-embed",
                "dimensions": EMBEDDING_DIMENSIONS, "top_k": 30, "min_cosine": 0.35,
                "candidate_limit": 5000, "timeout_seconds": 5, "batch_size": 16,
                "embed_on_write": True,
            },
        }
        db = scratch / "vector.sqlite3"
        token = secrets.token_urlsafe(32)
        headers = {"Authorization": f"Bearer {token}"}
        async with http_server(binary, db, "vector", token, settings=settings) as (base_url, _config):
            async with httpx.AsyncClient(headers=headers, trust_env=False, timeout=10) as client:
                async with connect(streamable_http_client(base_url + "/mcp", http_client=client)) as session:
                    latte = await call(session, "memory_write", content="咖啡 需要 手冲", importance=0.9)
                    assert latte["vector_embedded"] is True, latte
                    other = await call(session, "memory_write", content="server 部署 在 机房", importance=0.9)
                    assert vector_rows(db) == 2, vector_rows(db)

                    # 词面完全不重叠（拿铁 vs 咖啡/手冲），只有向量路由能召回。
                    result = await call(session, "memory_search", query="拿铁")
                    assert result["vector_used"] is True and result["reranked"] is False, result
                    assert [hit["memory"]["id"] for hit in result["hits"]][:1] == [latte["id"]], result

                    # strict 语义是「证据完整」，向量不得放宽。
                    strict = await call(session, "memory_search", query="拿铁", strict=True)
                    assert strict["hits"] == [], strict

                    # 更新正文后向量重算：旧语义不再命中，新语义可以召回。
                    updated = await call(
                        session, "memory_update", id=latte["id"], content="合同 模板 归档",
                        expected_revision=latte["revision"],
                    )
                    assert updated["vector_embedded"] is True, updated
                    stale = await call(session, "memory_search", query="拿铁")
                    assert all(hit["memory"]["id"] != latte["id"] for hit in stale["hits"]), stale
                    fresh = await call(session, "memory_search", query="协议")
                    assert [hit["memory"]["id"] for hit in fresh["hits"]][:1] == [latte["id"]], fresh

                    # 删除记忆后向量随外键级联清理。
                    assert (await call(session, "memory_delete", id=other["id"]))["deleted"]
                    assert vector_rows(db, other["id"]) == 0, vector_rows(db, other["id"])
                    assert vector_rows(db) == 1, vector_rows(db)

            # 假服务停掉后检索降级为词法并带 degraded 标记，写入仍成功。
            fake.stop()
            async with httpx.AsyncClient(headers=headers, trust_env=False, timeout=10) as client:
                async with connect(streamable_http_client(base_url + "/mcp", http_client=client)) as session:
                    degraded = await call(session, "memory_search", query="合同 模板")
                    assert degraded["vector_used"] is False, degraded
                    assert degraded["degraded"] == "embedding_unavailable", degraded
                    assert degraded["hits"], degraded
                    fallback = await call(session, "memory_write", content="降级 写入 仍 成功")
                    assert fallback["vector_embedded"] is False and fallback["vector_error"], fallback
    print("PASS vector recall, strict, write-through vectors, cascade delete and degraded fallback", flush=True)


def main():
    project_root = Path(__file__).resolve().parent.parent
    binary_name = "engram.exe" if os.name == "nt" else "engram"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=project_root / "target" / "debug" / binary_name)
    args = parser.parse_args()
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"Engram binary not found at {binary}. Run cargo build --locked or supply --binary.")

    scratch = project_root / "target"
    scratch.mkdir(exist_ok=True)
    with TemporaryDirectory(prefix="engram-smoke-", dir=scratch) as directory:
        db = Path(directory) / "smoke.sqlite3"
        asyncio.run(asyncio.wait_for(smoke(binary, db), timeout=90))


if __name__ == "__main__":
    main()
