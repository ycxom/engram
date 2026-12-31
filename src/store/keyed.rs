use super::*;

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum MutationError {
    NotFound,
    RevisionConflict { current_revision: i64 },
    ContentConflict,
    KeyExists { current_revision: i64 },
}

pub type MutationResult = Result<Result<Memory, MutationError>>;

impl Store {
    pub fn get_by_key(&self, key: &str) -> Result<Option<Memory>> {
        self.get_by_key_in(&self.namespace, key)
    }

    /// 与 [`Store::get_by_key`] 相同，但在指定命名空间里查找，供 `/engram/*`
    /// 这类「每个请求自带命名空间」的调用方使用。
    pub fn get_by_key_in(&self, namespace: &str, key: &str) -> Result<Option<Memory>> {
        if let Some(suffix) = key.strip_prefix("id/") {
            let Ok(id) = suffix.parse::<i64>() else {
                return Ok(None);
            };
            let sql = format!("SELECT {FIELDS} FROM memories WHERE namespace = ?1 AND id = ?2");
            return Ok(self
                .db
                .query_row(&sql, params![namespace, id], Memory::from_row)
                .optional()?
                .filter(|memory| memory.key == key));
        }
        let sql =
            format!("SELECT {FIELDS} FROM memories WHERE namespace = ?1 AND logical_key = ?2");
        Ok(self
            .db
            .query_row(&sql, params![namespace, key], Memory::from_row)
            .optional()?)
    }

    #[cfg(test)]
    pub fn write_keyed(
        &self,
        key: &str,
        expected_revision: Option<i64>,
        content: &str,
        kind: &str,
        importance: f64,
        context: Option<&str>,
    ) -> MutationResult {
        self.write_keyed_with_validity(
            key,
            expected_revision,
            MemoryInput {
                content,
                kind,
                importance,
                when_to_read: context,
                validity: Validity::default(),
                mem_type: MemType::Factual,
            },
        )
    }

    #[cfg(test)]
    pub fn write_keyed_with_validity(
        &self,
        key: &str,
        expected_revision: Option<i64>,
        input: MemoryInput<'_>,
    ) -> MutationResult {
        self.write_keyed_with_validity_in(&self.namespace, key, expected_revision, input)
    }

    /// 与 [`Store::write_keyed_with_validity`] 相同，但写入指定命名空间。
    /// 供 `/engram/memorize` 在请求所属的命名空间里做逻辑键写入。
    pub fn write_keyed_with_validity_in(
        &self,
        namespace: &str,
        key: &str,
        expected_revision: Option<i64>,
        input: MemoryInput<'_>,
    ) -> MutationResult {
        self.write_keyed_record(namespace, key, expected_revision, input, false)
    }

