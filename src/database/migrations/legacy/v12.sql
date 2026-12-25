-- An individual sender namespace has exactly one provider/account while it has
-- evidence. The public graph key contains no account or provider information.
CREATE TABLE actors (
    node_id INTEGER PRIMARY KEY REFERENCES graph_nodes(id) ON DELETE CASCADE,
    namespace TEXT NOT NULL UNIQUE,
    provider TEXT NOT NULL,
    account TEXT NOT NULL
) STRICT;

-- Reuse v10's validated edge as the sole owner of each name observation.
-- Removing the edge on revision or deletion also removes its observations.
CREATE TABLE actor_labels (
    id INTEGER PRIMARY KEY,
    edge_id INTEGER NOT NULL REFERENCES graph_edges(id) ON DELETE CASCADE,
    node_id INTEGER NOT NULL REFERENCES actors(node_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    label TEXT NOT NULL,
    is_alias INTEGER NOT NULL CHECK (is_alias IN (0,1)),
    UNIQUE(edge_id, name, is_alias)
) STRICT;
CREATE INDEX actor_labels_name ON actor_labels(name, edge_id);
CREATE INDEX actor_labels_current ON actor_labels(node_id, is_alias DESC, id DESC);
CREATE VIEW memory_actors AS
    SELECT e.id AS edge_id, a.node_id, e.memory_id, e.revision
    FROM actors a JOIN graph_edges e ON e.source_id=a.node_id
    WHERE e.relation='mentioned_in' AND e.origin='auto';
CREATE VIEW actor_names AS
    SELECT m.node_id, m.memory_id, l.name, l.label, l.is_alias, l.id
    FROM memory_actors m JOIN actor_labels l ON l.edge_id=m.edge_id AND l.node_id=m.node_id;

-- A surviving node must not display a name whose last evidence was erased.
CREATE TRIGGER actor_refresh_label AFTER DELETE ON graph_edges
WHEN EXISTS (SELECT 1 FROM actors WHERE node_id=old.source_id) BEGIN
    UPDATE graph_nodes SET label=coalesce((
        SELECT label FROM actor_labels WHERE node_id=old.source_id
        ORDER BY is_alias DESC, id DESC LIMIT 1
    ), '用户') WHERE id=old.source_id;
END;
-- A verified person mentioned by an imported node is not necessarily the speaker.
CREATE TABLE person_links (
    node_id INTEGER PRIMARY KEY REFERENCES graph_nodes(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    account TEXT NOT NULL,
    alias TEXT NOT NULL,
    normalized_alias TEXT NOT NULL
) STRICT;
CREATE INDEX person_links_account ON person_links(provider,account);
PRAGMA user_version = 12;
