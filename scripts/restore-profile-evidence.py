"""Offline recovery of existing profile evidence selected by a trusted adapter.

Only exact, complete historical references are eligible. Stop Engram first.
The default is a read-only preview. No text, identifiers or credentials are logged.
"""

import argparse
from collections import Counter
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import sqlite3
import unicodedata


MIN_SCHEMA, MAX_SCHEMA = 24, 30
SUPPORTED_SCHEMA = f'v{MIN_SCHEMA}–v{MAX_SCHEMA}'
PREFIX = '\0engram:'
TARGET = re.compile('[ab]_[0-9a-f]{32}')
IDENTITY = ('adapter', 'conversation', 'persona', 'sender')


class Skip(Exception):
    """A fixed reason code for the entire learning result, never source data."""


def exact(s):
    return (isinstance(s, str) and 0 < len(s) <= 512 and s.strip() == s and '*' not in s
            and not any(unicodedata.category(c) in ('Cc', 'Cs') for c in s))


def check(ok):
    if not ok:
        raise ValueError('invalid adapter settings')


def unique_object(items):
    result = dict(items)
    check(len(result) == len(items))
    return result


def names(items):
    check(isinstance(items, list) and all(map(exact, items)))
    return set(items)


def encode(fields):
    return json.dumps(fields, ensure_ascii=False, separators=(',', ':'))


def target_id(prefix, fields):
    return prefix + '_' + sha256(encode(fields).encode()).hexdigest()[:32]


class Policy:
    """Import only the selected client's read list and sample selection rules."""

    def __init__(self, data, client, legacy):
        check(exact(client) and len(client) <= 128)
        self.client = client
        self.legacy = names(legacy)
        self.tyxo = 'engram_policy' in data or 'readers' in data.get('profiles', {})
        rules = data.get('engram_policy', data)
        cfg = rules['profiles']
        self.targets = {}
        if self.tyxo:
            # import_engram.py stores the selected client even when social is disabled.
            check(rules['social']['client'] == client)
            readers = cfg['readers']
            self.base = readers['namespace']
            for key in names(readers['targets']):
                check(TARGET.fullmatch(key) and key.startswith('a_'))
                self.targets[key] = None
        else:
            self.base = rules['namespace']
            check(isinstance(rules['adapters'][client], dict))
            check(isinstance(rules['targets'], dict))
            auto = names(cfg.get('auto_clients', [])) if cfg.get('auto_create') is True else set()
            for key, item in rules['targets'].items():
                if not TARGET.fullmatch(key):
                    continue
                check(type(item['automatic']) is bool)
                readers = auto if item['automatic'] else names(item['clients'])
                if cfg.get('inject_clients', True) is True and client in readers:
                    self.targets[key] = item['automatic']
        check(exact(self.base))

        self.bindings = {}
        if not self.tyxo:
            for name, item in rules['social']['bindings'].items():
                scope = tuple(item[k] for k in IDENTITY)
                kind = item.get('conversation_kind')
                check(all(map(exact, scope)) and scope not in self.bindings)
                check(kind in (None, 'private', 'group') and exact(item['client']))
                person = item.get('person', '')
                check(exact(name) and (person == '' or exact(person)))
                fields = [self.base, name, item['client'], scope, person]
                if kind == 'group' and not scope[1].startswith('group:'):
                    fields.append('group')
                self.bindings[scope] = (item['client'], kind, target_id('b', fields))

        accounts = rules.get('accounts', {})
        self.grouped = set()
        enabled = accounts.get('enabled', not self.tyxo)
        check(type(enabled) is bool)
        if enabled:
            for group in accounts.get('groups', []):
                self.grouped.update(names(group['members']))

        self.learn = {kind: cfg.get('learn_' + kind) is True for kind in ('private', 'group')}
        self.scenes = {}
        for rule in cfg.get('scene_rules', []):
            adapter, scene, learn = rule.get('adapter', ''), rule['conversation'], rule.get('learn')
            check((adapter == '' or exact(adapter)) and exact(scene))
            check((adapter, scene) not in self.scenes and (learn is None or type(learn) is bool))
            self.scenes[adapter, scene] = learn

    def check_scope(self, key, scope, author, group_scene=None):
        adapter, conversation, persona, sender = scope
        provider, account = author
        identity = f'{provider}:{account}'
        if identity in self.grouped or adapter in self.grouped or adapter == identity:
            raise Skip('combined_or_self')
        if self.tyxo:
            protocol, sep, bot = adapter.removeprefix('tyxo:').partition(':')
            if (not adapter.startswith('tyxo:') or not sep or not bot or ':' in bot or bot == 'archive'
                    or protocol not in ('qq', 'qq-official') or group_scene is not None
                    or provider != ('qq' if protocol == 'qq' else 'qq-official:' + bot)
                    or bot == account or f'{provider}:{bot}' in self.grouped or sender != account):
                raise Skip('wrong_adapter')

        client, kind, binding = self.bindings.get(scope, (None, None, None))
        if client is not None and client != self.client:
            raise Skip('wrong_client')
        if key.startswith('b_') and (binding != key or group_scene is not None):
            raise Skip('binding_mismatch')
        scene = group_scene or conversation
        prefix, sep, value = scene.partition(':')
        if sep and prefix in ('private', 'group'):
            if not exact(value) or kind not in (None, prefix):
                raise Skip('invalid_scene')
            kind = prefix
        if self.tyxo and (not kind or (kind == 'private' and value != account)):
            raise Skip('invalid_scene')
        # Unknown opaque rooms never inherit private defaults. An exact scene
        # rule can still select them. A group binding additionally needs a
        # positive rule for this exact room, not a global learn_group flag.
        # The verified owner or --legacy-adapter already fixed its adapter.
        allowed = False if key.startswith('b_') and kind == 'group' else self.learn.get(kind, False)
        for name in ('', adapter):
            rule = self.scenes.get((name, scene))
            if rule is not None:
                allowed = rule
        if not allowed:
            raise Skip('learning_scene_denied')


