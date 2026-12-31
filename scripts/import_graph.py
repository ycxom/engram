"""Merge verified LivingMemory edges into an offline Engram database (Python 3.9+).

    python import_graph.py --db snapshot.sqlite3 --backup-root restore --export-package graph.json
    python3 import_graph.py --db engram.sqlite3 --from-package graph.json --apply

Use stopped, checkpointed databases. The default is a read-only preview. See
--apply for the supported destination schema versions. A package
contains entity labels, but no memory bodies, account bindings or raw session
IDs. Keep it private and transfer it over a trusted channel. Its checksum detects
corruption, not malicious changes. A stale package is rejected as a unit.
"""

import argparse
from collections import Counter, defaultdict
from contextlib import closing
import hashlib
from itertools import groupby
import json
import math
import os
from pathlib import Path
import re
import sqlite3
import time
import unicodedata


SOURCES = ("AstrBot-current", "NapCat-legacy")
RELATIONS = {"mentioned_in": ("person", "fact"), "describes": ("topic", "fact"),
             "co_occurs_with": ("person", "person")}
FORMAT = "engram-livingmemory-1"
MIN_SCHEMA, MAX_SCHEMA = 10, 29
SUPPORTED_SCHEMA = f"v{MIN_SCHEMA}–v{MAX_SCHEMA}"


class InvalidGraph(ValueError):
    pass


def require(condition, reason="invalid graph package"):
    if not condition:
        raise InvalidGraph(reason)


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


def digest(value):
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def text(value):
    return isinstance(value, str) and bool(value.strip()) and "\x00" not in value


def positive_id(value):
    return type(value) is int and value > 0


def number(value):
    return type(value) in (int, float) and math.isfinite(value)


def scores(weight, confidence):
    return number(weight) and weight >= 0 and number(confidence) and 0 <= confidence <= 1


def metadata(raw):
    try:
        obj = json.loads(raw or "{}")
    except (ValueError, TypeError):
        return None
    return obj if isinstance(obj, dict) else None


def connection(path, apply=False):
    uri = path.resolve(strict=True).as_uri()
    if not apply:
        # immutable avoids creating or changing SQLite's -shm and -wal sidecars.
        # It also ignores WAL contents, so never use it with outstanding writes.
        for suffix in ("-wal", "-journal"):
            sidecar = Path(str(path.resolve()) + suffix)
            require(not sidecar.exists() or sidecar.stat().st_size == 0,
                    "use a stopped, checkpointed snapshot (nonempty WAL or journal)")
    db = sqlite3.connect(uri + ("?mode=rw" if apply else "?mode=ro&immutable=1"), uri=True)
    db.row_factory = sqlite3.Row
    db.execute("PRAGMA foreign_keys=ON")
    db.execute("PRAGMA temp_store=MEMORY")
    return db


def targets(db, namespace, now):
    # Same UTC half-open intervals as Engram's strict temporal predicate.
    rows = db.execute("""
        SELECT id, logical_key, kind, revision, content FROM memories, (SELECT date(?, 'unixepoch') AS day)
        WHERE namespace=? AND (logical_key GLOB 'livingmemory/*/atom/*'
                            OR logical_key GLOB 'livingmemory/*/summary/*')
          AND (valid_from IS NULL OR date(valid_from) <= day)
          AND (valid_until IS NULL OR day < date(valid_until))
          AND (superseded_at IS NULL OR day < date(superseded_at))
    """, (now, namespace))
    return {r["logical_key"]: r for r in rows}


def document_scope(source, ident, meta):
    # Old backups omit status. LivingMemory treats a missing/null document
    # status as active. An explicit status on a document must be active.
    if (not meta or meta.get("status") not in (None, "active") or
            meta.get("visibility") not in (None, "public") or meta.get("disclosed") is False):
        return None
    sid, persona = meta.get("session_id"), meta.get("persona_id")
    window = meta.get("source_window") or {}
    windows = meta.get("source_windows") or []
    if not isinstance(window, dict) or not isinstance(windows, list):
        return None
    original = meta.get("source_session_id", window.get("session_id", sid))
    if (not all(map(text, (sid, persona, original))) or window.get("session_id", original) != original
            or any(not isinstance(w, dict) or w.get("session_id") != original for w in windows)):
        return None
    # Merged LivingMemory sessions may contain several different original rooms.
    # Keep a consolidated document without a single source in its own scope.
    scope = digest(encode([source, sid, persona, meta.get("adapter_id"), original,
                           ident if meta.get("consolidated_from") else None]))
    return scope, sid, persona, original


def clean(body):
    # Match the original record import exactly. No fuzzy match or substring
    # lookups against arbitrary Engram memories, including other namespaces.
    return body.replace("\x00", "").strip()


def normalized(body):
    return " ".join(unicodedata.normalize("NFKC", body).casefold().split())


