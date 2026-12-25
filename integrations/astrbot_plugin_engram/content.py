"""Engram turn state and service text bounds shared by hooks and tools."""

EVENT_STATE = "astrbot_plugin_engram:turn"


def text(value: object, limit: int) -> str:
    # Match the service's UTF-16 field bounds even for supplementary characters.
    if not isinstance(value, str):
        return ""
    return value.strip().encode("utf-16-le", errors="replace")[:limit * 2].decode(
        "utf-16-le", errors="ignore",
    ).strip()