LEARNING = """
    SELECT p.automatic,l.enabled,l.provider,l.account,l.learned_at,l.evidence,
           l.lease IS NOT NULL AND l.next_at>unixepoch() AS busy,
           length(trim(l.personality)) + length(trim(l.tone)) AS result_size,
           EXISTS(SELECT 1 FROM person_profile_exclusions WHERE base=l.base AND target_id=l.target_id) AS excluded
      FROM person_profile_learning l JOIN person_profiles p USING(base,target_id)
     WHERE l.base=? AND l.target_id=?
"""

# Read only the exact source and the same 320-character prefix used by Rust.
# Use the strict UTC validity interval, without any planned-item grace period.
SOURCE = """
    SELECT substr(s.content,1,320) AS quote,s.namespace,s.actor_node_id,
           b.origin,b.profile_adapter,b.multi_author,b.profile_sample,
           a.node_id,a.provider,a.account,
           p.base AS author_base,p.provider AS author_provider,p.account AS author_account,
           p.scene,p.revision AS author_revision,
           EXISTS(SELECT 1 FROM graph_edges e WHERE e.source_id=a.node_id
               AND e.memory_id=m.id AND e.revision=m.revision AND e.origin='auto'
               AND e.relation='mentioned_in' AND (e.expires_at IS NULL OR e.expires_at>unixepoch())) AS author_edge
      FROM memory_sources s JOIN memory_batches b USING(namespace,batch_id)
      JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
      LEFT JOIN actors a ON a.namespace=s.namespace
      LEFT JOIN profile_authors p ON p.seq=s.seq
     WHERE s.seq=? AND m.id=? AND m.revision=? AND s.role='user' AND m.kind='summary'
       AND (m.valid_from IS NULL OR m.valid_from<=date('now'))
       AND (m.valid_until IS NULL OR m.valid_until>date('now'))
       AND (m.superseded_at IS NULL OR m.superseded_at>date('now'))
"""