def active_until(value, now):
    return value is None or (number(value) and value > now)


class Backup:
    def __init__(self, db, source, now):
        self.source = source
        self.now = now
        self.nodes = {r["id"]: r for r in db.execute("SELECT id,node_type,node_value FROM graph_nodes")}
        self.documents = {}
        for ident, body, raw in db.execute("SELECT id,text,metadata FROM documents"):
            meta = metadata(raw)
            scope = document_scope(source, ident, meta)
            if scope and active_until(meta.get("expires_at"), now):
                self.documents[ident] = (scope, clean(body), meta)
        self.atoms = {}
        self.by_body = defaultdict(list)
        self.parents = set()
        self.inactive = set()
        self.forgotten = defaultdict(set)
        for atom in db.execute("""SELECT id,parent_memory_id,content,session_id,persona_id,status,expires_at
                                  FROM memory_atoms"""):
            self.atoms[atom["id"]] = atom
            parent = atom["parent_memory_id"]
            body = clean(atom["content"])
            self.parents.add(parent)
            self.by_body[parent, body].append(atom)
            if atom["status"] != "active" or not active_until(atom["expires_at"], now):
                self.inactive.add(normalized(body))
            if atom["status"] == "forgotten" and body:
                self.forgotten[atom["session_id"], atom["persona_id"]].add(normalized(body))

    def evidence(self, row, nodes):
        doc_id, relation = row["doc"], row["relation_type"]
        require(row["status"] == "active", "inactive_edge")
        require(doc_id in self.documents, "inactive_or_unscoped_document")
        (scope, sid, persona, original), summary, meta = self.documents[doc_id]
        entry, edge = metadata(row["entry_meta"]), metadata(row["edge_meta"])
        require(entry is not None and edge is not None and row["entry_type"] == "edge" and
                row["entry_relation"] == relation and row["session_id"] == sid and row["persona_id"] == persona
                and entry.get("session_id", sid) == sid and entry.get("persona_id", persona) == persona
                and entry.get("source_memory_id", doc_id) == doc_id, "unverified_entry")
        window = entry.get("source_window") or {}
        require(isinstance(window, dict) and window.get("session_id", original) == original
                and entry.get("source_session_id", original) == original
                and entry.get("adapter_id", meta.get("adapter_id")) == meta.get("adapter_id"), "unverified_entry")
        require(all(m.get("status", "active") == "active" for m in (entry, edge)), "inactive_entry")
        require(all(nodes) and RELATIONS.get(relation) == tuple(n["node_type"] for n in nodes)
                and all(text(n["node_value"]) and positive_id(n["id"]) for n in nodes)
                and nodes[0]["id"] != nodes[1]["id"] and scores(row["weight"], row["confidence"]), "invalid_edge")
        expiry = [m.get("expires_at") for m in (meta, entry, edge)]
        body = nodes[1]["node_value"].strip()
        atom = None
        if relation != "co_occurs_with":
            if "atom_id" in entry:
                # Never downgrade a bad explicit pointer to a text/summary match.
                require(positive_id(entry["atom_id"]), "invalid_atom_pointer")
                atom = self.atoms.get(entry["atom_id"])
                require(atom is not None, "missing_atom")
            else:
                matches = self.by_body.get((doc_id, body), [])
                require(len(matches) <= 1, "ambiguous_atom")
                atom = matches[0] if matches else None
            require(edge.get("atom_content", body) == body, "mismatched_atom_body")
        if atom is not None:
            require(atom["parent_memory_id"] == doc_id and atom["session_id"] == sid and
                    atom["persona_id"] == persona and clean(atom["content"]) == body, "mismatched_atom")
            require(atom["status"] == "active", "inactive_atom")
            expiry.append(atom["expires_at"])
            route = "atom_id" if "atom_id" in entry else "atom_body"
            key = f"livingmemory/{self.source}/atom/{atom['id']}"
        else:
            canonical = meta.get("canonical_summary") or summary
            require("atom_id" not in entry and "atom_content" not in edge and "atom_type" not in entry
                    and edge.get("summary") == canonical and entry.get("canonical_summary", canonical) == canonical
                    and text(canonical) and canonical in summary, "unverified_summary")
            route = "co_occurrence"
            if relation != "co_occurs_with":
                # Only the older summary extractor can justify this fallback.
                # Deleted/expired atoms, consolidated documents and graph-only
                # claims must never gain a second life through their summary.
                facts = meta.get("key_facts", [])
                require(doc_id not in self.parents and not meta.get("consolidated_from") and body in summary
                        and isinstance(facts, list) and (body in facts or (not facts and body == canonical))
                        and normalized(body) not in self.inactive, "unverified_summary_fact")
                rendered = normalized(summary)
                require(not any(old in rendered for old in self.forgotten[sid, persona]), "forgotten_summary_fact")
                route = "summary_fact"
            body = summary
            key = f"livingmemory/{self.source}/summary/{doc_id}"
        require(all(active_until(v, self.now) for v in expiry), "expired_source")
        return scope, key, body, min((v for v in expiry if v is not None), default=None), route


