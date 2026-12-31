-- Raise personality/tone character limits to 2000 for both manual and learned
-- profiles. The migration transaction disables foreign keys before rebuilding
-- these tables so DROP TABLE cannot cascade to child tables.
CREATE TABLE profiles_v27 (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL,
    label TEXT NOT NULL,
    revision TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    personality TEXT NOT NULL CHECK(length(personality)<=2000),
    tone TEXT NOT NULL CHECK(length(tone)<=2000),
    automatic INTEGER NOT NULL DEFAULT 0 CHECK(automatic IN (0,1)),
    PRIMARY KEY(base,target_id),
    CHECK(length(personality)+length(tone)>0 OR substr(target_id,1,2) IN ('a_', 'b_')),
    CHECK(automatic=0 OR (personality='' AND tone=''))
) STRICT;
INSERT INTO profiles_v27(base,target_id,label,revision,personality,tone,automatic)
    SELECT base,target_id,label,revision,personality,tone,automatic FROM person_profiles;
DROP TABLE person_profiles;
ALTER TABLE profiles_v27 RENAME TO person_profiles;

CREATE TABLE learning_v27 (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL CHECK(substr(target_id,1,2) IN ('a_', 'b_')),
    provider TEXT,
    account TEXT,
    next_at INTEGER NOT NULL DEFAULT 0,
    lease TEXT,
    failures INTEGER NOT NULL DEFAULT 0,
    learned_at INTEGER,
    personality TEXT NOT NULL DEFAULT '' CHECK(length(personality)<=2000),
    tone TEXT NOT NULL DEFAULT '' CHECK(length(tone)<=2000),
    evidence TEXT NOT NULL DEFAULT '[]' CHECK(json_array_length(evidence) BETWEEN 0 AND 96),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
    inconclusive_hash TEXT CHECK(length(inconclusive_hash)=64),
    PRIMARY KEY(base,target_id),
    FOREIGN KEY(base,target_id) REFERENCES person_profiles(base,target_id) ON DELETE CASCADE
) STRICT;
INSERT INTO learning_v27(rowid,base,target_id,provider,account,next_at,lease,failures,learned_at,personality,tone,evidence,enabled,inconclusive_hash)
    SELECT rowid,base,target_id,provider,account,next_at,lease,failures,learned_at,personality,tone,evidence,enabled,inconclusive_hash
    FROM person_profile_learning;
DROP TABLE person_profile_learning;
ALTER TABLE learning_v27 RENAME TO person_profile_learning;
CREATE INDEX profile_learning_due ON person_profile_learning(base,next_at) WHERE enabled=1;
CREATE INDEX profile_learning_busy ON person_profile_learning(base, next_at) WHERE lease IS NOT NULL;

PRAGMA user_version = 27;
