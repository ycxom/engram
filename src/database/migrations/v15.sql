-- Administrator-authored guidance belongs to one endpoint, never a mutable directory root.
CREATE TABLE person_profiles (
    base TEXT NOT NULL,
    target_id TEXT NOT NULL,
    label TEXT NOT NULL,
    revision TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    personality TEXT NOT NULL CHECK(length(personality)<=300),
    tone TEXT NOT NULL CHECK(length(tone)<=300),
    clients TEXT NOT NULL CHECK(json_type(clients)='array'),
    mcp INTEGER NOT NULL CHECK(mcp IN (0,1)),
    PRIMARY KEY(base,target_id),
    CHECK(length(personality)+length(tone)>0)
) STRICT;
PRAGMA user_version = 15;
