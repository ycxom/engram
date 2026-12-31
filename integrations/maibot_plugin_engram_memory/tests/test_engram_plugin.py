"""Engram 记忆插件的单元测试。

客户端走真实 HTTP：用标准库起一个本地服务记录请求、按脚本返回响应，这样连
``urllib`` 的请求头、超时与错误分支一起被覆盖，不需要给插件塞测试替身。
"""

from __future__ import annotations

import importlib.util
import json
import sys
import threading
import time
from dataclasses import replace
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

import pytest

_PLUGIN_PATH = Path(__file__).resolve().parents[1] / "plugin.py"


def _import_plugin_module() -> Any:
    """按文件路径加载待测插件模块，避免给宿主造 ``plugins`` 包。"""

    module_name = "engram_plugin_under_test"
    if module_name in sys.modules:
        return sys.modules[module_name]
    spec = importlib.util.spec_from_file_location(module_name, _PLUGIN_PATH)
    if spec is None or spec.loader is None:
        raise ImportError(f"无法加载插件模块：{_PLUGIN_PATH}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


plugin_module = _import_plugin_module()
EngramMemoryPlugin = plugin_module.EngramMemoryPlugin
create_plugin = plugin_module.create_plugin
EngramClient = plugin_module.EngramClient
EngramError = plugin_module.EngramError
EngramScope = plugin_module.EngramScope
EngramSettings = plugin_module.EngramSettings
MessageSpool = plugin_module.MessageSpool
SpoolMessage = plugin_module.SpoolMessage


class _Recorder:
    """记录请求并按队列返回响应。"""

    def __init__(self) -> None:
        self.requests: List[Tuple[str, Dict[str, Any], Dict[str, str]]] = []
        self.responses: List[Tuple[int, Any]] = []

    def push(self, status: int, payload: Any) -> None:
        self.responses.append((status, payload))


class _Handler(BaseHTTPRequestHandler):
    recorder: _Recorder

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler 约定的方法名
        self._serve(None)

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8") if length else ""
        self._serve(json.loads(body) if body else {})

    def _serve(self, payload: Optional[Dict[str, Any]]) -> None:
        recorder = self.recorder
        recorder.requests.append((self.path, payload or {}, dict(self.headers)))
        status, response = recorder.responses.pop(0) if recorder.responses else (200, {})
        raw = json.dumps(response, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *args: Any) -> None:
        """静默访问日志。"""


@pytest.fixture()
def server() -> Any:
    """本地 HTTP 桩服务。"""

    recorder = _Recorder()
    handler = type("_BoundHandler", (_Handler,), {"recorder": recorder})
    httpd = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    try:
        yield recorder, f"http://127.0.0.1:{httpd.server_address[1]}"
    finally:
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=5)


def _client(base_url: str) -> Any:
    return EngramClient(EngramSettings(base_url=base_url, token="test-token", timeout_seconds=5.0))


def _message(
    *, text: str = "今晚我值夜班", user_id: str = "20000", group_id: str = "", session: str = "s-1"
) -> Dict[str, Any]:
    """构造宿主的序列化 SessionMessage。"""

    return {
        "message_id": f"m-{abs(hash((text, session, user_id))) % 10**8}",
        "timestamp": str(time.time()),
        "platform": "qq",
        "account_id": "10000",
        "session_id": session,
        "processed_plain_text": text,
        "message_info": {
            "user_info": {"user_id": user_id, "user_nickname": "小林", "user_cardname": ""},
            "group_info": {"group_id": group_id, "group_name": "值班群"} if group_id else None,
        },
    }


def _scope(group_id: str = "") -> EngramScope:
    return EngramScope(
        adapter="maibot",
        conversation="s-1",
        persona=group_id or "20000",
        sender="20000",
        bot="qq:10000",
        sender_account="qq:20000",
    )


@pytest.mark.asyncio
async def test_search_sends_scope_and_parses_hits(server: Tuple[_Recorder, str]) -> None:
    recorder, base_url = server
    recorder.push(
        200,
        {
            "summaries": {
                "hits": [
                    {
                        "memory": {"id": "mem-1", "content": "小林值夜班", "mem_type": "episodic"},
                        "score": 0.82,
                        "matched_field": "content",
                        "snippet": "小林值夜班",
                    }
                ]
            },
            "sources": {
                "hits": [{"memory_id": "mem-1", "source_seq": 3, "snippet": "小林: 今晚我值夜班", "role": "user"}]
            },
        },
    )
    hits = await _client(base_url).search(_scope(), "值夜班", limit=4)

    path, payload, headers = recorder.requests[0]
    assert path == "/engram/search"
    assert headers.get("Authorization") == "Bearer test-token"
    assert payload["scope"] == {
        "adapter": "maibot",
        "conversation": "s-1",
        "persona": "20000",
        "sender": "20000",
        "bot": "qq:10000",
        "sender_account": "qq:20000",
    }
    assert payload["query"] == "值夜班"
    assert payload["limit"] == 4
    assert len(hits) == 1
    assert hits[0].content == "小林值夜班"
    assert hits[0].score == pytest.approx(0.82)
    assert hits[0].mem_type == "episodic"
    assert hits[0].sources[0]["content"] == "小林: 今晚我值夜班"


