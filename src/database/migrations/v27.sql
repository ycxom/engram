-- Imported records keep their original IDs. Membership only attests one revision.
CREATE TABLE history_collections (
    collection TEXT NOT NULL,
    memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    memory_revision INTEGER NOT NULL,
    expires_at REAL,
    PRIMARY KEY(collection, memory_id)
) STRICT;
CREATE INDEX history_collections_memory ON history_collections(memory_id, memory_revision, collection);

-- Selection of a summary now also depends on its live batch, including cases
-- where multiple batches reference one memory and no vector is rewritten.
CREATE TRIGGER vector_collection_insert AFTER INSERT ON history_collections BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(new.memory_id);
END;
CREATE TRIGGER vector_collection_update AFTER UPDATE ON history_collections BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(CASE WHEN new.memory_id=old.memory_id THEN new.memory_id END);
END;
CREATE TRIGGER vector_collection_delete AFTER DELETE ON history_collections BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(old.memory_id);
END;
CREATE TRIGGER vector_batch_insert AFTER INSERT ON memory_batches BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(new.memory_id);
END;
CREATE TRIGGER vector_batch_update AFTER UPDATE OF namespace,memory_id,profile_adapter,multi_author ON memory_batches BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(CASE WHEN new.memory_id=old.memory_id THEN new.memory_id END);
END;
CREATE TRIGGER vector_batch_delete AFTER DELETE ON memory_batches BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(old.memory_id);
END;
PRAGMA user_version=27;
