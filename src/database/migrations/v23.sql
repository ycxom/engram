-- Rename in place to preserve source sequences, FTS rowids and all referencing rows.
-- Updating only the namespace must not revoke evidence. Restore these triggers below.
DROP TRIGGER feedback_source_change;
DROP TRIGGER personal_record_source_change;
DROP TRIGGER room_term_source_change;
DROP TRIGGER astrbot_sources_delete;
DROP INDEX astrbot_batches_memory;
DROP INDEX astrbot_sources_batch;
DROP INDEX astrbot_sources_user_recent;
DROP INDEX astrbot_sources_time;
DROP INDEX astrbot_source_author;
ALTER TABLE astrbot_batches RENAME TO memory_batches;
ALTER TABLE astrbot_sources RENAME TO memory_sources;
ALTER TABLE astrbot_source_fts RENAME TO memory_source_fts;

-- Only dated summaries own generated keys. An explicit fact can use either prefix.
-- If the new key is taken, give the summary a unique suffix. Replays use batch_id.
UPDATE memories AS m SET logical_key = 'memory-batch/' || b.batch_id ||
    CASE WHEN EXISTS (SELECT 1 FROM memories other WHERE other.namespace=b.namespace
                       AND other.logical_key='memory-batch/' || b.batch_id)
         THEN '/' || lower(hex(randomblob(16))) ELSE '' END
FROM memory_batches AS b
WHERE m.id=b.memory_id AND m.namespace=b.namespace AND m.kind='summary'
  AND m.logical_key='astrbot-batch/' || b.batch_id;

-- The old prefix is nine bytes including the leading NUL. Text substr would truncate
-- at byte zero. Only replace the prefix, leaving the serialized tuple byte-exact.
UPDATE memories SET namespace=char(0)||'engram:'||substr(CAST(namespace AS BLOB),10)
 WHERE substr(CAST(namespace AS BLOB),1,9)=CAST(char(0)||'astrbot:' AS BLOB);
UPDATE memory_batches SET namespace=char(0)||'engram:'||substr(CAST(namespace AS BLOB),10)
 WHERE substr(CAST(namespace AS BLOB),1,9)=CAST(char(0)||'astrbot:' AS BLOB);
UPDATE memory_sources SET namespace=char(0)||'engram:'||substr(CAST(namespace AS BLOB),10)
 WHERE substr(CAST(namespace AS BLOB),1,9)=CAST(char(0)||'astrbot:' AS BLOB);
UPDATE memory_reads SET namespace=char(0)||'engram:'||substr(CAST(namespace AS BLOB),10)
 WHERE substr(CAST(namespace AS BLOB),1,9)=CAST(char(0)||'astrbot:' AS BLOB);
UPDATE graph_nodes SET namespace=char(0)||'engram:'||substr(CAST(namespace AS BLOB),10)
 WHERE substr(CAST(namespace AS BLOB),1,9)=CAST(char(0)||'astrbot:' AS BLOB);
UPDATE actors SET namespace=char(0)||'engram:'||substr(CAST(namespace AS BLOB),10)
 WHERE substr(CAST(namespace AS BLOB),1,9)=CAST(char(0)||'astrbot:' AS BLOB);

-- Personal owner tuples contain one JSON-escaped NUL before the namespace.
-- No other field permits a control character. Room keys and unprefixed history
-- links contain no such marker. Never rewrite content, evidence or labels.
UPDATE memory_batches SET origin=replace(origin,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(origin,',"\u0000astrbot:');
UPDATE memory_feedback SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE personal_record_versions SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE episode_followups SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE relationship_states SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE relationship_daily SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE relationship_events SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE conversation_policy SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE conversation_cooldowns SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE room_terms SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');
UPDATE persona_states SET owner=replace(owner,',"\u0000astrbot:',',"\u0000engram:') WHERE instr(owner,',"\u0000astrbot:');

CREATE INDEX memory_batches_memory ON memory_batches(memory_id);
CREATE INDEX memory_sources_batch ON memory_sources(namespace,batch_id,seq);
CREATE INDEX memory_sources_user_recent ON memory_sources(namespace,seq DESC) WHERE role='user';
CREATE INDEX memory_sources_time ON memory_sources(namespace,occurred_at,seq) WHERE occurred_at IS NOT NULL;
CREATE INDEX memory_source_author ON memory_sources(actor_node_id) WHERE actor_node_id IS NOT NULL;
CREATE TRIGGER memory_sources_delete AFTER DELETE ON memory_sources BEGIN
    DELETE FROM memory_source_fts WHERE rowid=old.seq;
END;
CREATE TRIGGER feedback_source_change AFTER UPDATE ON memory_sources BEGIN
    UPDATE memory_feedback SET source_seq=NULL, reason=NULL WHERE source_seq=old.seq;
END;
CREATE TRIGGER personal_record_source_change AFTER UPDATE ON memory_sources BEGIN
    DELETE FROM personal_record_evidence WHERE source_seq=old.seq;
END;
CREATE TRIGGER room_term_source_change AFTER UPDATE ON memory_sources BEGIN
    UPDATE room_terms SET source_seq=NULL, meaning=NULL WHERE source_seq=old.seq;
END;
PRAGMA user_version = 23;
