-- Older batches have no authenticated authoring client. Do not guess one on replay.
ALTER TABLE astrbot_batches ADD COLUMN origin TEXT;

-- Start observing successful writes after upgrade. A snapshot has no write history.
CREATE TABLE relationship_daily (
    owner TEXT NOT NULL REFERENCES relationship_states(owner) ON DELETE CASCADE,
    utc_day INTEGER NOT NULL,
    samples INTEGER NOT NULL CHECK(samples > 0),
    familiarity_sum REAL NOT NULL,
    affinity_sum REAL NOT NULL,
    trust_sum REAL NOT NULL,
    recent_mood_sum REAL NOT NULL,
    first_at INTEGER NOT NULL CHECK(first_at / 86400 = utc_day),
    last_at INTEGER NOT NULL CHECK(last_at / 86400 = utc_day AND last_at >= first_at),
    PRIMARY KEY(owner, utc_day)
) STRICT, WITHOUT ROWID;

CREATE TABLE relationship_events (
    owner TEXT NOT NULL REFERENCES relationship_states(owner) ON DELETE CASCADE,
    source_seq INTEGER NOT NULL REFERENCES astrbot_sources(seq) ON DELETE CASCADE,
    affinity_delta REAL NOT NULL,
    trust_delta REAL NOT NULL,
    applied_revision INTEGER NOT NULL,
    PRIMARY KEY(owner,source_seq)
) STRICT, WITHOUT ROWID;
CREATE INDEX relationship_event_source ON relationship_events(source_seq);

CREATE TABLE conversation_policy (
    owner TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    allow_interjections INTEGER NOT NULL,
    allow_proactive INTEGER NOT NULL,
    quiet_until INTEGER NOT NULL,
    cooldown_seconds INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE conversation_cooldowns (
    owner TEXT PRIMARY KEY,
    until_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- Never copy the title or the content. A new episode version invalidates the schedule.
CREATE TABLE episode_followups (
    owner TEXT NOT NULL,
    episode_id TEXT NOT NULL,
    episode_version INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    due_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    proactive INTEGER NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('open','cancelled','claimed')),
    kind TEXT NOT NULL DEFAULT 'episode' CHECK(kind='episode'),
    PRIMARY KEY(owner,episode_id),
    FOREIGN KEY(owner,kind,episode_id,episode_version)
        REFERENCES personal_record_versions(owner,kind,record_key,version) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX followups_pending ON episode_followups(owner,status,due_at);

CREATE TABLE room_terms (
    owner TEXT NOT NULL,
    term_key BLOB NOT NULL,
    term TEXT,
    revision INTEGER NOT NULL,
    meaning TEXT,
    source_seq INTEGER REFERENCES astrbot_sources(seq) ON DELETE SET NULL,
    memory_id INTEGER NOT NULL,
    memory_revision INTEGER NOT NULL,
    PRIMARY KEY(owner,term_key)
) STRICT, WITHOUT ROWID;
CREATE INDEX room_terms_source ON room_terms(source_seq);
CREATE TRIGGER room_term_withdraw AFTER UPDATE OF source_seq ON room_terms
WHEN new.source_seq IS NULL BEGIN
    UPDATE room_terms SET term=NULL,meaning=NULL WHERE owner=new.owner AND term_key=new.term_key;
END;
CREATE TRIGGER room_term_source_change AFTER UPDATE ON astrbot_sources BEGIN
    UPDATE room_terms SET source_seq=NULL, meaning=NULL WHERE source_seq=old.seq;
END;

CREATE TABLE persona_states (
    owner TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    body TEXT CHECK(body IS NULL OR json_valid(body)),
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

PRAGMA user_version = 20;
