CREATE TABLE memories (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('fact', 'summary', 'message')),
    content TEXT NOT NULL,
    normalized TEXT NOT NULL,
    terms TEXT NOT NULL,
    importance REAL NOT NULL CHECK(importance BETWEEN 0 AND 1),
    reinforcement INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    last_seen_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE(namespace, kind, normalized)
);
CREATE INDEX memories_namespace_id ON memories(namespace, id DESC);
CREATE VIRTUAL TABLE memory_fts USING fts5(terms);
CREATE TRIGGER memories_insert AFTER INSERT ON memories BEGIN
    INSERT INTO memory_fts(rowid, terms) VALUES (new.id, new.terms);
END;
CREATE TRIGGER memories_delete AFTER DELETE ON memories BEGIN
    DELETE FROM memory_fts WHERE rowid = old.id;
END;
PRAGMA user_version = 1;