def collect(db, source, memories, scopes, now):
    backup = Backup(db, source, now)
    stats = Counter()
    # Entries can repeat an edge_id across different source documents. Only the
    # entry for graph_edges.source_memory_id supplies evidence for this edge.
    rows = db.execute("""
        SELECT e.id, e.source_memory_id AS doc, e.source_node_id, e.target_node_id,
               e.status, e.relation_type, e.weight, e.confidence, e.metadata AS edge_meta,
               v.entry_type, v.session_id, v.persona_id, v.metadata AS entry_meta, v.relation_type AS entry_relation
        FROM graph_edges e LEFT JOIN graph_entries v
        ON v.edge_id=e.id AND v.source_memory_id=e.source_memory_id ORDER BY e.id
    """)
    for _, group in groupby(rows, key=lambda r: r["id"]):
        stats["scanned"] += 1
        row = next(group)
        nodes = [backup.nodes.get(row[k]) for k in ("source_node_id", "target_node_id")]
        try:
            require(next(group, None) is None, "ambiguous_entry")
            scope, key, body, expiry, route = backup.evidence(row, nodes)
            memory = memories.get(key)
            kind = "fact" if route in ("atom_id", "atom_body") else "summary"
            require(memory is not None and memory["kind"] == kind and memory["content"] == body
                    and positive_id(memory["revision"]), "missing_invalid_or_changed_target")
        except InvalidGraph as exc:
            stats["skipped_" + str(exc)] += 1
            continue
        stats[route] += 1
        bucket = scopes.setdefault(scope, {"source": source, "entities": {}, "records": {}})
        if key not in bucket["records"]:
            bucket["records"][key] = {"revision": memory["revision"], "sha256": digest(body),
                                      "expires_at": expiry, "edges": {}}
        record = bucket["records"][key]
        if expiry is not None:
            record["expires_at"] = min(expiry, record["expires_at"] or expiry)
        for node in nodes:
            if node["node_type"] != "fact":
                bucket["entities"][str(node["id"])] = [node["node_type"], node["node_value"]]
        # Several summary facts can collapse to the same entity -> summary.
        # Keep a real weight/confidence pair from the strongest original edge.
        target = nodes[1]["id"] if route == "co_occurrence" else None
        identity = (row["relation_type"], nodes[0]["id"], target)
        pair = (row["weight"], row["confidence"])
        edges = record["edges"]
        if identity in edges:
            stats["collapsed"] += 1
        edges[identity] = max(pair, edges.get(identity, pair))
    return stats


def build(root, namespace, memories, now):
    scopes, counts = {}, {}
    for source in SOURCES:
        with closing(connection(root / source / "livingmemory.db")) as db:
            counts[source] = collect(db, source, memories, scopes, now)
    for bucket in scopes.values():
        for record in bucket["records"].values():
            record["edges"] = [[*edge, *pair] for edge, pair in record["edges"].items()]
    return {"format": FORMAT, "namespace": namespace, "scopes": scopes}, counts


def node_id(db, namespace, key, kind, label, memory_id=None):
    db.execute("""INSERT INTO graph_nodes(namespace,node_key,kind,label,memory_id) VALUES (?,?,?,?,?)
                  ON CONFLICT(namespace,node_key) DO NOTHING""", (namespace, key, kind, label, memory_id))
    row = db.execute("SELECT id,kind,label,memory_id FROM graph_nodes WHERE namespace=? AND node_key=?",
                     (namespace, key)).fetchone()
    require(row and row[1:] == (kind, label, memory_id), "conflicting graph node")
    return row[0]


