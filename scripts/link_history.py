"""Preview, apply or roll back scoped links for imported LivingMemory records."""

import argparse
from collections import Counter, defaultdict
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3


MIN_SCHEMA, MAX_SCHEMA = 9, 30
SESSION = re.compile(r"([^:\x00]+):(GroupMessage|FriendMessage):([0-9]+)\Z")
RECORD = re.compile(r"livingmemory/([^/]+)/(summary|atom)/([0-9]+)(?:/([0-9]+))?\Z")


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def connection(path, mode):
    db = sqlite3.connect(path.resolve().as_uri() + "?mode=" + mode, uri=True)
    db.execute("PRAGMA foreign_keys=ON")
    db.execute("PRAGMA temp_store=MEMORY")
    return db


def check_target(db, *, writing):
    version = db.execute("PRAGMA user_version").fetchone()[0]
    if version > MAX_SCHEMA or (writing and version < MIN_SCHEMA):
        raise ValueError(f"unsupported Engram schema v{version}, writes require v{MIN_SCHEMA}–v{MAX_SCHEMA}")


def object_json(raw):
    try:
        value = json.loads(raw or "{}")
    except (ValueError, TypeError):
        return {}
    return value if isinstance(value, dict) else {}


def qq_id(value):
    return isinstance(value, str) and value.isascii() and value.isdecimal()


def read_bindings(path):
    if path is None:
        return {}
    bindings = {}
    for row in json.loads(path.read_text(encoding="utf-8")):
        coordinates = tuple(row[k] for k in ("source", "adapter", "persona"))
        if coordinates in bindings or not qq_id(row["tyxo_bot"]) or any(
            not isinstance(v, str) or not v.strip() or len(v) > 128 or any(ord(ch) < 32 for ch in v)
            for v in (*coordinates, row["tyxo_persona"], row["evidence"])
        ):
            raise ValueError("invalid or duplicate binding")
        bindings[coordinates] = row
    return bindings


class Backup:
    def __init__(self, path):
        with closing(connection(path / "conversations.db", "ro")) as db:
            self.sessions = dict(db.execute("SELECT session_id, platform FROM sessions"))
            self.users = defaultdict(set)
            for sid, platform, group, sender in db.execute(
                "SELECT DISTINCT session_id,platform,group_id,sender_id FROM messages WHERE role='user'"
            ):
                match = SESSION.fullmatch(sid or "")
                if not match or platform != "aiocqhttp" or not qq_id(sender):
                    continue
                _, kind, room = match.groups()
                if (kind == "GroupMessage" and group in (sid, room)) or (
                    kind == "FriendMessage" and group in (None, "") and sender == room
                ):
                    self.users[sid].add(sender)
        with closing(connection(path / "livingmemory.db", "ro")) as db:
            self.summaries = {i: (text, object_json(meta)) for i, text, meta in db.execute(
                "SELECT id,text,metadata FROM documents"
            )}
            self.atoms = {i: (text, parent, sid, persona, status) for i, text, parent, sid, persona, status in db.execute(
                "SELECT id,content,parent_memory_id,session_id,persona_id,status FROM memory_atoms"
            )}

    def identity(self, meta):
        sid = meta.get("session_id")
        persona = meta.get("persona_id")
        match = SESSION.fullmatch(sid) if isinstance(sid, str) else None
        if not match or not isinstance(persona, str) or not persona.strip():
            return "missing_session_or_persona", None
        adapter, kind, room = match.groups()
        if self.sessions.get(sid) != "aiocqhttp":
            return "unsupported_or_unknown_platform", None
        if (meta.get("status") not in (None, "active", "archived") or
            meta.get("visibility") not in (None, "public") or meta.get("disclosed") is False):
            return "restricted_visibility", None
        window = meta.get("source_window")
        if (meta.get("consolidated_from") or meta.get("source_windows") or
            not isinstance(window, dict) or window.get("session_id") != sid or
            meta.get("source_session_id", sid) != sid or meta.get("adapter_id", adapter) != adapter):
            return "uncertain_source_window", None
        participants = meta.get("participant_identities")
        if not isinstance(participants, list) or not participants:
            return "missing_participant_identity", None
        senders = set()
        for p in participants:
            if not isinstance(p, dict):
                return "unverified_participant", None
            if p.get("is_bot") is True:
                continue
            sender = p.get("sender_id")
            if (p.get("is_bot") is not False or p.get("platform") != "aiocqhttp" or
                not qq_id(sender) or p.get("identity_key") != f"aiocqhttp:{sender}" or
                sender not in self.users[sid]):
                return "unverified_participant", None
            senders.add(sender)
        if not senders or (kind == "FriendMessage" and senders != {room}):
            return "unverified_participant", None
        conversation = ("group:" if kind == "GroupMessage" else "private:") + room
        return None, (adapter, persona, sid, conversation, sorted(senders))

    def original(self, kind, ident):
        if kind == "summary":
            row = self.summaries.get(ident)
            if row is None:
                return None, "missing_original_record", None
            text, meta = row
            reason, identity = self.identity(meta)
            return text, reason, identity
        row = self.atoms.get(ident)
        if row is None:
            return None, "missing_original_record", None
        text, parent, sid, persona, status = row
        if status != "active":
            return text, "inactive_atom", None
        origin = self.summaries.get(parent)
        if origin is None or origin[1].get("session_id") != sid or origin[1].get("persona_id") != persona:
            return text, "unverified_atom_parent", None
        reason, identity = self.identity(origin[1])
        if identity and len(identity[-1]) != 1:
            return text, "ambiguous_atom_speaker", None
        return text, reason, identity


