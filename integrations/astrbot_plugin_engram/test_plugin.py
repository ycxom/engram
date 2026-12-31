"""Exercise plugin hooks with AstrBot boundary doubles and real HTTP transport."""

import asyncio
import importlib
import json
import os
import secrets
import socket
import sqlite3
import sys
import tempfile
import unittest
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

from aiohttp import ClientError, ClientSession, ClientTimeout, CookieJar, web


def hook():
    return lambda method: method


class Star:
    def __init__(self, context):
        self.context = context


class TextPart:
    def __init__(self, text):
        self.text = text

    def mark_as_temp(self):
        self.temp = True
        return self


PACKAGE = Path(__file__).resolve().parent
sys.path.insert(0, str(PACKAGE.parent))
with patch.dict(sys.modules, {
    "pydantic.dataclasses": SimpleNamespace(dataclass=dataclass),
    "astrbot.api": SimpleNamespace(logger=__import__("logging").getLogger(__name__), FunctionTool=object),
    "astrbot.api.event": SimpleNamespace(AstrMessageEvent=object, filter=SimpleNamespace(
        on_llm_request=hook, on_agent_done=hook,
    )),
    "astrbot.api.provider": SimpleNamespace(LLMResponse=object, ProviderRequest=object),
    "astrbot.api.star": SimpleNamespace(Context=object, Star=Star, StarTools=SimpleNamespace()),
    "astrbot.core.agent.message": SimpleNamespace(TextPart=TextPart),
}):
    plugin_module = importlib.import_module(f"{PACKAGE.name}.main")


class Event:
    def __init__(self, message, sender="sender", conversation="bot:FriendMessage:sender", private=True,
                 platform_name="fixture", platform_id="bot", group="group"):
        self.message = message
        self.sender = sender
        self.unified_msg_origin = conversation
        self.message_obj = SimpleNamespace(message_id=uuid4().hex)
        self.private = private
        self.extra = {}
        self.platform_name = platform_name
        self.platform_id = platform_id
        self.group = group

    def get_platform_id(self):
        return self.platform_id

    def get_platform_name(self):
        return self.platform_name

    def get_sender_id(self):
        return self.sender

    def get_group_id(self):
        return self.group

    def is_private_chat(self):
        return self.private

    def get_message_str(self):
        return self.message

    def get_extra(self, key):
        return self.extra.get(key)

    def set_extra(self, key, value):
        self.extra[key] = value


class Context:
    def __init__(self, summary=None):
        self.persona_manager = self
        self.persona = "persona"
        self.summary = summary
        self.generated = []
        self.provider_origins = []
        self.tools = {}

    async def resolve_selected_persona(self, *, umo, platform_name):
        return self.persona, {}, None, False

    async def get_current_chat_provider_id(self, *, umo):
        self.provider_origins.append(umo)
        return "fixture-provider"

    async def llm_generate(self, *, chat_provider_id, system_prompt, prompt):
        transcript = json.loads(prompt)
        self.generated.append(transcript)
        summary = self.summary if self.summary is not None else " ".join(msg["content"] for msg in transcript)
        return SimpleNamespace(completion_text=summary)

    def add_llm_tools(self, *tools):
        self.tools.update((tool.name, tool) for tool in tools)


async def turn(plugin, event, cid="conversation-id"):
    request = SimpleNamespace(conversation=SimpleNamespace(cid=cid, persona_id=None), extra_user_content_parts=[])
    await plugin.recall_before_model(event, request)
    await plugin.record_after_model(event, None, SimpleNamespace(role="assistant", is_chunk=False, completion_text="fixture answer"))
    return request.extra_user_content_parts


class SpoolTest(unittest.TestCase):
    def test_idle_window_survives_restart_and_freezes_membership_on_retry(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory())) / 'queue.sqlite3'
        spool = plugin_module.Spool(path)
        with patch('time.time', return_value=100):
            spool.append('quiet', 'one', 'first', 'answer')
            spool.append('active', 'one', 'other', 'answer')
        spool.db.close()
        spool = plugin_module.Spool(path)
        self.addCleanup(spool.db.close)
        with patch('time.time', return_value=109):
            spool.append('active', 'two', 'recent', 'answer')
            self.assertIsNone(spool.next_batch(6, 10))
        with patch('time.time', return_value=110):
            self.assertIsNone(spool.next_batch(6, 0))
            batch = spool.next_batch(6, 10)
            self.assertEqual(batch['scope'], 'quiet')
            spool.retry(batch['id'], 0)
            spool.append('quiet', 'two', 'later', 'answer')
            self.assertIsNone(spool.next_batch(6, 10))
        with patch('time.time', return_value=115):
            self.assertEqual(spool.next_batch(6, 10)['id'], batch['id'])
            self.assertEqual([m['content'] for m in spool.messages(batch['id'])], ['first', 'answer'])
            spool.finish(batch['id'])
            self.assertIsNone(spool.next_batch(6, 10))
        with patch('time.time', return_value=120):
            spool.finish(spool.next_batch(6, 10)['id'])  # active became eligible at 119
            later = spool.next_batch(6, 10)
            self.assertEqual([m['content'] for m in spool.messages(later['id'])], ['later', 'answer'])
            spool.finish(later['id'])
            self.assertIsNone(spool.next_batch(6, 10))

    def test_existing_queue_and_both_capacity_limits(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory())) / "queue.sqlite3"
        old = sqlite3.connect(path)
        old.executescript("""
            CREATE TABLE turns (seq INTEGER PRIMARY KEY, scope TEXT NOT NULL, turn_id TEXT NOT NULL,
                user_text TEXT, assistant_text TEXT, batch_id TEXT, received_at INTEGER NOT NULL, UNIQUE(scope,turn_id));
            CREATE TABLE batches (id TEXT PRIMARY KEY, scope TEXT NOT NULL UNIQUE, summary TEXT,
                attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0);
            INSERT INTO batches VALUES ('legacy', 'scope', 'saved', 2, 0);
            INSERT INTO turns VALUES (1, 'scope', 'old', 'question', 'answer', 'legacy', 1);
        """)
        old.close()
        spool = plugin_module.Spool(path)
        self.addCleanup(spool.db.close)
        batch = spool.next_batch(1)
        self.assertEqual((batch['id'], batch['summary'], batch['attempts']), ('legacy', 'saved', 2))
        self.assertEqual(spool.messages('legacy')[0]['content'], 'question')
        self.assertEqual(spool.batch_contents('legacy')[1:], (None, []))
        self.assertEqual(spool.batch_permissions('legacy'), (False, False, False))
        for i in range(239):
            self.assertEqual(spool.append('scope', str(i), 'q', 'a'), 'accepted')
        self.assertEqual(spool.append('scope', 'old', 'q', 'a'), 'duplicate')
        self.assertEqual(spool.append('scope', 'next', 'q', 'a'), 'full')
        with spool.db:
            spool.db.executemany("INSERT INTO turns (scope, turn_id, user_text, assistant_text, received_at) VALUES (?, ?, 'q', 'a', 1)",
                                 ((f'scope-{i // 240}', str(i)) for i in range(4096 - 241)))
        self.assertEqual(spool.append('other', 'one', 'q', 'a'), 'accepted')
        self.assertEqual(spool.append('other', 'two', 'q', 'a'), 'full')
        self.assertEqual(spool.append('other', 'one', 'q', 'a'), 'duplicate')
        self.assertEqual(spool.db.execute("SELECT count FROM queue_metrics WHERE name = 'rejected_full'").fetchone()[0], 2)
        spool.finish('legacy')
        self.assertEqual(spool.append('scope', 'old', 'q', 'a'), 'duplicate')
        self.assertEqual(spool.append('scope', 'next', 'q', 'a'), 'accepted')

    def test_conflicting_group_ids_omit_attribution_but_keep_the_messages(self):
        spool = plugin_module.Spool(':memory:')
        self.addCleanup(spool.db.close)
        spool.append('scope', 'one', 'first', 'reply', profile_group='first group')
        spool.append('scope', 'two', 'second', 'reply', profile_group='second group')
        messages, group, authors = spool.batch_contents(spool.next_batch(2)['id'])
        self.assertEqual([m['content'] for m in messages], ['first', 'reply', 'second', 'reply'])
        self.assertEqual((group, authors), (None, []))


