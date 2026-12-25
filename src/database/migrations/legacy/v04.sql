DROP INDEX astrbot_sources_batch;
ALTER TABLE astrbot_sources RENAME TO astrbot_sources_v3;
CREATE TABLE astrbot_sources (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    batch_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    FOREIGN KEY(namespace, batch_id) REFERENCES astrbot_batches(namespace,batch_id) ON DELETE CASCADE
);
INSERT INTO astrbot_sources(seq,namespace,batch_id,message_id,role,content)
    SELECT seq,namespace,batch_id,message_id,role,content FROM astrbot_sources_v3;
DROP TABLE astrbot_sources_v3;
CREATE INDEX astrbot_sources_batch ON astrbot_sources(namespace,batch_id,seq);
CREATE VIRTUAL TABLE astrbot_source_fts USING fts5(terms);
CREATE TRIGGER astrbot_sources_delete AFTER DELETE ON astrbot_sources BEGIN
    DELETE FROM astrbot_source_fts WHERE rowid = old.seq;
END;
PRAGMA user_version = 4;
