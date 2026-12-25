CREATE TABLE astrbot_batches (
    namespace TEXT NOT NULL, batch_id TEXT NOT NULL,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    PRIMARY KEY(namespace, batch_id)
);
CREATE TABLE astrbot_sources (
    seq INTEGER PRIMARY KEY, namespace TEXT NOT NULL, batch_id TEXT NOT NULL,
    message_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT NOT NULL,
    FOREIGN KEY(namespace, batch_id) REFERENCES astrbot_batches(namespace,batch_id) ON DELETE CASCADE
);
CREATE INDEX astrbot_batches_memory ON astrbot_batches(memory_id);
CREATE INDEX astrbot_sources_batch ON astrbot_sources(namespace,batch_id,seq);
PRAGMA user_version = 2;
