-- The memory row remains the sole source of truth for memory content.
CREATE TABLE graph_nodes (
    id INTEGER PRIMARY KEY,
    namespace TEXT NOT NULL,
    kind TEXT NOT NULL,
    node_key TEXT NOT NULL,
    label TEXT NOT NULL,
    memory_id INTEGER UNIQUE REFERENCES memories(id) ON DELETE CASCADE,
    UNIQUE(namespace, node_key),
    CHECK ((memory_id IS NULL AND kind IN ('person', 'topic') AND label <> '') OR
           (memory_id IS NOT NULL AND kind IN ('fact', 'summary', 'message')
            AND node_key = 'm:' || memory_id AND label = ''))
) STRICT;
CREATE INDEX graph_entities ON graph_nodes(namespace, label COLLATE NOCASE) WHERE memory_id IS NULL;
CREATE TABLE graph_edges (
    id INTEGER PRIMARY KEY,
    source_id INTEGER NOT NULL REFERENCES graph_nodes(id) ON DELETE CASCADE,
    target_id INTEGER NOT NULL REFERENCES graph_nodes(id) ON DELETE CASCADE,
    relation TEXT NOT NULL CHECK(relation IN ('mentioned_in', 'describes', 'co_occurs_with', 'similar')),
    origin TEXT NOT NULL CHECK(origin IN ('livingmemory', 'auto', 'vector')),
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    weight REAL NOT NULL CHECK(weight >= 0),
    confidence REAL NOT NULL CHECK(confidence BETWEEN 0 AND 1),
    expires_at REAL,
    CHECK(source_id <> target_id AND (origin = 'vector') = (relation = 'similar')),
    UNIQUE(source_id, target_id, relation, origin, memory_id)
) STRICT;
CREATE INDEX graph_edges_target ON graph_edges(target_id);
CREATE INDEX graph_edges_memory ON graph_edges(memory_id);

INSERT INTO graph_nodes(namespace, kind, node_key, label, memory_id)
SELECT namespace, kind, 'm:' || id, '', id FROM memories;
CREATE TRIGGER graph_memory_insert AFTER INSERT ON memories BEGIN
    INSERT INTO graph_nodes(namespace, kind, node_key, label, memory_id)
    VALUES (new.namespace, new.kind, 'm:' || new.id, '', new.id);
END;
CREATE TRIGGER graph_check_edge BEFORE INSERT ON graph_edges BEGIN
    SELECT RAISE(ABORT, 'invalid graph evidence or endpoints') WHERE NOT EXISTS (
        SELECT 1 FROM memories m, graph_nodes a, graph_nodes b
        WHERE m.id = new.memory_id AND m.revision = new.revision
          AND a.id = new.source_id AND a.namespace = m.namespace
          AND b.id = new.target_id AND b.namespace = m.namespace
          AND ((new.relation = 'mentioned_in' AND a.kind = 'person' AND b.memory_id = m.id)
            OR (new.relation = 'describes' AND a.kind = 'topic' AND b.memory_id = m.id)
            OR (new.relation = 'co_occurs_with' AND a.kind = 'person' AND b.kind = 'person')
            OR (new.relation = 'similar' AND a.memory_id = m.id AND b.memory_id IS NOT NULL))
    );
END;
CREATE TRIGGER graph_memory_change AFTER UPDATE OF revision ON memories
WHEN old.revision <> new.revision BEGIN
    DELETE FROM graph_edges WHERE memory_id = new.id;
    DELETE FROM graph_edges WHERE target_id = (SELECT id FROM graph_nodes WHERE memory_id = new.id);
    UPDATE graph_nodes SET kind = new.kind WHERE memory_id = new.id;
END;
CREATE TRIGGER graph_vector_delete AFTER DELETE ON memory_vectors BEGIN
    DELETE FROM graph_edges WHERE origin = 'vector' AND
      (memory_id = old.memory_id OR target_id = (SELECT id FROM graph_nodes WHERE memory_id = old.memory_id));
END;
-- Deleting the last piece of evidence must not leave a searchable name behind.
CREATE TRIGGER graph_prune_entity AFTER DELETE ON graph_edges BEGIN
    DELETE FROM graph_nodes WHERE id IN (old.source_id, old.target_id) AND memory_id IS NULL
      AND NOT EXISTS (SELECT 1 FROM graph_edges WHERE source_id = graph_nodes.id)
      AND NOT EXISTS (SELECT 1 FROM graph_edges WHERE target_id = graph_nodes.id);
END;
PRAGMA user_version = 10;