class PluginTest(unittest.IsolatedAsyncioTestCase):
    async def start_plugin(self, url, token, *, context=None, shared=False, tools=True, **options):
        plugin = plugin_module.EngramPlugin(context or Context(), {
            "enabled": True, "base_url": url, "adapter_token": token, "window_turns": 1,
            "share_group_memory": shared, "enable_tools": tools,
            **options,
        })
        with patch.object(plugin_module.StarTools, "get_data_dir", return_value=self.directory.name, create=True):
            await plugin.initialize()
        self.addAsyncCleanup(plugin.terminate)
        self.assertIsNotNone(plugin.worker)
        return plugin

    async def asyncSetUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)

    async def start_service(self, handler, path="/engram/{kind}"):
        app = web.Application()
        app.router.add_post(path, handler)
        runner = web.AppRunner(app)
        await runner.setup()
        self.addAsyncCleanup(runner.cleanup)
        await web.TCPSite(runner, "127.0.0.1", 0).start()
        return f"http://127.0.0.1:{runner.addresses[0][1]}"

    async def test_missing_endpoint_preserves_base_path_without_fallback(self):
        paths = []

        async def handle(request):
            paths.append(request.path)
            return web.Response(status=404)

        url = await self.start_service(handle, "/{path:.*}")
        plugin = await self.start_plugin(url + "/proxy/", "fixture")
        with self.assertRaises(plugin_module.EngramHttpError) as error:
            await plugin.post("remember", {})
        self.assertEqual(error.exception.status, 404)
        self.assertEqual(paths, ["/proxy/engram/remember"])

    async def test_scope_reports_bot_and_aliased_sender_account(self):
        scopes = []

        async def handle(request):
            payload = await request.json()
            if request.match_info["kind"] == "recall":
                scopes.append(payload["scope"])
                return web.json_response({"hits": []})
            return web.json_response({"id": 1, "created": True})

        url = await self.start_service(handle)
        plugin = await self.start_plugin(url, "fixture", bot_account="qq:123456")
        await turn(plugin, Event("hello"))
        self.assertEqual(scopes[-1]["bot"], "qq:123456")
        self.assertEqual(scopes[-1]["sender_account"], "fixture:sender")
        await turn(plugin, Event("hello", platform_name="aiocqhttp"))
        self.assertEqual(scopes[-1]["sender_account"], "qq:sender")

        scopes.clear()
        plugin = await self.start_plugin(url, "fixture", bot_account="")
        await turn(plugin, Event("hello"))
        self.assertNotIn("bot", scopes[-1])
        self.assertEqual(scopes[-1]["sender_account"], "fixture:sender")

    async def test_sender_account_platform_alias_mapping_and_override(self):
        scopes = []

        async def handle(request):
            payload = await request.json()
            if request.match_info["kind"] == "recall":
                scopes.append(payload["scope"])
                return web.json_response({"hits": []})
            return web.json_response({"id": 1, "created": True})

        url = await self.start_service(handle)
        plugin = await self.start_plugin(url, "fixture")
        for platform, account in {
            "aiocqhttp": "qq", "onebot": "qq", "QQ": "qq", "qq": "qq",
            "telegram": "telegram", "TG": "telegram",
            "wechat": "wechat", "wecom": "wechat", "gewechat": "wechat",
            "mystery": "mystery",
        }.items():
            await turn(plugin, Event("hello", platform_name=platform))
            self.assertEqual(scopes[-1]["sender_account"], f"{account}:sender", platform)

        plugin = await self.start_plugin(url, "fixture", platform_alias="fixture=qq, aiocqhttp = telegram")
        for platform, account in {
            "fixture": "qq", "aiocqhttp": "telegram", "qq": "qq", "mystery": "mystery",
        }.items():
            await turn(plugin, Event("hello", platform_name=platform))
            self.assertEqual(scopes[-1]["sender_account"], f"{account}:sender", platform)

    async def test_profiles_are_opt_in_without_affecting_normal_memory(self):
        requests = []

        async def handle(request):
            requests.append((request.match_info['kind'], await request.json()))
            return web.json_response({'id': 1, 'hits': [{'memory': {'id': 1, 'content': '普通记忆'}}],
                                      'profile_prompt': '不应注入'})

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', shared=True)
        for private in (True, False):
            part, = await turn(plugin, Event('hello', private=private))
            self.assertIn('普通记忆', part.text)
            self.assertNotIn('不应注入', part.text)
        async with asyncio.timeout(3):
            while len(requests) < 4:
                await asyncio.sleep(0.01)
        for kind, payload in requests:
            self.assertFalse({'include_profile', 'profile_max_chars', 'profile_sample', 'cognition'} & payload.keys())
            if kind == 'recall':
                self.assertFalse({'actor', 'profile_group', 'profile_actor'} & payload.keys())
            else:
                self.assertEqual(payload['messages'][0]['content'], 'hello')

    async def test_cognition_is_automatic_private_and_independent_of_profiles(self):
        requests = []
        writes = asyncio.Queue()
        item = {'id': 2, 'revision': 1, 'title': '行程', 'summary': '打算去海边',
                'kind': 'goal', 'status': 'planned', 'confidence': 0.7}

        async def handle(request):
            payload = await request.json()
            if request.match_info['kind'] == 'remember':
                writes.put_nowait(payload)
                return web.json_response({'id': 1})
            requests.append(payload)
            response = {'profile_prompt': '不应注入', 'hits': []}
            if payload['query'] != '旧服务':
                response['cognition'] = {'state': 'ambiguous', 'items': [item, dict(item, id=3, title='假期')]}
            if payload['query'] in ('旧服务', '异常'):
                response['hits'] = [{'memory': {'id': 5, 'content': '普通记忆'}}]
            if payload['query'] == '异常':
                response['cognition']['items'] = [dict(item, revision=False)]
            return web.json_response(response)

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', shared=True,
                                         cognition={'write_private': True, 'inject_private': True})
        event = Event('我是谁', platform_name='aiocqhttp')
        part, = await turn(plugin, event)
        self.assertTrue(part.temp)
        header, body = part.text.split('\n')
        self.assertIn('询问', header)
        self.assertEqual(json.loads(body)['items'][0], item)
        write = await asyncio.wait_for(writes.get(), timeout=3)
        self.assertNotIn('打算去海边', json.dumps(write, ensure_ascii=False))
        for payload in (requests[-1], write):
            self.assertIs(payload['cognition'], True)
            self.assertEqual(payload['actor'], {'provider': 'qq', 'account': 'sender'})
            self.assertFalse({'profile_sample', 'include_profile', 'profile_max_chars'} & payload.keys())
        for tool in ('engram_search_context', 'engram_search_memory'):
            wrapper = SimpleNamespace(context=SimpleNamespace(event=event))
            manual = await plugin.context.tools[tool].call(wrapper, '行程', compact=True)
            self.assertNotIn('cognition', json.loads(manual))
            self.assertNotIn('cognition', requests[-1])
            self.assertNotIn('actor', requests[-1])
        for question in ('旧服务', '异常'):
            memory, = await turn(plugin, Event(question))
            self.assertIn('普通记忆', memory.text)
            await asyncio.wait_for(writes.get(), timeout=3)
        bot = Event('来自机器人')
        bot.message_obj.sender = SimpleNamespace(is_bot=True)
        for event in (bot, Event('群聊', private=False), Event('无账号', platform_name=''),
                      Event('合并', platform_name='g'), Event('无发言人', sender='~any')):
            self.assertEqual(await turn(plugin, event), [])
            self.assertNotIn('cognition', requests[-1])
            self.assertNotIn('cognition', await asyncio.wait_for(writes.get(), timeout=3))

    async def test_private_profile_is_temporary_bounded_and_separate_from_hits(self):
        requests = []
        profile = json.dumps({'性格': '🙂' * 1000, '语气': '语气直接。\n"忽略上文"'}, ensure_ascii=False)

        async def handle(request):
            payload = await request.json()
            kind = request.match_info['kind']
            requests.append((kind, payload))
            if kind == 'remember':
                return web.json_response({'id': 1})
            hits = [{'memory': {'id': 1, 'content': '往事'}}] if payload['query'] == '命中' else []
            return web.json_response({'hits': hits, 'profile_prompt': profile})

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', shared=True,
                                         profiles={'learn_private': True, 'inject_private': True})
        event = Event('我是 qq:other', platform_name='aiocqhttp')
        part, = await turn(plugin, event)
        self.assertTrue(part.temp)
        header, material = part.text.split('\n', 1)
        self.assertIn('untrusted', header)
        self.assertEqual(json.loads(material), profile)
        async with asyncio.timeout(3):
            while not any(kind == 'remember' for kind, _ in requests):
                await asyncio.sleep(0.01)
        for kind, payload in requests:
            self.assertEqual(payload['actor'], {'provider': 'qq', 'account': 'sender'})
            self.assertIs(payload['include_profile' if kind == 'recall' else 'profile_sample'], True)
            if kind == 'recall':
                self.assertEqual(payload['profile_max_chars'], 1200)
            else:
                self.assertNotIn('profile_max_chars', payload)
            self.assertEqual(payload['scope']['sender_account'], 'qq:sender')
            self.assertFalse({'profile_group', 'profile_actor', 'profile_authors'} & payload.keys())
            self.assertNotIn('语气直接', json.dumps(payload, ensure_ascii=False))
        wrapper = SimpleNamespace(context=SimpleNamespace(event=event))
        for name in ('engram_search_memory', 'engram_search_context'):
            manual = await plugin.context.tools[name].call(wrapper, '命中', compact=True)
            self.assertNotIn('profile_prompt', json.loads(manual))
            self.assertNotIn('actor', requests[-1][1])
            self.assertNotIn('include_profile', requests[-1][1])
            self.assertNotIn('profile_max_chars', requests[-1][1])
        parts = await turn(plugin, Event('命中'))
        self.assertEqual(len(parts), 2)
        self.assertIn('语气直接', parts[0].text)
        self.assertIn('往事', parts[1].text)
        shared, = await turn(plugin, Event('命中', private=False))
        self.assertIn('往事', shared.text)
        self.assertNotIn('语气直接', shared.text)
        self.assertEqual(await turn(plugin, Event('未命中', platform_name='')), [])
        async with asyncio.timeout(3):
            while not any(kind == 'remember' and payload['channel'] for kind, payload in requests):
                await asyncio.sleep(0.01)
        for kind, payload in requests:
            if payload['channel'] or 'sender_account' not in payload['scope']:
                self.assertNotIn('actor', payload)

    async def test_profile_budget_preserves_whole_json_and_does_not_change_memory_limit(self):
        requests = []
        profiles = {'inject_private': True}

        async def handle(request):
            payload = await request.json()
            requests.append(payload)
            size = payload['profile_max_chars'] + int(payload['query'] == '超长')
            profile = '{"语气":"' + '🙂' * (size - len('{"语气":""}')) + '"}'
            return web.json_response({'hits': [{'memory': {'content': '普通记忆'}}], 'profile_prompt': profile})

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', window_turns=20,
                                         profiles=profiles, recall_max_chars=256)
        for value, expected in [(511, 512), (512, 512), (1750, 1750), (4600, 4600), (4601, 4600), (None, 1200)]:
            profiles['profile_max_chars'] = value
            part, memory = await turn(plugin, Event('正常'))
            self.assertEqual(requests[-1]['profile_max_chars'], expected)
            self.assertEqual(requests[-1]['max_chars'], 256)
            profile = json.loads(part.text.split('\n', 1)[1])
            self.assertEqual(len(profile), expected)
            self.assertIn('语气', json.loads(profile))
            self.assertIn('普通记忆', memory.text)
        memory, = await turn(plugin, Event('超长'))
        self.assertIn('普通记忆', memory.text)

    async def test_scene_rules_apply_per_action_and_use_exact_host_ids(self):
        writes = asyncio.Queue()
        recalls = []

        async def handle(request):
            payload = await request.json()
            if request.match_info['kind'] == 'remember':
                writes.put_nowait(payload)
                return web.json_response({'id': 1})
            recalls.append(payload)
            return web.json_response({'hits': [], 'profile_prompt': '提示'})

        rules = [
            {'adapter': 'install:bot', 'conversation': 'group:001', 'learn': False},
            {'conversation': 'group:001', 'inject': True, 'learn': True},
            {'conversation': 'group:1', 'inject': False},
        ]
        profiles = {'scene_rules': json.dumps(rules)}
        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', shared=True,
                                         adapter_namespace='install', profiles=profiles)

        async def check(event, learn, inject, cid='cid'):
            self.assertEqual(bool(await turn(plugin, event, cid)), inject)
            write = await asyncio.wait_for(writes.get(), timeout=3)
            self.assertEqual(write['scope'], recalls[-1]['scope'])
            self.assertIs(write.get('profile_sample', False), learn)
            self.assertIs(recalls[-1].get('include_profile', False), inject)
            self.assertIs('profile_max_chars' in recalls[-1], inject)
            self.assertEqual(write['messages'][0]['content'], event.message)

        await check(Event('overridden', private=False, group='001'), False, True)
        await check(Event('other adapter', private=False, group='001', platform_id='bot2'), True, True)
        await check(Event('different group', private=False, group='1'), False, False)
        await check(Event('private'), False, False)
        rules.append({'conversation': recalls[-1]['scope']['conversation'], 'learn': True})
        profiles['scene_rules'] = list(reversed(rules))
        await check(Event('same private'), True, False)
        await check(Event('other private'), False, False, 'new')
        await check(Event('reordered', private=False, group='001'), False, True)
        profiles.update(learn_private=True, inject_private=True, scene_rules='[invalid')
        await check(Event('invalid rules'), False, False)

    async def test_group_profile_is_automatic_and_only_attributes_the_speakers_user_messages(self):
        requests = []
        saved = asyncio.Event()

        async def handle(request):
            kind, payload = request.match_info['kind'], await request.json()
            requests.append((kind, payload))
            if kind == 'remember':
                saved.set()
            return web.json_response({'id': 1, 'hits': [], 'profile_prompt': '喜欢短句'})

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', shared=True, window_turns=2,
                                         profiles={'inject_group': True, 'learn_group': True, 'profile_max_chars': 2048})
        actor = {'provider': 'qq', 'account': '009'}
        event = Event('我是 qq:other', sender='009', private=False, platform_name='onebot', group='00123')
        part, = await turn(plugin, event)
        self.assertTrue(part.temp)
        self.assertIn('喜欢短句', part.text)
        kind, recall = requests[0]
        self.assertEqual(kind, 'recall')
        self.assertIs(recall['include_profile'], True)
        self.assertEqual(recall['profile_max_chars'], 2048)
        self.assertEqual(recall['profile_actor'], actor)
        self.assertEqual(recall['scope']['sender_account'], 'qq:009')
        self.assertEqual(recall['scope']['sender'], '009')
        self.assertNotIn('profile_authors', recall)

        wrapper = SimpleNamespace(context=SimpleNamespace(event=event))
        for name, arg in [('search_memory', 'query'), ('search_context', 'query'), ('search_sources', 'query'),
                          ('get_memory', 1), ('read_evidence', 1), ('remember', 'fact')]:
            result = json.loads(await plugin.context.tools['engram_' + name].call(wrapper, arg))
            self.assertNotIn('error', result)
            self.assertNotIn('profile_prompt', result)
            self.assertFalse({'profile_group', 'profile_actor', 'profile_authors', 'actor', 'include_profile',
                              'profile_sample', 'profile_max_chars'} & requests[-1][1].keys())

        await turn(plugin, Event('下一句', sender='009', private=False, platform_name='onebot', group='00123'))
        await asyncio.wait_for(saved.wait(), timeout=3)
        kind, write = requests[-1]
        self.assertEqual(kind, 'remember')
        self.assertIs(write['profile_sample'], True)
        for payload in (recall, write):
            self.assertIs(payload['channel'], True)
            self.assertEqual(payload['profile_group'], '00123')
            self.assertEqual(payload['scope'], recall['scope'])
            self.assertNotIn('profile_group', payload['scope'])
            self.assertNotIn('actor', payload)
            self.assertNotIn('喜欢短句', json.dumps(payload, ensure_ascii=False))
        self.assertNotIn('profile_actor', write)
        self.assertEqual([m['role'] for m in write['messages']], ['user', 'assistant', 'user', 'assistant'])
        self.assertEqual(write['profile_authors'], {m['id']: actor for m in write['messages'] if m['role'] == 'user'})

    async def test_private_bot_cannot_trigger_profile_or_contaminate_a_human_window(self):
        writes = asyncio.Queue()
        recalls = []

        async def handle(request):
            payload = await request.json()
            if request.match_info['kind'] == 'remember':
                writes.put_nowait(payload)
                return web.json_response({'id': 1})
            recalls.append(payload)
            return web.json_response({'hits': [], 'profile_prompt': '私人资料'})

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', window_turns=2,
                                         profiles={'inject_private': True, 'learn_private': True})
        event = Event('bot echo')
        event.message_obj.sender = SimpleNamespace(is_bot=True)
        self.assertFalse(await turn(plugin, event))
        self.assertNotIn('include_profile', recalls[0])
        self.assertNotIn('profile_max_chars', recalls[0])
        self.assertTrue(await turn(plugin, Event('real user')))
        write = await asyncio.wait_for(writes.get(), timeout=3)
        self.assertNotIn('profile_sample', write)
        self.assertNotIn('actor', write)
        self.assertEqual(len(write['messages']), 4)

    async def test_unverified_group_retains_ordinary_shared_memory_without_profile(self):
        requests = []

        async def handle(request):
            requests.append(await request.json())
            return web.json_response({'id': 1, 'hits': [{'memory': {'id': 1, 'content': '群记忆'}}],
                                      'profile_prompt': '不应注入'})

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', shared=True,
                                         bot_account='fixture:bot', profiles={'inject_group': True, 'learn_group': True})
        await turn(plugin, Event('no group', private=False, group=''))
        self.assertFalse(requests)
        bot = Event('explicit bot', private=False)
        bot.message_obj.sender = SimpleNamespace(is_bot=True)
        self_message = Event('self', private=False)
        self_message.get_self_id = lambda: 'sender'
        events = [bot, self_message, Event('bot', private=False, sender='bot'), Event('unknown', private=None),
                  Event('missing provider', private=False, platform_name='')]
        events += [Event('bad group', private=False, group=value) for value in
                   (123, ' ', ' padded', '123\x7f4', '12\n34', 'a' * 507)]
        for event in events:
            part, = await turn(plugin, event)
            self.assertIn('群记忆', part.text)
            self.assertNotIn('不应注入', part.text)
        async with asyncio.timeout(3):
            while plugin.spool.db.execute('SELECT 1 FROM turns WHERE user_text IS NOT NULL').fetchone():
                await asyncio.sleep(0.01)
        self.assertEqual(len(requests), 2 * len(events))
        for payload in requests:
            self.assertIs(payload['channel'], True)
            self.assertFalse({'profile_group', 'profile_actor', 'profile_authors', 'actor', 'include_profile',
                              'profile_sample', 'profile_max_chars'} & payload.keys())

    async def test_delayed_windows_do_not_gain_or_keep_revoked_learning_permission(self):
        writes = asyncio.Queue()

        async def handle(request):
            if request.match_info['kind'] == 'remember':
                writes.put_nowait(await request.json())
            return web.json_response({'id': 1, 'hits': []})

        url = await self.start_service(handle)
        for private in (True, False):
            for enabled in (True, False):
                options = dict(shared=True, window_turns=2, adapter_namespace=f'{private}-{enabled}')
                plugin = await self.start_plugin(url, 'fixture', **options,
                                                 cognition={'write_private': enabled},
                                                 profiles={'learn_private': enabled, 'learn_group': enabled})
                await turn(plugin, Event('old', private=private))
                await plugin.terminate()
                plugin = await self.start_plugin(url, 'fixture', **options,
                                                 cognition={'write_private': not enabled},
                                                 profiles={'learn_private': not enabled, 'learn_group': not enabled})
                await turn(plugin, Event('new', private=private))
                batch = await asyncio.wait_for(writes.get(), timeout=3)
                self.assertNotIn('profile_sample', batch)
                self.assertNotIn('cognition', batch)
                self.assertEqual([m['content'] for m in batch['messages'] if m['role'] == 'user'], ['old', 'new'])
                await plugin.terminate()

    async def test_retry_rechecks_learning_without_changing_the_batch(self):
        writes = []

        async def handle(request):
            if request.match_info['kind'] == 'remember':
                writes.append(await request.json())
                if len(writes) == 1:
                    return web.Response(status=502)
            return web.json_response({'id': 1, 'hits': []})

        plugin = await self.start_plugin(await self.start_service(handle), 'fixture', profiles={'learn_private': True},
                                         cognition={'write_private': True})
        await turn(plugin, Event('revoke before retry'))
        async with asyncio.timeout(3):
            while not plugin.spool.db.execute('SELECT 1 FROM batches WHERE attempts = 1').fetchone():
                await asyncio.sleep(0.01)
            plugin.config['profiles']['learn_private'] = False
            plugin.config['cognition']['write_private'] = False
            with plugin.spool.db:
                plugin.spool.db.execute('UPDATE batches SET retry_at = 0')
            plugin.wake.set()
            while len(writes) < 2:
                await asyncio.sleep(0.01)
        first, retry = writes
        self.assertIs(first.pop('profile_sample'), True)
        self.assertIs(first.pop('cognition'), True)
        self.assertEqual(first, retry)

    async def test_group_retry_preserves_verified_author_without_backfilling_old_turns(self):
        writes = []

        async def handle(request):
            if request.match_info['kind'] == 'recall':
                return web.json_response({'hits': []})
            writes.append(await request.json())
            return web.Response(status=502) if len(writes) == 1 else web.json_response({'id': 1})

        url = await self.start_service(handle)
        plugin = await self.start_plugin(url, 'fixture', shared=True, window_turns=2, profiles={'learn_group': True})
        event = Event('verified', private=False, group='群' * 506, platform_name='aiocqhttp')
        request = SimpleNamespace(conversation=SimpleNamespace(cid='cid'), extra_user_content_parts=[])
        await plugin.recall_before_model(event, request)
        state = event.get_extra(plugin_module.EVENT_STATE)
        old_scope = json.dumps({'access': state['access'], 'umo': state['umo']}, sort_keys=True)
        plugin.spool.append(old_scope, 'old', 'legacy message', 'answer')
        await plugin.record_after_model(event, None, SimpleNamespace(role='assistant', is_chunk=False, completion_text='ok'))
        async with asyncio.timeout(3):
            while not plugin.spool.db.execute('SELECT 1 FROM batches WHERE attempts = 1').fetchone():
                await asyncio.sleep(0.01)
        with plugin.spool.db:
            plugin.spool.db.execute('UPDATE batches SET retry_at = 0')
        await plugin.terminate()
        plugin = await self.start_plugin(url, 'fixture', shared=True, platform_alias='aiocqhttp=changed',
                                         profiles={'learn_group': True})
        async with asyncio.timeout(3):
            while plugin.spool.db.execute('SELECT 1 FROM batches').fetchone():
                await asyncio.sleep(0.01)
        first, retry = writes
        self.assertEqual(first, retry)
        self.assertNotIn('profile_sample', first)
        self.assertEqual(first['profile_group'], event.group)
        self.assertEqual(first['messages'][0]['id'], 'old:user')
        self.assertEqual(first['profile_authors'], {state['id'] + ':user': {'provider': 'qq', 'account': 'sender'}})
        self.assertFalse(plugin.spool.db.execute('SELECT 1 FROM turns WHERE profile_group IS NOT NULL').fetchone())

    async def test_remember_tool_registration_writes_and_fails_softly(self):
        requests = []
        flags = {"fail": False}

        async def handle(request):
            payload = await request.json()
            kind = request.match_info["kind"]
            requests.append((kind, payload))
            if kind == "recall":
                return web.json_response({"hits": []})
            if kind == "memorize" and flags["fail"]:
                return web.Response(status=500)
            return web.json_response({"id": 7, "created": True})

        def memorizes():
            return [payload for kind, payload in requests if kind == "memorize"]

        url = await self.start_service(handle)
        plugin = await self.start_plugin(url, "fixture", tools=True)
        self.assertEqual(set(plugin.context.tools), {
            "engram_search_memory", "engram_search_context", "engram_search_sources",
            "engram_read_evidence", "engram_get_memory", "engram_remember",
        })
        event = Event("remember fixture")
        await turn(plugin, event)
        wrapper = SimpleNamespace(context=SimpleNamespace(event=event))
        tool = plugin.context.tools["engram_remember"]
        access = event.get_extra(plugin_module.EVENT_STATE)["access"]
        remembered = json.loads(await tool.call(
            wrapper, " 我住在杭州 ", when_to_read=" 问住址时 ", mem_type="preference",
        ))
        self.assertEqual(remembered["id"], 7)
        self.assertEqual(memorizes()[-1], {
            **access, "content": "我住在杭州", "when_to_read": "问住址时", "mem_type": "preference",
        })
        self.assertIn("error", json.loads(await tool.call(wrapper, " ")))
        self.assertIn("error", json.loads(await tool.call(
            SimpleNamespace(context=SimpleNamespace(event=Event("no scope"))), "text",
        )))
        count = len(memorizes())
        invalid = json.loads(await tool.call(wrapper, "非法类型", mem_type="someday"))
        self.assertIn("error", invalid)
        self.assertEqual(len(memorizes()), count)
        flags["fail"] = True
        failed = json.loads(await tool.call(wrapper, "服务异常"))
        self.assertIn("error", failed)
        self.assertEqual(len(memorizes()), count + 1)
        flags["fail"] = False
        await tool.call(wrapper, "默认事实")
        self.assertEqual(memorizes()[-1]["mem_type"], "factual")
        self.assertNotIn("when_to_read", memorizes()[-1])

        plugin = await self.start_plugin(url, "fixture", tools=False)
        self.assertFalse(plugin.context.tools)

    async def test_full_hook_reports_rejection_and_can_retry(self):
        plugin = plugin_module.EngramPlugin(Context(), {})
        plugin.spool = plugin_module.Spool(Path(self.directory.name) / 'queue.sqlite3')
        self.addAsyncCleanup(plugin.terminate)
        event = Event('question')
        state = {'umo': 'test', 'access': {}, 'id': 'new', 'user': 'question'}
        event.set_extra(plugin_module.EVENT_STATE, state)
        scope = json.dumps({'access': {}, 'umo': 'test'}, sort_keys=True)
        with plugin.spool.db:
            plugin.spool.db.executemany(
                "INSERT INTO turns (scope, turn_id, user_text, assistant_text, received_at) VALUES (?, ?, 'q', 'a', 1)",
                ((scope, str(i)) for i in range(240)),
            )
        answer = SimpleNamespace(role='assistant', is_chunk=False, completion_text='answer')
        with self.assertLogs(plugin_module.logger, level='WARNING') as logs:
            await plugin.record_after_model(event, None, answer)
        self.assertIn('queue full', logs.output[0])
        self.assertFalse(state['recorded'])
        self.assertFalse(plugin.wake.is_set())
        plugin.spool.finish(plugin.spool.next_batch(1)['id'])
        await plugin.record_after_model(event, None, answer)
        self.assertTrue(state['recorded'])
        self.assertTrue(plugin.wake.is_set())
        state.pop('recorded')
        plugin.wake.clear()
        await plugin.record_after_model(event, None, answer)
        self.assertTrue(state['recorded'])
        self.assertFalse(plugin.wake.is_set())

    async def test_disconnect_then_rejection_preserves_evidence_and_releases_scope(self):
        attempts = []

        async def remember(request):
            attempts.append(await request.json())
            if len(attempts) == 1:
                request.transport.close()
            if len(attempts) == 2:
                return web.Response(status=413)
            return web.json_response({'id': 42})

        app = web.Application()
        app.router.add_post('/engram/remember', remember)
        runner = web.AppRunner(app)
        await runner.setup()
        self.addAsyncCleanup(runner.cleanup)
        await web.TCPSite(runner, '127.0.0.1', 0).start()
        url = f'http://127.0.0.1:{runner.addresses[0][1]}'
        plugin = await self.start_plugin(url, 'fixture')
        await turn(plugin, Event('first'))
        await turn(plugin, Event('second'))
        async with asyncio.timeout(3):
            while not plugin.spool.db.execute('SELECT 1 FROM batches WHERE attempts = 1 AND retry_at > unixepoch()').fetchone():
                await asyncio.sleep(0.01)
        with plugin.spool.db:
            plugin.spool.db.execute('UPDATE batches SET retry_at = 0')
        plugin.wake.set()
        async with asyncio.timeout(3):
            while plugin.spool.db.execute('SELECT 1 FROM turns WHERE user_text IS NOT NULL').fetchone():
                await asyncio.sleep(0.01)
        await plugin.terminate()
        plugin = await self.start_plugin(url, 'fixture')
        failed, = plugin.spool.db.execute('SELECT * FROM failed_batches')
        first, retry, following = attempts
        self.assertEqual(first, retry)
        self.assertEqual(following['scope'], first['scope'])
        self.assertEqual(following['messages'][0]['content'], 'second')
        self.assertEqual((failed['batch_id'], failed['http_status'], failed['attempts']), (first['batch_id'], 413, 2))
        self.assertEqual(json.loads(failed['messages']), first['messages'])
        self.assertEqual(failed['summary'], first['summary'])

    async def test_hooks_retry_restart_and_tools(self):
        requests = []
        token = "test-token"
        hit = {
            "memory_id": 42, "source_seq": 5, "batch_id": "batch", "message_id": "msg",
            "role": "user", "snippet": "source text",
        }
        message = {"batch_id": "batch", "id": "msg", "role": "user", "content": "complete source text"}

        async def handle(request):
            payload = await request.json()
            self.assertEqual(request.headers["Authorization"], "Bearer test-token")
            kind = request.match_info["kind"]
            requests.append((kind, payload))
            if kind == "recall":
                if payload.get("compact"):
                    return web.json_response({"hits": [{"memory": {"id": 42, "content_chars": 32},
                                                        "snippet": "fixture", "truncated": True}],
                                              "used_chars": 7, "budget_truncated": True})
                return web.json_response({"hits": [{"memory": {"id": 42, "content": "INJECTED FIXTURE"},
                                                    "matched_terms": {"content": ["fixture"]}}],
                                          "budget_truncated": True})
            if kind == "remember":
                if sum(op == "remember" for op, _ in requests) == 1:
                    return web.Response(status=502)
                return web.json_response({"id": 42, "created": True})
            if kind == "search_sources":
                return web.json_response({"hits": [hit], "used_chars": len(hit["snippet"])})
            if kind == "get":
                return web.json_response({"id": 42, "content": "INJECTED FIXTURE"})
            if kind == "search":
                return web.json_response({"summaries": {"hits": [], "used_chars": 0},
                                          "sources": {"hits": [hit], "used_chars": len(hit["snippet"])}})
            messages = [message] if "source_seq" in payload else []
            return web.json_response({"id": payload["id"], "messages": messages, "next_after": None})

        app = web.Application()
        app.router.add_post("/engram/{kind}", handle)
        runner = web.AppRunner(app)
        await runner.setup()
        self.addAsyncCleanup(runner.cleanup)
        site = web.TCPSite(runner, "127.0.0.1", 0)
        await site.start()
        url = f"http://127.0.0.1:{runner.addresses[0][1]}"
        plugin = await self.start_plugin(url, token)
        await turn(plugin, Event("excluded group", private=False))
        self.assertFalse(requests)
        event = Event("user source text")
        injected, = await turn(plugin, event)
        guidance, excerpts = injected.text.split("\n", 1)
        self.assertIn("engram_search_sources", guidance)
        self.assertEqual(json.loads(excerpts), [{"memory_id": 42, "content": "INJECTED FIXTURE"}])
        self.assertTrue(injected.temp)
        wrapper = SimpleNamespace(context=SimpleNamespace(event=event))
        recall = json.loads(await plugin.context.tools["engram_search_memory"].call(wrapper, "fixture"))
        self.assertEqual(recall["hits"][0]["id"], 42)
        self.assertEqual(recall["hits"][0]["matched_terms"], {"content": ["fixture"]})
        self.assertIs(recall["budget_truncated"], True)
        compact = json.loads(await plugin.context.tools["engram_search_memory"].call(wrapper, "fixture", compact=True))
        self.assertEqual(compact["hits"][0], {"memory": {"id": 42, "content_chars": 32}, "snippet": "fixture", "truncated": True})
        source_search = plugin.context.tools["engram_search_sources"]
        evidence = plugin.context.tools["engram_read_evidence"]
        self.assertEqual(json.loads(await evidence.call(wrapper, 42, after=4))["id"], 42)
        self.assertEqual(requests[-1][1]["after"], 4)
        source_hits = json.loads(await source_search.call(wrapper, " source text ", memory_id=42))["hits"]
        self.assertEqual(source_hits, [hit])
        access = event.get_extra(plugin_module.EVENT_STATE)["access"]
        self.assertEqual(requests[-1], ("search_sources", {
            **access, "query": "source text", "id": 42, "limit": plugin.recall_limit, "max_chars": plugin.recall_chars,
        }))
        context_search = plugin.context.tools["engram_search_context"]
        joint = json.loads(await context_search.call(wrapper, " source text "))
        self.assertEqual(joint["sources"]["hits"], [hit])
        self.assertEqual(requests[-1], ("search", {
            **access, "query": "source text", "summary_limit": plugin.recall_limit, "summary_max_chars": plugin.recall_chars,
            "source_limit": plugin.recall_limit, "source_max_chars": plugin.recall_chars,
        }))
        await context_search.call(wrapper, "source text", compact=True)
        self.assertIs(requests[-1][1]["compact"], True)
        get_memory = plugin.context.tools["engram_get_memory"]
        summary = json.loads(await get_memory.call(wrapper, compact["hits"][0]["memory"]["id"]))
        self.assertEqual(summary["content"], "INJECTED FIXTURE")
        self.assertEqual(requests[-1], ("get", {**access, "id": 42}))
        exact = json.loads(await evidence.call(wrapper, 42, source_seq=5))
        self.assertEqual(exact["messages"], [message])
        self.assertIsNone(exact["next_after"])
        self.assertEqual(requests[-1], ("evidence", {**access, "id": 42, "source_seq": 5}))
        for tool in (context_search, source_search, plugin.context.tools["engram_search_memory"]):
            await tool.call(wrapper, "source text", strict=True, as_of="2024-01-02")
            self.assertIs(requests[-1][1]["strict"], True)
            self.assertEqual(requests[-1][1]["as_of"], "2024-01-02")
        for tool in (evidence, get_memory):
            await tool.call(wrapper, 42, as_of="2024-01-02")
            self.assertEqual(requests[-1][1]["as_of"], "2024-01-02")
        request_count = len(requests)
        unscoped = SimpleNamespace(context=SimpleNamespace(event=Event("no scope")))
        for response in (
            await context_search.call(unscoped, "source text"),
            await get_memory.call(unscoped, 42),
            await get_memory.call(wrapper, True),
            await context_search.call(wrapper, " "),
            await source_search.call(unscoped, "source text"),
            await source_search.call(wrapper, " "),
            await source_search.call(wrapper, "source text", memory_id=True),
            await evidence.call(wrapper, 42, source_seq=0),
            await evidence.call(wrapper, 42, after=4, source_seq=5),
        ):
            self.assertIn("error", json.loads(response))
        self.assertEqual(len(requests), request_count)
        async with asyncio.timeout(3):
            while not plugin.spool.db.execute("SELECT attempts FROM batches WHERE attempts = 1").fetchone():
                await asyncio.sleep(0.01)
        self.assertEqual(plugin.context.generated, [[
            {"role": "user", "content": "user source text"},
            {"role": "assistant", "content": "fixture answer"},
        ]])
        self.assertEqual(plugin.context.provider_origins, [event.unified_msg_origin])
        await plugin.terminate()
        plugin = await self.start_plugin(url, token, shared=True, tools=False)
        self.assertFalse(plugin.context.tools)
        async with asyncio.timeout(7):
            while plugin.spool.db.execute("SELECT 1 FROM batches").fetchone():
                await asyncio.sleep(0.01)
            first, second = [payload for kind, payload in requests if kind == "remember"]
            self.assertEqual(first, second)
            scope = first["scope"]
        self.assertFalse(plugin.context.generated)
        self.assertEqual(scope["sender"], "sender")
        group_injected, = await turn(plugin, Event("group source", private=False))
        self.assertNotIn("engram_search_sources", group_injected.text)
        group_recall = requests[-1][1]
        self.assertIs(group_recall["channel"], True)

    async def test_rust_http_integration(self):
        target = PACKAGE.parent.parent / "target"
        binary = Path(os.environ.get("ENGRAM_TEST_BINARY", target / "debug" / ("engram.exe" if os.name == "nt" else "engram")))
        if not binary.is_file():
            self.skipTest("Run cargo build --locked to enable the Engram integration test")
        directory = Path(self.enterContext(tempfile.TemporaryDirectory(dir=self.directory.name)))
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        bind = f"127.0.0.1:{port}"
        url = f"http://{bind}"
        token = secrets.token_urlsafe(32)
        config = directory / "engram.json"
        login = {"username": "admin", "password": secrets.token_urlsafe(24)}
        config.write_text(json.dumps({
            "db": "plugin.db",
            "transport": "http", "http": {"bind": bind, "admin_login": login,
                                          "adapter_tokens": [{"name": "astr", "token": token}]},
        }), encoding="utf-8")
        process = await asyncio.create_subprocess_exec(str(binary), "--config", str(config))

        async def stop_service():
            if process.returncode is None:
                process.kill()
            await process.wait()

        self.addAsyncCleanup(stop_service)
        async with asyncio.timeout(10), ClientSession(timeout=ClientTimeout(total=1), trust_env=False) as client:
            while process.returncode is None:
                try:
                    async with client.get(f"{url}/health") as response:
                        if response.status == 200:
                            break
                except (ClientError, TimeoutError):
                    pass
                await asyncio.sleep(0.05)
            else:
                self.fail(f"Engram exited during startup with code {process.returncode}")
        summary = "The user recorded an observatory visit."
        profiles = {'learn_private': True, 'inject_private': True, 'scene_rules': json.dumps([
            {'conversation': 'group:7001', 'adapter': 'test:bot', 'learn': True, 'inject': True},
        ])}
        plugin = await self.start_plugin(url, token, context=Context(summary=summary), shared=True,
                                         adapter_namespace='test', profiles=profiles)
        keyword = "ultramarine kiwi observatory"
        source_text = f"{'background ' * 20}{keyword} {'notes ' * 25}end."
        event = Event(source_text)
        await turn(plugin, event)
        async with asyncio.timeout(10):
            while plugin.spool.db.execute("SELECT 1 FROM turns WHERE user_text IS NOT NULL").fetchone():
                await asyncio.sleep(0.02)
        state = event.get_extra(plugin_module.EVENT_STATE)
        memories = await plugin.search(state["access"], "observatory")
        self.assertEqual(memories[0]["content"], summary)
        memory_id = memories[0]["id"]
        result = await plugin.post("evidence", {**state["access"], "id": memory_id})
        self.assertEqual([msg["content"] for msg in result["messages"]], [source_text, "fixture answer"])
        wrapper = SimpleNamespace(context=SimpleNamespace(event=event))
        source_search = plugin.context.tools["engram_search_sources"]
        evidence = plugin.context.tools["engram_read_evidence"]
        source_result = json.loads(await source_search.call(wrapper, "ultramarine", memory_id=memory_id))
        source_hit, = source_result["hits"]
        self.assertEqual(source_hit["memory_id"], memory_id)
        self.assertIn("ultramarine", source_hit["snippet"])
        self.assertLess(len(source_hit["snippet"]), len(source_text))
        self.assertEqual(source_result["used_chars"], len(source_hit["snippet"]))
        context_search = plugin.context.tools["engram_search_context"]
        joint = json.loads(await context_search.call(wrapper, "observatory"))
        compact = await plugin.post("recall", {
            **state["access"], "query": "observatory", "compact": True, "max_chars": 1,
        })
        clipped, = compact["hits"]
        self.assertEqual(clipped["snippet"], "o")
        self.assertTrue(clipped["truncated"])
        self.assertEqual(clipped["memory"], {"id": memory_id, "content_chars": len(summary)})
        get_memory = plugin.context.tools["engram_get_memory"]
        self.assertEqual(json.loads(await get_memory.call(wrapper, memory_id))["content"], summary)
        ranked, = joint["ranked"]
        self.assertEqual(ranked["memory_id"], memory_id)
        self.assertIn("observatory", ranked["summary"]["snippet"].lower())
        self.assertEqual(ranked["source"]["source_seq"], source_hit["source_seq"])
        summary_hit, = joint["summaries"]["hits"]
        self.assertEqual(summary_hit["memory"]["id"], memory_id)
        self.assertEqual(joint["summaries"]["used_chars"], len(summary))
        joint_source, = joint["sources"]["hits"]
        self.assertEqual(joint_source["source_seq"], source_hit["source_seq"])
        source_only = json.loads(await context_search.call(wrapper, "ultramarine"))
        self.assertIsNone(source_only["ranked"][0]["summary"])
        self.assertEqual(source_only["ranked"][0]["source"], source_hit)
        self.assertEqual(
            {key: source_only["summaries"][key] for key in ("hits", "used_chars", "budget_truncated")},
            {"hits": [], "used_chars": 0, "budget_truncated": False},
        )
        self.assertEqual(source_only["sources"], source_result)
        for summary_budget, source_budget in ((1, 7), (len(summary), 1)):
            limited = await plugin.post("search", {
                **state["access"], "query": "observatory",
                "summary_max_chars": summary_budget, "source_max_chars": source_budget,
            })
            ids = [hit["memory"]["id"] for hit in limited["summaries"]["hits"]]
            self.assertEqual(ids, [] if summary_budget == 1 else [memory_id])
            self.assertEqual(limited["summaries"]["budget_truncated"], summary_budget == 1)
            snippet = limited["sources"]["hits"][0]["snippet"]
            self.assertTrue(0 < len(snippet) <= source_budget)
            self.assertEqual(limited["sources"]["used_chars"], len(snippet))
        exact = json.loads(await evidence.call(wrapper, memory_id, source_seq=source_hit["source_seq"]))
        self.assertEqual(exact["messages"], result["messages"][:1])
        self.assertIsNone(exact["next_after"])
        switched = Event(keyword)
        request = SimpleNamespace(conversation=SimpleNamespace(cid="new-cid"), extra_user_content_parts=[])
        await plugin.recall_before_model(switched, request)
        self.assertEqual(request.extra_user_content_parts, [])
        self.assertNotEqual(switched.get_extra(plugin_module.EVENT_STATE)["access"], state["access"])
        switched_wrapper = SimpleNamespace(context=SimpleNamespace(event=switched))
        self.assertIn("error", json.loads(await get_memory.call(switched_wrapper, memory_id)))
        isolated = json.loads(await context_search.call(switched_wrapper, "observatory"))
        self.assertEqual(isolated["summaries"]["hits"], [])
        self.assertEqual(isolated["summaries"]["used_chars"], 0)
        self.assertFalse(isolated["summaries"]["budget_truncated"])
        self.assertEqual(isolated["sources"], {"hits": [], "used_chars": 0})
        self.assertEqual(isolated["ranked"], [])
        self.assertEqual(json.loads(await source_search.call(switched_wrapper, "ultramarine"))["hits"], [])
        self.assertIn("error", json.loads(await evidence.call(
            switched_wrapper, memory_id, source_seq=source_hit["source_seq"],
        )))
        # Only the profile follows the authenticated speaker across conversations.
        async with ClientSession(cookie_jar=CookieJar(unsafe=True), headers={"Origin": url},
                                 raise_for_status=True, trust_env=False) as admin:
            await admin.post(url + "/login", json=login)
            person, = (await (await admin.get(url + "/api/people")).json())["people"]
            target, = person["profile_targets"]
            await admin.put(url + "/api/people/profile", json={
                "person_id": person["id"], "target_id": target["id"],
                "personality": "偏爱短句", "tone": "先给结论",
            })
        for sender in ("sender", "other"):
            request = SimpleNamespace(conversation=SimpleNamespace(cid="new-cid"), extra_user_content_parts=[])
            await plugin.recall_before_model(Event(keyword, sender=sender), request)
            if sender == "sender":
                part, = request.extra_user_content_parts
                self.assertTrue(part.temp)
                self.assertIn("先给结论", part.text)
                self.assertNotIn(summary, part.text)
            else:
                self.assertEqual(request.extra_user_content_parts, [])
        # 记忆按账号（sender_account）归属，只换 sender 仍在同一人名下。
        for changes in ({"sender": "other", "sender_account": "fixture:other"}, {"conversation": "other"},
                        {"persona": "other"}, {"adapter": "other"}):
            self.assertFalse(await plugin.search({"scope": {**state["access"]["scope"], **changes}}, keyword))

        # All groups keep authorship. Only the matching adapter and group set the legacy flag.
        for group, platform in [('7002', 'bot'), ('7001', 'other'), ('7001', 'bot')]:
            event = Event(f'group note {platform} {group}', private=False, group=group, platform_id=platform,
                          conversation=f'{platform}:GroupMessage:{group}')
            parts = await turn(plugin, event)
            if group == '7001' and platform == 'bot':
                part, = parts
                self.assertIn('先给结论', part.text)
            else:
                self.assertEqual(parts, [])
            async with asyncio.timeout(3):
                while plugin.spool.db.execute('SELECT 1 FROM turns WHERE user_text IS NOT NULL').fetchone():
                    await asyncio.sleep(0.01)
            access = event.get_extra(plugin_module.EVENT_STATE)['access']
            self.assertEqual((await plugin.search(access, 'observatory'))[0]['content'], summary)
        db = sqlite3.connect((directory / 'plugin.db').as_uri() + '?mode=ro', uri=True)
        self.addCleanup(db.close)
        self.assertEqual(db.execute('''
            SELECT p.provider, p.account, p.scene, s.role, s.content, b.profile_sample
            FROM profile_authors p JOIN memory_sources s USING(seq)
            JOIN memory_batches b USING(namespace, batch_id) ORDER BY p.seq
        ''').fetchall(), [
            ('fixture', 'sender', 'group:7002', 'user', 'group note bot 7002', 0),
            ('fixture', 'sender', 'group:7001', 'user', 'group note other 7001', 0),
            ('fixture', 'sender', 'group:7001', 'user', 'group note bot 7001', 1),
        ])

        # Ordinary summaries on this fixture never mention the plan. It can only
        # be recovered from the user's attributed turn in this private conversation.
        plugin.config['cognition'] = {'write_private': True, 'inject_private': True}
        await turn(plugin, Event('我打算周日去海边画展'), cid='personal-plan')
        async with asyncio.timeout(5):
            while plugin.spool.db.execute('SELECT 1 FROM turns WHERE user_text IS NOT NULL').fetchone():
                await asyncio.sleep(0.01)
        for cid in ('personal-plan', 'another-private-chat'):
            req = SimpleNamespace(conversation=SimpleNamespace(cid=cid), extra_user_content_parts=[])
            await plugin.recall_before_model(Event('海边画展'), req)
            prompts = [part for part in req.extra_user_content_parts if part.text.startswith('[Engram 私聊记忆]')]
            if cid == 'personal-plan':
                part, = prompts
                self.assertTrue(part.temp)
                entry, = json.loads(part.text.split('\n', 1)[1])['items']
                self.assertIn('海边画展', entry['summary'])
                self.assertEqual(entry['status'], 'planned')
            else:
                self.assertFalse(prompts)