def verify_source(policy, key, account, row, revision):
    ns = row['namespace']
    if not ns.startswith(PREFIX):
        raise Skip('invalid_scope')
    parts = json.loads(ns[len(PREFIX):])
    if (not isinstance(parts, list) or len(parts) != 5 or parts[0] != policy.base
            or not all(map(exact, parts[1:4])) or ns != PREFIX + encode(parts)):
        raise Skip('invalid_scope')
    _, adapter, conversation, persona, sender = parts
    scope = (adapter, conversation, persona, sender)
    if adapter.startswith('g:') or (sender is not None and (not exact(sender) or sender.startswith('g:'))):
        raise Skip('invalid_scope')

    if row['multi_author']:
        # A channel must attest the room owner and the author of this exact
        # message. Neither a legacy-adapter declaration nor a binding suffices.
        scene = row['scene']
        if (sender is not None or row['actor_node_id'] is not None or row['author_base'] != policy.base
                or row['author_revision'] != revision or not account
                or (row['author_provider'], row['author_account']) != account
                or not exact(scene) or not scene.startswith('group:') or conversation.startswith('private:')
                or (conversation.startswith('group:') and conversation != scene)):
            raise Skip('group_author_mismatch')
        owner = ['room', policy.client, policy.base, adapter, None, conversation, persona]
        if row['profile_adapter'] != adapter or row['origin'] != encode(owner):
            raise Skip('wrong_client')
        policy.check_scope(key, scope, account, scene)
        return

    author = (row['provider'], row['account'])
    if (not all(map(exact, author)) or len(author[0]) > 64 or not row['author_edge'] or row['author_base'] is not None
            or row['actor_node_id'] not in (None, row['node_id']) or (account and author != account)
            or sender not in (author[1], ':'.join(author))):
        raise Skip('author_mismatch')
    if row['origin'] is None:
        # Only pre-v20 individual batches can use this explicit confirmation.
        # actors.namespace is UNIQUE. Require its current automatic edge even
        # if an old source predates actor_node_id. Never backfill the source.
        if row['profile_adapter'] is not None or adapter not in policy.legacy:
            raise Skip('legacy_unconfirmed')
    else:
        owner = json.loads(row['origin'])
        if (row['actor_node_id'] is None or not isinstance(owner, list) or len(owner) != 10
                or owner[0] != policy.client or owner[1] != ns or owner[2] != row['profile_adapter']
                or not exact(owner[2]) or owner[3:6] != [conversation, persona, author[1]]
                or owner[6] not in (None, adapter) or (owner[6] or owner[2]) != adapter
                or owner[7] not in (None, ':'.join(author)) or (owner[7] or owner[5]) != sender
                or tuple(owner[8:]) != author or owner[6] == ':'.join(author)
                or ((key.startswith('b_') or policy.tyxo) and owner[6:8] != [None, None])):
            raise Skip('wrong_client')
        scope = (owner[2], conversation, persona, owner[5])
        if owner[6] in policy.grouped:
            raise Skip('combined_or_self')
    policy.check_scope(key, scope, author)


def plan_target(db, policy, key):
    if key not in policy.targets:
        raise Skip('not_authorized')
    pair = (policy.base, key)
    row = db.execute(LEARNING, pair).fetchone()
    if not row or not row['learned_at'] or not row['result_size']:
        raise Skip('no_result')
    if row['enabled'] != 1 or row['busy'] or row['excluded']:
        raise Skip('disabled_busy_or_excluded')
    if policy.targets[key] not in (None, bool(row['automatic'])):
        raise Skip('target_changed')
    account = (row['provider'], row['account'])
    if key.startswith('a_'):
        if not all(map(exact, account)) or len(account[0]) > 64 or target_id('a', [policy.base, *account]) != key:
            raise Skip('target_changed')
    elif account != (None, None):
        raise Skip('target_changed')
    else:
        account = None
    refs = json.loads(row['evidence'])
    # Historical results predate the larger v25 learning window.
    if not isinstance(refs, list) or not 3 <= len(refs) <= 12:
        raise Skip('invalid_references')
    pending, seen = {}, set()
    for ref in refs:
        if (not isinstance(ref, list) or len(ref) != 4 or not isinstance(ref[3], str)
                or not re.fullmatch('[0-9a-f]{64}', ref[3]) or any(type(n) is not int for n in ref[:3])):
            raise Skip('invalid_references')
        seq, memory, revision, digest = ref
        if seq < 0:
            raise Skip('new_samples')
        if seq in pending or not all(0 < n < 2**63 for n in ref[:3]):
            raise Skip('invalid_references')
        source = db.execute(SOURCE, ref[:3]).fetchone()
        if not source:
            raise Skip('missing_changed_or_expired')
        if source['profile_sample'] != 0:
            raise Skip('new_samples')
        quote = source['quote']
        # Rust lowercases each scalar independently (e.g. Greek final sigma).
        lowered = ''.join(c.lower() for c in unicodedata.normalize('NFKC', quote))
        normalized = ' '.join(lowered.split())
        if not normalized or normalized in seen or sha256(quote.encode()).hexdigest() != digest:
            raise Skip('quote_changed_or_duplicate')
        verify_source(policy, key, account, source, revision)
        seen.add(normalized)
        pending[seq] = (memory, revision, digest)

    for seq, memory, revision, digest in db.execute(
            'SELECT seq,memory_id,revision,digest FROM profile_restored_evidence WHERE base=? AND target_id=?', pair):
        if pending.pop(seq, None) != (memory, revision, digest):
            raise Skip('conflicting_confirmation')
    return [(*pair, seq, *record) for seq, record in pending.items()]


