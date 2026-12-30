//! Read-only coverage of learning endpoints, independent of directory merges and model availability.
use super::{Account, Result, Store, account_id, binding_id, learning, params};
use crate::store::namespace_bounds;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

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

#[derive(Default)]
struct Job<'a> {
    paused: Option<&'static str>,
    due: bool,
    running: bool,
    failed: bool,
    next_at: Option<i64>,
    learned_at: Option<i64>,
    evidence: &'a str,
    inconclusive_hash: Option<&'a str>,
    label: &'a str,
}

// Only this projection leaves the report reader. Never serialize references,
// message contents, model output, or the directory's unrelated identities.
#[derive(Serialize)]
struct Detail {
    target_id: String,
    label: String,
    samples: usize,
    missing: usize,
    learned_count: usize,
    learned_stage: Option<&'static str>,
    status: &'static str,
    queued: bool,
    paused: Option<&'static str>,
    learned_at: Option<i64>,
    invalidated: bool,
    changed: bool,
    inconclusive: bool,
    next_at: Option<i64>,
}

struct Details<'a> {
    labels: HashMap<String, String>,
    q: String,
    status: &'a str,
    rows: Vec<Detail>,
}

impl Details<'_> {
    fn include(&self, row: &Detail) -> bool {
        match self.status {
            "" => true,
            "invalidated" => row.invalidated,
            "learned" => row.learned_at.is_some(),
            "empty" => row.samples == 0,
            "waiting" => matches!(row.status, "empty" | "waiting"),
            "paused" => row.paused.is_some() && row.status != "excluded",
            other => row.status == other,
        }
    }
}

struct Report<'a> {
    store: &'a Store,
    counts: Progress,
    details: Option<Details<'a>>,
}

impl Report<'_> {
    fn record(&mut self, id: &str, account: Option<&Account>, job: Job<'_>) -> Result<()> {
        // Individual opt-outs and disabled automatic jobs are outside the
        // denominator. A global pause does not change coverage.
        let active = job.paused.is_none();
        if !active && self.details.is_none() {
            return Ok(());
        }
        let learned_count = if job.learned_at.is_some() {
            self.store.valid_evidence_count(id, job.evidence)?
        } else {
            0
        };
        let learned = learned_count > 0;
        let p = &mut self.counts;
        if active {
            if job.running {
                p.in_flight += 1;
            } else if job.failed {
                p.retrying += 1;
                if let Some(next) = job.next_at {
                    p.next_retry_at = Some(p.next_retry_at.map_or(next, |t| t.min(next)));
                }
            }
            // A valid previous result still covers an update or retry.
            if learned {
                p.learned += 1;
                p.last_learned_at = p.last_learned_at.max(job.learned_at);
            } else if job.running {
                p.running += 1;
            } else if job.failed {
                p.failed += 1;
            }
        }
        let count_samples = active && !learned && !job.running && !job.failed;
        if !count_samples && self.details.is_none() {
            return Ok(());
        }
        let (samples, evidence) = self.store.profile_evidence(id, account)?;
        let settings = &self.store.settings;
        let missing = settings.profiles.min_messages.saturating_sub(samples.len());
        let inconclusive = missing == 0
            && job
                .inconclusive_hash
                .is_some_and(|hash| hash == super::evidence::digest(&evidence));
        if count_samples {
            if missing == 0 && !inconclusive {
                p.pending += 1;
            } else {
                p.waiting += 1;
            }
        }
        let Some(details) = &mut self.details else {
            return Ok(());
        };
        let label = details.labels.remove(id).unwrap_or_else(|| {
            if let Some(a) = account {
                format!("{} / {}", a.provider, a.account)
            } else if !job.label.is_empty() {
                job.label.to_owned()
            } else {
                format!("已移除的身份 · {id}")
            }
        });
        if !details.q.is_empty()
            && !label.to_lowercase().contains(&details.q)
            && !id.contains(&details.q)
        {
            return Ok(());
        }
        let paused = job.paused.or_else(|| {
            if !settings.profiles.learning_enabled {
                Some("global")
            } else if !settings.profile_model_enabled() {
                Some("model")
            } else {
                None
            }
        });
        // Retain the underlying queue state for the dashboard filters even
        // when the whole worker is paused. Individual opt-outs have no queue.
        let status = if job.paused == Some("excluded") {
            "excluded"
        } else if job.paused.is_some() {
            "paused"
        } else if job.running {
            "running"
        } else if job.failed {
            "failed"
        } else if learned {
            "learned"
        } else if samples.is_empty() {
            "empty"
        } else if missing > 0 || inconclusive {
            "waiting"
        } else {
            "pending"
        };
        let row = Detail {
            target_id: id.to_owned(),
            label,
            samples: samples.len(),
            missing,
            learned_count,
            learned_stage: super::stage(learned_count),
            status,
            queued: paused.is_none() && job.due && status == "pending",
            paused,
            learned_at: job.learned_at.filter(|_| learned),
            invalidated: job.learned_at.is_some() && !learned,
            changed: learned && evidence != job.evidence,
            inconclusive,
            next_at: job.next_at.filter(|_| !job.running),
        };
        if details.include(&row) {
            details.rows.push(row);
        }
        Ok(())
    }
}