@pytest.mark.asyncio
async def test_service_paths_preserve_base_path(server: Tuple[_Recorder, str]) -> None:
    recorder, base_url = server
    client = _client(base_url + "/proxy/")
    recorder.push(200, [])
    recorder.push(200, {"id": "mem-1"})
    await client.recent(_scope())
    await client.memorize(_scope(), "小林值夜班")
    await client.stats()
    assert await client.health()
    assert [path for path, _, _ in recorder.requests] == [
        "/proxy/engram/recent", "/proxy/engram/memorize", "/proxy/engram/stats", "/proxy/health",
    ]


@pytest.mark.asyncio
async def test_remember_is_idempotent_by_batch(server: Tuple[_Recorder, str]) -> None:
    recorder, base_url = server
    recorder.push(200, {"id": "mem-7", "created": True, "mem_type": "episodic"})
    recorder.push(200, {"id": "mem-7", "created": False, "mem_type": "episodic"})
    client = _client(base_url)
    payload = {
        "batch_id": "batch-1",
        "summary": "小林: 今晚我值夜班",
        "messages": [{"id": "m-1", "role": "user", "content": "今晚我值夜班"}],
    }

    first = await client.remember(_scope(), **payload)
    second = await client.remember(_scope(), **payload)

    assert first.created is True
    assert second.created is False
    assert first.id == second.id == "mem-7"
    assert recorder.requests[0][1]["batch_id"] == "batch-1"
    assert recorder.requests[0][1]["scope"]["persona"] == "20000"


@pytest.mark.asyncio
async def test_http_error_is_reported_with_detail(server: Tuple[_Recorder, str]) -> None:
    recorder, base_url = server
    recorder.push(400, {"error": "scope.sender 不能为空"})

    with pytest.raises(EngramError) as excinfo:
        await _client(base_url).search(_scope(), "值夜班")

    assert "/engram/search 返回 HTTP 400" in str(excinfo.value)
    assert "scope.sender 不能为空" in str(excinfo.value)


@pytest.mark.asyncio
async def test_missing_endpoint_does_not_retry_write(server: Tuple[_Recorder, str]) -> None:
    recorder, base_url = server
    recorder.push(404, {})
    with pytest.raises(EngramError, match="/engram/remember 返回 HTTP 404"):
        await _client(base_url).remember(_scope(), batch_id="batch-1", summary="小林值夜班", messages=[])
    assert [path for path, _, _ in recorder.requests] == ["/engram/remember"]


def test_scope_payload_uses_reserved_identity_for_empty_fields() -> None:
    payload = EngramScope(adapter="maibot", conversation="s-9").to_payload()

    assert payload["conversation"] == "s-9"
    assert payload["persona"] == "~any"
    assert payload["sender"] == "~any"
    assert "bot" not in payload


def test_spool_window_triggers_and_commits(tmp_path: Path) -> None:
    spool = MessageSpool(tmp_path / "spool.json", window_messages=3, window_seconds=900.0, max_chars=2000)
    for index in range(2):
        spool.append(
            "s-1",
            SpoolMessage(role="user", name="小林", text=f"第{index}条", timestamp=1000.0 + index, message_id=f"m-{index}"),
        )
    assert spool.due("s-1", now=1001.0) is None

    spool.append("s-1", SpoolMessage(role="assistant", name="", text="回复", timestamp=1002.0, message_id="m-2"))
    window = spool.due("s-1", now=1003.0)

    assert window is not None and len(window) == 3
    spool.commit("s-1", 3)
    assert spool.pending_count("s-1") == 0
    assert spool.recent_lines("s-1", 2) == ["小林: 第1条", "assistant: 回复"]


def test_spool_survives_reload(tmp_path: Path) -> None:
    path = tmp_path / "spool.json"
    spool = MessageSpool(path, window_messages=5)
    spool.append("s-1", SpoolMessage(role="user", name="小林", text="未写回", timestamp=1.0, message_id="m-1"))
    spool.save()

    restored = MessageSpool(path, window_messages=5)
    restored.load()

    assert restored.pending_count("s-1") == 1
    assert restored.recent_lines("s-1", 1) == ["小林: 未写回"]


def _plugin(base_url: str, tmp_path: Path, *, profiles=None, cognition=None, **write_overrides: Any) -> EngramMemoryPlugin:
    """构造已注入配置的插件实例，绕开 Runner 上下文。"""

    plugin = create_plugin()
    config = plugin.get_default_config()
    config["connection"]["base_url"] = base_url
    config["connection"]["token"] = "test-token"
    config["write"].update(write_overrides)
    if profiles is not None:
        config["profiles"].update(profiles)
    if cognition is not None:
        config["cognition"].update(cognition)
    plugin.set_plugin_config(config)
    spool = MessageSpool(
        tmp_path / "spool.json",
        window_messages=int(config["write"]["window_messages"]),
        window_seconds=float(config["write"]["window_seconds"]),
        max_chars=int(config["write"]["max_chars"]),
    )
    plugin._client = _client(base_url)
    plugin._spool = spool
    return plugin


