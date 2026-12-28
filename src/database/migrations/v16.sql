-- A row exists only while the administrator has opted this endpoint in. Keep
-- learned guidance and scheduler state independent of the manual revision.
CREATE TABLE person_profile_learning (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL CHECK(substr(target_id,1,2) IN ('a_', 'b_')),
    provider TEXT,
    account TEXT,
    next_at INTEGER NOT NULL DEFAULT 0,
    lease TEXT,
    failures INTEGER NOT NULL DEFAULT 0,
    learned_at INTEGER,
    personality TEXT NOT NULL DEFAULT '' CHECK(length(personality)<=100),
    tone TEXT NOT NULL DEFAULT '' CHECK(length(tone)<=100),
    -- [source sequence, memory id, revision, sample digest] per quote. Never copy quotes.
    evidence TEXT NOT NULL DEFAULT '[]' CHECK(json_array_length(evidence) BETWEEN 0 AND 12),
    PRIMARY KEY(base,target_id),
    FOREIGN KEY(base,target_id) REFERENCES person_profiles(base,target_id) ON DELETE CASCADE
) STRICT;
CREATE INDEX profile_learning_due ON person_profile_learning(base, next_at);
CREATE INDEX profile_learning_busy ON person_profile_learning(base, next_at) WHERE lease IS NOT NULL;
PRAGMA user_version = 16;