def merge(db, package, namespace, memories, now, apply, counts):
    require(package["format"] == FORMAT and package["namespace"] == namespace, "wrong package format or namespace")
    seen = set()
    for scope, bucket in package["scopes"].items():
        source = bucket["source"]
        require(source in SOURCES and re.fullmatch("[0-9a-f]{64}", scope))
        stats = counts.setdefault(source, Counter())
        entities, used = {}, set()
        for ident, (kind, label) in bucket["entities"].items():
            require(re.fullmatch("[1-9][0-9]*", ident) and kind in ("person", "topic") and text(label))
            key = f"livingmemory:{source}:{scope}:{kind}:{ident}"
            entities[int(ident)] = (kind, node_id(db, namespace, key, kind, label) if apply else int(ident))
        stats["entities"] += len(entities)
        for key, record in bucket["records"].items():
            match = re.fullmatch(rf"livingmemory/{source}/(atom|summary)/[1-9][0-9]*", key)
            require(match and key not in seen and record["edges"])
            seen.add(key)
            kind = "fact" if match[1] == "atom" else "summary"
            memory = memories.get(key)
            require(memory is not None and memory["kind"] == kind and positive_id(record["revision"])
                    and record["revision"] == memory["revision"] and record["sha256"] == digest(memory["content"])
                    and active_until(record["expires_at"], now), "stale, missing or expired evidence; regenerate package")
            mid = memory["id"]
            stats["evidence_records"] += 1
            memory_node = None
            unique = set()
            for relation, src, dst, weight, confidence in record["edges"]:
                require(relation in RELATIONS and positive_id(src) and src in entities and
                        entities[src][0] == RELATIONS[relation][0] and scores(weight, confidence)
                        and (relation, src, dst) not in unique)
                unique.add((relation, src, dst))
                used.add(src)
                if relation == "co_occurs_with":
                    require(kind == "summary" and positive_id(dst) and dst != src and dst in entities
                            and entities[dst][0] == "person")
                    target = entities[dst][1]
                    used.add(dst)
                else:
                    require(dst is None)
                    if apply and memory_node is None:
                        memory_node = node_id(db, namespace, f"m:{mid}", kind, "", mid)
                    target = memory_node
                stats[relation] += 1
                stats["edges"] += 1
                if apply:
                    stats["changed_edges"] += db.execute("""
                        INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,
                                                weight,confidence,expires_at)
                        VALUES (?,?,?,'livingmemory',?,?,?,?,?)
                        ON CONFLICT(source_id,target_id,relation,origin,memory_id) DO UPDATE SET
                            revision=excluded.revision, weight=excluded.weight, confidence=excluded.confidence,
                            expires_at=excluded.expires_at
                        WHERE revision<>excluded.revision OR weight<>excluded.weight OR confidence<>excluded.confidence
                           OR expires_at IS NOT excluded.expires_at
                    """, (entities[src][1], target, relation, mid, record["revision"],
                          weight, confidence, record["expires_at"])).rowcount
        require(used == set(entities), "package contains unreferenced entities")


def run(args):
    require(text(args.namespace), "invalid namespace")
    counts = {}
    if args.from_package:
        package = json.loads(args.from_package.read_text(encoding="utf-8"))
        require(package.pop("checksum") == digest(encode(package)), "package checksum mismatch")
    with closing(connection(args.db, args.apply)) as db, db:
        db.execute("BEGIN IMMEDIATE" if args.apply else "BEGIN")
        version = db.execute("PRAGMA user_version").fetchone()[0]
        require(version <= MAX_SCHEMA, f"unsupported Engram schema v{version}, latest supported is v{MAX_SCHEMA}")
        require(not args.apply or version >= MIN_SCHEMA,
                f"--apply requires an Engram {SUPPORTED_SCHEMA} database")
        memories = targets(db, args.namespace, time.time())
        if not args.from_package:
            package, counts = build(args.backup_root, args.namespace, memories, time.time())
        merge(db, package, args.namespace, memories, time.time(), args.apply, counts)
    if args.export_package:
        package["checksum"] = digest(encode(package))
        with open(args.export_package, "x", encoding="utf-8", opener=lambda p, f: os.open(p, f, 0o600)) as out:
            out.write(encode(package) + "\n")
    return {"mode": "apply" if args.apply else "dry-run", "schema": version, "sources": counts,
            "edges": sum(s["edges"] for s in counts.values()), "entities": sum(s["entities"] for s in counts.values())}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--db", type=Path, required=True, help="offline Engram database")
    parser.add_argument("--namespace", default="default")
    inputs = parser.add_mutually_exclusive_group(required=True)
    inputs.add_argument("--backup-root", type=Path, help="directory containing both LivingMemory backup folders")
    inputs.add_argument("--from-package", type=Path, help="verify and load a private exported JSON package")
    parser.add_argument("--export-package", type=Path, help="write verified edges to a new private JSON file")
    parser.add_argument("--apply", action="store_true",
                        help=f"merge into the stopped {SUPPORTED_SCHEMA} destination in one transaction")
    args = parser.parse_args(argv)
    if args.export_package and (args.from_package or args.apply):
        parser.error("--export-package requires a read-only --backup-root preview")
    try:
        print(json.dumps(run(args), sort_keys=True, indent=2))
    except InvalidGraph as exc:
        parser.exit(1, f"Import rejected: {exc}\n")
    except (OSError, sqlite3.Error, ValueError, TypeError, KeyError, AttributeError, OverflowError) as exc:
        # Never echo malformed metadata, private keys, labels or memory contents.
        parser.exit(1, f"Import failed ({type(exc).__name__}); check paths, schema and package.\n")


if __name__ == "__main__":
    main()
