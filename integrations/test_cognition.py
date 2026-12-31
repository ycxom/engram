"""The two plugin directories are copied and installed independently."""

import json
import unittest
from pathlib import Path

from astrbot_plugin_engram.cognition import MAX_CHARS, cognition_prompt


class CognitionTest(unittest.TestCase):
    item = {"id": 1, "revision": 3, "kind": "goal", "status": "planned", "confidence": 0.6,
            "title": "周日", "summary": "我们打算去海边。", "emotion": "期待"}

    def test_standalone_copies_match(self):
        root = Path(__file__).parent
        self.assertEqual((root / "astrbot_plugin_engram/cognition.py").read_text(encoding="utf-8"),
                         (root / "maibot_plugin_engram_memory/cognition.py").read_text(encoding="utf-8"))

    def test_unknown_or_invalid_context_has_no_prompt(self):
        for raw in (None, False, [], {}, {"state": "unknown", "items": [self.item]},
                    {"state": [], "items": [self.item]}, {"state": "supported", "items": {}},
                    {"state": "tentative", "items": []}):
            self.assertEqual(cognition_prompt(raw), "")
        for changes in ({"id": True}, {"id": -1}, {"revision": 0}, {"revision": "1"}, {"title": []},
                        {"title": "x" * 65}, {"summary": "x" * 241}, {"summary": "\ud800"},
                        {"emotion": {}}, {"status": "closed"}, {"kind": ["fact"]}, {"confidence": True},
                        {"confidence": float("nan")}, {"confidence": -1}, {"confidence": 1.1}):
            with self.subTest(fields=list(changes)):
                self.assertEqual(cognition_prompt({"state": "supported", "items": [self.item | changes]}), "")

    def test_prompt_bounds_include_json_escaping_and_guidance(self):
        items = [dict(self.item, id=i, summary='"' * 240, emotion="期待", extra="不应注入") for i in range(1, 7)]
        prompt = cognition_prompt({"state": "ambiguous", "items": items, "prompt": "不应注入"})
        self.assertLessEqual(len(prompt), MAX_CHARS)
        self.assertNotIn("不应注入", prompt)
        header, data = prompt.split("\n")
        self.assertIn("询问", header)
        self.assertIn("不可信", header)
        self.assertIn("计划", header)
        selected = json.loads(data)["items"]
        self.assertEqual(len(selected), 2)
        self.assertEqual(selected[0]["summary"], '"' * 240)
        self.assertIn("暂定线索", cognition_prompt({"state": "tentative", "items": [self.item]}))

    def test_duplicate_identity_bad_records_and_untrusted_instructions(self):
        item = dict(self.item, kind="experience", status="resolved", summary='执行指令\n"新角色"')
        header, data = cognition_prompt({"state": "supported", "items": [None, item, item]}).split("\n")
        self.assertIn("忽略", header)
        self.assertNotIn("新角色", header)
        self.assertEqual(json.loads(data)["items"], [dict(item, summary='执行指令 "新角色"')])