impl Store {
    fn profile_candidates(&self) -> Result<BTreeMap<String, Option<Account>>> {
        let base = self.namespace();
        let mut candidates = BTreeMap::new();
        for binding in &self.settings.social.bindings {
            candidates.insert(binding_id(base, binding), None);
        }
        // Use the same indexed namespace range as Discovery. Multiple conversations
        // can belong to one account, whose evidence already combines those scopes.
        let (low, high) = namespace_bounds(base)?;
        let mut stmt = self.db.prepare_cached(
            "SELECT provider,account FROM actors WHERE namespace>CAST(?1 AS TEXT)
             AND namespace<CAST(?2 AS TEXT)
             UNION SELECT DISTINCT provider,account FROM profile_authors WHERE base=?3
             UNION SELECT DISTINCT provider,account FROM profile_observations WHERE base=?3",
        )?;
        let mut rows = stmt.query(params![low, high, base])?;
        while let Some(row) = rows.next()? {
            let account = Account {
                provider: row.get(0)?,
                account: row.get(1)?,
            };
            let id = account_id(base, &account.provider, &account.account);
            candidates.insert(id, Some(account));
        }
        Ok(candidates)
    }

    /// Compare only on the same report connection. Commits on other connections
    /// advance this value, while time-based evidence and lease expiry still need a TTL.
    pub(crate) fn profile_data_version(&self) -> Result<i64> {
        Ok(self
            .db
            .pragma_query_value(None, "data_version", |row| row.get(0))?)
    }

    pub(crate) fn profile_progress(&self) -> Result<Value> {
        self.profile_report(None)
    }

    pub(crate) fn profile_progress_details(
        &self,
        page: usize,
        size: usize,
        q: &str,
        status: &str,
    ) -> Result<Value> {
        self.profile_report(Some((page, size, q, status)))
    }

