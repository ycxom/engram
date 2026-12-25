-- Opt-in shared facts and the last local mood are separate from normal recall,
-- graph indexing and chat evidence. No cross-chat quotes are persisted here.
CREATE TABLE social_facts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    binding_key TEXT NOT NULL,
    content TEXT NOT NULL CHECK (length(content) BETWEEN 1 AND 300),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE(binding_key,content)
);
CREATE INDEX social_facts_recent ON social_facts(binding_key,updated_at DESC,id DESC);
CREATE TABLE social_moods (
    binding_key TEXT PRIMARY KEY,
    score INTEGER NOT NULL CHECK (score BETWEEN -100 AND 100),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX astrbot_sources_user_recent ON astrbot_sources(namespace,seq DESC) WHERE role='user';
PRAGMA user_version = 11;
