use super::*;
use crate::store::{SearchOptions, SearchResult};
use std::collections::BTreeMap;

#[derive(Serialize)]
pub(crate) struct Context {
    state: &'static str,
    items: Vec<Item>,
    #[serde(skip)]
    withheld: HashSet<i64>,
}

impl Context {
    pub(crate) fn filter_joint(
        &self,
        summaries: &mut SearchResult,
        sources: &mut crate::store::SourceSearchResult,
        ranked: &mut Vec<crate::store::joint::RankedMemory>,
    ) {
        if self.withheld.is_empty() {
            return;
        }
        self.filter(summaries);
        ranked.retain(|h| !self.withheld.contains(&h.memory_id));
        sources
            .hits
            .retain(|h| !self.withheld.contains(&h.memory_id));
        sources.used_chars = sources.hits.iter().map(|h| h.snippet.chars().count()).sum();
    }
    // A single summary can cover multiple turns. Do not expose the whole batch
    // as a present-day fact when any of its claims has been corrected.
    pub(crate) fn filter(&self, result: &mut SearchResult) {
        if self.withheld.is_empty() {
            return;
        }
        result
            .hits
            .retain(|h| !self.withheld.contains(&h.memory.id()));
        result.used_chars = result
            .hits
            .iter()
            .map(|h| match &h.memory {
                crate::store::SearchMemory::Full(m) => m.content.chars().count(),
                crate::store::SearchMemory::Compact { .. } => h.snippet.chars().count(),
            })
            .sum();
    }
}

#[derive(Serialize)]
struct Item {
    id: i64,
    revision: i64,
    title: String,
    summary: String,
    kind: String,
    status: String,
    started_at: i64,
    last_at: i64,
    confidence: f64,
    attribution: &'static str,
    shared_milestone: bool,
    last_confirmed_days: Option<i64>,
    completeness: f64,
    conflicting: bool,
    changed: bool,
    inferred_link: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    emotion: Option<String>,
    emotions: Vec<String>,
    evidence_count: usize,
    distinct_count: usize,
    evidence: Vec<Reference>,
    tier: &'static str,
    strength: f64,
    stability_days: f64,
    helpful_count: usize,
    uses: usize,
    last_used_at: Option<i64>,
    reason: &'static str,
    consolidated: bool,
}
#[derive(Serialize)]
struct Reference {
    memory_id: i64,
    source_seq: Option<i64>,
}

impl Event {
    fn item(&self, clock: i64, reason: &'static str) -> Item {
        let computed;
        let digest = match &self.digest {
            Some(d) => d,
            None => {
                computed = self.summarize();
                &computed
            }
        };
        let rating = self.rating.as_deref();
        let last = self.last();
        let inferred_link = self.traces.iter().any(|t| t.dependent);
        let uncertain = last.signal.uncertain || inferred_link || reason == "association";
        let distinct = digest.distinct as f64;
        let confirmed = rating == Some("confirmed");
        // Recalling or using a sentence cannot make it true. Repetition stabilises
        // recall, but only independent observations or confirmation affect confidence.
        let confidence = if digest.conflict {
            0.25
        } else if uncertain {
            0.4
        } else if confirmed {
            0.95
        } else {
            (0.5 + 0.14 * (distinct - 1.)).min(0.86)
        };
        let days = (clock - last.at).max(0) as f64 / DAY as f64;
        let stability = if confirmed {
            365.
        } else if self.first().key.is_some() {
            90.
        } else if self.open() {
            21.
        } else {
            10.
        };
        let boost = match self.relevance.as_deref() {
            Some("helpful") => 0.15,
            Some("irrelevant") => -0.5,
            _ => 0.0,
        };
        let use_bonus = self.last_use.map_or(0., |at| {
            0.025
                * self.uses.min(4) as f64
                * (-((clock - at).max(0) as f64) / (7. * DAY as f64)).exp()
        });
        let strength = (use_bonus
            + (0.55
                + distinct.min(4.) * 0.08
                + boost
                + if digest.emotions.is_empty() { 0. } else { 0.05 })
                * (-days / stability).exp())
        .clamp(0., 1.);
        let tier = if confirmed && confidence >= 0.9 {
            "core"
        } else if strength < 0.12 {
            "cold"
        } else if strength < 0.3 {
            "weak"
        } else if confidence < 0.6 {
            "tentative"
        } else if self.digest.is_some() && distinct >= 3. {
            "stable"
        } else {
            "ordinary"
        };
        Item {
            id: self.id,
            revision: self.revision,
            title: self.title().into(),
            summary: digest.summary.clone(),
            kind: self.first().signal.kind.clone(),
            status: last.signal.status.clone(),
            started_at: self.first().at,
            last_at: last.at,
            confidence,
            attribution: if last.seq.is_some() {
                "self_report"
            } else {
                "mcp_record"
            },
            shared_milestone: self
                .traces
                .iter()
                .any(|t| extract::shared_milestone(&t.text)),
            last_confirmed_days: self.confirmed_at.map(|at| (clock - at).max(0) / DAY),
            completeness: if digest.conflict {
                0.25
            } else if self.open() || inferred_link || uncertain {
                0.5
            } else if confirmed || digest.distinct > 1 {
                1.
            } else {
                0.75
            },
            conflicting: digest.conflict,
            changed: digest.changed,
            inferred_link,
            emotion: last.signal.emotion.clone(),
            emotions: digest.emotions.clone(),
            evidence_count: self.traces.len(),
            distinct_count: digest.distinct,
            evidence: self
                .traces
                .iter()
                .rev()
                .take(5)
                .map(|t| Reference {
                    memory_id: t.memory,
                    source_seq: t.seq,
                })
                .collect(),
            tier,
            strength,
            stability_days: stability,
            helpful_count: self.helpful_count,
            uses: self.uses,
            last_used_at: self.last_use,
            reason,
            consolidated: self.digest.is_some(),
        }
    }
}

