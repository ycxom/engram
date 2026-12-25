-- 记忆向量（v8）：同一记忆可保存多个模型的向量，换模型不冲突。
-- 删除记忆时靠外键级联清理 memory_vectors，避免陈旧向量。
CREATE TABLE IF NOT EXISTS memory_vectors (
  memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  model TEXT NOT NULL,
  dimensions INTEGER NOT NULL,
  vector BLOB NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (memory_id, model)
);
CREATE INDEX IF NOT EXISTS memory_vectors_model ON memory_vectors(model);
PRAGMA user_version = 8;
