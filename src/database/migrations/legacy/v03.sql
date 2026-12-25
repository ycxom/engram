ALTER TABLE memories ADD COLUMN when_to_read TEXT;
ALTER TABLE memories ADD COLUMN context_terms TEXT NOT NULL DEFAULT '';

DROP TRIGGER memories_insert;
DROP TRIGGER memories_delete;
DROP TABLE memory_fts;
CREATE VIRTUAL TABLE memory_fts USING fts5(terms, context_terms);
INSERT INTO memory_fts(rowid, terms, context_terms)
SELECT id, terms, context_terms FROM memories;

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

CREATE TABLE memory_versions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    content TEXT NOT NULL,
    kind TEXT NOT NULL,
    importance REAL NOT NULL,
    when_to_read TEXT,
    recorded_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX memory_versions_page ON memory_versions(memory_id, id DESC);
CREATE TRIGGER memories_version AFTER UPDATE OF content, kind, importance, when_to_read ON memories
WHEN old.content IS NOT new.content OR old.kind IS NOT new.kind OR
     old.importance IS NOT new.importance OR old.when_to_read IS NOT new.when_to_read BEGIN
    INSERT INTO memory_versions(memory_id, content, kind, importance, when_to_read)
    VALUES (old.id, old.content, old.kind, old.importance, old.when_to_read);
END;

CREATE TABLE memory_relations (
    from_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    to_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    weight REAL NOT NULL DEFAULT 0 CHECK(weight >= 0),
    manual INTEGER NOT NULL DEFAULT 0 CHECK(manual IN (0, 1)),
    PRIMARY KEY(from_id, to_id),
    CHECK(from_id <> to_id)
);
CREATE INDEX memory_relations_target ON memory_relations(to_id);
CREATE TABLE memory_reads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    session_id TEXT NOT NULL,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    read_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX memory_reads_session ON memory_reads(namespace, session_id, id DESC);
CREATE INDEX memory_reads_expiry ON memory_reads(read_at);
CREATE INDEX memory_reads_memory ON memory_reads(memory_id);

PRAGMA user_version = 3;
