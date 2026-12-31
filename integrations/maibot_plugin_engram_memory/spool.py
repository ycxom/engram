"""按聊天流缓存最近消息，供批量写入与召回查询使用。

缓冲区只保留「还没写进 Engram 的消息」加上少量上下文消息：写回成功后窗口会被清空，
但最近几条会保留下来，作为下一轮召回的查询词。状态落在插件数据目录的
``spool.json`` 里，进程重启不会丢掉未写回的消息。
"""

from __future__ import annotations

import json
import os
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, List, Optional


@dataclass
class SpoolMessage:
    """缓冲区内的一条消息。

    ``session_id`` 是宿主的 md5 会话键，拆不出平台与账号，所以身份字段随消息一起记住：
    写作用域与写回内容都靠这份快照，而不是回头去解析会话 ID。
    """

    role: str
    name: str
    text: str
    timestamp: float
    message_id: str = ""
    platform: str = ""
    account_id: str = ""
    user_id: str = ""
    group_id: str = ""
    private: bool = False
    verified_group: bool = False  # 原始群号、平台与接收账号均已确认，旧缓存不补认。
    group_author: bool = False
    private_author: bool = False
    profile_sample: bool = False  # 接收原文时的旧版学习标记，旧缓存不补标。
    cognition: bool = False  # 每条消息接收时记录，不能为旧窗口事后开启。
    supplemented: bool = False  # 插件生成的图片描述不作为用户原话。

    def to_dict(self) -> Dict[str, object]:
        """序列化为落盘结构。"""

        return {
            "role": self.role,
            "name": self.name,
            "text": self.text,
            "timestamp": self.timestamp,
            "message_id": self.message_id,
            "platform": self.platform,
            "account_id": self.account_id,
            "user_id": self.user_id,
            "group_id": self.group_id,
            "private": self.private,
            "verified_group": self.verified_group,
            "group_author": self.group_author,
            "private_author": self.private_author,
            "profile_sample": self.profile_sample,
            "cognition": self.cognition,
            "supplemented": self.supplemented,
        }

    @classmethod
    def from_dict(cls, raw: Dict[str, object]) -> "SpoolMessage":
        """从落盘结构恢复。"""

        return cls(
            role=str(raw.get("role") or "user"),
            name=str(raw.get("name") or ""),
            text=str(raw.get("text") or ""),
            timestamp=float(raw.get("timestamp") or 0.0),
            message_id=str(raw.get("message_id") or ""),
            platform=str(raw.get("platform") or ""),
            account_id=str(raw.get("account_id") or ""),
            user_id=str(raw.get("user_id") or ""),
            group_id=str(raw.get("group_id") or ""),
            private=raw.get("private") is True,
            verified_group=raw.get("verified_group") is True,
            group_author=raw.get("group_author") is True and raw.get("role") == "user",
            private_author=raw.get("private_author") is True and raw.get("role") == "user",
            profile_sample=raw.get("profile_sample") is True,
            cognition=raw.get("cognition") is True,
            supplemented=raw.get("supplemented", True) is not False,
        )


@dataclass
class StreamBuffer:
    """单个聊天流的缓冲区：pending 等待写回，recent 仅用于拼召回查询。"""

    pending: List[SpoolMessage] = field(default_factory=list)
    recent: List[SpoolMessage] = field(default_factory=list)


