"""Optional v21 migration example for a trusted adapter, never loaded by Engram.

Pass the private JSON from scripts/migrate-adapters.py and the configured client
name. Construct scope, actor, group and requested operations from verified host
metadata. Never merge an untrusted tool payload over the resulting fields.
"""

from hashlib import sha256
import json


_IDENTITY = ('adapter', 'conversation', 'persona', 'sender')


def _target(prefix, fields):
    # Match the existing stable IDs in src/store/people.rs. Display names aren't keys.
    key = json.dumps(fields, ensure_ascii=False, separators=(',', ':'))
    return prefix + '_' + sha256(key.encode()).hexdigest()[:32]


def mcp_profile(rules, target_id):
    """Pass the result as profile_id only when present, after verifying the caller."""
    cfg = rules['profiles']
    row = (rules['targets'] or {}).get(target_id)
    if row and cfg.get('inject_mcp', True) is True:
        if row['automatic']:
            if cfg.get('auto_create') is True and cfg.get('auto_mcp') is True:
                return target_id
        elif row['mcp'] is True:
            return target_id
    return None


class AdapterPolicy:
    def __init__(self, rules, client):
        self.rules = rules
        self.client = client
        self.adapter = rules['adapters'][client]

    def _account_group(self, account):
        cfg = self.rules['accounts']
        if cfg.get('enabled', True) is True:
            return next((g for g in cfg.get('groups', []) if account in g['members']), None)
        return None

    def scope(self, event):
        """Resolve raw account aliases once for ordinary memories, not personal records."""
        out = {k: event[k] for k in _IDENTITY}
        for key in ('bot', 'sender_account'):
            account = event.get(key)
            if not account:
                continue
            if account.startswith('g:'):
                raise ValueError('expected an unresolved platform account')
            group = self._account_group(account)
            out[key] = 'g:' + group['name'] if group else account
            if group and group.get('share_across_chats') is True:
                out['shared'] = True
        return out

    def history(self):
        """Use on recall/get/graph search only when this operation needs history."""
        cfg = self.adapter
        include_all = cfg.get('all_history_sources') is True
        return {'sources': [] if include_all else list(cfg.get('history_sources', [])),
                'all': include_all,
                'linked_only': cfg.get("linked_history_only") is True,
                'semantic': cfg.get('history_semantic') is True}

    def recognition(self, provider):
        return provider in self.adapter.get('recognition_providers', [])

    def identity_providers(self, provider):
        if self.adapter.get('identity_inference') is True and self.recognition(provider):
            return list(self.adapter['recognition_providers'])
        return []

    def encounters(self, adapter):
        return self.recognition('qq') and adapter in self.adapter.get('group_recognition_adapters', [])

    def _binding(self, scope):
        for name, item in self.rules['social']['bindings'].items():
            if item['client'] == self.client and all(item[k] == scope[k] for k in _IDENTITY):
                return name, item
        return None, None

    def profile(self, scope, actor=None, *, group=None):
        """Return (profile_sample, include_profile). Use the same identity in the API call.

        Filter messages before archival and observation. Servers with historical
        sampling can use attributable messages regardless of the legacy flag.
        For group reads send profile_group and profile_actor too.
        """
        if scope.get('shared') or any((scope.get(k) or '').startswith('g:') for k in ('bot', 'sender_account')):
            return False, False
        scene = scope['conversation']
        if group is not None:
            if not group or scene.startswith('private:') or (scene.startswith('group:') and scene != 'group:' + group):
                return False, False
            scene = 'group:' + group
        name, binding = self._binding(scope)
        is_group = scene.startswith('group:') or (binding or {}).get('conversation_kind') == 'group'
        base = self.rules['namespace']
        if actor is not None:
            account = actor['provider'] + ':' + actor['account']
            if (actor['account'] != scope['sender'] or scope.get('bot') == account
                    or (is_group and self._account_group(account))
                    or scope.get('sender_account') not in (None, account)):
                return False, False
            target = _target('a', [base, actor['provider'], actor['account']])
        else:
            if not binding or group is not None or scope.get('bot') or scope.get('sender_account'):
                return False, False
            fields = [base, name, self.client, [binding[k] for k in _IDENTITY], binding.get('person', '')]
            if binding.get('conversation_kind') == 'group' and not scene.startswith('group:'):
                fields.append('group')
            target = _target('b', fields)
        cfg = self.rules['profiles']
        kind = 'group' if is_group else 'private'
        learn = cfg.get('learn_' + kind, kind == 'private')
        inject = cfg.get('inject_' + kind, kind == 'private')
        for adapter in ('', scope['adapter']):
            for rule in cfg.get('scene_rules', []):
                if rule['conversation'] == scene and rule.get('adapter', '') == adapter:
                    if rule.get('learn') is not None:
                        learn = rule['learn']
                    if rule.get('inject') is not None:
                        inject = rule['inject']
        if is_group and actor is None:
            learn = False
        row = (self.rules['targets'] or {}).get(target)
        if not row or cfg.get('inject_clients', True) is not True:
            return learn is True, False
        readers = row['clients']
        if row['automatic']:
            readers = cfg.get('auto_clients', []) if cfg.get('auto_create') is True else []
        return learn is True, inject is True and self.client in readers

    def social(self, scope, query, *, facts=False, mood=False, chat=None, activity=None,
               action=None, mood_score=None):
        """Choose operations explicitly. The host checks opt-outs and confirms edits.

        chat is 'gossip' or 'report'. Unrequested categories are never prefetched.
        A None result means skip the HTTP request.
        """
        cfg = self.rules['social']
        name, current = self._binding(scope)
        if cfg.get('enabled') is not True or not current:
            return None
        request = {'scope': {k: scope[k] for k in _IDENTITY}, 'query': query}
        sources, refs = [], {}
        for grant in cfg.get('grants', []):
            if grant['from'] == name:
                if mood_score is not None and grant.get('mood') is True:
                    request['mood'] = mood_score
                if action and current.get('person') and grant.get('memories') is True:
                    request['action'] = action
            if grant['to'] != name or action:
                continue
            source = grant['from']
            selection = {'binding': source}
            if facts and grant.get('memories') is True:
                selection['facts'] = True
                # In v21 a reference could belong to the base or to this binding.
                # Both lookups still verify namespace, ID, revision and lifetime.
                items = cfg['bindings'][source].get('memory_refs', [])
                if items:
                    selection['memory_refs'] = items
                    refs.update({(r['id'], r['revision']): r for r in items})
            if mood and grant.get('mood') is True:
                selection['mood'] = True
            if activity and grant.get('activity') is True:
                selection['activity'] = activity
            if ((chat == 'gossip' and grant.get('gossip') is True)
                    or (chat == 'report' and current.get('owner') is True and grant.get('report') is True)):
                selection['chat'] = 'quotes' if grant.get('quotes') is True else 'topics'
            if len(selection) > 1:
                sources.append(selection)
        if sources:
            request['sources'] = sources
        if refs:
            request['base_memory_refs'] = list(refs.values())
        return request if sources or 'action' in request or 'mood' in request else None