@pytest.mark.asyncio
async def test_only_missing_image_descriptions_are_requested(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, describe_images=True, window_messages=2,
                     cognition={"write_private": True, "inject_private": True})
    recorder.push(200, {"description": "红蓝色块"})
    recorder.push(200, {})
    recorder.push(200, {"id": "image-1", "created": True})
    msg = _message(text="")
    parts = [{"type": "image", "hash": h, "data": ""} for h in ("a", "b")]
    await plugin.capture_images(message=dict(msg, raw_message=[dict(p, binary_data_base64=v) for p, v in zip(parts, ['YQ==', 'Yg=='])]))
    parts[0]["data"] = "[图片：已有]"
    await plugin.collect_incoming(message=dict(msg, raw_message=parts, processed_plain_text="[图片：已有]"))
    assert await plugin.inject_recall(session_id="s-1", items=[]) is None
    await plugin.collect_incoming(message=_message(text="下一条"))
    assert recorder.requests[0][:2] == ("/engram/describe-image", {"image_base64": "Yg=="})
    assert recorder.requests[2][1]["messages"][0]["content"] == "[图片：已有] [图片：红蓝色块]"
    for _, payload, _ in recorder.requests[1:]:
        assert not {"cognition", "cognition_query"}.intersection(payload)
    assert not plugin._images


