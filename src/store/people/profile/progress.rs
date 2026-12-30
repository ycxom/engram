//! Read-only coverage of learning endpoints, independent of directory merges and model availability.
use super::{Account, Result, Store, account_id, binding_id, learning, params};
use crate::store::namespace_bounds;
use serde::Serialize;
use std::collections::HashSet;

#[derive(Default, Serialize)]
struct Progress {
    total: usize,
    learned: usize,
    pending: usize,
    running: usize,
    failed: usize,
    waiting: usize,
    excluded: usize,
    manual: usize,
    automatic: usize,
    in_flight: usize,
    retrying: usize,
    last_learned_at: Option<i64>,
    next_retry_at: Option<i64>,
}

impl Progress {
    fn count_samples(&mut self, store: &Store, id: &str, account: Option<&Account>) -> Result<()> {
        if store.profile_evidence(id, account)?.0.len() >= store.settings.profiles.min_messages {
            self.pending += 1;
        } else {
            self.waiting += 1;
        }
        Ok(())
    }

    fn count_undiscovered(&mut self, store: &Store, mut known: HashSet<String>) -> Result<()> {
        let base = store.namespace();
        for binding in &store.settings.social.bindings {
            let id = binding_id(base, binding);
            if known.insert(id.clone()) {
                self.count_samples(store, &id, None)?;
            }
        }
        // Use the same indexed namespace range as Discovery. Multiple conversations
        // can belong to one account, whose evidence already combines those scopes.
        let (low, high) = namespace_bounds(base)?;
        let mut stmt = store.db.prepare_cached(
            "SELECT provider,account FROM actors WHERE namespace>CAST(?1 AS TEXT)
             AND namespace<CAST(?2 AS TEXT)
             UNION ALL SELECT DISTINCT provider,account FROM profile_authors WHERE base=?3",
        )?;
        let mut rows = stmt.query(params![low, high, base])?;
        while let Some(row) = rows.next()? {
            let account = Account {
                provider: row.get(0)?,
                account: row.get(1)?,
            };
            let id = account_id(base, &account.provider, &account.account);
            if known.insert(id.clone()) {
                self.count_samples(store, &id, Some(&account))?;
            }
        }
        Ok(())
    }
}

impl Store {
    /// Compare only on the same report connection. Commits on other connections
    /// advance this value, while time-based evidence and lease expiry still need a TTL.
    pub(crate) fn profile_data_version(&self) -> Result<i64> {
        Ok(self
            .db
            .pragma_query_value(None, "data_version", |row| row.get(0))?)
    }

    pub(crate) fn profile_progress(&self) -> Result<serde_json::Value> {
        let snapshot = self.db.unchecked_transaction()?;
        let base = self.namespace();
        let auto = self.settings.profiles.auto_create;
        let mut known = snapshot
            .prepare_cached("SELECT target_id FROM person_profile_exclusions WHERE base=?1")?
            .query_map([base], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut progress = Progress {
            excluded: known.len(),
            ..Default::default()
        };
        let now: i64 = snapshot.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
        let mut stmt = snapshot.prepare_cached(
            "SELECT p.target_id,p.automatic,l.next_at,l.lease IS NOT NULL AS leased,
                    l.failures,l.learned_at,l.evidence,l.provider,l.account
             FROM person_profiles p LEFT JOIN person_profile_learning l
               ON l.base=p.base AND l.target_id=p.target_id AND l.enabled=1
             WHERE p.base=?1",
        )?;
        let mut rows = stmt.query([base])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, bool>("automatic")? {
                progress.automatic += 1;
                if !auto {
                    continue;
                }
            } else {
                progress.manual += 1;
            }
            let id = row.get_ref("target_id")?.as_str()?;
            if auto {
                known.insert(id.to_owned());
            }
            // A saved manual profile without a learning row also blocks discovery.
            let Some(next) = row.get::<_, Option<i64>>("next_at")? else {
                continue;
            };
            // A new lease retains the previous failure count until completion.
            let running = next > now && row.get::<_, bool>("leased")?;
            let failed = next > now && !running && row.get::<_, i64>("failures")? > 0;
            if running {
                progress.in_flight += 1;
            } else if failed {
                progress.retrying += 1;
                progress.next_retry_at = Some(progress.next_retry_at.map_or(next, |t| t.min(next)));
            }
            // Match visible_learning: a valid earlier result still covers a refresh,
            // even if the configured minimum for new jobs has since increased.
            if let Some(at) = row.get::<_, Option<i64>>("learned_at")?
                && self.valid_evidence_count(id, row.get_ref("evidence")?.as_str()?)? > 0
            {
                progress.learned += 1;
                progress.last_learned_at = progress.last_learned_at.max(Some(at));
            } else if running {
                progress.running += 1;
            } else if failed {
                progress.failed += 1;
            } else {
                progress.count_samples(self, id, learning::account_from_row(row)?.as_ref())?;
            }
        }
        if auto {
            progress.count_undiscovered(self, known)?;
        }
        progress.total = progress.learned + progress.pending + progress.running + progress.failed;
        Ok(serde_json::to_value(progress)?)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Discovery, Edit, Target};
    use super::*;
    use crate::store::{MemType, ProfileArchive, SourceMessage, Validity, actors::Actor};
    use serde_json::json;
    use std::path::Path;

