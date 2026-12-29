-- Rebuild with foreign keys off in the migration transaction. Keep the old
-- endpoint key, revision, grants and every child learning row intact.
CREATE TABLE profiles_v19 (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL,
    label TEXT NOT NULL,
    revision TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    personality TEXT NOT NULL CHECK(length(personality)<=300),
    tone TEXT NOT NULL CHECK(length(tone)<=300),
    clients TEXT NOT NULL CHECK(json_type(clients)='array'),
    mcp INTEGER NOT NULL CHECK(mcp IN (0,1)),
    automatic INTEGER NOT NULL DEFAULT 0 CHECK(automatic IN (0,1)),
    PRIMARY KEY(base,target_id),
    CHECK(length(personality)+length(tone)>0 OR substr(target_id,1,2) IN ('a_', 'b_')),
    CHECK(automatic=0 OR (personality='' AND tone='' AND clients='[]' AND mcp=0))
) STRICT;
INSERT INTO profiles_v19(base,target_id,label,revision,personality,tone,clients,mcp)
    SELECT base,target_id,label,revision,personality,tone,clients,mcp FROM person_profiles;
DROP TABLE person_profiles;
ALTER TABLE profiles_v19 RENAME TO person_profiles;

-- Deleting a profile must not cause a new model request on the next tick.
CREATE TABLE person_profile_exclusions (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL CHECK(substr(target_id,1,2) IN ('a_', 'b_')),
    PRIMARY KEY(base,target_id)
) STRICT;
PRAGMA user_version = 19;