    pub(crate) fn write_keyed_record(
        &self,
        namespace: &str,
        key: &str,
        expected_revision: Option<i64>,
        input: MemoryInput<'_>,
        cognition: bool,
    ) -> MutationResult {
        let MemoryInput {
            content,
            kind,
            importance,
            when_to_read: context,
            validity,
            mem_type,
        } = input;
        ensure!(
            valid_key(key) && !key.starts_with("id/"),
            "invalid or reserved logical key"
        );
        let transaction = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let normalized = normalized_content(content);
        let terms = tokenize(&normalized, false).join(" ");
        let context_terms = context_index(context);
        let memory = if let Some(memory) = self.get_by_key_in(namespace, key)? {
            if expected_revision.is_some_and(|rev| rev != memory.revision) {
                return Ok(Err(MutationError::RevisionConflict {
                    current_revision: memory.revision,
                }));
            }
            validity.prepare(&transaction, namespace, Some(&memory))?;
            if memory.content == content
                && memory.kind == kind
                && memory.importance == importance
                && memory.when_to_read.as_deref() == context
                && memory.mem_type == mem_type
            {
                return Ok(Ok(memory));
            }
            if expected_revision.is_none() {
                return Ok(Err(MutationError::KeyExists {
                    current_revision: memory.revision,
                }));
            }
            transaction.query_row(&format!("UPDATE memories SET kind=?3, content=?4, normalized=?5, terms=?6, importance=?7, when_to_read=?8, context_terms=?9, revision=revision+1, mem_type=?10 WHERE namespace=?1 AND logical_key=?2 RETURNING {FIELDS}"), params![namespace,key,kind,content,normalized,terms,importance,context,context_terms,mem_type.as_str()], Memory::from_row)?
        } else {
            if expected_revision.is_some_and(|rev| rev != 0) {
                return Ok(Err(MutationError::NotFound));
            }
            let start = validity.prepare(&transaction, namespace, None)?;
            transaction.query_row(&format!(
                "INSERT INTO memories(namespace, logical_key, kind, content, normalized, terms,
                    importance, when_to_read, context_terms, revision, valid_from, valid_until, supersedes_id, mem_type)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, highest + 1, ?10, ?11, ?12, ?13 FROM deleted_key_revision
                 RETURNING {FIELDS}"
            ),params![namespace,key,kind,content,normalized,terms,importance,context,context_terms,start,validity.valid_until.as_ref().map(Date::as_str),validity.supersedes_id,mem_type.as_str()],Memory::from_row)?
        };
        self.index_entities(namespace, &memory, false)?;
        if cognition {
            self.capture_trace(&super::cognition::mcp_owner(namespace), &memory, None)?;
        }
        transaction.commit()?;
        Ok(Ok(self.vectorize(memory)))
    }

    fn check_and_change(
        &self,
        id: i64,
        expected_revision: i64,
        change: impl FnOnce() -> MutationResult,
    ) -> MutationResult {
        let transaction = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let Some(current) = self.get(id)? else {
            return Ok(Err(MutationError::NotFound));
        };
        if current.revision != expected_revision {
            return Ok(Err(MutationError::RevisionConflict {
                current_revision: current.revision,
            }));
        }
        let result = change()?;
        transaction.commit()?;
        Ok(result.map(|memory| self.vectorize(memory)))
    }

    pub fn update_checked(
        &self,
        id: i64,
        expected_revision: i64,
        content: &str,
        when_to_read: Option<Option<&str>>,
        mem_type: Option<MemType>,
    ) -> MutationResult {
        self.check_and_change(id, expected_revision, || {
            Ok(self
                .update_content(id, content, when_to_read, mem_type)?
                .ok_or(MutationError::ContentConflict))
        })
    }

    pub fn restore_checked(
        &self,
        id: i64,
        version_id: i64,
        expected_revision: i64,
    ) -> MutationResult {
        self.check_and_change(id, expected_revision, || self.restore_in(id, version_id))
    }
}

pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.trim() == key
        && key.chars().count() <= 256
        && !key.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::{Arc, Barrier},
        thread,
    };

    struct TestDatabase(PathBuf);

    impl TestDatabase {
        fn new() -> Self {
            Self(
                std::env::current_exe()
                    .unwrap()
                    .with_file_name(format!("engram-{}.db", uuid::Uuid::new_v4())),
            )
        }
        fn open(&self, namespace: &str) -> Result<Store> {
            Store::open(&self.0, namespace.into())
        }
    }

    impl Drop for TestDatabase {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn concurrent_edit_and_restore_preserve_history() -> Result<()> {
        let db = TestDatabase::new();
        let store = db.open("team")?;
        let original = store
            .write_keyed("prefs/drink", None, "tea", "fact", 0.5, Some("menu"))?
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let mut writers = Vec::new();
        for content in ["coffee", "juice"] {
            let writer = db.open("team")?;
            let start = barrier.clone();
            writers.push(thread::spawn(move || {
                start.wait();
                writer.update_checked(original.id, original.revision, content, None, None)
            }));
        }
        let results = writers
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Result<Vec<_>>>()?;
        let current = store.get_by_key("prefs/drink")?.unwrap();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(results.iter().any(|r| matches!(r, Err(MutationError::RevisionConflict {current_revision}) if *current_revision == current.revision)));
        let versions = store.list_versions(original.id, 10, None)?.unwrap().items;
        assert_eq!(versions.len(), 1);
        assert_eq!(
            (&versions[0].content, versions[0].revision),
            (&original.content, original.revision)
        );
        let restored = store
            .restore_checked(original.id, versions[0].id, current.revision)?
            .unwrap();
        assert_eq!((restored.content.as_str(), restored.revision), ("tea", 3));
        assert!(matches!(
            store.restore_checked(original.id, versions[0].id, current.revision)?,
            Err(MutationError::RevisionConflict { .. })
        ));
        let history = store.list_versions(original.id, 10, None)?.unwrap().items;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].content, current.content);
        Ok(())
    }

    #[test]
    fn keys_are_independent_idempotent_and_scoped() -> Result<()> {
        let db = TestDatabase::new();
        let store = db.open("one")?;
        let other = db.open("two")?;
        let create = |key, expected| store.write_keyed(key, expected, "same", "fact", 0.5, None);
        let a = create("a", Some(0))?.unwrap();
        let replay = create("a", None)?.unwrap();
        assert_eq!(
            (replay.id, replay.revision, replay.reinforcement),
            (a.id, 1, 1)
        );
        assert!(matches!(
            create("a", Some(0))?,
            Err(MutationError::RevisionConflict { .. })
        ));
        let b = create("b", None)?.unwrap();
        let unkeyed = store.write("same", "fact", 0.5)?;
        assert_ne!(a.id, b.id);
        assert_ne!(a.id, unkeyed.id);
        assert_eq!(store.search("same", None, 10, 100)?.hits.len(), 3);
        assert!(other.get_by_key("a")?.is_none());
        assert!(matches!(
            other.update_checked(a.id, 1, "x", None, None)?,
            Err(MutationError::NotFound)
        ));
        assert!(matches!(
            store.write_keyed("a", None, "changed", "summary", 0.8, None)?,
            Err(MutationError::KeyExists { .. })
        ));
        let updated = store
            .write_keyed("a", Some(1), "changed", "summary", 0.8, Some("new"))?
            .unwrap();
        assert_eq!(updated.revision, 2);
        assert!(store.delete(a.id)?);
        let recreated = create("a", None)?.unwrap();
        assert!(recreated.revision > updated.revision);
        assert!(matches!(
            create("a", Some(updated.revision))?,
            Err(MutationError::RevisionConflict { .. })
        ));
        assert!(store.get_by_key(&format!("id/{}", b.id))?.is_none());
        Ok(())
    }

    #[test]
    fn migrating_v4_preserves_ids_versions_and_foreign_keys() -> Result<()> {
        let file = TestDatabase::new();
        {
            let db = Connection::open(&file.0)?;
            crate::database::reference_schema(&db, 4)?;
            db.execute_batch("INSERT INTO memories(namespace,kind,content,normalized,terms,importance) VALUES ('n','fact','before','before','before',0.5),('n','fact','delete','delete','delete',0.5);
                DELETE FROM memories WHERE id=2;
                UPDATE memories SET content='after',normalized='after',terms='after' WHERE id=1;
                INSERT INTO astrbot_batches VALUES ('n','batch',1);
                INSERT INTO astrbot_sources(namespace,batch_id,message_id,role,content) VALUES ('n','batch','one','user','source');")?;
        }
        let store = file.open("n")?;
        let migrated = store.get_by_key("id/1")?.unwrap();
        assert!(
            migrated.valid_from.is_none()
                && migrated.valid_until.is_none()
                && migrated.supersedes_id.is_none()
                && migrated.superseded_at.is_none()
        );
        assert!(
            store
                .get_on(
                    "n",
                    Some(1),
                    None,
                    None,
                    serde_json::from_str("\"1900-01-01\"")?
                )?
                .is_some()
        );
        assert_eq!((migrated.content.as_str(), migrated.revision), ("after", 2));
        let versions = store.list_versions(1, 10, None)?.unwrap().items;
        assert_eq!(
            (versions[0].content.as_str(), versions[0].revision),
            ("before", 1)
        );
        assert_eq!(store.evidence("n", 1, 0, None)?.unwrap().messages.len(), 1);
        assert_eq!(store.search("after", None, 1, 100)?.hits[0].memory.id(), 1);
        let new = store.write("new", "fact", 0.5)?;
        assert!(new.id > 2);
        assert!(store.delete(1)?);
        assert!(store.evidence("n", 1, 0, None)?.is_none());
        Ok(())
    }

    #[test]
    fn failed_history_insert_rolls_back_memory_and_search_index() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "demo".into())?;
        let original = store.write("before", "fact", 0.5)?;
        store.db.execute_batch("CREATE TRIGGER reject_version BEFORE INSERT ON memory_versions BEGIN SELECT raise(ABORT, 'history unavailable'); END;")?;
        assert!(
            store
                .update_checked(original.id, 1, "after", None, None)
                .is_err()
        );
        let current = store.get(original.id)?.unwrap();
        assert_eq!((current.content, current.revision), (original.content, 1));
        assert_eq!(store.search("before", None, 1, 100)?.hits.len(), 1);
        assert!(store.search("after", None, 1, 100)?.hits.is_empty());
        Ok(())
    }
}