impl Store {
    pub(crate) fn cognition(
        &self,
        owner: &str,
        text: &str,
        hint: Option<&str>,
        hits: (&SearchResult, &[i64]),
        options: SearchOptions,
    ) -> Result<Option<Context>> {
        if !self.settings.cognition.enabled
            || options.strict
            || options.as_of.is_some()
            || options.include_expired
            || super::super::contains_identifier(text)
        {
            return Ok(None);
        }
        let clock = now(&self.db)?;
        let cfg = &self.settings.cognition;
        let (hits, additional) = hits;
        let seeds: Vec<_> = hits
            .hits
            .iter()
            .filter(|h| h.matched_field != "graph")
            .map(|h| h.memory.id())
            .collect();
        let terms = extract::terms(text);
        let vague = terms.is_empty();
        let hint_terms = hint.map(extract::terms);
        let key = extract::extract(text).and_then(|s| s.key);
        let mut events = BTreeMap::new();
        let mut scores = BTreeMap::new();
        let mut withheld = HashSet::new();
        let selected: Vec<_> = hits
            .hits
            .iter()
            .map(|h| h.memory.id())
            .chain(additional.iter().copied())
            .collect();
        for id in self.event_ids(owner, &selected, key.as_deref())? {
            let Some(ev) = self.event(owner, id)? else {
                continue;
            };
            let age = clock - ev.last().at;
            let recent = age <= i64::from(cfg.working_hours) * 3600;
            if ev.rating.as_deref() == Some("contradicted")
                || ev.last().signal.temporary_choice && !recent
            {
                withheld.extend(ev.traces.iter().map(|t| t.memory));
                continue;
            }
            if ev.first().key.is_some() && ev.traces.len() > 1 {
                let computed;
                let digest = if let Some(d) = &ev.digest {
                    d
                } else {
                    computed = ev.summarize();
                    &computed
                };
                if digest.changed {
                    withheld.extend(ev.traces.iter().take(ev.traces.len() - 1).map(|t| t.memory));
                    if digest.conflict {
                        withheld.insert(ev.last().memory);
                    }
                }
            }
            let active = ev.open() && age <= i64::from(cfg.focus_days) * DAY;
            let title_terms = extract::terms(ev.title());
            let hint_score = hint_terms
                .as_ref()
                .map_or(0., |h| extract::overlap(h, &title_terms));
            let seeded = ev.traces.iter().any(|t| seeds.contains(&t.memory));
            let direct = if vague {
                0.
            } else {
                extract::overlap(&terms, &title_terms)
                    .max(extract::overlap(&terms, &extract::terms(&ev.last().text)))
            };
            let (score, reason) = if vague {
                if active && hint_score >= 0.4 {
                    (1.0 + hint_score, "focus")
                } else if active {
                    (if recent { 0.72 } else { 0.58 }, "working")
                } else {
                    (0., "")
                }
            } else if key.is_some() && ev.first().key == key {
                (1.2, "attribute")
            } else if direct >= 0.33 {
                (direct + if seeded { 0.25 } else { 0. }, "topic")
            } else if seeded {
                (0.44, "retrieval")
            } else if active && hint_score >= 0.5 {
                (hint_score * 0.7, "focus")
            } else {
                (0., "")
            };
            if score > 0. && (ev.relevance.as_deref() != Some("irrelevant") || direct >= 0.75) {
                scores.insert(id, (score, reason));
            }
            events.insert(id, ev);
        }
        // An indirect clue is always weaker than its seed. Only traverse links
        // whose two evidence sets are still valid after expiry or withdrawal.
        if !vague && self.settings.features.graph_search && !scores.is_empty() {
            let mut links=self.db.prepare_cached("SELECT src,dst,weight FROM cognition_links WHERE src IN (SELECT value FROM json_each(?1)) OR dst IN (SELECT value FROM json_each(?1)) LIMIT 512")?;
            let ids = serde_json::to_string(&events.keys().collect::<Vec<_>>())?;
            let edges = links
                .query_map([ids], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, f64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for _ in 0..2 {
                let old = scores.clone();
                for &(a, b, w) in &edges {
                    for (src, dst) in [(a, b), (b, a)] {
                        if let Some(&(s, _)) = old.get(&src)
                            && let (Some(left), Some(right)) = (events.get(&src), events.get(&dst))
                            && left.digest.is_some()
                            && right.digest.is_some()
                            && right.relevance.as_deref() != Some("irrelevant")
                        {
                            let score = s * w * 0.55;
                            if score >= 0.14 && scores.get(&dst).is_none_or(|x| x.0 < score) {
                                scores.insert(dst, (score, "association"));
                            }
                        }
                    }
                }
            }
        }
        let mut ranked: Vec<_> = scores
            .into_iter()
            .filter_map(|(id, (score, reason))| {
                let item = events[&id].item(clock, reason);
                if item.tier == "cold" && (vague || reason == "association") {
                    return None;
                }
                Some((score + item.strength * 0.18, item))
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.1.last_at.cmp(&a.1.last_at))
                .then(b.1.id.cmp(&a.1.id))
        });
        let state = match ranked.first() {
            None => "unknown",
            Some((score, top))
                if top.conflicting
                    || ranked.get(1).is_some_and(|(next, item)| {
                        (vague && (top.reason != "focus" || item.reason == "focus"))
                            || score - next < 0.1 && top.title != item.title
                    }) =>
            {
                "ambiguous"
            }
            Some((_, top)) if vague || top.confidence < 0.6 => "tentative",
            Some(_) => "supported",
        };
        let limit = if vague && state != "ambiguous" { 1 } else { 3 };
        Ok(Some(Context {
            state,
            withheld,
            items: ranked.into_iter().take(limit).map(|(_, i)| i).collect(),
        }))
    }