def content_matches(original, copied, offset):
    if not isinstance(original, str):
        return False
    original = original.replace("\x00", "").strip()
    offset = int(offset or 0)
    if not offset and copied == original:
        return True
    return copied == original[offset:offset + 5000].strip()


def preview(args):
    bindings = read_bindings(args.bindings)
    backups = {}
    records = []
    counts = defaultdict(Counter)
    cohorts = Counter()
    candidates_by_kind = defaultdict(Counter)
    with closing(connection(args.db, "ro")) as db:
        check_target(db, writing=False)
        for ident, key, content, revision, kind in db.execute(
            "SELECT id,logical_key,content,revision,kind FROM memories WHERE namespace=? ORDER BY logical_key",
            (args.namespace,),
        ):
            parts = key.split("/", 2)
            source = parts[1] if len(parts) == 3 and parts[0] == "livingmemory" else "(其他)"
            stats = counts[source]
            stats["total"] += 1
            match = RECORD.fullmatch(key)
            if match is None:
                stats["no_record_level_persona_or_speaker" if source != "(其他)" else "not_imported"] += 1
                continue
            source, record_type, original_id, offset = match.groups()
            if source in (".", "..") or "\\" in source or kind != {"summary": "summary", "atom": "fact"}[record_type]:
                stats["invalid_import_key"] += 1
                continue
            if source not in backups:
                folder = args.backup_root / source
                backups[source] = Backup(folder) if all((folder / name).is_file() for name in (
                    "conversations.db", "livingmemory.db"
                )) else None
            backup = backups[source]
            if backup is None:
                stats["missing_source_backup"] += 1
                continue
            original, reason, identity = backup.original(record_type, int(original_id))
            if reason is not None:
                stats[reason] += 1
                continue
            if not content_matches(original, content, offset):
                stats["import_content_mismatch"] += 1
                continue
            adapter, persona, session, conversation, senders = identity
            cohorts[(source, adapter, persona)] += 1
            candidates_by_kind[source][f"{conversation.split(':', 1)[0]}_{record_type}"] += 1
            binding = bindings.get((source, adapter, persona))
            if binding is None:
                stats["awaiting_verified_target_binding"] += 1
                continue
            scopes = [encode([args.namespace, f"tyxo:qq:{binding['tyxo_bot']}", conversation,
                              binding["tyxo_persona"], sender]) for sender in senders]
            records.append({"key": key, "id": ident, "revision": revision, "content_sha256": digest(content),
                            "source_session": session, "source_persona": persona, "scope_keys": scopes})
            stats["linked_records"] += 1
    payload = {"namespace": args.namespace, "bindings": list(bindings.values()), "records": records}
    migration_id = digest(encode(payload))
    if args.plan:
        with open(args.plan, "x", encoding="utf-8", opener=lambda path, flags: os.open(path, flags, 0o600)) as file:
            file.write(encode({**payload, "migration_id": migration_id}) + "\n")
    print(json.dumps({"migration_id": migration_id, "counts": counts, "candidates_by_kind": candidates_by_kind,
                      "cohorts": [dict(source=s, adapter=a, persona=p, records=n)
                                  for (s, a, p), n in sorted(cohorts.items())],
                      "scope_links": sum(len(r["scope_keys"]) for r in records)}, ensure_ascii=False, indent=2))


def apply(args):
    plan = json.loads(args.plan.read_text(encoding="utf-8"))
    migration_id = plan.pop("migration_id")
    if migration_id != digest(encode(plan)):
        raise ValueError("plan checksum mismatch")
    with closing(connection(args.db, "rw")) as db, db:
        db.execute("BEGIN IMMEDIATE")
        check_target(db, writing=True)
        for row in plan["records"]:
            current = db.execute("SELECT id,revision,content FROM memories WHERE namespace=? AND logical_key=?",
                                 (plan["namespace"], row["key"])).fetchone()
            if (current is None or current[:2] != (row["id"], row["revision"]) or
                digest(current[2]) != row["content_sha256"]):
                raise ValueError(f"record changed after preview: {row['key']}")
            db.executemany("""INSERT INTO history_scope_links VALUES (?, ?, ?, ?)
                               ON CONFLICT (migration_id, memory_id, scope_key) DO NOTHING""",
                           ((migration_id, row["id"], row["revision"], scope) for scope in row["scope_keys"]))
    print(json.dumps({"migration_id": migration_id, "records": len(plan["records"])}))


def rollback(args):
    with closing(connection(args.db, "rw")) as db, db:
        db.execute("BEGIN IMMEDIATE")
        check_target(db, writing=True)
        count = db.execute("DELETE FROM history_scope_links WHERE migration_id=?", (args.migration_id,)).rowcount
    print(json.dumps({"migration_id": args.migration_id, "removed_links": count}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    scan = commands.add_parser("preview")
    scan.add_argument("--backup-root", type=Path, required=True)
    scan.add_argument("--namespace", default="default")
    scan.add_argument("--bindings", type=Path)
    scan.add_argument("--plan", type=Path)
    commands.add_parser("apply").add_argument("--plan", type=Path, required=True)
    commands.add_parser("rollback").add_argument("--migration-id", required=True)
    for command in commands.choices.values():
        command.add_argument("--db", type=Path, required=True)
    args = parser.parse_args()
    {"preview": preview, "apply": apply, "rollback": rollback}[args.command](args)


if __name__ == "__main__":
    main()
