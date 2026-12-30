-- The migration transaction disables foreign keys before rebuilding this parent
-- so DROP TABLE cannot cascade to profile_restored_evidence. Keep its key intact.
CREATE TABLE learning_v25 (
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
    evidence TEXT NOT NULL DEFAULT '[]' CHECK(json_array_length(evidence) BETWEEN 0 AND 96),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
    inconclusive_hash TEXT CHECK(length(inconclusive_hash)=64),
    PRIMARY KEY(base,target_id),
    FOREIGN KEY(base,target_id) REFERENCES person_profiles(base,target_id) ON DELETE CASCADE
) STRICT;
INSERT INTO learning_v25(rowid,base,target_id,provider,account,next_at,lease,failures,learned_at,personality,tone,evidence,enabled)
    SELECT rowid,base,target_id,provider,account,next_at,lease,failures,learned_at,personality,tone,evidence,enabled
    FROM person_profile_learning;
DROP TABLE person_profile_learning;
ALTER TABLE learning_v25 RENAME TO person_profile_learning;
CREATE INDEX profile_learning_due ON person_profile_learning(base,next_at) WHERE enabled=1;
CREATE INDEX profile_learning_busy ON person_profile_learning(base, next_at) WHERE lease IS NOT NULL;
PRAGMA user_version = 25;
