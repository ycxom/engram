-- Profile-only observations never enter memory search, graph edges or embeddings.
-- Anchor their insertion order to the last allocated source sequence, including
-- deleted sources. AUTOINCREMENT prevents a retraction from reusing an evidence id.
CREATE TABLE profile_observations (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    base TEXT NOT NULL,
    namespace TEXT NOT NULL,
    owner TEXT NOT NULL,
    provider TEXT NOT NULL,
    account TEXT NOT NULL,
    display_name TEXT NOT NULL,
    message_id TEXT NOT NULL,
    content TEXT NOT NULL CHECK(length(content) BETWEEN 1 AND 320),
    normalized TEXT NOT NULL,
    occurred_at INTEGER,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    after_source INTEGER NOT NULL,
    UNIQUE(owner,message_id)
) STRICT;
CREATE INDEX observation_author ON profile_observations(base,provider,account,seq DESC);
CREATE INDEX observation_scope ON profile_observations(namespace,provider,account);

-- Empty until an adapter confirms a precise set of previously learned references.
-- Never change a whole batch's sample flag when restoring individual quotes.
CREATE TABLE profile_restored_evidence (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL,
    seq INTEGER NOT NULL REFERENCES memory_sources(seq) ON DELETE CASCADE,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    digest TEXT NOT NULL CHECK(length(digest)=64),
    PRIMARY KEY(base,target_id,seq),
    FOREIGN KEY(base,target_id) REFERENCES person_profile_learning(base,target_id) ON DELETE CASCADE
) STRICT;
CREATE INDEX restored_source ON profile_restored_evidence(seq);
CREATE INDEX restored_memory ON profile_restored_evidence(memory_id);
CREATE TRIGGER restored_source_change AFTER UPDATE ON memory_sources BEGIN
    DELETE FROM profile_restored_evidence WHERE seq=old.seq;
END;
CREATE TRIGGER restored_batch_change AFTER UPDATE ON memory_batches BEGIN
    DELETE FROM profile_restored_evidence WHERE seq IN (
        SELECT seq FROM memory_sources WHERE namespace=old.namespace AND batch_id=old.batch_id
    );
END;
PRAGMA user_version=24;
