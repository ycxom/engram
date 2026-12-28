-- Leave old rows undated and unattributed. Batch creation time is not event time.
ALTER TABLE astrbot_sources ADD COLUMN occurred_at INTEGER
    CHECK(occurred_at IS NULL OR (typeof(occurred_at)='integer' AND occurred_at BETWEEN 0 AND 253402300799));
ALTER TABLE astrbot_sources ADD COLUMN actor_node_id INTEGER REFERENCES actors(node_id) ON DELETE SET NULL;
CREATE INDEX astrbot_sources_time ON astrbot_sources(namespace,occurred_at,seq) WHERE occurred_at IS NOT NULL;
CREATE INDEX astrbot_source_author ON astrbot_sources(actor_node_id) WHERE actor_node_id IS NOT NULL;

CREATE TABLE memory_feedback (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK(revision > 0),
    owner TEXT NOT NULL,
    action TEXT NOT NULL CHECK(action IN ('helpful','irrelevant','confirmed','contradicted','superseded','uncertain')),
    reason TEXT,
    source_seq INTEGER REFERENCES astrbot_sources(seq) ON DELETE SET NULL,
    evidence_revision INTEGER,
    replacement_id INTEGER REFERENCES memories(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL DEFAULT(unixepoch())
) STRICT;
CREATE INDEX feedback_log ON memory_feedback(memory_id,owner,id DESC);
CREATE INDEX feedback_source ON memory_feedback(source_seq) WHERE source_seq IS NOT NULL;
CREATE INDEX feedback_replacement ON memory_feedback(replacement_id) WHERE replacement_id IS NOT NULL;
CREATE TRIGGER feedback_withdraw AFTER UPDATE OF source_seq ON memory_feedback
WHEN new.source_seq IS NULL BEGIN
    UPDATE memory_feedback SET reason=NULL WHERE id=new.id;
END;
CREATE TRIGGER feedback_source_change AFTER UPDATE ON astrbot_sources BEGIN
    UPDATE memory_feedback SET source_seq=NULL, reason=NULL WHERE source_seq=old.seq;
END;

-- Keep the version slot after a withdrawal so an older version cannot become current.
CREATE TABLE personal_record_versions (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('fact','episode')),
    record_key TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version > 0),
    recorded_at INTEGER NOT NULL DEFAULT (unixepoch()),
    body TEXT CHECK (body IS NULL OR json_valid(body)),
    UNIQUE (owner, kind, record_key, version)
) STRICT;
CREATE INDEX personal_record_recent ON personal_record_versions(owner, kind, id DESC);

CREATE TABLE personal_record_evidence (
    version_id INTEGER NOT NULL REFERENCES personal_record_versions(id) ON DELETE CASCADE,
    source_seq INTEGER NOT NULL REFERENCES astrbot_sources(seq) ON DELETE CASCADE,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK (revision > 0),
    PRIMARY KEY (version_id, source_seq)
) STRICT;
CREATE INDEX personal_record_source ON personal_record_evidence(source_seq);
CREATE INDEX personal_record_memory ON personal_record_evidence(memory_id);

-- Losing even one source invalidates the entire version, including its derived text.
CREATE TRIGGER personal_record_withdraw AFTER DELETE ON personal_record_evidence BEGIN
    UPDATE personal_record_versions SET body=NULL WHERE id=old.version_id;
END;
CREATE TRIGGER personal_record_source_change AFTER UPDATE ON astrbot_sources BEGIN
    DELETE FROM personal_record_evidence WHERE source_seq=old.seq;
END;

-- The server derives owner from the authenticated client and personal scope.
CREATE TABLE relationship_states (
    owner TEXT PRIMARY KEY NOT NULL,
    familiarity REAL NOT NULL CHECK(familiarity BETWEEN 0 AND 100),
    affinity REAL NOT NULL CHECK(affinity BETWEEN -100 AND 100),
    trust REAL NOT NULL CHECK(trust BETWEEN 0 AND 100),
    recent_mood REAL NOT NULL CHECK(recent_mood BETWEEN -100 AND 100),
    interaction_count INTEGER NOT NULL CHECK(interaction_count >= 0),
    last_interaction_at INTEGER NOT NULL CHECK(last_interaction_at BETWEEN 0 AND 253402300799),
    revision INTEGER NOT NULL CHECK(revision > 0)
) STRICT, WITHOUT ROWID;

PRAGMA user_version = 17;
