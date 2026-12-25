-- Unknown validity on existing records is an open interval.
ALTER TABLE memories ADD COLUMN valid_from TEXT;
ALTER TABLE memories ADD COLUMN valid_until TEXT;
ALTER TABLE memories ADD COLUMN supersedes_id INTEGER REFERENCES memories(id) ON DELETE SET NULL;
ALTER TABLE memories ADD COLUMN superseded_at TEXT;
CREATE INDEX memories_predecessor ON memories(supersedes_id) WHERE supersedes_id IS NOT NULL;
PRAGMA user_version = 6;
