use super::*;
use crate::tools::MemoryTools;
use rusqlite::{Transaction, TransactionBehavior};

/// Each bounded pass is one transaction. A crash leaves the dirty rows queued.
pub(crate) async fn run(service: MemoryTools) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let settings = service.settings();
        if !settings.cognition.enabled || !settings.cognition.automatic {
            continue;
        }
        if let Err(err) = service.run_store(|s| s.consolidate(None)).await {
            crate::diagnostics::record("WARN", "记忆整理", format!("后台整理失败: {err}"));
        }
    }
}

impl Store {
    pub(crate) fn consolidate(&self, owner: Option<&str>) -> Result<usize> {
        let cfg = &self.settings.cognition;
        if !cfg.enabled || owner.is_none() && !cfg.automatic {
            return Ok(0);
        }
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let cutoff = now(&tx)?
            - if owner.is_none() {
                i64::from(cfg.idle_minutes) * 60
            } else {
                0
            };
        let pending=tx.prepare_cached("SELECT id,owner FROM cognition_events WHERE dirty_at<=?1 AND (?2 IS NULL OR owner=?2) ORDER BY dirty_at,id LIMIT 16")?
            .query_map(params![cutoff,owner],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        // The transaction freezes all source revisions. Only keep topic terms
        // for this pass, never the source text or an authorization across passes.
        let mut topics = std::collections::HashMap::new();
        for (id, who) in &pending {
            tx.execute("DELETE FROM cognition_links WHERE src=?1 OR dst=?1", [id])?;
            let Some(ev) = self.event(who, *id)? else {
                tx.execute("UPDATE cognition_events SET dirty_at=NULL,signature=NULL,digest=NULL,consolidated_at=NULL WHERE id=?1",[id])?;
                continue;
            };
            let digest = ev.summarize();
            tx.execute("UPDATE cognition_events SET dirty_at=NULL,consolidated_at=unixepoch(),signature=?2,digest=?3 WHERE id=?1",
                params![id,ev.signature(),serde_json::to_string(&digest)?])?;
            // Rebuild only direct local associations. No model calls while holding the writer.
            let candidates = topics.entry(who).or_insert_with(Vec::new);
            if candidates.is_empty() {
                for other in self.event_ids(who, &[], None)? {
                    if let Some(candidate) = self.event(who, other)? {
                        candidates.push((other, extract::terms(candidate.title())));
                    }
                }
            }
            let mut related = vec![];
            let terms = extract::terms(ev.title());
            for (other, topic) in candidates.iter() {
                if other == id {
                    continue;
                }
                let weight = extract::overlap(&terms, topic);
                if weight >= 0.26 {
                    related.push((*other, weight.min(1.0)))
                }
            }
            related.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (other, w) in related.into_iter().take(6) {
                tx.execute(
                    "INSERT OR REPLACE INTO cognition_links(src,dst,weight) VALUES(?,?,?)",
                    params![id, other, w],
                )?;
            }
        }
        tx.commit()?;
        Ok(pending.len())
    }
}
