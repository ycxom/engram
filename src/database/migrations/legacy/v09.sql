CREATE TABLE history_scope_links (
    migration_id TEXT NOT NULL,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    memory_revision INTEGER NOT NULL,
    scope_key TEXT NOT NULL,
    PRIMARY KEY (migration_id, memory_id, scope_key)
) STRICT;
CREATE INDEX history_scope_lookup ON history_scope_links(scope_key, memory_id, memory_revision);
PRAGMA user_version = 9;
