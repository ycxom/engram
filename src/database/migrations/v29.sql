-- No automatic enrollment of legacy batches. Only explicit writes enter this projection.
CREATE TABLE cognition_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1,
    last_at INTEGER NOT NULL,
    dirty_at INTEGER,
    consolidated_at INTEGER,
    signature TEXT,
    digest TEXT
) STRICT;
CREATE INDEX cognition_owner ON cognition_events(owner,last_at DESC,id DESC);
CREATE INDEX cognition_dirty ON cognition_events(dirty_at,id) WHERE dirty_at IS NOT NULL;

CREATE TABLE cognition_traces (
    id INTEGER PRIMARY KEY,
    event_id INTEGER NOT NULL REFERENCES cognition_events(id) ON DELETE CASCADE,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    memory_revision INTEGER NOT NULL,
    source_seq INTEGER UNIQUE REFERENCES memory_sources(seq) ON DELETE CASCADE,
    signal TEXT NOT NULL,
    topic_key TEXT,
    occurred_at INTEGER NOT NULL,
    dependent INTEGER NOT NULL CHECK(dependent IN (0,1))
) STRICT;
CREATE INDEX cognition_by_event ON cognition_traces(event_id,occurred_at,id);
CREATE INDEX cognition_by_memory ON cognition_traces(memory_id);
CREATE INDEX cognition_key ON cognition_traces(topic_key,event_id) WHERE topic_key IS NOT NULL;
CREATE UNIQUE INDEX cognition_mcp ON cognition_traces(memory_id) WHERE source_seq IS NULL;

CREATE TABLE cognition_links (
    src INTEGER NOT NULL REFERENCES cognition_events(id) ON DELETE CASCADE,
    dst INTEGER NOT NULL REFERENCES cognition_events(id) ON DELETE CASCADE,
    weight REAL NOT NULL CHECK(weight>0 AND weight<=1),
    PRIMARY KEY(src,dst), CHECK(src<>dst)
) STRICT;
CREATE INDEX cognition_backlinks ON cognition_links(dst);
CREATE TABLE cognition_feedback (
    owner TEXT NOT NULL,
    request_id TEXT NOT NULL,
    event_id INTEGER NOT NULL REFERENCES cognition_events(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    action TEXT NOT NULL,
    proof INTEGER REFERENCES memory_sources(seq) ON DELETE CASCADE,
    proof_revision INTEGER,
    signature TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT(unixepoch()),
    PRIMARY KEY(owner,request_id)
) STRICT;
CREATE INDEX cognition_rating ON cognition_feedback(event_id,revision,created_at);

-- A revision change must never reattribute the old source to the new content.
CREATE TRIGGER cognition_revision AFTER UPDATE OF revision,content,namespace ON memories
WHEN NEW.revision<>OLD.revision OR NEW.content<>OLD.content OR NEW.namespace<>OLD.namespace BEGIN
    DELETE FROM cognition_traces WHERE memory_id=OLD.id;
END;
CREATE TRIGGER cognition_source AFTER UPDATE ON memory_sources BEGIN
    DELETE FROM cognition_feedback WHERE proof=OLD.seq;
    DELETE FROM cognition_traces WHERE source_seq=OLD.seq;
END;
CREATE TRIGGER cognition_withdraw AFTER DELETE ON cognition_traces BEGIN
    DELETE FROM cognition_links WHERE src=OLD.event_id OR dst=OLD.event_id;
    DELETE FROM cognition_events WHERE id=OLD.event_id AND NOT EXISTS(
        SELECT 1 FROM cognition_traces WHERE event_id=OLD.event_id AND dependent=0);
    UPDATE cognition_events SET revision=revision+1,dirty_at=unixepoch(),
        last_at=(SELECT max(occurred_at) FROM cognition_traces WHERE event_id=OLD.event_id),
        consolidated_at=NULL,signature=NULL,digest=NULL WHERE id=OLD.event_id;
END;
PRAGMA user_version = 29;
