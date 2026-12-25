-- Keep corrections apart from administrator confirmations. Deleted predictions
-- must never reuse an id held by an old browser tab.
CREATE TABLE inferred_people (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    base TEXT NOT NULL,
    left_id TEXT NOT NULL,
    right_id TEXT NOT NULL,
    rejected INTEGER NOT NULL DEFAULT 0 CHECK(rejected IN (0,1)),
    CHECK(left_id < right_id),
    UNIQUE(base,left_id,right_id)
) STRICT;
CREATE INDEX inferred_right ON inferred_people(base,right_id);
PRAGMA user_version = 14;