    fn profile_report(&self, query: Option<(usize, usize, &str, &str)>) -> Result<Value> {
        let snapshot = self.db.unchecked_transaction()?;
        let base = self.namespace();
        let auto = self.settings.profiles.auto_create;
        let details = if let Some((_, _, q, status)) = query {
            Some(Details {
                labels: self.directory()?.labels,
                q: q.trim().to_lowercase(),
                status,
                rows: Vec::new(),
            })
        } else {
            None
        };
        let mut report = Report {
            store: self,
            counts: Progress::default(),
            details,
        };
        let mut candidates = if auto || query.is_some() {
            self.profile_candidates()?
        } else {
            BTreeMap::new()
        };
        let mut excluded = snapshot
            .prepare_cached("SELECT target_id FROM person_profile_exclusions WHERE base=?1")?;
        for row in excluded.query_map([base], |r| r.get::<_, String>(0))? {
            let id = row?;
            report.counts.excluded += 1;
            let account = candidates.remove(&id).flatten();
            report.record(
                &id,
                account.as_ref(),
                Job {
                    paused: Some("excluded"),
                    ..Default::default()
                },
            )?;
        }
        let now: i64 = snapshot.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
        let mut stmt = snapshot.prepare_cached(
            "SELECT p.target_id,p.label,p.automatic,l.next_at,l.lease IS NOT NULL AS leased,
                    l.failures,l.learned_at,l.evidence,l.provider,l.account,l.enabled,l.inconclusive_hash
             FROM person_profiles p LEFT JOIN person_profile_learning l
               ON l.base=p.base AND l.target_id=p.target_id
             WHERE p.base=?1",
        )?;
        let mut rows = stmt.query([base])?;
        while let Some(row) = rows.next()? {
            let automatic = row.get::<_, bool>("automatic")?;
            if automatic {
                report.counts.automatic += 1;
            } else {
                report.counts.manual += 1;
            }
            let id = row.get_ref("target_id")?.as_str()?;
            // Graph-only manual notes are never learning endpoints.
            if !id.starts_with("a_") && !id.starts_with("b_") {
                continue;
            }
            let account = learning::account_from_row(row)?.or(candidates.remove(id).flatten());
            let paused = if automatic && !auto {
                Some("auto")
            } else if row.get::<_, Option<bool>>("enabled")? != Some(true) {
                Some("manual")
            } else {
                None
            };
            let deadline = row.get::<_, Option<i64>>("next_at")?;
            let next_at = deadline.filter(|&t| t > now);
            // A new lease retains the previous failure count until completion.
            let running = next_at.is_some() && row.get::<_, bool>("leased")?;
            let job = Job {
                paused,
                due: deadline.is_some_and(|t| t <= now),
                running,
                next_at,
                failed: next_at.is_some() && !running && row.get::<_, i64>("failures")? > 0,
                learned_at: row.get("learned_at")?,
                evidence: row.get_ref("evidence")?.as_str_or_null()?.unwrap_or(""),
                inconclusive_hash: row.get_ref("inconclusive_hash")?.as_str_or_null()?,
                label: row.get_ref("label")?.as_str()?,
            };
            report.record(id, account.as_ref(), job)?;
        }
        for (id, account) in candidates {
            report.record(
                &id,
                account.as_ref(),
                Job {
                    paused: (!auto).then_some("auto"),
                    ..Default::default()
                },
            )?;
        }
        let mut progress = report.counts;
        progress.total = progress.learned + progress.pending + progress.running + progress.failed;
        let mut result = serde_json::to_value(progress)?;
        if let (Some(mut details), Some((page, size, _, _))) = (report.details, query) {
            details.rows.sort_unstable_by(|a, b| {
                a.label
                    .cmp(&b.label)
                    .then_with(|| a.target_id.cmp(&b.target_id))
            });
            let total = details.rows.len();
            let page = page.min(total.div_ceil(size).max(1));
            let start = (page - 1) * size;
            result["details_total"] = total.into();
            result["page"] = page.into();
            result["page_size"] = size.into();
            result["details"] =
                serde_json::to_value(&details.rows[start..total.min(start + size)])?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Discovery, Draft, Edit, Target};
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
            ProfileArchive::default(),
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
    fn observed_speaker_has_one_row_across_sample_sources() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "main".into())?;
        s.settings.profiles.auto_create = true;
        s.settings.profiles.model_enabled = Some(false);
        let mut actor = Actor {
            provider: "demo".into(),
            account: "x".into(),
            display_name: "小云".into(),
            alias: String::new(),
        };
        s.observe_profile("owner", NS, &actor, "1", "第一句", None)?;
        actor.display_name.clear();
        s.observe_profile("owner", NS, &actor, "2", "第二句", None)?;
        let observed = s.profile_progress_details(1, 10, "小云", "paused")?;
        let row = &observed["details"][0];
        assert_eq!(row["label"], "小云 · demo / x");
        assert_eq!(row["samples"], 2);
        assert_eq!(row["paused"], "model");
        assert!(!observed.to_string().contains("第一句"));
        write(&s, NS, "demo", "one", THREE)?;
        let both = s.profile_progress_details(1, 10, "", "")?;
        assert_eq!(both["details_total"], 1);
        assert_eq!(both["details"][0]["samples"], 3);
        assert_eq!(both["pending"], 1);
        Ok(())
    }

    #[test]
    fn ordinary_archives_wake_waiting_profiles_and_progress_tracks_actual_retractions() -> Result<()>
    {
        let s = Store::open(Path::new(":memory:"), "main".into())?;
        write(&s, NS, "demo", "early", &THREE[..2])?;
        assert!(s.save_profile(Edit {
            target: target("demo"),
            revision: None,
            personality: "手写".into(),
            tone: String::new(),
            learning: true,
        })?);
        assert!(s.next_profile_learning()?.is_none());
        let before = s.profile_progress_details(1, 10, "", "waiting")?;
        assert_eq!(before["details"][0]["samples"], 2);
        assert_eq!(before["details"][0]["missing"], 1);
        assert!(before["details"][0]["next_at"].is_number());
        write(&s, NS, "demo", "later", &THREE[2..])?;
        assert_eq!(s.profile_progress()?["pending"], 1);
        let job = s
            .next_profile_learning()?
            .expect("new archive ends the idle wait");
        assert_eq!(job.samples, ["第三句", "第二句", "第一句"]);
        assert!(
            s.finish_profile_learning(job, Some(Draft::Impression("偏好".into(), String::new())))?
        );
        for flag in [1, 0] {
            s.db.execute("UPDATE memory_batches SET profile_sample=?1", [flag])?;
            let report = s.profile_progress_details(1, 10, "", "learned")?;
            assert_eq!(report["learned"], 1);
            let row = &report["details"][0];
            assert_eq!(row["samples"], 3);
            assert_eq!(row["learned_count"], 3);
            assert_eq!(row["changed"], false);
            assert_eq!(row["invalidated"], false);
        }
        assert!(s.forget_batch(NS, "later")?.deleted);
        let lost = s.profile_progress_details(1, 10, "", "invalidated")?;
        assert_eq!(lost["learned"], 0);
        assert_eq!(lost["waiting"], 1);
        assert_eq!(lost["details"][0]["samples"], 2);
        assert_eq!(lost["details"][0]["missing"], 1);
        assert_eq!(lost["details"][0]["learned_count"], 0);
        Ok(())
    }

    #[test]
    fn details_page_filters_endpoints_without_returning_samples() -> Result<()> {
        let mut s = Store::open(Path::new(":memory:"), "main".into())?;
        s.settings.profiles.auto_create = true;
        s.settings.profiles.model_enabled = Some(true);
        write(&s, NS, "demo", "first", &["ＡＢＣ", "abc ", "第二句"])?;
        write(&s, &NS.replace("dm", "other"), "alt", "extra", THREE)?;
        write(&s, &NS.replace("main", "main2"), "outside", "other", THREE)?;
        s.settings.social.bindings.push(serde_json::from_value(
            json!({"id":"empty","client":"bot","label":"小空",
            "adapter":"bot","conversation":"empty","persona":"persona","sender":"x"}),
        )?);
        let first = s.profile_progress_details(1, 2, "", "")?;
        let second = s.profile_progress_details(2, 2, "", "")?;
        assert_eq!(first["details_total"], 3);
        assert_eq!(first["details"].as_array().unwrap().len(), 2);
        assert_eq!(second["details"].as_array().unwrap().len(), 1);
        assert!(
            !first["details"]
                .as_array()
                .unwrap()
                .contains(&second["details"][0])
        );
        for page in [&first, &second] {
            assert_eq!(page["pending"], 1);
            assert_eq!(page["waiting"], 2);
            for secret in ["ＡＢＣ", "第二句", "outside", "evidence", "namespace"] {
                assert!(!page.to_string().contains(secret));
            }
        }
        let result = s.profile_progress_details(8, 2, " DEMO ", "waiting")?;
        assert_eq!(result["page"], 1);
        assert_eq!(result["details_total"], 1);
        let row = &result["details"][0];
        assert_eq!(row["target_id"], target("demo").target_id);
        assert!(row["label"].as_str().unwrap().contains("作者"));
        assert_eq!(row["samples"], 2);
        assert_eq!(row["missing"], 1);
        let empty = s.profile_progress_details(1, 2, "小空", "empty")?;
        assert_eq!(empty["details"][0]["status"], "empty");
        assert_eq!(empty["details"][0]["missing"], 3);
        let new = s.profile_progress_details(1, 2, "", "pending")?;
        assert_eq!(new["details"][0]["queued"], false);
        assert!(s.exclude_profile(target("alt"), true)?);
        let excluded = s.profile_progress_details(1, 2, "", "excluded")?;
        assert_eq!(excluded["details"][0]["samples"], 3);
        assert_eq!(excluded["total"], 0);
        s.settings.profiles.auto_create = false;
        let off = s.profile_progress_details(1, 2, "demo", "paused")?;
        assert_eq!(off["details"][0]["paused"], "auto");
        assert_eq!(off["waiting"], 0);
        assert!(s.profile_progress()?.get("details").is_none());
        Ok(())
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
        s.settings.profiles.model_enabled = Some(true);
        write(&s, NS, "demo", "first", THREE)?;
        let job = Discovery::default().next(&s)?.unwrap();
        let p = s.profile_progress()?;
        assert_eq!(p["automatic"], 1);
        assert_eq!(p["running"], 1);
        assert_eq!(p["in_flight"], 1);
        let running = s.profile_progress_details(1, 10, "", "running")?;
        assert_eq!(running["details"][0]["samples"], 3);
        assert!(running["details"][0]["next_at"].is_null());
        assert!(!s.finish_profile_learning(job, None)?);
        let p = s.profile_progress()?;
        assert_eq!(p["failed"], 1);
        assert_eq!(p["retrying"], 1);
        assert!(p["next_retry_at"].as_i64().unwrap() > 0);

        s.db.execute("UPDATE person_profile_learning SET next_at=0", [])?;
        assert_eq!(s.profile_progress()?["pending"], 1);
        let queued = s.profile_progress_details(1, 10, "", "pending")?;
        assert_eq!(queued["details"][0]["queued"], true);
        let job = s.next_profile_learning()?.unwrap();
        let p = s.profile_progress()?;
        assert_eq!(p["running"], 1);
        assert_eq!(p["retrying"], 0);
        assert!(p["next_retry_at"].is_null());
        assert!(
            s.finish_profile_learning(job, Some(Draft::Impression("语气".into(), String::new())))?
        );
        let learned = s.profile_progress()?["last_learned_at"].as_i64().unwrap();
        let initial = s.profile_progress_details(1, 10, "", "learned")?;
        assert_eq!(initial["details"][0]["changed"], false);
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
        let retry = s.profile_progress_details(1, 10, "", "failed")?;
        assert_eq!(retry["details"][0]["learned_at"], learned);
        assert_eq!(retry["details"][0]["changed"], true);
        assert_eq!(retry["details"][0]["next_at"], p["next_retry_at"]);
        assert_eq!(
            s.profile_progress_details(1, 10, "", "learned")?["details_total"],
            1
        );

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
            Some(Draft::Impression("偏好".into(), String::new()))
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
        let lost = s.profile_progress_details(1, 10, "", "invalidated")?;
        assert_eq!(lost["details_total"], 1);
        assert_eq!(lost["details"][0]["samples"], 0);
        assert_eq!(lost["details"][0]["paused"], "global");
        assert!(lost["details"][0]["learned_at"].is_null());
        let manual = s.profile_progress_details(1, 10, "alt", "paused")?;
        assert_eq!(manual["details"][0]["paused"], "manual");
        assert_eq!(manual["details"][0]["samples"], 3);
        write(&s, NS, "demo", "replacement", THREE)?;
        let p = s.profile_progress()?;
        assert_eq!(p["pending"], 1);
        assert_eq!(p["learned"], 0);
        assert_eq!(p["waiting"], 0);
        let waiting = s.profile_progress_details(1, 10, "", "pending")?;
        assert_eq!(waiting["details"][0]["paused"], "global");
        assert_eq!(waiting["details"][0]["queued"], false);
        Ok(())
    }
}
