"""Build one offline collection of verified OneBot group summaries and facts."""

import argparse
from collections import Counter, defaultdict
from contextlib import closing
import json
import os
from pathlib import Path
import re
import sqlite3
import time

from import_graph import (SOURCES, InvalidGraph, active_until, clean, connection, digest, encode,
                          metadata, number, positive_id, text)


FORMAT = "engram-bot-groups-1"
MIN_SCHEMA, MAX_SCHEMA = 27, 29
COLLECTION = re.compile(r"[A-Za-z0-9_-][A-Za-z0-9_.-]{0,127}")
ACCOUNT = re.compile(r"[1-9][0-9]*")
GROUP = re.compile(r"([^:\x00]+):GroupMessage:([1-9][0-9]*)")
RECORD = re.compile(r"livingmemory/([^/]+)/(summary|atom)/([1-9][0-9]*)")
PLATFORM = "aiocqhttp"


class HistoryError(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise HistoryError(message)


def account(value):
    return isinstance(value, str) and ACCOUNT.fullmatch(value) is not None


def owners(folder):
    """Only an unambiguous assistant identity in this exact group is evidence."""
    senders = defaultdict(set)
    conflicts = set()
    with closing(connection(folder / "conversations.db")) as db:
        sessions = set()
        for sid, platform in db.execute("SELECT session_id, platform FROM sessions"):
            if isinstance(sid, str) and GROUP.fullmatch(sid):
                if platform != PLATFORM or sid in sessions:
                    conflicts.add(sid)
                sessions.add(sid)
        for sid, platform, room, sender, raw in db.execute("""
            SELECT DISTINCT session_id, platform, group_id, sender_id, metadata
            FROM messages WHERE role='assistant'
        """):
            if sid not in sessions:
                continue
            adapter, group = GROUP.fullmatch(sid).groups()
            meta = metadata(raw)
            if room not in (sid, group) or meta is None or meta.get("is_bot_message", True) is not True:
                conflicts.add(sid)
            elif platform == PLATFORM:
                if account(sender):
                    senders[sid].add(sender)
                else:
                    conflicts.add(sid)
            # LivingMemory also wrote synthetic assistant rows under the adapter
            # instance name. Those rows cannot establish a OneBot identity.
            elif platform != adapter or meta.get("is_bot_message") is not True:
                conflicts.add(sid)
    return {sid: next(iter(ids)) for sid, ids in senders.items() if sid not in conflicts and len(ids) == 1}


def select_bot(sessions, variable):
    identities = [set(mapping.values()) for mapping in sessions.values()]
    if variable:
        bot = os.environ.get(variable)
        require(account(bot) and any(bot in ids for ids in identities), "unverified bot in environment")
        return bot
    common = set.intersection(*identities)
    require(len(common) == 1, "no unique common group bot; specify a verified identity via --bot-env")
    return common.pop()


def visible(meta, now):
    return (meta is not None and meta.get("status") in (None, "active", "archived")
            and meta.get("visibility") in (None, "public") and meta.get("disclosed", True) is True
            and active_until(meta.get("expires_at"), now))


def earliest(*times):
    return min((float(t) for t in times if t is not None), default=None)


def consistent_windows(meta, sid):
    window = meta.get("source_window", {})
    windows = meta.get("source_windows", [])
    return (not meta.get("consolidated_from") and meta.get("source_session_id", sid) == sid and
            isinstance(window, dict) and window.get("session_id", sid) == sid and isinstance(windows, list) and
            all(isinstance(w, dict) and w.get("session_id") == sid for w in windows))


def document_reason(meta, sessions, bot, now):
    if not visible(meta, now):
        return "restricted_document"
    window = meta.get("source_window")
    if not isinstance(window, dict):
        return "uncertain_window"
    sid = window.get("session_id")
    match = GROUP.fullmatch(sid) if isinstance(sid, str) else None
    if not match:
        return "not_group"
    if (meta.get("session_id") not in (sid, "livingmemory:global") or not consistent_windows(meta, sid)
            or meta.get("adapter_id", match[1]) != match[1]):
        return "uncertain_window"
    if sid not in sessions:
        return "unverified_group"
    if sessions[sid] != bot:
        return "different_bot"
    participants = meta.get("participant_identities", [])
    if not isinstance(participants, list):
        return "conflicting_identity"
    for person in participants:
        if not isinstance(person, dict):
            return "conflicting_identity"
        if (person.get("is_bot") is not False or person.get("sender_id") == bot or
                person.get("identity_key") == f"{PLATFORM}:{bot}"):
            if (person.get("is_bot") is not True or person.get("platform") != PLATFORM or
                    person.get("sender_id") != bot or person.get("identity_key") != f"{PLATFORM}:{bot}"):
                return "conflicting_identity"
    return None


def originals(folder, sessions, bot, now):
    records = {}
    parents = {}
    with closing(connection(folder / "livingmemory.db")) as db:
        for ident, body, raw in db.execute("SELECT id, text, metadata FROM documents"):
            meta = metadata(raw)
            reason = document_reason(meta, sessions, bot, now)
            proof = digest(encode([ident, body, raw]))
            parents[ident] = (meta, reason, proof)
            records["summary", ident] = (body, reason, proof, None if reason else earliest(meta.get("expires_at")))
        for atom in db.execute("""SELECT id, content, parent_memory_id, session_id, persona_id,
                                  status, expires_at, metadata FROM memory_atoms"""):
            ident, body, parent, sid, persona, status, expiry, raw = atom
            doc, reason, proof = parents.get(parent, (None, "missing_parent", None))
            meta = metadata(raw)
            if status != "active" or not active_until(expiry, now) or not visible(meta, now):
                reason = "inactive_atom"
            elif not reason:
                source_sid = doc["source_window"]["session_id"]
                adapter = source_sid.split(":", 1)[0]
                if (doc.get("session_id") != sid or doc.get("persona_id") != persona or
                        meta.get("session_id", sid) != sid or meta.get("adapter_id", adapter) != adapter or
                        meta.get("status", "active") != "active" or not consistent_windows(meta, source_sid)):
                    reason = "conflicting_parent"
            until = None if reason else earliest(doc.get("expires_at"), expiry, meta.get("expires_at"))
            records["atom", ident] = (body, reason, digest(encode([proof, list(atom)])), until)
    return records


def scan(db, args):
    now = time.time()
    sessions = {source: owners(args.backup_root / source) for source in SOURCES}
    bot = select_bot(sessions, args.bot_env)
    rows = []
    counts = {}
    for source in SOURCES:
        source_rows = originals(args.backup_root / source, sessions[source], bot, now)
        stats = counts[source] = Counter(total=0, summary=0, fact=0, skipped=0)
        for ident, key, kind, revision, body, valid in db.execute("""
            SELECT id, logical_key, kind, revision, content,
                   (valid_from IS NULL OR date(valid_from) <= day)
               AND (valid_until IS NULL OR day < date(valid_until))
               AND (superseded_at IS NULL OR day < date(superseded_at))
            FROM memories, (SELECT date(?, 'unixepoch') AS day)
            WHERE namespace=? AND logical_key GLOB ? ORDER BY id
        """, (now, args.namespace, f"livingmemory/{source}/*")):
            stats["total"] += 1
            match = RECORD.fullmatch(key)
            if not match:
                reason = "unsupported_record"
            elif not valid:
                reason = "inactive_target"
            elif (kind != {"atom": "fact", "summary": "summary"}[match[2]] or not positive_id(ident)
                  or not positive_id(revision) or not text(body)):
                reason = "invalid_target"
            else:
                original, reason, proof, until = source_rows.get((match[2], int(match[3])),
                                                                 (None, "missing_record", None, None))
                if not reason and (not isinstance(original, str) or clean(original) != body):
                    reason = "changed_content"
            if reason:
                stats[reason] += 1
                stats["skipped"] += 1
            else:
                stats[kind] += 1
                rows.append(dict(id=ident, revision=revision, key=key, kind=kind, expires_at=until,
                                 content_sha256=digest(body), source_sha256=proof))
    return dict(format=FORMAT, collection=args.collection, namespace=args.namespace,
                bot_sha256=digest(bot), records=rows), counts


def links(db, collection):
    return {ident: (revision, expiry) for ident, revision, expiry in db.execute(
        "SELECT memory_id, memory_revision, expires_at FROM history_collections WHERE collection=?", (collection,))}


def preview(args):
    with closing(connection(args.db)) as db:
        version = db.execute("PRAGMA user_version").fetchone()[0]
        require(version <= MAX_SCHEMA, f"unsupported Engram schema v{version}, latest supported is v{MAX_SCHEMA}")
        if args.plan and version >= MIN_SCHEMA:
            require(not links(db, args.collection), "use a new, empty collection")
        plan, counts = scan(db, args)
    checksum = digest(encode(plan))
    if args.plan:
        require(plan["records"], "no verified records")
        with open(args.plan, "x", encoding="utf-8", opener=lambda p, flags: os.open(p, flags, 0o600)) as file:
            file.write(encode(dict(plan, checksum=checksum)) + "\n")
    return dict(counts=counts, records=len(plan["records"]), checksum=checksum)


def change(args):
    plan = json.loads(args.plan.read_text(encoding="utf-8"))
    checksum = plan.pop("checksum")
    require(checksum == digest(encode(plan)) and plan["format"] == FORMAT and
            plan["collection"] == args.collection and plan["namespace"] == args.namespace, "plan mismatch")
    expected = {r["id"]: (r["revision"], r["expires_at"]) for r in plan["records"]}
    require(expected and len(expected) == len(plan["records"]) and
            all(positive_id(k) and positive_id(v) and (expiry is None or number(expiry))
                for k, (v, expiry) in expected.items()), "invalid records")
    records = ((args.collection, k, rev, expiry) for k, (rev, expiry) in expected.items())
    with closing(connection(args.db, apply=True)) as db, db:
        db.execute("BEGIN IMMEDIATE")
        require(MIN_SCHEMA <= db.execute("PRAGMA user_version").fetchone()[0] <= MAX_SCHEMA,
                f"expected a migrated v{MIN_SCHEMA}–v{MAX_SCHEMA} database")
        if args.command == "apply":
            existing = links(db, args.collection)
            require(not existing or existing == expected, "collection differs from this plan")
            current, _ = scan(db, args)
            require(digest(encode(current)) == checksum, "source or destination changed; repeat preview")
            changed = 0 if existing else db.executemany("""
                INSERT INTO history_collections(collection, memory_id, memory_revision, expires_at)
                VALUES (?, ?, ?, ?)
            """, records).rowcount
        else:
            # Revocation targets the attested tuple, even after an edit or a cascading delete.
            changed = db.executemany("""
                DELETE FROM history_collections WHERE collection=? AND memory_id=?
                    AND memory_revision=? AND expires_at IS ?
            """, records).rowcount
        return dict(checksum=checksum, changed=changed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("preview", "apply", "revert"):
        command = commands.add_parser(name)
        command.add_argument("--db", type=Path, required=True)
        command.add_argument("--collection", required=True)
        command.add_argument("--namespace", default="default")
        command.add_argument("--plan", type=Path, required=name != "preview")
        if name != "revert":
            command.add_argument("--backup-root", type=Path, required=True)
            command.add_argument("--bot-env", help="Environment variable containing a verified OneBot account")
    args = parser.parse_args()
    try:
        require(COLLECTION.fullmatch(args.collection) and text(args.namespace), "invalid collection or namespace")
        result = preview(args) if args.command == "preview" else change(args)
    except (HistoryError, InvalidGraph) as exc:
        parser.error(str(exc))
    except FileExistsError:
        parser.error("use a new plan file")
    except (ValueError, TypeError, KeyError, AttributeError, OSError, sqlite3.Error):
        # Raw input and database errors can contain names, session IDs or message content.
        parser.error("check files, plan and database schema")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
