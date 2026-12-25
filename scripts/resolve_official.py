"""Export verified QQ Official archive mentions for bind-actors from a LivingMemory snapshot."""
import argparse
import json
import re
from collections import Counter
from contextlib import closing
from pathlib import Path
from unicodedata import category

from import_graph import FORMAT, SOURCES, connection, digest, encode, metadata


SOURCE = 'AstrBot-current'
PREFIX = 'qq_official:'
OPENID = re.compile('[0-9A-Fa-f]{32}')


def verified_people(db):
    claims = Counter()
    candidates = {}
    for ident, name, raw in db.execute(
            "SELECT id,node_value,metadata FROM graph_nodes WHERE node_type='person'"):
        m = metadata(raw) or {}
        sender, key = m.get('sender_id'), m.get('identity_key')
        # The snapshot stores uppercase sender IDs and lowercase identity keys.
        # Count both claims even on inconsistent or bot rows outside the export.
        sender_id = (sender.lower() if m.get('platform') == 'qq_official'
                     and isinstance(sender, str) and OPENID.fullmatch(sender) else None)
        suffix = key[len(PREFIX):] if isinstance(key, str) and key.startswith(PREFIX) else ''
        key_id = suffix.lower() if OPENID.fullmatch(suffix) else None
        claims.update({sender_id, key_id} - {None})
        if sender_id and sender_id == key_id and m.get('is_bot') is False:
            candidates[str(ident)] = (sender, name)
    return {ident: pair for ident, pair in candidates.items() if claims[pair[0].lower()] == 1}


def links(root, package):
    payload = {k: v for k, v in package.items() if k != 'checksum'}
    if package.get('checksum') != digest(encode(payload)):
        raise ValueError('graph package checksum mismatch')
    if package.get('format') != FORMAT:
        raise ValueError('unsupported graph package')
    with closing(connection(root / SOURCE / 'livingmemory.db')) as db:
        people = verified_people(db)
    result = []
    for scope, bucket in package['scopes'].items():
        if bucket['source'] not in SOURCES or not re.fullmatch('[0-9a-f]{64}', scope):
            raise ValueError('invalid graph source or scope')
        if bucket['source'] != SOURCE:
            continue
        for ident, (kind, label) in bucket['entities'].items():
            if kind != 'person' or ident not in people:
                continue
            sender, name = people[ident]
            if name != label:
                raise ValueError(f'{SOURCE}: graph person {ident} differs from snapshot')
            if (not isinstance(name, str) or not name.strip() or len(name) > 64
                    or any(category(c) == 'Cc' for c in name)):
                continue
            result.append(dict(node_key=f'livingmemory:{SOURCE}:{scope}:person:{ident}',
                               actor=dict(provider='qq-official:archive', account=sender, alias=name)))
    return sorted(result, key=lambda item: item['node_key'])


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('root', type=Path)
    p.add_argument('package', type=Path)
    p.add_argument('output', type=Path)
    a = p.parse_args()
    items = links(a.root, json.loads(a.package.read_text(encoding='utf-8')))
    with a.output.open('x', encoding='utf-8') as out:
        out.write(encode(dict(authors=[], mentions=items)))
    print(len(items), 'verified source-scoped person links for',
          len({item['actor']['account'] for item in items}), 'accounts')
