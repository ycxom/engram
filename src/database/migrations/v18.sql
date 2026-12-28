-- Cache invalidation must survive same-second writes, imports and other processes.
-- Keep the compact key scan independent of the much larger vector BLOB pages.
-- The newest row doubles as the clock. A NULL id requires a full refresh.
CREATE TABLE vector_changes (generation INTEGER PRIMARY KEY, memory_id INTEGER);
INSERT INTO vector_changes VALUES(1,NULL);
CREATE TRIGGER vector_trim AFTER INSERT ON vector_changes WHEN new.generation>4096 BEGIN
    DELETE FROM vector_changes WHERE generation=new.generation-4096;
END;
CREATE TABLE vector_keys (
    memory_id INTEGER NOT NULL,
    model TEXT NOT NULL,
    dimensions INTEGER NOT NULL,
    stamp INTEGER NOT NULL,
    PRIMARY KEY(memory_id,model)
) WITHOUT ROWID;
INSERT INTO vector_keys SELECT memory_id,model,dimensions,1 FROM memory_vectors;

CREATE TRIGGER vector_insert AFTER INSERT ON memory_vectors BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(new.memory_id);
    INSERT OR REPLACE INTO vector_keys SELECT new.memory_id,new.model,new.dimensions,max(generation) FROM vector_changes;
END;
CREATE TRIGGER vector_change AFTER UPDATE OF vector,dimensions,model,memory_id ON memory_vectors BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(CASE WHEN new.memory_id=old.memory_id THEN new.memory_id END);
    DELETE FROM vector_keys WHERE memory_id=old.memory_id AND model=old.model;
    INSERT OR REPLACE INTO vector_keys SELECT new.memory_id,new.model,new.dimensions,max(generation) FROM vector_changes;
END;
CREATE TRIGGER vector_remove AFTER DELETE ON memory_vectors BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(old.memory_id);
    DELETE FROM vector_keys WHERE memory_id=old.memory_id AND model=old.model;
END;

-- Never expose the previous content's vector during asynchronous replacement.
CREATE TRIGGER vector_content AFTER UPDATE OF content ON memories WHEN old.content<>new.content BEGIN
    DELETE FROM memory_vectors WHERE memory_id=new.id;
END;
CREATE TRIGGER vector_visibility AFTER UPDATE OF namespace,kind,mem_type,revision,logical_key,valid_from,valid_until,superseded_at ON memories BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(new.id);
END;
CREATE TRIGGER vector_link_insert AFTER INSERT ON history_scope_links BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(new.memory_id);
END;
CREATE TRIGGER vector_link_update AFTER UPDATE ON history_scope_links BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(CASE WHEN new.memory_id=old.memory_id THEN new.memory_id END);
END;
CREATE TRIGGER vector_link_delete AFTER DELETE ON history_scope_links BEGIN
    INSERT INTO vector_changes(memory_id) VALUES(old.memory_id);
END;
PRAGMA user_version=18;
