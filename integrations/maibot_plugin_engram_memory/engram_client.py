"""Engram 记忆服务的插件侧 HTTP 客户端。

插件进程只能依赖标准库，这里用 ``urllib.request`` 在工作者线程里发起请求，避免与
Host 的依赖（httpx 等）耦合。

作用域映射（Engram Scope）：
- ``adapter`` 固定为 ``maibot``；
- ``conversation`` 取聊天流 ID；
- ``persona`` 取群 ID 或发言人 ID；
- ``sender`` 取发言人 ``user_id``；
- ``bot`` 取配置里的 bot 账号，缺省时由调用方用接收账号拼出 ``<platform>:<账号>``；
- ``sender_account`` 取 ``<platform>:<user_id>``，标识当前平台上的发言人。
"""

from __future__ import annotations

import asyncio
import json
import urllib.error
import urllib.request
from collections import Counter
from dataclasses import dataclass, field
from typing import Any, Dict, List, Mapping, Optional, Sequence

ADAPTER = "maibot"
SEARCH_PATH = "/engram/search"
RECENT_PATH = "/engram/recent"
REMEMBER_PATH = "/engram/remember"
MEMORIZE_PATH = "/engram/memorize"
STATS_PATH = "/engram/stats"
DESCRIBE_IMAGE_PATH = "/engram/describe-image"
HEALTH_PATH = "/health"
QUERY_MAX_CHARS = 1024
DEFAULT_PROFILE_MAX_CHARS = 1200
PROFILE_GROUP_MAX_CHARS = 506  # 插件匹配场景时还会加上 group: 前缀。
#: `/engram/recent` 的条数上限，与 Engram `limits.list_limit` 默认值一致。
RECENT_MAX_LIMIT = 50
#: conversation / persona / sender 缺省时的保留身份，平台账号不会以 `~` 开头。
UNSPECIFIED = "~any"


class EngramError(RuntimeError):
    """Engram 返回非 2xx、无法解析的响应，或连接失败。"""


def valid_profile_id(value: object, limit: int) -> bool:
    return (
        isinstance(value, str) and 0 < len(value) <= limit and value != UNSPECIFIED
        and value == value.strip() and value.isprintable()
    )


@dataclass(frozen=True)
class EngramScope:
    """Engram 作用域，adapter 固定为 maibot。"""

    adapter: str = ADAPTER
    conversation: str = ""
    persona: str = ""
    sender: str = ""
    bot: str = ""
    sender_account: str = ""
    private: bool = False

    def private_actor(self) -> Dict[str, str]:
        """仅从宿主确认的单人私聊作用域提取身份，不解析昵称和消息正文。"""

        provider, _, account = self.sender_account.partition(":")
        if (not self.private or not provider or len(provider) > 64 or provider.strip() != provider
                or not account or account != self.sender or account == UNSPECIFIED
                or not self.sender_account.isprintable() or self.bot == self.sender_account):
            return {}
        return {"provider": provider, "account": account}

    def allows_cognition(self) -> bool:
        return (self.private is True and bool(self.private_actor())
                and valid_profile_id(self.conversation, 512) and not self.conversation.startswith("group:")
                and valid_profile_id(self.sender, 512) and self.persona == self.sender
                and not self.sender_account.startswith("g:") and not self.bot.startswith("g:"))

    def group_provider(self, group: str) -> str:
        """只接受与 MaiBot 现有群作用域和接收账号一致的真实群号。"""

        provider, _, bot = self.bot.partition(":")
        if (self.private or not valid_profile_id(group, PROFILE_GROUP_MAX_CHARS) or group != self.persona
                or not valid_profile_id(provider, 64) or not valid_profile_id(bot, 512)
                or not self.conversation or self.conversation.startswith("private:")
                or (self.conversation.startswith("group:") and self.conversation != f"group:{group}")):
            return ""
        return provider

    def group_actor(self, group: str) -> Dict[str, str]:
        provider = self.group_provider(group)
        if (not provider or not valid_profile_id(self.sender, 512) or self.bot == self.sender_account
                or self.sender_account != f"{provider}:{self.sender}"):
            return {}
        return {"provider": provider, "account": self.sender}

    def to_payload(self) -> Dict[str, Any]:
        """Engram 要求 adapter/conversation/persona/sender 四项都非空。

        群聊摘要没有发言人、跨会话召回没有会话，这里统一用保留身份 ``~any``：既满足
        协议，又让「不区分」这件事在命名空间里是一个稳定取值，而不是把不同含义的空串
        混成同一个桶。
        """
        payload: Dict[str, Any] = {
            "adapter": self.adapter,
            "conversation": self.conversation or UNSPECIFIED,
            "persona": self.persona or UNSPECIFIED,
            "sender": self.sender or UNSPECIFIED,
        }
        if self.bot:
            payload["bot"] = self.bot
        if self.sender_account:
            payload["sender_account"] = self.sender_account
        return payload