    const NS: &str = "\0engram:[\"main\",\"bot\",\"dm\",\"persona\",\"x\"]";
    const THREE: &[&str] = &["第一句", "第二句", "第三句"];

    fn write(s: &Store, ns: &str, provider: &str, batch: &str, lines: &[&str]) -> Result<()> {
        let messages: Vec<_> = lines
            .iter()
            .enumerate()
            .map(|(i, line)| SourceMessage {
                occurred_at: None,
                id: i.to_string(),
                role: "user".into(),
                content: (*line).into(),
            })
            .collect();
        s.archive_batch(
            ns,
            batch,
            batch,
            &messages,
            None,
            Validity::default(),
            MemType::Factual,
            Some(&Actor {
                provider: provider.into(),
                account: "x".into(),
                display_name: "作者".into(),
                alias: String::new(),
            }),
            None,
            ProfileArchive {
                sample: true,
                ..Default::default()
            },
        )?;
        Ok(())
    }

    fn target(provider: &str) -> Target {
        let id = account_id("main", provider, "x");
        Target {
            person_id: id.clone(),
            target_id: id,
        }
    }

    #[test]
    fn report_counts_endpoints_before_discovery_and_sees_writer_commits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(&dir.path().join("report.db"), "main".into())?;
        s.settings.profiles.auto_create = true;
        s.settings.profiles.learning_enabled = false;
        s.settings.profiles.model_enabled = Some(false);
        let binding = serde_json::from_value(json!({"id":"bound","client":"bot","label":"绑定",
            "adapter":"bot","conversation":"dm","persona":"persona","sender":"x"}))?;
        let bound_id = binding_id("main", &binding);
        s.settings.social.bindings.push(binding);
        write(&s, NS, "demo", "first", &["ＡＢＣ", "abc ", "第二句"])?;
        write(&s, &NS.replace("dm", "group"), "demo", "extra", &["第三句"])?;
        write(&s, &NS.replace("\"x\"", "\"alt:x\""), "alt", "alt", THREE)?;
        write(
            &s,
            &NS.replace("main", "main2"),
            "outside",
            "outside",
            THREE,
        )?;
        s.people_link(&target("demo").target_id, &bound_id)?;

