-- Sampling is an explicit decision on each new batch. Keep all old sources and
-- author links, but never infer sample selection from legacy settings or grants.
ALTER TABLE astrbot_batches ADD COLUMN profile_sample INTEGER NOT NULL DEFAULT 0 CHECK(profile_sample IN (0,1));

-- Rebuild with foreign keys disabled by the migration transaction. Keep the
-- primary key and revision so learning rows and in-progress edits still match.
CREATE TABLE profiles_v22 (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL,
    label TEXT NOT NULL,
    revision TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    personality TEXT NOT NULL CHECK(length(personality)<=300),
    tone TEXT NOT NULL CHECK(length(tone)<=300),
    automatic INTEGER NOT NULL DEFAULT 0 CHECK(automatic IN (0,1)),
    PRIMARY KEY(base,target_id),
    CHECK(length(personality)+length(tone)>0 OR substr(target_id,1,2) IN ('a_', 'b_')),
    CHECK(automatic=0 OR (personality='' AND tone=''))
) STRICT;
INSERT INTO profiles_v22(base,target_id,label,revision,personality,tone,automatic)
    SELECT base,target_id,label,revision,personality,tone,automatic FROM person_profiles;
DROP TABLE person_profiles;
ALTER TABLE profiles_v22 RENAME TO person_profiles;

-- Pausing an endpoint cancels its job but keeps the last result and evidence.
ALTER TABLE person_profile_learning ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1));
DROP INDEX profile_learning_due;
CREATE INDEX profile_learning_due ON person_profile_learning(base,next_at) WHERE enabled=1;
PRAGMA user_version = 22;
