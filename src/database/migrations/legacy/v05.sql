-- Foreign-key enforcement is suspended by the migration transaction's caller
-- while replacing the parent table. Child rows retain their original IDs.
CREATE TABLE memories_v5 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('fact', 'summary', 'message')),
    content TEXT NOT NULL, normalized TEXT NOT NULL, terms TEXT NOT NULL,
    importance REAL NOT NULL CHECK(importance BETWEEN 0 AND 1),
    reinforcement INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    last_seen_at INTEGER NOT NULL DEFAULT (unixepoch()),
    when_to_read TEXT, context_terms TEXT NOT NULL DEFAULT '',
    logical_key TEXT,
    revision INTEGER NOT NULL DEFAULT 1 CHECK(revision >= 1)
);
ALTER TABLE memory_versions ADD COLUMN revision INTEGER;
WITH numbered AS MATERIALIZED (
    SELECT id, row_number() OVER (PARTITION BY memory_id ORDER BY id) AS revision FROM memory_versions
)
UPDATE memory_versions SET revision = (SELECT revision FROM numbered WHERE numbered.id = memory_versions.id);
INSERT INTO memories_v5(id, namespace, kind, content, normalized, terms, importance, reinforcement,
    created_at, last_seen_at, when_to_read, context_terms, revision)
SELECT id, namespace, kind, content, normalized, terms, importance, reinforcement,
    created_at, last_seen_at, when_to_read, context_terms,
    1 + (SELECT count(*) FROM memory_versions WHERE memory_id = m.id) FROM memories AS m;
-- Preserve the allocator even if the highest allocated IDs have been deleted.
UPDATE sqlite_sequence SET seq = max(seq, coalesce((SELECT seq FROM sqlite_sequence WHERE name='memories'), 0))
WHERE name='memories_v5';
DROP TABLE memories;
ALTER TABLE memories_v5 RENAME TO memories;
CREATE INDEX memories_namespace_id ON memories(namespace, id DESC);
CREATE UNIQUE INDEX memories_legacy_content ON memories(namespace, kind, normalized) WHERE logical_key IS NULL;
CREATE UNIQUE INDEX memories_named ON memories(namespace, logical_key) WHERE logical_key IS NOT NULL;
-- Avoid reusing a named memory's revision after deletion and recreation,
-- without retaining its key or any other identifying data.
CREATE TABLE deleted_key_revision (highest INTEGER NOT NULL);
INSERT INTO deleted_key_revision VALUES (0);
CREATE TRIGGER named_memory_deleted AFTER DELETE ON memories WHEN old.logical_key IS NOT NULL BEGIN
    UPDATE deleted_key_revision SET highest = max(highest, old.revision);
END;
CREATE TRIGGER memories_insert AFTER INSERT ON memories BEGIN
    INSERT INTO memory_fts(rowid, terms, context_terms) VALUES (new.id, new.terms, new.context_terms);
END;
CREATE TRIGGER memories_delete AFTER DELETE ON memories BEGIN
    DELETE FROM memory_fts WHERE rowid = old.id;
END;
CREATE TRIGGER memories_reindex AFTER UPDATE OF terms, context_terms ON memories
WHEN old.terms IS NOT new.terms OR old.context_terms IS NOT new.context_terms BEGIN
    UPDATE memory_fts SET terms = new.terms, context_terms = new.context_terms WHERE rowid = new.id;
END;
CREATE TRIGGER memories_version AFTER UPDATE OF revision ON memories WHEN old.revision <> new.revision BEGIN
    INSERT INTO memory_versions(memory_id, content, kind, importance, when_to_read, revision)
    VALUES (old.id, old.content, old.kind, old.importance, old.when_to_read, old.revision);
END;
PRAGMA user_version = 5;
