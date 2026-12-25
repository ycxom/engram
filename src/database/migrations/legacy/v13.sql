-- SQLite can reuse graph_nodes.id. A new unverified person must never inherit
-- the previous occupant's identity, including links submitted by a stale page.
CREATE TABLE person_tokens (
    node_id INTEGER PRIMARY KEY REFERENCES graph_nodes(id) ON DELETE CASCADE,
    token TEXT NOT NULL UNIQUE DEFAULT ('n_' || lower(hex(randomblob(16))))
) STRICT;
INSERT INTO person_tokens(node_id) SELECT id FROM graph_nodes WHERE kind='person';
CREATE TRIGGER person_token_insert AFTER INSERT ON graph_nodes WHEN new.kind='person' BEGIN
    INSERT INTO person_tokens(node_id) VALUES(new.id);
END;

-- Edges only. No rewriting of source evidence, permissions or social bindings.
CREATE TABLE people_links (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    base TEXT NOT NULL,
    left_id TEXT NOT NULL,
    right_id TEXT NOT NULL,
    CHECK(left_id < right_id),
    UNIQUE(base,left_id,right_id)
) STRICT;
CREATE TRIGGER person_token_delete AFTER DELETE ON person_tokens BEGIN
    DELETE FROM people_links WHERE left_id=old.token OR right_id=old.token;
END;
CREATE INDEX actors_account ON actors(provider,account);
PRAGMA user_version = 13;
