//! A projection of explicitly selected evidence. No text from another namespace,
//! account alias, assistant reply, inferred identity or history grant is learned here.
mod extract;
mod recall;
mod sleep;
#[cfg(test)]
mod tests;

use super::{Memory, SourceMessage, Store, normalized_content};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub(crate) use recall::Context;
pub(crate) use sleep::run;
const DAY: i64 = 86400;
const WINDOW: usize = 64;

#[derive(Deserialize)]
pub(crate) struct Rating {
    id: i64,
    revision: i64,
    request_id: String,
    action: String,
    source_seq: Option<i64>,
}
impl Rating {
    pub(crate) fn valid(&self) -> bool {
        self.id > 0
            && self.revision > 0
            && super::actors::valid_identifier(&self.request_id, 128)
            && match self.action.as_str() {
                "used" | "irrelevant" | "helpful" => self.source_seq.is_none(),
                "confirmed" | "contradicted" => self.source_seq.is_some_and(|s| s > 0),
                _ => false,
            }
    }
}

impl Store {
    pub(crate) fn rate_event(&self, owner: &str, r: &Rating) -> Result<Option<bool>> {
        let tx = self.db.unchecked_transaction()?;
        let replay=tx.query_row("SELECT event_id=?3 AND revision=?4 AND action=?5 AND proof IS ?6 FROM cognition_feedback WHERE owner=?1 AND request_id=?2",
            params![owner,r.request_id,r.id,r.revision,r.action,r.source_seq],|row|row.get::<_,bool>(0)).optional()?;
        if let Some(same) = replay {
            return Ok(same.then_some(false));
        }
        let Some(ev) = self.event(owner, r.id)? else {
            return Ok(None);
        };
        if ev.revision != r.revision {
            return Ok(None);
        }
        let proof = if let Some(seq) = r.source_seq {
            if seq <= ev.traces.iter().filter_map(|t| t.seq).max().unwrap_or(0) {
                return Ok(None);
            }
            let active = self.typed_active_on("m", "NULL", false);
            let Some(revision)=tx.query_row(&format!("SELECT m.revision FROM memory_sources s JOIN memory_batches b USING(namespace,batch_id)
                JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace JOIN actors a ON a.node_id=s.actor_node_id
                WHERE s.seq=?1 AND s.role='user' AND b.origin=?2 AND b.multi_author=0 AND a.namespace=m.namespace
                AND a.provider=json_extract(?2,'$[8]') AND a.account=json_extract(?2,'$[9]') AND {active}
                AND coalesce(s.occurred_at,unixepoch()) BETWEEN ?3 AND unixepoch()
                AND EXISTS (SELECT 1 FROM graph_edges g WHERE g.source_id=a.node_id AND g.memory_id=m.id
                AND g.method='actor' AND g.revision=m.revision)"),params![seq,owner,ev.last().at],|row|row.get::<_,i64>(0)).optional()? else {return Ok(None)};
            Some(revision)
        } else {
            None
        };
        tx.execute("INSERT INTO cognition_feedback(owner,request_id,event_id,revision,action,proof,proof_revision,signature) VALUES(?,?,?,?,?,?,?,?)",
            params![owner,r.request_id,r.id,r.revision,r.action,r.source_seq,proof,ev.signature()])?;
        tx.commit()?;
        Ok(Some(true))
    }
}

#[derive(Serialize, Deserialize)]
struct Signal {
    title: String,
    kind: String,
    status: String,
    emotion: Option<String>,
    polarity: i8,
    correction: bool,
    uncertain: bool,
    #[serde(default)]
    temporary_choice: bool,
}

struct Trace {
    id: i64,
    memory: i64,
    at: i64,
    seq: Option<i64>,
    text: String,
    signal: Signal,
    dependent: bool,
    key: Option<String>,
}

struct Event {
    id: i64,
    revision: i64,
    traces: Vec<Trace>,
    digest: Option<Digest>,
    rating: Option<String>,
    relevance: Option<String>,
    confirmed_at: Option<i64>,
    helpful_count: usize,
    uses: usize,
    last_use: Option<i64>,
}

impl Event {
    fn first(&self) -> &Trace {
        &self.traces[0]
    }
    fn last(&self) -> &Trace {
        self.traces.last().unwrap()
    }
    fn open(&self) -> bool {
        matches!(self.first().signal.kind.as_str(), "episode" | "goal")
            && matches!(self.last().signal.status.as_str(), "planned" | "ongoing")
    }
    fn signature(&self) -> String {
        self.traces
            .iter()
            .map(|t| t.id.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
    fn title(&self) -> &str {
        if self.first().key.is_some() {
            &self.last().signal.title
        } else {
            &self.first().signal.title
        }
    }
}

fn clip(text: &str, n: usize) -> String {
    text.trim().chars().take(n).collect()
}
fn now(db: &rusqlite::Connection) -> Result<i64> {
    Ok(db.query_row("SELECT unixepoch()", [], |r| r.get(0))?)
}
pub(crate) fn mcp_owner(namespace: &str) -> String {
    serde_json::json!(["mcp", namespace]).to_string()
}

impl Store {
    // Events are bounded. Old events outside the active window are reached through
    // ordinary full-text/vector results or a specific stable attribute, never a global scan.
    fn event_ids(&self, owner: &str, seeds: &[i64], key: Option<&str>) -> Result<Vec<i64>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id FROM (SELECT id FROM cognition_events WHERE owner=?1 ORDER BY last_at DESC,id DESC LIMIT 64)
             UNION SELECT event_id FROM cognition_traces t JOIN cognition_events e ON e.id=t.event_id
               WHERE t.memory_id IN (SELECT value FROM json_each(?2)) AND e.owner=?1
             UNION SELECT event_id FROM cognition_traces t JOIN cognition_events e ON e.id=t.event_id
               WHERE t.topic_key=?3 AND e.owner=?1 ORDER BY 1 DESC LIMIT 96")?;
        Ok(stmt
            .query_map(params![owner, serde_json::to_string(seeds)?, key], |r| {
                r.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn event(&self, owner: &str, id: i64) -> Result<Option<Event>> {
        let meta = self
            .db
            .prepare_cached(
                "SELECT revision, signature,digest FROM cognition_events WHERE owner=?1 AND id=?2",
            )?
            .query_row(params![owner, id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .optional()?;
        let Some((revision, signature, digest)) = meta else {
            return Ok(None);
        };
        let active = self.typed_active_on("m", "NULL", false);
        let mut stmt=self.db.prepare_cached(&format!(
            "SELECT t.id,m.id,t.occurred_at,t.source_seq,substr(coalesce(s.content,m.content),1,512),t.signal,t.dependent,t.topic_key
             FROM cognition_traces t JOIN memories m ON m.id=t.memory_id AND m.revision=t.memory_revision
             LEFT JOIN memory_sources s ON s.seq=t.source_seq AND s.namespace=m.namespace
             LEFT JOIN memory_batches b ON b.namespace=s.namespace AND b.batch_id=s.batch_id AND b.memory_id=m.id
             WHERE t.event_id=?1 AND m.namespace=json_extract(?2,'$[1]') AND {active} AND t.occurred_at<=unixepoch()
             AND ((t.source_seq IS NULL AND json_array_length(?2)=2 AND json_extract(?2,'$[0]')='mcp')
               OR (s.role='user' AND b.origin=?2 AND b.multi_author=0 AND EXISTS(
                SELECT 1 FROM actors a JOIN graph_edges g ON g.source_id=a.node_id
                WHERE a.node_id=s.actor_node_id AND a.namespace=m.namespace AND a.provider=json_extract(?2,'$[8]')
                  AND a.account=json_extract(?2,'$[9]') AND g.memory_id=m.id AND g.revision=m.revision AND g.method='actor')))
             ORDER BY t.occurred_at,t.id"))?;
        let mut rows = stmt.query(params![id, owner])?;
        let mut traces = Vec::new();
        while let Some(r) = rows.next()? {
            let dependent: bool = r.get(6)?;
            if dependent && traces.is_empty() {
                continue;
            }
            traces.push(Trace {
                id: r.get(0)?,
                memory: r.get(1)?,
                at: r.get(2)?,
                seq: r.get(3)?,
                text: r.get(4)?,
                signal: serde_json::from_str(r.get_ref(5)?.as_str()?)?,
                dependent,
                key: r.get(7)?,
            });
        }
        if traces.is_empty() {
            return Ok(None);
        }
        let mut ev = Event {
            id,
            revision,
            traces,
            digest: None,
            rating: None,
            relevance: None,
            confirmed_at: None,
            helpful_count: 0,
            uses: 0,
            last_use: None,
        };
        if let (Some(sig), Some(data)) = (signature, digest)
            && ev.signature() == sig
        {
            ev.digest = Some(serde_json::from_str(&data)?);
        }
        {
            let mut ratings=self.db.prepare_cached(&format!("SELECT f.action,f.created_at FROM cognition_feedback f WHERE f.event_id=?1 AND f.revision=?2 AND f.signature=?3
                AND (f.proof IS NULL OR EXISTS(SELECT 1 FROM memory_sources s JOIN memory_batches b USING(namespace,batch_id)
                JOIN memories m ON m.id=b.memory_id AND m.namespace=b.namespace
                WHERE s.seq=f.proof AND s.role='user' AND b.origin=f.owner AND m.revision=f.proof_revision AND {active}
                AND EXISTS(SELECT 1 FROM graph_edges g WHERE g.memory_id=m.id AND g.revision=m.revision
                    AND g.source_id=s.actor_node_id AND g.method='actor')))
                ORDER BY f.created_at DESC,f.rowid DESC"))?;
            let mut rows = ratings.query(params![id, revision, ev.signature()])?;
            while let Some(row) = rows.next()? {
                let action: String = row.get(0)?;
                if !self.settings.features.feedback_ranking
                    && !matches!(action.as_str(), "confirmed" | "contradicted")
                {
                    continue;
                }
                if action == "used" {
                    ev.uses += 1;
                    ev.last_use.get_or_insert(row.get(1)?);
                } else if matches!(action.as_str(), "helpful" | "irrelevant") {
                    ev.helpful_count += usize::from(action == "helpful");
                    ev.relevance.get_or_insert(action);
                } else if ev.rating.is_none() {
                    if action == "confirmed" {
                        ev.confirmed_at = Some(row.get(1)?);
                    }
                    ev.rating = Some(action);
                }
            }
        }
        Ok(Some(ev))
    }

    /// Runs inside archive_batch's transaction. MCP uses the just-written namespace
    /// record itself as evidence. A replay never adds a second observation.
    pub(super) fn capture_trace(
        &self,
        owner: &str,
        memory: &Memory,
        source: Option<(i64, &SourceMessage)>,
    ) -> Result<()> {
        if !self.settings.cognition.enabled {
            return Ok(());
        }
        let seq = source.map(|s| s.0);
        if seq.is_none()
            && self
                .db
                .prepare_cached(
                    "SELECT 1 FROM cognition_traces WHERE memory_id=? AND source_seq IS NULL",
                )?
                .exists([memory.id])?
        {
            return Ok(());
        }
        let text = clip(source.map_or(&memory.content, |s| &s.1.content), 512);
        let Some(s) = extract::extract(&text) else {
            return Ok(());
        };
        let clock = now(&self.db)?;
        let at = source.and_then(|s| s.1.occurred_at).unwrap_or(clock);
        if at > clock + 300 {
            return Ok(());
        }
        let vague = extract::vague(&text);
        let uncertain = extract::uncertain(&text);
        let mut matches = Vec::new();
        for id in self.event_ids(owner, &[], s.key.as_deref())? {
            let Some(ev) = self.event(owner, id)? else {
                continue;
            };
            let age = at - ev.last().at;
            if ev.traces.len() >= WINDOW || ev.rating.as_deref() == Some("contradicted") {
                continue;
            }
            let same_key = s.key.is_some() && ev.first().key == s.key;
            if same_key && !uncertain && !ev.last().signal.uncertain {
                matches.push((2.0, id));
                break;
            }
            if s.temporary_choice
                || age < 0
                || age > i64::from(self.settings.cognition.focus_days) * DAY
                || !ev.open()
                || s.key.is_some()
                || (uncertain && s.status != "resolved")
                || ev.last().signal.uncertain
            {
                continue;
            }
            if vague
                || s.status == "resolved"
                    && age < 3600
                    && !s.recurrence
                    && extract::implicit_result(&text)
            {
                matches.push((0.25, id));
            }
            if !vague && !s.recurrence {
                let sim = extract::similarity(&s.title, ev.title());
                if sim >= 0.5 && !extract::different_incidents(&ev.last().text, &text) {
                    matches.retain(|m| m.1 != id);
                    matches.push((sim, id));
                }
            }
        }
        matches.sort_by(|a, b| b.0.total_cmp(&a.0));
        let best = matches
            .first()
            .filter(|m| matches.get(1).is_none_or(|n| m.0 - n.0 >= 0.12));
        if vague && best.is_none() {
            return Ok(());
        }
        let dependent = best.is_some_and(|m| m.0 < 0.5);
        let id = if let Some(&(_, id)) = best {
            self.db.execute("UPDATE cognition_events SET revision=revision+1,last_at=max(last_at,?2),dirty_at=?3,signature=NULL,digest=NULL,consolidated_at=NULL WHERE id=?1",params![id,at,clock])?;
            self.db
                .execute("DELETE FROM cognition_links WHERE src=?1 OR dst=?1", [id])?;
            id
        } else {
            self.db.execute(
                "INSERT INTO cognition_events(owner,last_at,dirty_at) VALUES(?1,?2,?3)",
                params![owner, at, clock],
            )?;
            self.db.last_insert_rowid()
        };
        let signal = Signal {
            title: clip(&s.title, 64),
            kind: s.kind.into(),
            status: s.status.into(),
            emotion: s.emotion.map(str::to_owned),
            polarity: s.polarity,
            correction: s.correction,
            uncertain,
            temporary_choice: s.temporary_choice,
        };
        self.db.execute("INSERT INTO cognition_traces(event_id,memory_id,memory_revision,source_seq,signal,topic_key,occurred_at,dependent) VALUES(?,?,?,?,?,?,?,?)",
            params![id,memory.id,memory.revision,seq,serde_json::to_string(&signal)?,s.key,at,dependent])?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Digest {
    summary: String,
    distinct: usize,
    conflict: bool,
    changed: bool,
    emotions: Vec<String>,
}

impl Event {
    fn summarize(&self) -> Digest {
        let mut seen = HashSet::new();
        let mut emotions = Vec::new();
        let mut changed = false;
        let mut conflict = false;
        let mut polarity = 0;
        let mut previous_fact = None;
        for trace in &self.traces {
            let s = &trace.signal;
            if let Some(emotion) = &s.emotion
                && emotions.last() != Some(emotion)
            {
                emotions.push(emotion.clone())
            }
            let fact_changed = s.kind == "fact" && previous_fact.is_some_and(|old| old != s.title);
            if s.kind == "fact" {
                previous_fact = Some(s.title.as_str());
            }
            if s.correction
                || fact_changed
                || (s.polarity != 0 && polarity != 0 && polarity != s.polarity)
            {
                changed |= !seen.is_empty();
                conflict = !s.correction;
                seen.clear();
            }
            if s.polarity != 0 {
                polarity = s.polarity;
            }
            seen.insert(normalized_content(&trace.text));
        }
        let last = self.last();
        let summary = if self.traces.len() == 1 || last.key.is_some() || changed {
            clip(&last.text, 240)
        } else {
            let mut parts = vec![clip(&self.first().text, 80)];
            if self.traces.len() > 2 {
                parts.push(clip(&self.traces[self.traces.len() - 2].text, 64));
            }
            parts.push(clip(&last.text, 88));
            parts.dedup();
            parts.join(" → ")
        };
        Digest {
            summary,
            distinct: seen.len(),
            conflict,
            changed,
            emotions: emotions
                .into_iter()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect(),
        }
    }
}
