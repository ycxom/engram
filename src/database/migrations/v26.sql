-- Existing evidence keeps its weight and identity. Only new writes enqueue work.
ALTER TABLE graph_edges ADD COLUMN method TEXT NOT NULL DEFAULT 'legacy'
    CHECK(method IN ('legacy','explicit','heuristic','semantic','topic','cooccurrence','actor'));
ALTER TABLE graph_edges ADD COLUMN suppressed_weight REAL DEFAULT NULL
    CHECK(suppressed_weight IS NULL OR
          (origin='auto' AND weight=0 AND suppressed_weight>0
           AND relation IN ('mentioned_in','co_occurs_with')));
ALTER TABLE person_tokens ADD COLUMN confirmed INTEGER NOT NULL DEFAULT 0 CHECK(confirmed IN (0,1));

-- A change to importance or recall metadata alone must not prune the last
-- reviewed mention and its token. Only text-local names can carry forward.
-- Author, import and vector evidence still expire on every revision change.
DROP TRIGGER graph_memory_change;
CREATE TRIGGER graph_memory_change AFTER UPDATE OF revision ON memories
WHEN old.revision <> new.revision BEGIN
    DELETE FROM graph_edges WHERE memory_id = new.id AND NOT (
        old.content = new.content AND old.namespace = new.namespace AND revision = old.revision
        AND origin = 'auto' AND relation IN ('mentioned_in','co_occurs_with')
        AND EXISTS (SELECT 1 FROM graph_nodes WHERE id = graph_edges.source_id
                    AND node_key GLOB 'auto:person:*')
    );
    UPDATE graph_edges SET revision = new.revision WHERE memory_id = new.id;
    DELETE FROM graph_edges WHERE target_id = (SELECT id FROM graph_nodes WHERE memory_id = new.id)
        AND memory_id <> new.id;
    UPDATE graph_nodes SET kind = new.kind WHERE memory_id = new.id;
END;

CREATE TABLE graph_entity_queue (
    memory_id INTEGER PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_at INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX graph_entity_queue_due ON graph_entity_queue(next_at, memory_id);

PRAGMA user_version = 26;