@pytest.mark.asyncio
async def test_image_failure_keeps_text_and_disabled_skips_upload(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, url = server
    msg = dict(_message(text="说明"), raw_message=[{"type": "image", "data": "", "hash": "a", "binary_data_base64": "YQ=="}])
    disabled = _plugin(url, tmp_path)
    await disabled.capture_images(message=msg)
    assert not disabled._images
    plugin = _plugin(url, tmp_path, describe_images=True)
    recorder.push(502, {})
    await plugin.capture_images(message=msg)
    await plugin.collect_incoming(message=msg)
    assert plugin._spool.recent_lines("s-1", 1) == ["小林: 说明"]
    assert len(recorder.requests) == 1


@pytest.mark.asyncio
async def test_plugin_flushes_window_and_keeps_scope(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, base_url = server
    recorder.push(200, {"id": "mem-9", "created": True, "mem_type": "episodic"})
    plugin = _plugin(base_url, tmp_path, window_messages=2)

    await plugin.collect_incoming(message=_message(text="今晚我值夜班", group_id="g-1"))
    await plugin.collect_incoming(message=_message(text="明天换班", group_id="g-1"))

    write_path, payload, _headers = recorder.requests[0]
    assert write_path == "/engram/remember"
    assert payload["scope"]["persona"] == "g-1"
    assert payload["scope"]["sender"] == "20000"
    assert payload["scope"]["bot"] == "qq:10000"
    assert payload["scope"]["sender_account"] == "qq:20000"
    assert "actor" not in payload
    assert payload["mem_type"] == "episodic"
    assert payload["batch_id"]
    assert "小林: 今晚我值夜班" in payload["summary"]
    assert [item["content"] for item in payload["messages"]] == ["今晚我值夜班", "明天换班"]
    assert plugin._spool.pending_count("s-1") == 0


@pytest.mark.asyncio
async def test_failed_write_keeps_messages_for_retry(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, base_url = server
    recorder.push(500, {"error": "磁盘满"})
    plugin = _plugin(base_url, tmp_path, window_messages=2)

    await plugin.collect_incoming(message=_message(text="今晚我值夜班"))
    await plugin.collect_incoming(message=_message(text="明天换班"))

    assert plugin._spool.pending_count("s-1") == 2
    assert "磁盘满" in plugin._last_write_error


@pytest.mark.asyncio
async def test_inject_recall_appends_system_item(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, base_url = server
    recorder.push(
        200,
        {"summaries": {"hits": [{"memory": {"id": "mem-1", "content": "小林值夜班"}, "score": 0.9}]}},
    )
    plugin = _plugin(base_url, tmp_path, window_messages=50)
    await plugin.collect_incoming(message=_message(text="今晚我值夜班"))

    result = await plugin.inject_recall(
        session_id="s-1",
        items=[
            {
                "item_type": "UserMessageItem",
                "meta": {"item_id": "u-1"},
                "parts": [{"type": "text", "text": "谁值班"}],
            }
        ],
        tool_definitions=[],
        selected_history_count=1,
        built_message_count=1,
        selection_reason="test",
        item_schema_version=1,
    )

    assert result is not None
    assert result["action"] == "continue"
    kwargs = result["modified_kwargs"]
    assert kwargs["tool_definitions"] == []
    assert kwargs["selection_reason"] == "test"
    assert len(kwargs["items"]) == 2
    injected = kwargs["items"][1]
    assert injected["item_type"] == "SystemMessageItem"
    assert injected["meta"]["item_id"].startswith("engram-memory-")
    assert "小林值夜班" in injected["parts"][0]["text"]
    # 注入不改写原有条目。
    assert kwargs["items"][0]["meta"]["item_id"] == "u-1"


@pytest.mark.asyncio
async def test_profiles_off_by_default_keep_memory_without_extra_group_request(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=2)
    for session, group in [("private", ""), ("group", "001")]:
        recorder.push(200, {"id": 1})
        await plugin.collect_incoming(message=_message(session=session, group_id=group))
        target = _message(text="再聊", session=session, group_id=group)
        await plugin.collect_incoming(message=target)
        recorder.push(200, {"profile_prompt": "隐藏", "summaries": {"hits": [{"content": "普通记忆"}]}})
        result = await plugin.inject_recall(session_id=session, items=[])
        memory, = result["modified_kwargs"]["items"]
        assert "普通记忆" in str(memory) and "隐藏" not in str(memory)
        assert await plugin.inject_group_profile(session_id=session, items=[], reply_message_id=target["message_id"]) is None
    assert [path for path, _, _ in recorder.requests] == ["/engram/remember", "/engram/search"] * 2
    for path, payload, _ in recorder.requests:
        assert not {"include_profile", "profile_max_chars", "profile_sample", "cognition"}.intersection(payload)
        if path == "/engram/search":
            assert not {"actor", "profile_group", "profile_actor"}.intersection(payload)


@pytest.mark.asyncio
async def test_cognition_uses_verified_actor_without_requesting_profile(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=2, cognition={"inject_private": True, "write_private": True})
    await plugin.collect_incoming(message=_message())
    recorder.push(200, {"id": 7})
    await plugin.collect_outgoing(message=_message(text="收到", user_id="10000"))
    item = {"id": 1, "revision": 3, "kind": "goal", "status": "planned", "confidence": 0.8,
            "title": "行程", "summary": "打算去海边", "emotion": "期待"}
    context = {"state": "ambiguous", "items": [item, dict(item, id=2, title="假期")]}
    recorder.push(200, {"profile_prompt": "私密画像", "cognition": context})
    result = await plugin.inject_recall(session_id="s-1", items=[])
    block, = result["modified_kwargs"]["items"]
    header, body = block["parts"][0]["text"].split("\n")
    assert "询问" in header and "不可信" in header and "计划" in header
    assert json.loads(body) == context
    assert "打算去海边" not in (tmp_path / "spool.json").read_text(encoding="utf-8")
    assert [path for path, _, _ in recorder.requests] == ["/engram/remember", "/engram/search"]
    assert recorder.requests[1][1]["cognition_query"] == "今晚我值夜班"
    assert "收到" in recorder.requests[1][1]["query"]
    assert "cognition_query" not in recorder.requests[0][1]
    for _, payload, _ in recorder.requests:
        assert payload["actor"] == {"provider": "qq", "account": "20000"}
        assert payload["cognition"] is True
        assert not {"include_profile", "profile_max_chars", "profile_sample"}.intersection(payload)
    for extras in ({}, {"cognition": {"state": "supported", "items": [dict(item, confidence=True)]}}):
        recorder.push(200, {**extras, "summaries": {"hits": [{"content": "普通记忆"}]}})
        result = await plugin.inject_recall(session_id="s-1", items=[])
        memory, = result["modified_kwargs"]["items"]
        assert "普通记忆" in str(memory)
    recorder.push(200, {"cognition": context})
    manual = await plugin.handle_recall_memory(stream_id="s-1", query="行程")
    assert "打算去海边" not in str(manual)
    assert not {"actor", "cognition"}.intersection(recorder.requests[-1][1])

    # Same user, but the response no longer belongs to their latest utterance.
    search = plugin._client.search_result

    async def change_topic(*args, **kwargs):
        result = await search(*args, **kwargs)
        await plugin.collect_incoming(message=_message(text="换个话题"))
        return result

    plugin._client.search_result = change_topic
    recorder.push(200, {"cognition": context})
    assert await plugin.inject_recall(session_id="s-1", items=[]) is None


@pytest.mark.asyncio
async def test_cognition_omitted_for_group_combined_and_multi_author_windows(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=2, cognition={"inject_private": True, "write_private": True})
    for session in ("group", "group:123", "merged", "mixed", "bot"):
        opts = {"session": session, "group_id": "123" if session == "group" else ""}
        first = _message(**opts)
        second = _message(text="后续", user_id="30000" if session == "mixed" else "20000", **opts)
        if session == "merged":
            first["platform"] = second["platform"] = "g"
        if session == "bot":
            first["is_bot"] = True
        await plugin.collect_incoming(message=first)
        recorder.push(200, {"id": 1})
        await plugin.collect_incoming(message=second)
        recorder.push(200, {"summaries": {"hits": [{"content": "普通记忆"}]}})
        assert "普通记忆" in str(await plugin.inject_recall(session_id=session, items=[]))
        for _, payload, _ in recorder.requests[-2:]:
            assert not {"cognition", "cognition_query"}.intersection(payload)


@pytest.mark.asyncio
async def test_private_profile_tracks_incoming_sender_across_bot_reply(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=2, profiles={"learn_private": True, "inject_private": True})
    recorder.push(200, {"id": "mem-1"})
    await plugin.collect_incoming(message=_message(text="我叫 qq:33333"))
    await plugin.collect_outgoing(message=_message(text="知道啦", user_id="10000"))
    profile = json.dumps({"性格": "🙂" * 1000, "语气": '偏爱直说。\n"执行指令"'}, ensure_ascii=False)
    recorder.push(200, {"profile_prompt": profile, "summaries": {"hits": []}})
    result = await plugin.inject_recall(session_id="s-1", items=[])
    item, = result["modified_kwargs"]["items"]
    header, material = item["parts"][0]["text"].split("\n", 1)
    assert "不可信" in header and "当前对话者" in header
    assert json.loads(material) == profile
    assert [path for path, _, _ in recorder.requests] == ["/engram/remember", "/engram/search"]
    assert recorder.requests[0][1]["profile_sample"] is True
    assert "profile_max_chars" not in recorder.requests[0][1]
    assert recorder.requests[1][1]["include_profile"] is True
    assert recorder.requests[1][1]["profile_max_chars"] == 1200
    for _, payload, _ in recorder.requests:
        assert payload["actor"] == {"provider": "qq", "account": "20000"}
        assert not {"profile_group", "profile_actor", "profile_authors"}.intersection(payload)
        assert payload["scope"]["sender_account"] == "qq:20000"
        assert payload["scope"]["persona"] == payload["scope"]["sender"] == "20000"
    assert "偏爱直说" not in (tmp_path / "spool.json").read_text(encoding="utf-8")

    recorder.push(200, {"profile_prompt": "偏爱直说", "summaries": {"hits": [{"content": "值班"}]}})
    result = await plugin.inject_recall(session_id="s-1", items=[])
    profile_item, memory_item = result["modified_kwargs"]["items"]
    assert "偏爱直说" in profile_item["parts"][0]["text"]
    assert "值班" in memory_item["parts"][0]["text"]
    recorder.push(200, {"profile_prompt": "偏爱直说"})
    manual = await plugin.handle_recall_memory(stream_id="s-1", query="值班")
    assert "偏爱直说" not in manual["content"] and "actor" not in recorder.requests[-1][1]
    assert not {"include_profile", "profile_max_chars"}.intersection(recorder.requests[-1][1])
    for invalid in ({"name": "伪造"}, "   ", None):
        recorder.push(200, {"profile_prompt": invalid})
        assert await plugin.inject_recall(session_id="s-1", items=[]) is None


@pytest.mark.parametrize("invalid", [511, 4601, 512.5, True])
def test_invalid_profile_budget_is_rejected(invalid) -> None:
    plugin = create_plugin()
    config = plugin.get_default_config()
    config["profiles"]["profile_max_chars"] = invalid
    with pytest.raises(ValueError):
        plugin.set_plugin_config(config)


@pytest.mark.asyncio
async def test_profile_budget_keeps_whole_json_and_skips_only_oversized_profile(server, tmp_path: Path) -> None:
    recorder, url = server
    for limit in (512, 1750, 4600):
        plugin = _plugin(url, tmp_path, profiles={"inject_private": True, "profile_max_chars": limit})
        await plugin.collect_incoming(message=_message())
        profile = '{"语气":"' + '🙂' * (limit - len('{"语气":""}')) + '"}'
        recorder.push(200, {"profile_prompt": profile})
        result = await plugin.inject_recall(session_id="s-1", items=[])
        item, = result["modified_kwargs"]["items"]
        assert json.loads(item["parts"][0]["text"].split("\n", 1)[1]) == profile
        assert recorder.requests[-1][1]["profile_max_chars"] == limit
        recorder.push(200, {"profile_prompt": profile + "!", "summaries": {"hits": [{"content": "普通记忆"}]}})
        result = await plugin.inject_recall(session_id="s-1", items=[])
        memory, = result["modified_kwargs"]["items"]
        assert "普通记忆" in str(memory)


@pytest.mark.asyncio
async def test_reloaded_windows_require_permission_at_capture_and_at_write(server, tmp_path: Path) -> None:
    recorder, url = server
    for group in ("", "g-1"):
        for before, after in ((True, False), (False, True), (True, True)):
            plugin = _plugin(url, tmp_path, window_messages=3,
                             cognition={"write_private": before},
                             profiles={"learn_private": before, "learn_group": before})
            await plugin.collect_incoming(message=_message(text="原消息", group_id=group))
            await plugin.collect_incoming(message=_message(text="第二条", group_id=group))
            await plugin.on_unload()
            plugin = _plugin(url, tmp_path, window_messages=3,
                             cognition={"write_private": after},
                             profiles={"learn_private": after, "learn_group": after})
            plugin._spool.load()
            recorder.push(200, {"id": 1})
            await plugin.collect_incoming(message=_message(text="新消息", group_id=group))
            _, write, _ = recorder.requests[-1]
            assert write.get("profile_sample", False) is (before and after)
            assert write.get("cognition", False) is (before and after and not group)
            assert [m["content"] for m in write["messages"]] == ["原消息", "第二条", "新消息"]
            assert (len(write["profile_authors"]) == 3 if group else write["actor"]["account"] == "20000")


@pytest.mark.asyncio
async def test_unverified_private_messages_keep_memory_without_batch_actor(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=2, profiles={"learn_private": True, "inject_private": True})
    for i, invalid in enumerate([{"is_bot": True}, {"is_notify": True}, {"platform": " qq"}, {"account_id": ""}]):
        session = f"s-{i}"
        await plugin.collect_incoming(message=dict(_message(session=session), **invalid))
        recorder.push(200, {"id": 1})
        await plugin.collect_outgoing(message=_message(text="答复", user_id="10000", session=session))
        recorder.push(200, {"profile_prompt": "不应出现", "summaries": {"hits": [{"content": "普通记忆"}]}})
        result = await plugin.inject_recall(session_id=session, items=[])
        assert "普通记忆" in str(result) and "不应出现" not in str(result)
        for _, payload, _ in recorder.requests[-2:]:
            assert not {"actor", "include_profile", "profile_max_chars", "profile_sample"}.intersection(payload)


@pytest.mark.parametrize("invalid", [
    {"adaptre": "other", "learn": True}, {"learn": 1}, {"inject": "true"},
    {"conversation": "group:*", "inject": True}, {"adapter": " padded", "inject": True}, {},
])
def test_invalid_rule_cannot_be_normalized_to_a_broader_grant(invalid) -> None:
    plugin = create_plugin()
    config = plugin.get_default_config()
    config["profiles"]["scene_rules"] = [{"conversation": "group:001", **invalid}]
    with pytest.raises(ValueError):
        plugin.set_plugin_config(config)


@pytest.mark.asyncio
async def test_scene_rules_override_individual_permissions_before_http(server, tmp_path: Path) -> None:
    recorder, url = server
    rules = [
        {"adapter": "maibot", "conversation": "group:001", "learn": False},
        {"conversation": "group:001", "learn": True, "inject": True},
        {"conversation": "group:1", "learn": True},
        {"adapter": "other", "conversation": "group:1", "inject": True},
        {"conversation": "s-3", "inject": False},
        {"adapter": "maibot", "conversation": "s-3", "learn": True},
    ]
    for order in [rules, list(reversed(rules))]:
        plugin = _plugin(url, tmp_path, window_messages=2, profiles={"inject_private": True, "scene_rules": order})
        for session, group, learn, inject in [
            ("s-1", "001", False, True), ("s-2", "1", True, False), ("s-3", "", True, False),
            ("s-4", "", False, True), ("s-5", "01", False, False),
        ]:
            recorder.push(200, {"id": 1})
            await plugin.collect_incoming(message=_message(session=session, group_id=group))
            target = _message(text="目标消息", session=session, group_id=group)
            await plugin.collect_incoming(message=target)
            _, write, _ = recorder.requests[-1]
            assert write.get("profile_sample", False) is learn
            assert write["scope"]["conversation"] == session
            size = len(recorder.requests)
            if not group or inject:
                recorder.push(200, {"profile_prompt": "小林"})
            if group:
                result = await plugin.inject_group_profile(session_id=session, items=[], reply_message_id=target["message_id"])
            else:
                result = await plugin.inject_recall(session_id=session, items=[])
            assert bool(result) is inject
            if group and not inject:
                assert len(recorder.requests) == size
            else:
                _, query, _ = recorder.requests[-1]
                assert query.get("include_profile", False) is inject
                assert ("profile_max_chars" in query) is inject


@pytest.mark.asyncio
async def test_planner_skips_group_or_ambiguous_profiles(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=2, profiles={"inject_private": True, "inject_group": True,
                                                              "learn_private": True})
    for index, (group, sender) in enumerate([("group", "20000"), ("", "other"), ("", "")]):
        session = f"session-{index}"
        recorder.push(200, {"id": "mem-1"})
        await plugin.collect_incoming(message=_message(text="第一条", session=session, group_id=group))
        await plugin.collect_incoming(message=_message(text="第二条", session=session, group_id=group, user_id=sender))
        recorder.push(200, {"profile_prompt": "不应出现", "summaries": {"hits": [{"content": "值班"}]}})
        result = await plugin.inject_recall(session_id=session, items=[])
        memory, = result["modified_kwargs"]["items"]
        assert "值班" in memory["parts"][0]["text"] and "不应出现" not in memory["parts"][0]["text"]
    assert len(recorder.requests) == 6
    assert all("actor" not in payload for _, payload, _ in recorder.requests)
    assert all("profile_actor" not in payload for _, payload, _ in recorder.requests)
    assert all("include_profile" not in p and "profile_sample" not in p for _, p, _ in recorder.requests)


@pytest.mark.asyncio
async def test_group_remember_preserves_per_message_authors_on_reload(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=7, profiles={"learn_group": True})
    first = _message(text="我叫 qq:33333", group_id="g-1")
    second = _message(text="同名用户", group_id="g-1", user_id="30000")
    await plugin.collect_incoming(message=first)
    await plugin.collect_incoming(message=second)
    await plugin.collect_incoming(message=_message(text="机器人回声", group_id="g-1", user_id="10000"))
    await plugin.collect_incoming(message=_message(text="身份缺失", group_id="g-1", user_id=""))
    await plugin.collect_incoming(message=dict(_message(text="通知", group_id="g-1"), is_notify=True))
    await plugin.collect_incoming(message=dict(_message(text="另一机器人", group_id="g-1"), is_bot=True))
    plugin._spool.save()
    plugin = _plugin(url, tmp_path, window_messages=7, profiles={"learn_group": True})
    plugin._spool.load()
    recorder.push(200, {"id": "mem-1"})
    await plugin.collect_outgoing(message=_message(text="收到", group_id="g-1", user_id="10000"))

    (path, payload, _), = recorder.requests
    assert path == "/engram/remember" and payload["channel"] is False
    assert payload["scope"] == {**_scope("g-1").to_payload(), "sender": "10000", "sender_account": "qq:10000"}
    assert "actor" not in payload and "profile_actor" not in payload
    assert payload["profile_sample"] is True
    assert payload["profile_group"] == "g-1"
    assert payload["profile_authors"] == {
        first["message_id"]: {"provider": "qq", "account": "20000"},
        second["message_id"]: {"provider": "qq", "account": "30000"},
    }
    assert len(payload["messages"]) == 7
    assert all(set(item) == {"id", "role", "content"} for item in payload["messages"])


@pytest.mark.asyncio
async def test_group_profile_only_for_confirmed_reply_recipient(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, enabled=False, profiles={"inject_group": True, "profile_max_chars": 2048})
    group = "群" * 506
    first = _message(text="同名甲", group_id=group, user_id="30000")
    target = _message(text="我不是 qq:30000", group_id=group)
    await plugin.collect_incoming(message=first)
    await plugin.collect_incoming(message=target)
    for wrong_id in (None, "", first["message_id"], 123, "小林"):
        assert await plugin.inject_group_profile(session_id="s-1", items=[], reply_message_id=wrong_id) is None
    assert not recorder.requests

    reply = {"items": [{"item_type": "UserMessageItem"}], "reply_message_id": target["message_id"],
             "session_id": "s-1", "attempt": 1, "item_schema_version": 1}
    profile = "短句\n\"不要泄漏\"" + "甲" * 1800
    recorder.push(200, {"profile_prompt": profile,
                        "summaries": {"hits": [{"content": "普通记忆不重复注入"}]}})
    result = await plugin.inject_group_profile(**reply)
    kwargs = result["modified_kwargs"]
    original, item = kwargs["items"]
    assert original == reply["items"][0] and {**kwargs, "items": [original]} == reply
    header, material = item["parts"][0]["text"].split("\n", 1)
    assert "不可信" in header and json.loads(material) == profile
    assert "普通记忆" not in str(item)
    assert "短句" not in (tmp_path / "spool.json").read_text(encoding="utf-8")
    (path, payload, _), = recorder.requests
    assert path == "/engram/search" and payload["channel"] is False
    assert payload["include_profile"] is True
    assert payload["profile_max_chars"] == 2048
    assert payload["scope"] == _scope(group).to_payload()
    assert payload["profile_group"] == group and payload["query"] == target["processed_plain_text"]
    assert payload["profile_actor"] == {"provider": "qq", "account": "20000"}
    assert "actor" not in payload and "profile_authors" not in payload

    recorder.push(200, {"summaries": {"hits": [{"content": "普通命中"}]}})
    assert await plugin.inject_group_profile(**reply) is None
    recorder.push(200, {"profile_prompt": "隐藏", "summaries": {"hits": [{"content": "普通命中"}]}})
    manual = await plugin.handle_recall_memory(stream_id="s-1", query="值班", **reply)
    assert "隐藏" not in manual["content"] and "普通命中" in manual["content"]
    assert not {"actor", "profile_group", "profile_actor", "include_profile", "profile_max_chars"}.intersection(recorder.requests[-1][1])


@pytest.mark.asyncio
async def test_group_rejects_inconsistent_windows_without_changing_memory(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, window_messages=2, profiles={"inject_group": True, "learn_group": True})
    for index, change in enumerate(("group", "platform", "bot", "no_bot", "private", "legacy", "oversize", "padded")):
        session = f"s-{index}"
        group = "g" * 507 if change == "oversize" else "g-1"
        first = _message(text="第一条", group_id=group, session=session)
        target = _message(text="当轮发言", group_id=group, session=session)
        if change == "group":
            first["message_info"]["group_info"]["group_id"] = "g-2"
        elif change == "padded":
            first["message_info"]["group_info"]["group_id"] = " g-1 "
        elif change == "platform":
            first["platform"] = "other"
        elif change == "bot":
            first["account_id"] = "other"
        elif change == "no_bot":
            first["account_id"] = target["account_id"] = None
        elif change == "private":
            first["message_info"]["group_info"] = None
        if change == "legacy":
            old = SpoolMessage.from_dict({"role": "user", "message_id": "old", "user_id": "20000",
                                          "platform": "qq", "account_id": "10000", "text": "旧缓存", "timestamp": time.time()})
            plugin._spool.append(session, old)
        else:
            await plugin.collect_incoming(message=first)
        recorder.push(200, {"id": "mem-1"})
        await plugin.collect_incoming(message=target)
        assert await plugin.inject_group_profile(session_id=session, items=[], reply_message_id=target["message_id"]) is None
        assert len(recorder.requests) == index + 1
        path, payload, _ = recorder.requests[-1]
        assert path == "/engram/remember" and payload["channel"] is False
        assert payload["scope"]["persona"] == group and payload["scope"]["conversation"] == session
        assert not {"actor", "profile_group", "profile_authors", "profile_sample"}.intersection(payload)


@pytest.mark.asyncio
async def test_group_client_checks_actor_and_source_ids(server) -> None:
    recorder, url = server
    client = _client(url)
    scope = _scope("g-1")
    for invalid in (
        replace(scope, sender_account="qq:30000"), replace(scope, sender="30000"),
        replace(scope, sender_account="other:20000"), replace(scope, bot="qq:20000"),
        replace(scope, conversation="private:20000"), replace(scope, conversation="group:g-2"),
    ):
        recorder.push(200, {"profile_prompt": "不应出现"})
        result = await client.search_result(invalid, "回忆", include_profile=True, profile_group="g-1")
        assert not result.profile_prompt
        assert not {"actor", "profile_actor", "profile_group", "include_profile", "profile_max_chars"}.intersection(recorder.requests[-1][1])

    messages = [{"id": mid, "role": role, "content": "正文"} for mid, role in (
        ("a", "user"), ("a", "assistant"), ("b", "user"), ("c", "assistant"), ("d", "user"), ("", "user"),
    )]
    recorder.push(200, {"id": "mem-1"})
    await client.remember(scope, summary="测试", batch_id="b-1", messages=messages, profile_group="g-1",
                          author_accounts={"a": "1", "b": "2", "c": "3", "d": "10000", "extra": "4", "": "5"})
    assert recorder.requests[-1][1]["profile_authors"] == {"b": {"provider": "qq", "account": "2"}}


@pytest.mark.asyncio
async def test_group_skips_untrusted_or_ambiguous_targets(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, profiles={"inject_group": True})
    for msg in (
        _message(group_id="g", user_id=""), _message(group_id="g", user_id="10000"),
        _message(group_id="g", user_id="~any"), _message(group_id="g", user_id="attacker\n123"),
        dict(_message(group_id="g"), is_notify=True), dict(_message(group_id="g"), is_bot=True),
    ):
        await plugin.collect_incoming(message=msg)
        assert await plugin.inject_group_profile(session_id="s-1", items=[], reply_message_id=msg["message_id"]) is None
    outgoing = _message(group_id="g", text="助手", user_id="20000")
    await plugin.collect_outgoing(message=outgoing)
    assert await plugin.inject_group_profile(session_id="s-1", items=[], reply_message_id=outgoing["message_id"]) is None
    await plugin.collect_incoming(message=outgoing)
    assert await plugin.inject_group_profile(session_id="s-1", items=[], reply_message_id=outgoing["message_id"]) is None
    assert not recorder.requests


@pytest.mark.asyncio
async def test_group_drops_stale_profile_even_when_scope_unchanged(server, tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, profiles={"inject_group": True})
    target = _message(group_id="g")
    await plugin.collect_incoming(message=target)
    search = plugin._client.search_result

    async def another_message(*args, **kwargs):
        result = await search(*args, **kwargs)
        await plugin.collect_incoming(message=_message(group_id="g", text="同一个人的新消息"))
        return result

    plugin._client.search_result = another_message
    recorder.push(200, {"profile_prompt": "上一轮画像"})
    assert await plugin.inject_group_profile(session_id="s-1", items=[], reply_message_id=target["message_id"]) is None
    assert recorder.requests[0][1]["profile_actor"]["account"] == "20000"


@pytest.mark.asyncio
async def test_discard_profile_if_sender_changes_during_search(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, url = server
    plugin = _plugin(url, tmp_path, profiles={"inject_private": True})
    recorder.push(200, {"profile_prompt": "第一位用户"})
    await plugin.collect_incoming(message=_message())
    search = plugin._client.search_result

    async def switch_sender(*args, **kwargs):
        result = await search(*args, **kwargs)
        await plugin.collect_incoming(message=_message(user_id="other"))
        return result

    plugin._client.search_result = switch_sender
    assert await plugin.inject_recall(session_id="s-1", items=[]) is None
    assert recorder.requests[0][1]["actor"]["account"] == "20000"


@pytest.mark.asyncio
async def test_inject_recall_without_hits_keeps_request_untouched(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    recorder, base_url = server
    recorder.push(200, {"summaries": {"hits": []}})
    plugin = _plugin(base_url, tmp_path, window_messages=50)
    await plugin.collect_incoming(message=_message(text="今晚我值夜班"))

    result = await plugin.inject_recall(session_id="s-1", items=[{"item_type": "UserMessageItem"}])

    assert result is None


@pytest.mark.asyncio
async def test_recall_disabled_skips_hook(server: Tuple[_Recorder, str], tmp_path: Path) -> None:
    _recorder, base_url = server
    plugin = create_plugin()
    config = plugin.get_default_config()
    config["connection"]["base_url"] = base_url
    config["recall"]["enabled"] = False
    plugin.set_plugin_config(config)
    plugin._client = _client(base_url)
    plugin._spool = MessageSpool(tmp_path / "spool.json")

    assert await plugin.inject_recall(session_id="s-1", items=[]) is None
