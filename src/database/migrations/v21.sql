-- A shared window is never an individual sender scope. Keep this marker even
-- when learning is off or no message has a known author.
ALTER TABLE astrbot_batches ADD COLUMN profile_adapter TEXT;
ALTER TABLE astrbot_batches ADD COLUMN multi_author INTEGER NOT NULL DEFAULT 0 CHECK(multi_author IN (0,1));

-- v20 recorded the actual adapter in an authenticated origin, even if the
-- namespace uses a bot alias. Do not infer an adapter or any new authors.
UPDATE astrbot_batches SET profile_adapter=json_extract(origin,'$[2]')
WHERE json_valid(origin) AND json_array_length(origin)=10
  AND json_extract(origin,'$[1]')=namespace AND json_type(origin,'$[2]')='text';
UPDATE astrbot_batches SET profile_adapter=json_extract(origin,'$[3]'), multi_author=1
WHERE json_valid(origin) AND json_array_length(origin)=7
  AND json_extract(origin,'$[0]')='room' AND json_type(origin,'$[3]')='text';

-- Per-message attribution is for profiles only. It does not grant access to
-- the room or create a personal graph edge on the shared summary.
CREATE TABLE profile_authors (
    seq INTEGER PRIMARY KEY REFERENCES astrbot_sources(seq) ON DELETE CASCADE,
    base TEXT NOT NULL,
    provider TEXT NOT NULL,
    account TEXT NOT NULL,
    scene TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision > 0)
) STRICT;
CREATE INDEX profile_account ON profile_authors(base,provider,account,seq DESC);
PRAGMA user_version = 21;