@dataclass(frozen=True)
class EngramSettings:
    """插件配置里 ``connection`` 段的连接设置。"""

    base_url: str = "http://127.0.0.1:8765"
    token: str = ""
    timeout_seconds: float = 5.0


@dataclass(frozen=True)
class MemoryHit:
    """一条命中的记忆及其证据片段。"""

    id: str
    content: str
    score: float = 0.0
    mem_type: str = ""
    sources: Sequence[Mapping[str, Any]] = field(default_factory=tuple)


@dataclass(frozen=True)
class SearchResult:
    hits: List[MemoryHit]
    profile_prompt: str = ""
    cognition: Optional[Dict[str, Any]] = None


@dataclass(frozen=True)
class RememberResult:
    """写入结果：``created=False`` 表示幂等键命中了已有记忆。"""

    id: str
    created: bool
    mem_type: str = ""


class EngramClient:
    """Engram HTTP 客户端；所有请求都是非阻塞的。"""

    def __init__(self, settings: EngramSettings) -> None:
        base_url = str(settings.base_url or "").strip()
        if not base_url:
            raise ValueError("Engram 客户端缺少服务地址")
        self._settings = EngramSettings(
            base_url=base_url.rstrip("/"),
            token=str(settings.token or "").strip(),
            timeout_seconds=max(0.1, float(settings.timeout_seconds)),
        )
        self._search_calls = 0
        self._search_failures = 0
        self._write_calls = 0
        self._write_failures = 0
        self._last_error = ""

    @property
    def settings(self) -> EngramSettings:
        """当前连接设置。"""

        return self._settings

    @property
    def counters(self) -> Dict[str, Any]:
        """本进程的调用计数，供状态命令与日志对账。"""

        return {
            "search_calls": self._search_calls,
            "search_failures": self._search_failures,
            "write_calls": self._write_calls,
            "write_failures": self._write_failures,
            "last_error": self._last_error,
        }

    async def search(
        self,
        scope: EngramScope,
        query: str,
        *,
        limit: int = 4,
        channel: bool = False,
    ) -> List[MemoryHit]:
        """命令和工具只返回记忆，不请求人物画像。"""

        return (await self.search_result(scope, query, limit=limit, channel=channel)).hits

    async def search_result(
        self,
        scope: EngramScope,
        query: str,
        *,
        limit: int = 4,
        channel: bool = False,
        include_profile: bool = False,
        profile_max_chars: int = DEFAULT_PROFILE_MAX_CHARS,
        profile_group: str = "",
        cognition_query: str = "",
    ) -> SearchResult:
        """把画像与本次检索结果一起返回，避免并发会话复用上次响应。"""

        clean_query = str(query or "").strip()
        if not clean_query:
            return SearchResult([])
        self._search_calls += 1
        personal = (isinstance(cognition_query, str) and bool(cognition_query.strip()) and "\x00" not in cognition_query
                    and not channel and not profile_group and scope.allows_cognition())
        actor = scope.private_actor() if (include_profile or personal) and not channel and not profile_group else {}
        group_actor = scope.group_actor(profile_group) if include_profile and profile_group else {}
        payload = {
            "scope": scope.to_payload(),
            "channel": bool(channel),
            **({"actor": actor} if actor else {}),
            **({"cognition": True, "cognition_query": cognition_query.strip()[-QUERY_MAX_CHARS:]} if personal else {}),
            **({"profile_group": profile_group, "profile_actor": group_actor} if group_actor else {}),
            "query": clean_query[-QUERY_MAX_CHARS:],
            "limit": max(1, int(limit)),
        }
        if include_profile and (actor or group_actor):
            profile_max_chars = max(512, min(4600, profile_max_chars))
            payload.update(include_profile=True, profile_max_chars=profile_max_chars)
        try:
            data = await self._request("POST", SEARCH_PATH, payload)
        except EngramError as exc:
            self._search_failures += 1
            self._last_error = str(exc)
            raise
        if not isinstance(data, dict):
            raise EngramError(f"{SEARCH_PATH} 返回的 JSON 不是对象")
        raw = data.get("profile_prompt")
        # 超出请求上限时跳过画像，避免截断服务端按栏生成的 JSON。
        profile = raw.strip() if payload.get("include_profile") and isinstance(raw, str) and len(raw) <= profile_max_chars else ""
        context = data.get("cognition") if personal else None
        return SearchResult(_hits_from_search(data), profile.encode("utf-8", "replace").decode("utf-8"),
                            context if isinstance(context, dict) else None)

    async def remember(
        self,
        scope: EngramScope,
        *,
        batch_id: str,
        summary: str,
        messages: Sequence[Mapping[str, str]],
        channel: bool = False,
        mem_type: str = "episodic",
        profile_sample: bool = False,
        profile_group: str = "",
        author_accounts: Optional[Mapping[str, str]] = None,
        cognition: bool = False,
    ) -> RememberResult:
        """把一段消息窗口连同摘要写入 Engram，``batch_id`` 保证重放幂等。"""

        clean_summary = str(summary or "").strip()
        if not clean_summary:
            raise ValueError("摘要内容为空，未写入 Engram")
        self._write_calls += 1
        payload: Dict[str, Any] = {
            "scope": scope.to_payload(),
            "channel": bool(channel),
            "batch_id": str(batch_id)[:256],
            "summary": clean_summary,
            "messages": [dict(item) for item in messages],
        }
        if provider := scope.group_provider(profile_group):
            # 同一个 ID 若被多条原文占用，就无法确定对应的作者。
            ids = Counter(item.get("id", "") for item in messages)
            accounts = author_accounts or {}
            authors = {}
            for item in messages:
                mid = item.get("id", "")
                if item.get("role") != "user" or ids[mid] != 1 or not valid_profile_id(mid, 256):
                    continue
                account = accounts.get(mid, "")
                if valid_profile_id(account, 512) and f"{provider}:{account}" != scope.bot:
                    authors[mid] = {"provider": provider, "account": account}
            payload["profile_group"] = profile_group
            payload["profile_authors"] = authors
        elif (not profile_group and not channel and (actor := scope.private_actor())
              and any(item.get("role") == "user" for item in messages)):
            payload["actor"] = actor
            if cognition is True and not author_accounts and scope.allows_cognition():
                payload["cognition"] = True
        if profile_sample is True and (payload.get("actor") or payload.get("profile_authors")):
            payload["profile_sample"] = True
        if mem_type:
            payload["mem_type"] = mem_type
        try:
            data = await self._request("POST", REMEMBER_PATH, payload)
        except EngramError as exc:
            self._write_failures += 1
            self._last_error = str(exc)
            raise
        if not isinstance(data, dict) or not str(data.get("id") or "").strip():
            raise EngramError(f"{REMEMBER_PATH} 未返回记忆 ID")
        return RememberResult(
            id=str(data.get("id")),
            created=bool(data.get("created")),
            mem_type=str(data.get("mem_type") or ""),
        )

    async def memorize(
        self,
        scope: EngramScope,
        content: str,
        *,
        dedupe_key: str = "",
        channel: bool = False,
        mem_type: str = "factual",
    ) -> RememberResult:
        """写入一条事实记忆；``dedupe_key`` 重复提交时返回同一 ID。"""

        clean_content = str(content or "").strip()
        if not clean_content:
            raise ValueError("内容为空，未写入 Engram")
        self._write_calls += 1
        payload: Dict[str, Any] = {
            "scope": scope.to_payload(),
            "channel": bool(channel),
            "content": clean_content,
            "mem_type": mem_type,
        }
        if dedupe_key:
            payload["dedupe_key"] = str(dedupe_key)
        try:
            data = await self._request("POST", MEMORIZE_PATH, payload)
        except EngramError as exc:
            self._write_failures += 1
            self._last_error = str(exc)
            raise
        if not isinstance(data, dict) or not str(data.get("id") or "").strip():
            raise EngramError(f"{MEMORIZE_PATH} 未返回记忆 ID")
        return RememberResult(
            id=str(data.get("id")),
            created=bool(data.get("created")),
            mem_type=str(data.get("mem_type") or ""),
        )

    async def recent(
        self,
        scope: EngramScope,
        *,
        limit: int = 5,
        kind: str = "",
        channel: bool = False,
    ) -> List[Dict[str, Any]]:
        """按作用域取最近的记忆，不做检索；画像这类「没有查询词」的读取走这里。"""

        payload: Dict[str, Any] = {
            "scope": scope.to_payload(),
            "channel": bool(channel),
            "limit": max(1, min(int(limit), RECENT_MAX_LIMIT)),
        }
        if kind:
            payload["kind"] = kind
        data = await self._request("POST", RECENT_PATH, payload)
        if not isinstance(data, list):
            raise EngramError(f"{RECENT_PATH} 返回的 JSON 不是数组")
        return [item for item in data if isinstance(item, dict)]

    async def describe_image(self, image: str, timeout: float) -> str:
        result = await asyncio.to_thread(
            self._blocking_request, "POST", DESCRIBE_IMAGE_PATH, {"image_base64": image}, timeout
        )
        description = result.get("description") if isinstance(result, dict) else None
        if not isinstance(description, str) or not description.strip():
            raise EngramError("没有返回图片描述")
        return description.strip()

    async def stats(self) -> Dict[str, Any]:
        """读取服务端规模统计。"""

        data = await self._request("POST", STATS_PATH, {})
        if not isinstance(data, dict):
            raise EngramError(f"{STATS_PATH} 返回的 JSON 不是对象")
        return data

    async def health(self) -> bool:
        """探测服务是否可达；``/health`` 返回纯文本 ``ok``，只看状态码。"""

        return await asyncio.to_thread(self._probe_health)

    def _probe_health(self) -> bool:
        request = urllib.request.Request(f"{self._settings.base_url}{HEALTH_PATH}", method="GET")
        if self._settings.token:
            request.add_header("Authorization", f"Bearer {self._settings.token}")
        try:
            with urllib.request.urlopen(request, timeout=self._settings.timeout_seconds) as response:
                return response.status == 200
        except (urllib.error.URLError, OSError):
            return False

    async def _request(self, method: str, path: str, payload: Optional[Dict[str, Any]]) -> Any:
        return await asyncio.to_thread(self._blocking_request, method, path, payload)

    def _blocking_request(self, method: str, path: str, payload: Optional[Dict[str, Any]], timeout: Optional[float] = None) -> Any:
        url = f"{self._settings.base_url}{path}"
        body = None if payload is None else json.dumps(payload, ensure_ascii=False).encode("utf-8")
        request = urllib.request.Request(url, data=body, method=method)
        request.add_header("Accept", "application/json")
        if body is not None:
            request.add_header("Content-Type", "application/json")
        if self._settings.token:
            request.add_header("Authorization", f"Bearer {self._settings.token}")
        try:
            with urllib.request.urlopen(request, timeout=timeout or self._settings.timeout_seconds) as response:
                raw = response.read()
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", "replace").strip()
            raise EngramError(f"{path} 返回 HTTP {exc.code}：{_error_text(detail) or exc.reason}") from exc
        except urllib.error.URLError as exc:
            raise EngramError(f"{path} 连接失败：{exc.reason}") from exc
        except (TimeoutError, OSError) as exc:
            raise EngramError(f"{path} 连接失败：{exc}") from exc
        if not raw:
            return None
        try:
            return json.loads(raw.decode("utf-8"))
        except ValueError as exc:
            raise EngramError(f"{path} 返回了非 JSON 响应：{exc}") from exc


