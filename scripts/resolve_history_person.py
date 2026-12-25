"""Resolve one confirmed account or --all verified OneBot accounts in a LivingMemory export."""
import argparse
import json
import re
from collections import Counter
from contextlib import closing
from pathlib import Path
from unicodedata import category

from import_graph import FORMAT, SOURCES, connection, digest, encode, metadata


def verified_people(db):
    # A second claim, even on a bot or inconsistent row, makes this source ambiguous.
    claims = Counter()
    candidates = {}
    for ident, name, raw in db.execute(
            "SELECT id,node_value,metadata FROM graph_nodes WHERE node_type='person'"):
        m = metadata(raw) or {}
        sender, key = m.get('sender_id'), m.get('identity_key')
        claimed = set()
        if m.get('platform') == 'aiocqhttp' and isinstance(sender, str):
            claimed.add(sender)
        if isinstance(key, str) and key.startswith('aiocqhttp:'):
            claimed.add(key[len('aiocqhttp:'):])
        claims.update(claimed)
        if (m.get('platform') == 'aiocqhttp' and isinstance(sender, str)
                and re.fullmatch('[0-9]{1,512}', sender) and key == 'aiocqhttp:' + sender
                and m.get('is_bot') is False):
            candidates[str(ident)] = (sender, name)
    return {ident: pair for ident, pair in candidates.items() if claims[pair[0]] == 1}


def links(root, package, account=None, alias=None, *, aliases=None):
    aliases = aliases or {}
    if account is not None and not (account.isascii() and account.isdigit() and alias and alias.strip()):
        raise ValueError('a numeric account and a verified alias are required')
    payload = {k: v for k, v in package.items() if k != 'checksum'}
    if package.get('checksum') != digest(encode(payload)):
        raise ValueError('graph package checksum mismatch')
    if package.get('format') != FORMAT:
        raise ValueError('unsupported graph package')
    people = {}
    for source in SOURCES:
        with closing(connection(root / source / 'livingmemory.db')) as db:
            people[source] = verified_people(db)
        if account is not None and not any(s == account for s, _ in people[source].values()):
            raise ValueError(f'{source}: no unique verified identity')
    result = []
    for scope, bucket in package['scopes'].items():
        source = bucket['source']
        if source not in people or not re.fullmatch('[0-9a-f]{64}', scope):
            raise ValueError('invalid graph source or scope')
        for ident, (kind, label) in bucket['entities'].items():
            if kind != 'person' or ident not in people[source]:
                continue
            sender, name = people[source][ident]
            if name != label:
                raise ValueError(f'{source}: graph person {ident} differs from snapshot')
            if account is not None and sender != account:
                continue
            display = alias if account is not None else aliases.get(sender, name)
            if (not isinstance(display, str) or not display.strip() or len(display) > 64
                    or any(category(c) == 'Cc' for c in display)):
                continue
            result.append(dict(node_key=f'livingmemory:{source}:{scope}:person:{ident}',
                               actor=dict(provider='qq', account=sender, alias=display)))
    return sorted(result, key=lambda item: item['node_key'])


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('root', type=Path)
    p.add_argument('package', type=Path)
    p.add_argument('--all', action='store_true', help='export all verified accounts using node names')
    p.add_argument('account', nargs='?')
    p.add_argument('alias', nargs='?')
    p.add_argument('output', type=Path)
    a = p.parse_args()
    if (a.all and (a.account is not None or a.alias is not None)) or (not a.all and not (a.account and a.alias)):
        p.error('provide either --all or account and alias')
    local = Path(__file__).resolve().parents[1] / 'data-device/aliases.local.json'
    aliases = json.loads(local.read_text(encoding='utf-8-sig')) if a.all and local.exists() else {}
    items = links(a.root, json.loads(a.package.read_text(encoding='utf-8')), a.account, a.alias, aliases=aliases)
    with a.output.open('x', encoding='utf-8') as out:
        out.write(encode(dict(authors=[], mentions=items)))
    print(len(items), 'verified source-scoped person links for',
          len({item['actor']['account'] for item in items}), 'accounts')