def connection(path, mode):
    db = sqlite3.connect(path.resolve().as_uri() + '?mode=' + mode, uri=True, timeout=0)
    db.row_factory = sqlite3.Row
    db.execute('PRAGMA trusted_schema=OFF')
    db.execute('PRAGMA foreign_keys=ON')
    return db


def save_backup(path, backup):
    check(backup.resolve() not in [Path(str(path.resolve()) + ext) for ext in ('-wal', '-shm', '-journal')])
    os.close(os.open(backup, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
    # The writer holds BEGIN IMMEDIATE throughout. A second, read-only handle
    # sees its exact pre-write snapshot including committed WAL pages.
    with closing(connection(path, 'ro')) as src, closing(connection(backup, 'rw')) as dst:
        src.backup(dst)
        if dst.execute('PRAGMA quick_check').fetchone()[0] != 'ok':
            raise sqlite3.DatabaseError('invalid backup')


def restore(args):
    data = json.loads(args.rules.read_text(encoding='utf-8-sig'), object_pairs_hook=unique_object)
    policy = Policy(data, args.client, args.legacy_adapter)
    selected = set(args.target or policy.targets)
    check(all(TARGET.fullmatch(key) for key in selected))
    skipped, pending, unchanged = Counter(), [], 0
    with closing(connection(args.db, 'rw' if args.apply else 'ro')) as db, db:
        db.execute('BEGIN IMMEDIATE' if args.apply else 'BEGIN')
        if not MIN_SCHEMA <= db.execute('PRAGMA user_version').fetchone()[0] <= MAX_SCHEMA:
            raise ValueError(f'expected {SUPPORTED_SCHEMA}')
        db.execute('SELECT base,target_id,seq,memory_id,revision,digest FROM profile_restored_evidence LIMIT 0')
        for key in sorted(selected):
            try:
                rows = plan_target(db, policy, key)
            except Skip as reason:
                skipped[str(reason)] += 1
            except (ValueError, TypeError, RecursionError):
                skipped['malformed_record'] += 1
            else:
                pending.extend(rows)
                unchanged += not rows
        if args.apply and pending:
            save_backup(args.db, args.backup)
            inserted = db.executemany('INSERT INTO profile_restored_evidence(base,target_id,seq,memory_id,revision,digest) '
                                      'VALUES(?,?,?,?,?,?)', pending)
            if inserted.rowcount != len(pending):
                raise sqlite3.DatabaseError('incomplete confirmation')
    return dict(mode='apply' if args.apply else 'dry-run', selected=len(selected), skipped=dict(skipped),
                already_confirmed=unchanged, eligible=len(selected)-sum(skipped.values())-unchanged,
                references=len(pending), written=len(pending) if args.apply else 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('--db', required=True, type=Path, help=f'offline {SUPPORTED_SCHEMA} database')
    parser.add_argument('--rules', required=True, type=Path, help='private migrated rules or TYXO engram_policy JSON')
    parser.add_argument('--client', required=True, help='exact adapter client name')
    group = parser.add_mutually_exclusive_group()
    group.add_argument('--target', action='append', help='restrict to this exact authorized ID (repeatable)')
    group.add_argument('--all-authorized', action='store_true', help='select the full policy allowlist')
    parser.add_argument('--legacy-adapter', action='append', default=[],
                        help='attest ownership of pre-origin individual batches on this exact adapter (repeatable)')
    parser.add_argument('--apply', action='store_true', help='commit confirmations after a verified backup')
    parser.add_argument('--backup', type=Path, help='new SQLite backup file, required with --apply')
    args = parser.parse_args()
    if args.apply != bool(args.backup) or (args.apply and not (args.target or args.all_authorized)):
        parser.error('writing requires --apply, --backup and either --target or --all-authorized')
    try:
        print(json.dumps(restore(args), sort_keys=True))
    except (KeyError, ValueError, AttributeError, TypeError, RecursionError, OSError, sqlite3.Error) as error:
        parser.error(f'check {SUPPORTED_SCHEMA} database, client, policy and new backup path ({type(error).__name__})')


if __name__ == '__main__':
    main()
