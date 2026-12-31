"""端到端验证：真实 Engram 服务 + 插件 hook 流程。

脚本自己拉起一个临时 Engram 实例（随机端口、临时数据目录），验证以下流程。

1. 观察型 hook 收两条消息 → 窗口满 → ``POST /engram/remember`` 写入；
2. 阻断型 hook ``maisaka.planner.before_request`` → 检索命中 → 追加系统消息；
3. 工具 ``recall_memory`` 与命令 ``engram_status`` / ``engram_search``。
4. 私聊授权、群场景规则、多人原文作者和定向回复。

用法（在 MaiBot 仓库根目录执行）::

    .venv\\Scripts\\python.exe plugins/maibot_plugin_engram_memory/scripts/e2e.py

默认二进制路径 ``../../Engram/target/debug/engram.exe``，可用 ``--bin`` 或环境变量
``ENGRAM_BIN`` 覆盖。全部通过时退出码 0，任一断言失败退出码 1。
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import os
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Dict, List

PLUGIN_DIR = Path(__file__).resolve().parents[1]
DEFAULT_BIN = PLUGIN_DIR.parents[2] / "Engram" / "target" / "debug" / "engram.exe"
TOKEN = "e2e-token"
MCP_TOKEN = "{{SECRET_zk4msq8e}}"


def load_plugin_module() -> Any:
    """按文件路径加载插件模块。"""

    module_name = "engram_e2e_plugin"
    spec = importlib.util.spec_from_file_location(module_name, PLUGIN_DIR / "plugin.py")
    if spec is None or spec.loader is None:
        raise RuntimeError(f"无法加载插件模块：{PLUGIN_DIR / 'plugin.py'}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


def free_port() -> int:
    """取一个空闲端口。"""

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return int(probe.getsockname()[1])


def write_config(root: Path, port: int, login: Dict[str, str]) -> Path:
    """写临时 Engram 配置。"""

    config = {
        "db": str(root / "engram.sqlite3"),
        "namespace": "default",
        "transport": "http",
        "http": {
            "bind": f"127.0.0.1:{port}",
            "allowed_hosts": [],
            "adapter_tokens": [{"name": "mai", "token": TOKEN}],
            "admin_login": login,
            "mcp_token": MCP_TOKEN,
        },
    }
    path = root / "engram.json"
    path.write_text(json.dumps(config, ensure_ascii=False, indent=2), encoding="utf-8")
    return path


def edit_profile(url: str, login: Dict[str, str]) -> None:
    import urllib.request

    admin = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor())
    admin.addheaders = [("Origin", url)]
    headers = {"Content-Type": "application/json"}
    with admin.open(urllib.request.Request(url + "/login", json.dumps(login).encode(), headers), timeout=5):
        pass
    with admin.open(url + "/api/people", timeout=5) as response:
        person, = json.load(response)["people"]
    target, = person["profile_targets"]
    edit = dict(person_id=person["id"], target_id=target["id"], personality="偏爱短句", tone="轻松调侃")
    request = urllib.request.Request(url + "/api/people/profile", json.dumps(edit).encode(), headers, method="PUT")
    with admin.open(request, timeout=5) as response:
        assert json.load(response)["ok"]


def wait_healthy(url: str, process: subprocess.Popen[Any], timeout: float = 20.0) -> None:
    """等服务起来；进程提前退出就报错。"""

    import urllib.error
    import urllib.request

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"Engram 进程提前退出，退出码 {process.returncode}")
        try:
            with urllib.request.urlopen(f"{url}/health", timeout=1.0) as response:
                if response.status == 200:
                    return
        except (urllib.error.URLError, OSError):
            time.sleep(0.2)
    raise RuntimeError(f"Engram 未在 {timeout:.0f}s 内就绪：{url}")


def message(text: str, *, role_user: str, session: str = "e2e-session", group: str = "") -> Dict[str, Any]:
    """构造宿主序列化后的消息。"""

    return {
        "message_id": f"e2e-{abs(hash((text, session))) % 10**8}",
        "timestamp": str(time.time()),
        "platform": "qq",
        "account_id": "10000",
        "session_id": session,
        "processed_plain_text": text,
        "message_info": {
            "user_info": {"user_id": role_user, "user_nickname": "小林", "user_cardname": ""},
            "group_info": {"group_id": group, "group_name": "夜班群"} if group else None,
        },
    }


class CapturingContext:
    """最小 ctx：只提供插件用到的 paths / logger / send.text。"""

    def __init__(self, data_dir: Path) -> None:
        self.paths = SimpleNamespace(data_dir=data_dir)
        self.logger = None
        self.sent: List[str] = []
        self.send = SimpleNamespace(text=self._send_text)

    async def _send_text(self, text: str, stream_id: str = "") -> None:
        del stream_id
        self.sent.append(text)


async def run(binary: Path, *, keep: bool) -> None:
    """跑完整流程。"""

    plugin_module = load_plugin_module()
    root = Path(tempfile.mkdtemp(prefix="engram-e2e-"))
    port = free_port()
    login = {"username": "admin", "password": secrets.token_urlsafe(24)}
    config_path = write_config(root, port, login)
    url = f"http://127.0.0.1:{port}"

    process = subprocess.Popen(
        [str(binary), "--config", str(config_path)],
        cwd=str(root),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    checks: List[str] = []
    try:
        wait_healthy(url, process)
        checks.append(f"服务就绪 {url}")

        plugin = plugin_module.create_plugin()
        config = plugin.get_default_config()
        config["connection"].update({"base_url": url, "token": TOKEN, "timeout_seconds": 5.0})
        config["write"].update({"window_messages": 2, "window_seconds": 60.0, "max_chars": 2000})
        config["recall"].update({"limit": 4, "query_messages": 3})
        config["cognition"].update({"write_private": True, "inject_private": True})
        config["profiles"].update({"learn_private": True, "inject_private": True, "scene_rules": [
            {"adapter": "maibot", "conversation": "group:g-2", "learn": True, "inject": True},
        ]})
        plugin.set_plugin_config(config)
        context = CapturingContext(root / "plugin-data")
        context.paths.data_dir.mkdir(parents=True, exist_ok=True)
        plugin._set_context(context)
        await plugin.on_load()

        await plugin.collect_incoming(message=message("今晚我值夜班，十二点去机房", role_user="20000", group="g-1"))
        await plugin.collect_incoming(message=message("收到，记得带门禁卡", role_user="20000", group="g-1"))
        assert plugin._client is not None and plugin._client.counters["write_calls"] >= 1, "没有触发写回"
        assert plugin._spool is not None and plugin._spool.pending_count("e2e-session") == 0, "写回后仍有待写消息"
        checks.append("hook 收消息 → 窗口写回")

        question = message("我夜班几点去机房？", role_user="20000", group="g-1")
        await plugin.collect_incoming(message=question)
        injected = await plugin.inject_recall(
            session_id="e2e-session",
            items=[{"item_type": "UserMessageItem", "meta": {"item_id": "u-1"}, "parts": [{"type": "text", "text": "我夜班几点去机房？"}]}],
            tool_definitions=[],
            selected_history_count=1,
            built_message_count=1,
            selection_reason="e2e",
            item_schema_version=1,
        )
        assert injected is not None, "planner 钩子没有注入记忆"
        kwargs = injected["modified_kwargs"]
        system_items = [item for item in kwargs["items"] if item["item_type"] == "SystemMessageItem"]
        assert system_items, "注入结果里没有系统消息"
        injected_text = "\n".join(part["text"] for part in system_items[0]["parts"])
        assert "机房" in injected_text or "门禁" in injected_text, f"注入内容与记忆无关：{injected_text}"
        assert kwargs["selection_reason"] == "e2e", "注入时丢了原有 kwargs 字段"
        checks.append("planner 钩子注入系统消息")

        tool_result = await plugin.handle_recall_memory(stream_id="e2e-session", query="夜班 机房", limit=3)
        assert tool_result["content"] and "没有检索到" not in tool_result["content"], tool_result
        checks.append("工具 recall_memory")

        ok, reply, stop = await plugin.handle_status(stream_id="e2e-session")
        assert ok is True and stop is True, (ok, reply, stop)
        assert context.sent and "服务：可用" in context.sent[-1], context.sent
        checks.append("命令 engram_status")

        ok, reply, _stop = await plugin.handle_search(
            stream_id="e2e-session", matched_groups={"query": "门禁卡"}
        )
        assert ok is True, reply
        assert context.sent and "门禁" in context.sent[-1], context.sent[-1]
        checks.append("命令 engram_search")

        await plugin.collect_incoming(message=message("我打算周日去海边画展", role_user="20000", session="private"))
        await plugin.collect_outgoing(message=message("好呀", role_user="10000", session="private"))
        await plugin.collect_incoming(message=message("海边画展", role_user="20000", session="private"))
        blocks = await plugin._recall_blocks("private")
        prompt, = [block for block in blocks if block.startswith("[Engram 私聊记忆]")]
        entry, = json.loads(prompt.split("\n", 1)[1])["items"]
        assert entry["status"] == "planned" and "海边画展" in entry["summary"]
        checks.append("单人私聊认知记忆保留计划状态")
        await asyncio.to_thread(edit_profile, url, login)
        await plugin.collect_incoming(message=message("海边画展", role_user="20000", session="new-private"))
        result = await plugin.inject_recall(session_id="new-private", items=[])
        item, = result["modified_kwargs"]["items"]
        assert "轻松调侃" in item["parts"][0]["text"] and "画展" not in item["parts"][0]["text"]
        group = await plugin.inject_recall(session_id="e2e-session", items=[])
        assert "轻松调侃" not in str(group)
        assert await plugin.inject_group_profile(
            session_id="e2e-session", items=[], reply_message_id=question["message_id"]
        ) is None
        checks.append("私聊跨会话注入已授权画像，默认群不开启画像")

        other = message("我明天值班", role_user="30000", session="enabled", group="g-2")
        target = message("今晚听音乐", role_user="20000", session="enabled", group="g-2")
        await plugin.collect_incoming(message=other)
        assert await plugin.inject_group_profile(
            session_id="enabled", items=[], reply_message_id=other["message_id"]
        ) is None
        await plugin.collect_incoming(message=target)
        assert await plugin.inject_group_profile(
            session_id="enabled", items=[], reply_message_id=other["message_id"]
        ) is None
        group = await plugin.inject_group_profile(session_id="enabled", items=[], reply_message_id=target["message_id"])
        assert group is not None, "已授权群的回复器未收到画像"
        item, = group["modified_kwargs"]["items"]
        assert "轻松调侃" in item["parts"][0]["text"] and "画展" not in str(group)
        checks.append("群场景按回复目标注入画像，无画像用户及过期目标跳过")

        with closing(sqlite3.connect((root / "engram.sqlite3").as_uri() + "?mode=ro", uri=True)) as db:
            rows = db.execute(
                "SELECT s.message_id,p.provider,p.account,p.scene,s.actor_node_id,b.profile_sample "
                "FROM profile_authors p JOIN memory_sources s USING(seq) "
                "JOIN memory_batches b USING(namespace,batch_id) ORDER BY p.seq"
            ).fetchall()
        assert [row[1:] for row in rows[:2]] == [("qq", "20000", "group:g-1", None, 0)] * 2, rows
        assert rows[2:] == [
            (other["message_id"], "qq", "30000", "group:g-2", None, 1),
            (target["message_id"], "qq", "20000", "group:g-2", None, 1),
        ], rows
        checks.append("两个群均按原文记录作者，只有匹配规则的群附加旧版学习标记")

        await plugin.on_unload()
    finally:
        process.terminate()
        try:
            output = process.communicate(timeout=10)[0]
        except subprocess.TimeoutExpired:
            process.kill()
            output = process.communicate()[0]
        if process.returncode not in (0, None) and "error" in (output or "").lower():
            print(output[-2000:])
    for line in checks:
        print(f"PASS  {line}")
    if keep:
        print(f"临时数据目录：{root}")
    else:
        shutil.rmtree(root, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="Engram MaiBot 插件端到端验证")
    parser.add_argument(
        "--bin",
        default=os.environ.get("ENGRAM_BIN", str(DEFAULT_BIN)),
        help="Engram 可执行文件路径",
    )
    parser.add_argument("--keep", action="store_true", help="保留临时数据目录，便于排查")
    args = parser.parse_args()
    binary = Path(args.bin)
    if not binary.is_file():
        print(f"找不到 Engram 可执行文件：{binary}（先用 cargo build 构建，或设置 ENGRAM_BIN）", file=sys.stderr)
        return 1
    try:
        asyncio.run(run(binary, keep=args.keep))
    except AssertionError as exc:
        print(f"FAIL  {exc}", file=sys.stderr)
        return 1
    except Exception as exc:  # noqa: BLE001 - 脚本要把失败原因完整打给使用者
        print(f"FAIL  {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