class MessageSpool:
    """按聊天流维护消息窗口。"""

    def __init__(
        self,
        path: Path,
        *,
        window_messages: int = 20,
        window_seconds: float = 900.0,
        max_chars: int = 2000,
        keep_recent: int = 8,
        max_streams: int = 256,
    ) -> None:
        self._path = Path(path)
        self._window_messages = max(2, int(window_messages))
        self._window_seconds = max(30.0, float(window_seconds))
        self._max_chars = max(200, int(max_chars))
        self._keep_recent = max(1, int(keep_recent))
        self._max_streams = max(8, int(max_streams))
        self._streams: Dict[str, StreamBuffer] = {}

    # ---- 状态读写 ----

    def load(self) -> None:
        """从磁盘恢复缓冲区；损坏的文件直接丢弃并重建。"""

        if not self._path.is_file():
            return
        try:
            raw = json.loads(self._path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            self._streams = {}
            return
        streams: Dict[str, StreamBuffer] = {}
        if isinstance(raw, dict):
            for stream_id, payload in raw.items():
                if not isinstance(stream_id, str) or not isinstance(payload, dict):
                    continue
                streams[stream_id] = StreamBuffer(
                    pending=[SpoolMessage.from_dict(item) for item in payload.get("pending") or [] if isinstance(item, dict)],
                    recent=[SpoolMessage.from_dict(item) for item in payload.get("recent") or [] if isinstance(item, dict)],
                )
        self._streams = streams

    def save(self) -> None:
        """把缓冲区写回磁盘；先写临时文件再替换，避免半截文件。"""

        payload = {
            stream_id: {
                "pending": [item.to_dict() for item in buffer.pending],
                "recent": [item.to_dict() for item in buffer.recent],
            }
            for stream_id, buffer in self._streams.items()
            if buffer.pending or buffer.recent
        }
        try:
            self._path.parent.mkdir(parents=True, exist_ok=True)
            temp_path = self._path.with_suffix(".tmp")
            temp_path.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
            os.replace(temp_path, self._path)
        except OSError:
            # 落盘失败不能影响聊天主链：内存里的窗口仍然可用于本轮写回。
            pass

    # ---- 写入与查询 ----

    def append(self, stream_id: str, message: SpoolMessage) -> None:
        """把一条消息放进待写回队列，并维护最近上下文。"""

        buffer = self._streams.setdefault(stream_id, StreamBuffer())
        buffer.pending.append(message)
        buffer.recent.append(message)
        if len(buffer.recent) > self._keep_recent:
            del buffer.recent[: len(buffer.recent) - self._keep_recent]
        self._trim_streams()

    def due(self, stream_id: str, *, now: Optional[float] = None) -> Optional[List[SpoolMessage]]:
        """返回应当立即写回的窗口；不满一个窗口时返回 ``None``。"""

        buffer = self._streams.get(stream_id)
        if buffer is None or not buffer.pending:
            return None
        moment = time.time() if now is None else float(now)
        chars = sum(len(item.text) for item in buffer.pending)
        aged = moment - buffer.pending[0].timestamp >= self._window_seconds
        if len(buffer.pending) >= self._window_messages or aged or chars >= self._max_chars:
            return list(buffer.pending)
        return None

    def commit(self, stream_id: str, count: int) -> None:
        """确认前 ``count`` 条待写回消息已经入库，从队列里移除。

        只在写入成功后调用：失败时消息留在队列里，下一轮用同样的消息 ID 重算批次键，
        Engram 侧靠批次键幂等，不会产生重复记忆。
        """

        buffer = self._streams.get(stream_id)
        if buffer is None or count <= 0:
            return
        del buffer.pending[:count]

    def recent_lines(self, stream_id: str, limit: int) -> List[str]:
        """取最近若干条消息的「角色: 文本」，作为召回查询词。"""

        buffer = self._streams.get(stream_id)
        if buffer is None:
            return []
        items = buffer.recent[-max(1, int(limit)) :]
        return [f"{item.name or item.role}: {item.text}" for item in items if item.text]

    def latest(self, stream_id: str) -> Optional[SpoolMessage]:
        """取该聊天流最近的一条消息，用来推断写入与召回的作用域。"""

        buffer = self._streams.get(stream_id)
        if buffer is None or not buffer.recent:
            return None
        return buffer.recent[-1]

    def recent_messages(self, stream_id: str) -> List[SpoolMessage]:
        """保留角色与宿主身份信息，用于核对近期消息的会话归属。"""

        buffer = self._streams.get(stream_id)
        return list(buffer.recent) if buffer else []

    def pending_count(self, stream_id: str) -> int:
        """当前待写回条数。"""

        buffer = self._streams.get(stream_id)
        return len(buffer.pending) if buffer else 0

    def streams(self) -> List[str]:
        """已知的聊天流 ID。"""

        return list(self._streams)

    def _trim_streams(self) -> None:
        """聊天流数量超限时丢弃最久未更新的流，避免数据目录无限增长。"""

        if len(self._streams) <= self._max_streams:
            return
        ordered = sorted(
            self._streams.items(),
            key=lambda item: item[1].pending[0].timestamp if item[1].pending else 0.0,
        )
        for stream_id, _ in ordered[: len(self._streams) - self._max_streams]:
            self._streams.pop(stream_id, None)
