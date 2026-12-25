-- Engram v14 baseline for empty databases. Keep DDL identical to the legacy migration result.

-- Tables

CREATE TABLE astrbot_batches (
    namespace TEXT NOT NULL, batch_id TEXT NOT NULL,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    PRIMARY KEY(namespace, batch_id)
);

CREATE VIRTUAL TABLE memory_fts USING fts5(terms, context_terms);

CREATE TABLE memory_versions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    content TEXT NOT NULL,
    kind TEXT NOT NULL,
    importance REAL NOT NULL,
    when_to_read TEXT,
    recorded_at INTEGER NOT NULL DEFAULT (unixepoch())
, revision INTEGER);

CREATE TABLE memory_relations (
    from_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    to_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    weight REAL NOT NULL DEFAULT 0 CHECK(weight >= 0),
    manual INTEGER NOT NULL DEFAULT 0 CHECK(manual IN (0, 1)),
    PRIMARY KEY(from_id, to_id),
    CHECK(from_id <> to_id)
);

CREATE TABLE memory_reads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    session_id TEXT NOT NULL,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    read_at INTEGER NOT NULL DEFAULT (unixepoch())
);

CREATE TABLE astrbot_sources (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    batch_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    FOREIGN KEY(namespace, batch_id) REFERENCES astrbot_batches(namespace,batch_id) ON DELETE CASCADE
);

CREATE VIRTUAL TABLE astrbot_source_fts USING fts5(terms);

CREATE TABLE "memories" (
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
, valid_from TEXT, valid_until TEXT, supersedes_id INTEGER REFERENCES memories(id) ON DELETE SET NULL, superseded_at TEXT, mem_type TEXT NOT NULL DEFAULT 'factual'
    CHECK (mem_type IN ('episodic','planned','factual','relational','preference')));

CREATE TABLE deleted_key_revision (highest INTEGER NOT NULL);

CREATE TABLE memory_vectors (
  memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  model TEXT NOT NULL,
  dimensions INTEGER NOT NULL,
  vector BLOB NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (memory_id, model)
);

CREATE TABLE history_scope_links (
    migration_id TEXT NOT NULL,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    memory_revision INTEGER NOT NULL,
    scope_key TEXT NOT NULL,
    PRIMARY KEY (migration_id, memory_id, scope_key)
) STRICT;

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

CREATE TABLE social_facts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    binding_key TEXT NOT NULL,
    content TEXT NOT NULL CHECK (length(content) BETWEEN 1 AND 300),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE(binding_key,content)
);

CREATE TABLE social_moods (
    binding_key TEXT PRIMARY KEY,
    score INTEGER NOT NULL CHECK (score BETWEEN -100 AND 100),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);

CREATE TABLE actors (
    node_id INTEGER PRIMARY KEY REFERENCES graph_nodes(id) ON DELETE CASCADE,
    namespace TEXT NOT NULL UNIQUE,
    provider TEXT NOT NULL,
    account TEXT NOT NULL
) STRICT;

