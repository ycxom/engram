"""Read-only vector inventory across all namespaces in an Engram v18+ database.

    python scripts/vector_coverage.py snapshot.sqlite3 --config engram.json
    python scripts/vector_coverage.py snapshot.sqlite3 --model sample --dimensions 1024 --verify-values

Use an SQLite backup or a local live database with its WAL. No network requests.
Model aliases are local to this report. When dimensions are unset, use the width
observed in a successful query embedding, never a guess from the stored vectors.
Compatibility describes storage only, before query scope and score filters.
"""

import argparse
from contextlib import closing
from datetime import date
from itertools import groupby
import json
import math
from pathlib import Path
import sqlite3
import struct


# Mirrors Store::typed_active_on with include_expired=false.
ACTIVE = '''
           (m.valid_from IS NULL OR m.valid_from <= :day)
           AND (m.superseded_at IS NULL OR :day < m.superseded_at)
           AND (m.valid_until IS NULL OR CASE WHEN :lifecycle AND m.mem_type='planned'
                THEN :day <= date(m.valid_until, :grace) ELSE :day < m.valid_until END)
'''

# Keep memory text, namespaces and source records out of the projection.
ROWS = f'''
    SELECT m.id, {ACTIVE},
           v.model, v.dimensions,
           k.memory_id IS NOT NULL AND typeof(v.vector)='blob'
                AND typeof(v.dimensions)='integer' AND v.dimensions BETWEEN 1 AND 8192
                AND length(v.vector)=4*v.dimensions,
           CASE WHEN :verify AND typeof(v.vector)='blob' AND length(v.vector)<=32768
                THEN v.vector END
      FROM memories m
      LEFT JOIN memory_vectors v ON v.memory_id=m.id
      LEFT JOIN vector_keys k ON k.memory_id=m.id AND k.model=v.model AND k.dimensions=v.dimensions
     ORDER BY m.id
'''


def usable_values(blob):
    values = struct.unpack(f'<{len(blob) // 4}f', blob)
    return all(map(math.isfinite, values)) and any(values)


def inventory(path, model, dimensions=None, *, day=None, lifecycle=True, grace=3, verify=False):
    """Count each memory once for coverage, even with multiple model generations."""
    if not isinstance(model, str) or not model.strip():
        raise ValueError('Missing target model')
    if dimensions is not None and (type(dimensions) is not int or not 1 <= dimensions <= 8192):
        raise ValueError('Invalid dimensions')
    if type(lifecycle) is not bool or type(grace) is not int or not 0 <= grace <= 3650:
        raise ValueError('Invalid lifecycle settings')

    total = active = covered = same = compatible = 0
    groups = {}
    aliases = {model: 'target'}
    with closing(sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True)) as db:
        db.execute('PRAGMA query_only=ON')
        db.execute('PRAGMA trusted_schema=OFF')
        db.execute('BEGIN')
        if day is None:
            day, = db.execute("SELECT date('now')").fetchone()
        params = dict(day=day, lifecycle=lifecycle, grace=f'+{grace} days', verify=verify)
        for _, rows in groupby(db.execute(ROWS, params), key=lambda row: row[0]):
            total += 1
            has_vector = has_model = matches = False
            for _, current, name, dims, valid, blob in rows:
                if name is None:
                    continue
                alias = aliases.setdefault(name, f'other-{len(aliases)}')
                width = dims if type(dims) is int else None
                group = groups.setdefault((alias, width), dict(model=alias, dimensions=width,
                                           total=0, active=0, active_usable=0))
                group['total'] += 1
                if not current:
                    continue
                group['active'] += 1
                has_vector = True
                has_model |= name == model
                if valid and (not verify or usable_values(blob)):
                    group['active_usable'] += 1
                    matches |= name == model and width == dimensions
            active += bool(current)
            covered += has_vector
            same += has_model
            compatible += matches

    known = dimensions is not None
    return dict(as_of=day, lifecycle=lifecycle, planned_grace_days=grace if lifecycle else None,
                verified_values=verify, target_dimensions=dimensions, memories=total,
                active_memories=active, active_with_vector=covered, active_same_model=same,
                active_compatible=compatible if known else None, active_gap=active-compatible if known else None,
                compatible_percent=round(100 * compatible / active, 2) if known and active else None,
                groups=list(groups.values()))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('db', type=Path)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument('--model', help='Exact model name, using default lifecycle settings')
    target.add_argument('--config', type=Path, help='Local Engram configuration for vector and lifecycle settings')
    parser.add_argument('--dimensions', type=int, help='Observed query dimensions (1..8192)')
    parser.add_argument('--as-of', type=date.fromisoformat, help='Reference date YYYY-MM-DD (default UTC today)')
    parser.add_argument('--verify-values', action='store_true', help='Also reject nonfinite and all-zero active vectors')
    args = parser.parse_args(argv)
    try:
        settings = json.loads(args.config.read_text(encoding='utf-8-sig'))['settings'] if args.config else {}
        vector = settings.get('vector', {})
        life = settings.get('lifecycle', {})
        dimensions = vector.get('dimensions')
        if args.dimensions is not None:
            if dimensions is not None and dimensions != args.dimensions:
                parser.error('Observed dimensions conflict with vector.dimensions; query embeddings would be rejected')
            dimensions = args.dimensions
        report = inventory(args.db, vector.get('model', args.model), dimensions,
                           day=args.as_of.isoformat() if args.as_of else None,
                           lifecycle=life.get('enabled', True), grace=life.get('planned_expiry_grace_days', 3),
                           verify=args.verify_values)
    except (OSError, sqlite3.Error, ValueError, KeyError, TypeError, AttributeError):
        parser.error('Check the local Engram v18+ database, target model, dimensions and lifecycle settings')
    print(json.dumps(report, indent=2))


if __name__ == '__main__':
    main()
