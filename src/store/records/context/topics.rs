//! Scheduling is separate from episode content. Claims are single-use and are
//! committed together with cooldowns, without sending messages or running a model.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyWrite {
    expected_revision: i64,
    allow_interjections: bool,
    allow_proactive: bool,
    quiet_until: i64,
    cooldown_seconds: i64,
}

#[derive(Serialize)]
struct Policy {
    revision: i64,
    allow_interjections: bool,
    allow_proactive: bool,
    quiet_until: i64,
    cooldown_seconds: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Schedule {
    episode_id: String,
    episode_version: i64,
    expected_revision: i64,
    due_at: i64,
    expires_at: i64,
    #[serde(default)]
    proactive: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Topic {
    episode_id: String,
    expected_revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct List {
    episode_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Intent {
    Interject,
    Resume,
    Proactive,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Check {
    intent: Intent,
    topic: Option<Topic>,
    // Only the client can judge relevance, an ongoing reply, or a sensitive scene.
    relevant: bool,
    busy: bool,
}

#[derive(Serialize)]
struct Followup {
    episode_id: String,
    episode_version: i64,
    revision: i64,
    due_at: i64,
    expires_at: i64,
    proactive: bool,
    status: String,
}

impl Followup {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            episode_id: row.get(0)?,
            episode_version: row.get(1)?,
            revision: row.get(2)?,
            due_at: row.get(3)?,
            expires_at: row.get(4)?,
            proactive: row.get(5)?,
            status: row.get(6)?,
        })
    }
}

const FOLLOWUPS: &str = "SELECT episode_id,episode_version,revision,due_at,expires_at,proactive,status FROM episode_followups WHERE owner=?1";

impl Context<'_> {
    fn policy(&self) -> Result<Policy> {
        let saved = self
            .store
            .db
            .query_row(
                "SELECT revision,allow_interjections,allow_proactive,quiet_until,cooldown_seconds
             FROM conversation_policy WHERE owner=?1",
                [self.owner],
                |row| {
                    Ok(Policy {
                        revision: row.get(0)?,
                        allow_interjections: row.get(1)?,
                        allow_proactive: row.get(2)?,
                        quiet_until: row.get(3)?,
                        cooldown_seconds: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(saved.unwrap_or(Policy {
            revision: 0,
            allow_interjections: false,
            allow_proactive: false,
            quiet_until: 0,
            cooldown_seconds: 3600,
        }))
    }

    pub(crate) fn get_policy(&self, _: Empty) -> Result<Value> {
        Ok(json!(self.policy()?))
    }

    pub(crate) fn save_policy(&self, req: PolicyWrite) -> Result<Value> {
        check(
            (0..=253_402_300_799).contains(&req.quiet_until)
                && (60..=604800).contains(&req.cooldown_seconds),
            "invalid quiet_until or cooldown_seconds",
        )?;
        let tx = self.write()?;
        let next = cas(req.expected_revision, self.policy()?.revision)?;
        tx.execute("INSERT INTO conversation_policy(owner,revision,allow_interjections,allow_proactive,quiet_until,cooldown_seconds) VALUES(?1,?2,?3,?4,?5,?6)
            ON CONFLICT(owner) DO UPDATE SET revision=excluded.revision,allow_interjections=excluded.allow_interjections,
            allow_proactive=excluded.allow_proactive,quiet_until=excluded.quiet_until,cooldown_seconds=excluded.cooldown_seconds",
            params![self.owner,next,req.allow_interjections,req.allow_proactive,req.quiet_until,req.cooldown_seconds])?;
        // Regranting general permission must not revive an earlier per-topic consent.
        if !req.allow_proactive {
            tx.execute(
                "UPDATE episode_followups SET proactive=0,revision=revision+1
                        WHERE owner=?1 AND status='open' AND proactive=1",
                [self.owner],
            )?;
        }
        let result = json!(self.policy()?);
        tx.commit()?;
        Ok(result)
    }

    fn lookup(&self, id: &str) -> Result<Option<Followup>> {
        check(valid_key(id), "invalid episode_id")?;
        Ok(self
            .store
            .db
            .query_row(
                &format!("{FOLLOWUPS} AND episode_id=?2"),
                params![self.owner, id],
                Followup::from_row,
            )
            .optional()?)
    }

    fn live_title(&self, id: &str, version: i64) -> Result<Option<String>> {
        let actor = self.actor.ok_or(crate::social::Forbidden)?;
        let records = self.store.records(self.owner, self.namespace, actor);
        let item = match records.current("episode", id) {
            Err(error) if error.downcast_ref::<RecordError>() == Some(&RecordError::Missing) => {
                return Ok(None);
            }
            other => other?,
        };
        let Some(item) = item.filter(|item| {
            item.version == version
                && matches!(item.body["status"].as_str(), Some("planned" | "ongoing"))
        }) else {
            return Ok(None);
        };
        for e in &item.evidence {
            if let Err(error) = self.check_source(e, None) {
                if error.downcast_ref::<RecordError>() == Some(&RecordError::Missing) {
                    return Ok(None);
                }
                return Err(error);
            }
        }
        Ok(item.body["title"].as_str().map(str::to_owned))
    }

    pub(crate) fn schedule(&self, req: Schedule) -> Result<Value> {
        let tx = self.write()?;
        let now = self.now()?;
        check(
            req.due_at >= 0
                && req.expires_at > req.due_at.max(now)
                && req.expires_at <= 253_402_300_799,
            "invalid follow-up window in Unix seconds",
        )?;
        let old = self.lookup(&req.episode_id)?;
        let next = cas(req.expected_revision, old.map_or(0, |v| v.revision))?;
        self.live_title(&req.episode_id, req.episode_version)?
            .ok_or(RecordError::Missing)?;
        if req.proactive && !self.policy()?.allow_proactive {
            return Err(crate::social::Forbidden.into());
        }
        tx.execute("INSERT INTO episode_followups(owner,episode_id,episode_version,revision,due_at,expires_at,proactive,status) VALUES(?1,?2,?3,?4,?5,?6,?7,'open')
            ON CONFLICT(owner,episode_id) DO UPDATE SET episode_version=excluded.episode_version, revision=excluded.revision, due_at=excluded.due_at,
            expires_at=excluded.expires_at,proactive=excluded.proactive,status='open'",
            params![self.owner,req.episode_id,req.episode_version,next,req.due_at,req.expires_at,req.proactive])?;
        tx.commit()?;
        Ok(json!({"revision":next,"status":"open"}))
    }

    pub(crate) fn cancel(&self, req: Topic) -> Result<Value> {
        let tx = self.write()?;
        let prior = self.lookup(&req.episode_id)?.ok_or(RecordError::Missing)?;
        let next = cas(req.expected_revision, prior.revision)?;
        check(prior.status == "open", "follow-up already closed")?;
        tx.execute("UPDATE episode_followups SET status='cancelled',revision=?3 WHERE owner=?1 AND episode_id=?2",params![self.owner,req.episode_id,next])?;
        tx.commit()?;
        Ok(json!({"revision":next,"status":"cancelled"}))
    }

    pub(crate) fn due(&self, req: List) -> Result<Value> {
        let n = limit(req.limit)?;
        let tx = self.store.db.unchecked_transaction()?;
        let now = self.now()?;
        if let Some(id) = req.episode_id {
            let schedule = self.lookup(&id)?.ok_or(RecordError::Missing)?;
            let title = self.live_title(&id, schedule.episode_version)?;
            if title.is_none() {
                return Ok(json!({"status":"invalidated","revision":schedule.revision}));
            }
            return Ok(json!({"schedule":schedule,"title":title}));
        }
        let mut stmt = tx.prepare_cached(&format!(
            "{FOLLOWUPS} AND status='open' AND due_at<=?2 AND expires_at>?2 ORDER BY due_at,episode_id"
        ))?;
        let mut hits = Vec::new();
        for item in stmt.query_map(params![self.owner, now], Followup::from_row)? {
            let item = item?;
            if let Some(title) = self.live_title(&item.episode_id, item.episode_version)? {
                hits.push(json!({"title":title,"schedule":item}));
                if hits.len() == n {
                    break;
                }
            }
        }
        Ok(json!({"items":hits,"as_of":now}))
    }

    pub(crate) fn decide(&self, req: Check, claim: bool) -> Result<Value> {
        let features = &self.store.settings().features;
        if req.intent != Intent::Interject && !(features.followups && features.episodes) {
            return Err(crate::social::Forbidden.into());
        }
        check(
            (req.intent == Intent::Interject) == req.topic.is_none(),
            "resume and proactive require a topic, interject must omit it",
        )?;
        let tx = if claim {
            self.write()?
        } else {
            self.store.db.unchecked_transaction()?
        };
        let policy = self.policy()?;
        let now = self.now()?;
        let silent = |reason: &str| Ok(json!({"allowed":false,"claimed":false,"reason":reason}));
        if policy.quiet_until > now {
            return silent("quiet");
        }
        if req.busy {
            return silent("busy");
        }
        if !req.relevant {
            return silent("unrelated");
        }
        if (req.intent == Intent::Interject && !policy.allow_interjections)
            || (req.intent == Intent::Proactive && !policy.allow_proactive)
        {
            return silent("not_permitted");
        }
        if tx
            .prepare_cached(
                "SELECT 1 FROM conversation_cooldowns WHERE owner IN (?1,?2) AND until_at>?3",
            )?
            .exists(params![self.owner, self.room, now])?
        {
            return silent("cooldown");
        }
        let mut result = json!({"allowed":true,"claimed":claim,"reason":"eligible"});
        if let Some(topic) = req.topic {
            let item = self
                .lookup(&topic.episode_id)?
                .ok_or(RecordError::Missing)?;
            let next = cas(topic.expected_revision, item.revision)?;
            if item.status != "open" || item.due_at > now || item.expires_at <= now {
                return silent("not_due");
            }
            if req.intent == Intent::Proactive && !item.proactive {
                return silent("not_permitted");
            }
            let Some(title) = self.live_title(&item.episode_id, item.episode_version)? else {
                return silent("invalidated");
            };
            result["title"] = json!(title);
            if claim {
                tx.execute("UPDATE episode_followups SET status='claimed',revision=?3 WHERE owner=?1 AND episode_id=?2",params![self.owner,item.episode_id,next])?;
                result["revision"] = json!(next);
            }
        }
        if claim {
            let until = now + policy.cooldown_seconds;
            let mut save = tx.prepare_cached(
                "INSERT INTO conversation_cooldowns(owner,until_at) VALUES(?1,?2)
                 ON CONFLICT(owner) DO UPDATE SET until_at=excluded.until_at",
            )?;
            save.execute(params![self.owner, until])?;
            // A separate short room limit prevents back-to-back unsolicited replies to different senders.
            if req.intent != Intent::Resume {
                save.execute(params![self.room, now + 60])?;
            }
            drop(save);
            result["cooldown_until"] = json!(until);
            tx.commit()?;
        }
        Ok(result)
    }
}