        let reader = s.open_report_reader()?.unwrap();
        let version = reader.profile_data_version()?;
        // Two accounts qualify. The linked binding has only two distinct local quotes.
        assert_eq!(
            reader.profile_progress()?,
            json!({
                "total":2,"learned":0,"pending":2,"running":0,"failed":0,"waiting":1,
                "excluded":0,"manual":0,"automatic":0,"in_flight":0,"retrying":0,
                "last_learned_at":null,"next_retry_at":null
            })
        );
        assert_eq!(reader.profile_data_version()?, version);
        assert!(s.exclude_profile(target("alt"), true)?);
        assert_ne!(reader.profile_data_version()?, version);
        let p = reader.profile_progress()?;
        assert_eq!(p["excluded"], 1);
        assert_eq!(p["pending"], 1);
        assert_eq!(p["waiting"], 1);
        Ok(())
    }

    #[test]
    fn leases_and_backoff_do_not_double_count_retries_or_valid_refreshes() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "main".into())?;
        s.settings.profiles.auto_create = true;
        write(&s, NS, "demo", "first", THREE)?;
        let job = Discovery::default().next(&s)?.unwrap();
        let p = s.profile_progress()?;
        assert_eq!(p["automatic"], 1);
        assert_eq!(p["running"], 1);
        assert_eq!(p["in_flight"], 1);
        assert!(!s.finish_profile_learning(job, None)?);
        let p = s.profile_progress()?;
        assert_eq!(p["failed"], 1);
        assert_eq!(p["retrying"], 1);
        assert!(p["next_retry_at"].as_i64().unwrap() > 0);

        s.db.execute("UPDATE person_profile_learning SET next_at=0", [])?;
        assert_eq!(s.profile_progress()?["pending"], 1);
        let job = s.next_profile_learning()?.unwrap();
        let p = s.profile_progress()?;
        assert_eq!(p["running"], 1);
        assert_eq!(p["retrying"], 0);
        assert!(p["next_retry_at"].is_null());
        assert!(s.finish_profile_learning(job, Some(("语气".into(), String::new())))?);
        let learned = s.profile_progress()?["last_learned_at"].as_i64().unwrap();
        s.settings.profiles.min_messages = 4;
        assert_eq!(s.profile_progress()?["learned"], 1);
        write(&s, NS, "demo", "extra", &["新增发言"])?;
        s.db.execute("UPDATE person_profile_learning SET next_at=0", [])?;
        let job = s.next_profile_learning()?.unwrap();
        let p = s.profile_progress()?;
        assert_eq!(p["in_flight"], 1);
        assert_eq!(p["running"], 0);
        assert_eq!(p["learned"], 1);
        assert!(!s.finish_profile_learning(job, None)?);
        let p = s.profile_progress()?;
        assert_eq!(p["total"], 1);
        assert_eq!(p["learned"], 1);
        assert_eq!(p["failed"], 0);
        assert_eq!(p["retrying"], 1);
        assert_eq!(p["last_learned_at"], learned);
        assert!(p["next_retry_at"].is_number());

        s.settings.profiles.auto_create = false;
        let p = s.profile_progress()?;
        assert_eq!(p["automatic"], 1);
        assert_eq!(p["total"], 0);
        assert_eq!(p["retrying"], 0);
        assert!(p["last_learned_at"].is_null() && p["next_retry_at"].is_null());
        Ok(())
    }

    #[test]
    fn manual_learning_tracks_revocation_but_manual_only_blocks_discovery() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "main".into())?;
        for (provider, learning) in [("demo", true), ("alt", false)] {
            write(&s, &NS.replace("dm", provider), provider, "first", THREE)?;
            assert!(s.save_profile(Edit {
                target: target(provider),
                revision: None,
                personality: "手写".into(),
                tone: String::new(),
                learning,
            })?);
        }
        let p = s.profile_progress()?;
        assert_eq!(p["manual"], 2);
        assert_eq!(p["pending"], 1);
        assert!(s.finish_profile_learning(
            s.next_profile_learning()?.unwrap(),
            Some(("偏好".into(), String::new()))
        )?);
        s.settings.profiles.auto_create = true;
        s.settings.profiles.learning_enabled = false;
        let p = s.profile_progress()?;
        assert_eq!(p["total"], 1);
        assert_eq!(p["learned"], 1);
        s.forget_batch(&NS.replace("dm", "demo"), "first")?;
        let p = s.profile_progress()?;
        assert!(p["last_learned_at"].is_null());
        assert_eq!(p["total"], 0);
        assert_eq!(p["waiting"], 1);
        write(&s, NS, "demo", "replacement", THREE)?;
        let p = s.profile_progress()?;
        assert_eq!(p["pending"], 1);
        assert_eq!(p["learned"], 0);
        assert_eq!(p["waiting"], 0);
        Ok(())
    }
}