CREATE TABLE actor_labels (
    id INTEGER PRIMARY KEY,
    edge_id INTEGER NOT NULL REFERENCES graph_edges(id) ON DELETE CASCADE,
    node_id INTEGER NOT NULL REFERENCES actors(node_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    label TEXT NOT NULL,
    is_alias INTEGER NOT NULL CHECK (is_alias IN (0,1)),
    UNIQUE(edge_id, name, is_alias)
) STRICT;

CREATE TABLE person_links (
    node_id INTEGER PRIMARY KEY REFERENCES graph_nodes(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    account TEXT NOT NULL,
    alias TEXT NOT NULL,
    normalized_alias TEXT NOT NULL
) STRICT;

CREATE TABLE person_tokens (
    node_id INTEGER PRIMARY KEY REFERENCES graph_nodes(id) ON DELETE CASCADE,
    token TEXT NOT NULL UNIQUE DEFAULT ('n_' || lower(hex(randomblob(16))))
) STRICT;

CREATE TABLE people_links (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    base TEXT NOT NULL,
    left_id TEXT NOT NULL,
    right_id TEXT NOT NULL,
    CHECK(left_id < right_id),
    UNIQUE(base,left_id,right_id)
) STRICT;

CREATE TABLE inferred_people (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    base TEXT NOT NULL,
    left_id TEXT NOT NULL,
    right_id TEXT NOT NULL,
    rejected INTEGER NOT NULL DEFAULT 0 CHECK(rejected IN (0,1)),
    CHECK(left_id < right_id),
    UNIQUE(base,left_id,right_id)
) STRICT;

-- Indexs

CREATE INDEX astrbot_batches_memory ON astrbot_batches(memory_id);

CREATE INDEX memory_versions_page ON memory_versions(memory_id, id DESC);

CREATE INDEX memory_relations_target ON memory_relations(to_id);

CREATE INDEX memory_reads_session ON memory_reads(namespace, session_id, id DESC);

CREATE INDEX memory_reads_expiry ON memory_reads(read_at);

CREATE INDEX memory_reads_memory ON memory_reads(memory_id);

CREATE INDEX astrbot_sources_batch ON astrbot_sources(namespace,batch_id,seq);

CREATE INDEX memories_namespace_id ON memories(namespace, id DESC);

CREATE UNIQUE INDEX memories_legacy_content ON memories(namespace, kind, normalized) WHERE logical_key IS NULL;

CREATE UNIQUE INDEX memories_named ON memories(namespace, logical_key) WHERE logical_key IS NOT NULL;

CREATE INDEX memories_predecessor ON memories(supersedes_id) WHERE supersedes_id IS NOT NULL;

CREATE INDEX memory_vectors_model ON memory_vectors(model);

CREATE INDEX history_scope_lookup ON history_scope_links(scope_key, memory_id, memory_revision);

CREATE INDEX graph_entities ON graph_nodes(namespace, label COLLATE NOCASE) WHERE memory_id IS NULL;

CREATE INDEX graph_edges_target ON graph_edges(target_id);

CREATE INDEX graph_edges_memory ON graph_edges(memory_id);

CREATE INDEX social_facts_recent ON social_facts(binding_key,updated_at DESC,id DESC);

CREATE INDEX astrbot_sources_user_recent ON astrbot_sources(namespace,seq DESC) WHERE role='user';

CREATE INDEX actor_labels_name ON actor_labels(name, edge_id);

CREATE INDEX actor_labels_current ON actor_labels(node_id, is_alias DESC, id DESC);

CREATE INDEX person_links_account ON person_links(provider,account);

CREATE INDEX actors_account ON actors(provider,account);

CREATE INDEX inferred_right ON inferred_people(base,right_id);

-- Views

CREATE VIEW memory_actors AS
    SELECT e.id AS edge_id, a.node_id, e.memory_id, e.revision
    FROM actors a JOIN graph_edges e ON e.source_id=a.node_id
    WHERE e.relation='mentioned_in' AND e.origin='auto';

CREATE VIEW actor_names AS
    SELECT m.node_id, m.memory_id, l.name, l.label, l.is_alias, l.id
    FROM memory_actors m JOIN actor_labels l ON l.edge_id=m.edge_id AND l.node_id=m.node_id;

-- Triggers

CREATE TRIGGER astrbot_sources_delete AFTER DELETE ON astrbot_sources BEGIN
    DELETE FROM astrbot_source_fts WHERE rowid = old.seq;
END;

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

CREATE TRIGGER graph_prune_entity AFTER DELETE ON graph_edges BEGIN
    DELETE FROM graph_nodes WHERE id IN (old.source_id, old.target_id) AND memory_id IS NULL
      AND NOT EXISTS (SELECT 1 FROM graph_edges WHERE source_id = graph_nodes.id)
      AND NOT EXISTS (SELECT 1 FROM graph_edges WHERE target_id = graph_nodes.id);
END;

CREATE TRIGGER actor_refresh_label AFTER DELETE ON graph_edges
WHEN EXISTS (SELECT 1 FROM actors WHERE node_id=old.source_id) BEGIN
    UPDATE graph_nodes SET label=coalesce((
        SELECT label FROM actor_labels WHERE node_id=old.source_id
        ORDER BY is_alias DESC, id DESC LIMIT 1
    ), '用户') WHERE id=old.source_id;
END;

CREATE TRIGGER person_token_insert AFTER INSERT ON graph_nodes WHEN new.kind='person' BEGIN
    INSERT INTO person_tokens(node_id) VALUES(new.id);
END;

CREATE TRIGGER person_token_delete AFTER DELETE ON person_tokens BEGIN
    DELETE FROM people_links WHERE left_id=old.token OR right_id=old.token;
END;

INSERT INTO deleted_key_revision VALUES (0);

PRAGMA user_version = 14;