def _error_text(raw: str) -> str:
    """从错误响应体里取出可读原因，取不到就返回原文前 200 字符。"""

    if not raw:
        return ""
    try:
        payload = json.loads(raw)
    except ValueError:
        return raw[:200]
    if isinstance(payload, dict):
        for key in ("error", "detail", "message"):
            value = payload.get(key)
            if value:
                return str(value)
    return raw[:200]


def _hits_from_search(data: Mapping[str, Any]) -> List[MemoryHit]:
    """解析 `/engram/search` 的命中。

    响应结构是 ``{"summaries": {"hits": [...]}, "sources": {"hits": [...]}}``：摘要命中带
    ``memory`` 与 ``score``，证据片段按 ``memory_id`` 分组。
    """

    grouped: Dict[str, List[Mapping[str, Any]]] = {}
    sources = data.get("sources")
    raw_sources = sources.get("hits") if isinstance(sources, dict) else None
    for item in raw_sources if isinstance(raw_sources, list) else []:
        if not isinstance(item, dict):
            continue
        memory_id = str(item.get("memory_id") or "").strip()
        if not memory_id:
            continue
        grouped.setdefault(memory_id, []).append(
            {
                "seq": item.get("source_seq"),
                "content": str(item.get("snippet") or ""),
                "role": str(item.get("role") or ""),
            }
        )

    summaries = data.get("summaries")
    raw_hits = summaries.get("hits") if isinstance(summaries, dict) else None

    hits: List[MemoryHit] = []
    for item in raw_hits if isinstance(raw_hits, list) else []:
        if not isinstance(item, dict):
            continue
        memory = item.get("memory")
        if not isinstance(memory, dict):
            memory = item
        memory_id = str(memory.get("id") or item.get("id") or "").strip()
        content = str(memory.get("content") or "").strip() or str(item.get("snippet") or "").strip()
        if not content:
            continue
        inline = item.get("sources")
        hits.append(
            MemoryHit(
                id=memory_id,
                content=content,
                score=float(item.get("score") or 0.0),
                mem_type=str(memory.get("mem_type") or ""),
                sources=tuple(grouped.get(memory_id) or (inline if isinstance(inline, list) else ())),
            )
        )
    return hits
