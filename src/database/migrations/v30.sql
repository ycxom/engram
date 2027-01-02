-- Only explicitly confirmed outbound events. No message, persona or sender projection.
CREATE TABLE reply_activity (
    base TEXT NOT NULL,
    client TEXT NOT NULL,
    adapter TEXT NOT NULL,
    conversation TEXT NOT NULL,
    event_hash BLOB NOT NULL CHECK(length(event_hash)=32),
    occurred_at INTEGER NOT NULL CHECK(occurred_at>0),
    label TEXT CHECK(length(label) BETWEEN 1 AND 64),
    PRIMARY KEY(base,client,adapter,conversation,event_hash)
) STRICT;
CREATE INDEX reply_activity_window ON reply_activity(base,client,adapter,occurred_at);
PRAGMA user_version = 30;