    // A migrated bot can revisit its earlier conversations. This is a separate
    // read on every request: do not infer a speaker or copy anything into events.
    pub(crate) fn archive_timeline(
        &self,
        scope: crate::store::SearchScope<'_>,
        before: Option<(i64, i64)>,
    ) -> Result<serde_json::Value> {
        let active = self.typed_active_on("memories", "NULL", false);
        let (at, bound) = before.unwrap_or((i64::MAX, i64::MAX));
        let selection = super::super::SELECTED_HISTORY;
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT id,revision,last_seen_at,substr(content,1,240),namespace=:base
             FROM memories WHERE kind='summary' AND namespace<>:local
               AND (last_seen_at,id)<(:at,:bound) AND ({active}) AND {selection}
             ORDER BY last_seen_at DESC,id DESC LIMIT 9"
        ))?;
        let mut rows = stmt.query(rusqlite::named_params! {
            ":local":scope.namespace, ":base":self.namespace(), ":at":at, ":bound":bound,
            ":pattern":super::super::IMPORTED_KEY_PATTERN, ":all_sources":scope.all_history_sources,
            ":sources":scope.sources_json()?, ":collections":scope.collections_json()?,
            ":sessions":scope.sessions_json()?, ":linked":scope.linked_scope,
        })?;
        let mut items = vec![];
        let mut next = None;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)?;
            let time = row.get::<_, i64>(2)?;
            let source = if row.get::<_, bool>(4)? {
                "imported_summary"
            } else {
                "session_summary"
            };
            items.push(
                serde_json::json!({"memory_id":id,"revision":row.get::<_,i64>(1)?,
                "last_seen_at":time,"summary":row.get::<_,String>(3)?,"attribution":source}),
            );
            if items.len() == 8 {
                next = rows.next()?.is_some().then_some((time, id));
                break;
            }
        }
        Ok(serde_json::json!({"items":items,"next":next}))
    }

    pub(crate) fn autobiography(
        &self,
        owner: &str,
        before: Option<(i64, i64)>,
    ) -> Result<serde_json::Value> {
        let at = now(&self.db)?;
        let (time, bound) = before.unwrap_or((i64::MAX, i64::MAX));
        let ids=self.db.prepare_cached("SELECT id,last_at FROM cognition_events WHERE owner=?1 AND (last_at,id)<(?2,?3) ORDER BY last_at DESC,id DESC LIMIT 33")?
            .query_map(params![owner,time,bound],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut items = vec![];
        let mut next = None;
        for (idx, &(id, when)) in ids.iter().enumerate() {
            if let Some(ev) = self.event(owner, id)?
                && ev.rating.as_deref() != Some("contradicted")
            {
                items.push(ev.item(at, "timeline"));
            }
            if items.len() == 8 || idx == 31 {
                next = (idx + 1 < ids.len()).then_some((when, id));
                break;
            }
        }
        Ok(serde_json::json!({"items":items,"next":next}))
    }
}
