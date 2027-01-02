//! Outbound confirmations are independent of archives, observations and identity links.
use super::Store;
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use sha2::{Digest, Sha256};

const MAX_GROUPS: usize = 100;

#[derive(Serialize)]
pub(crate) struct Daily {
    items: Vec<Group>,
    truncated: bool,
}

#[derive(Serialize)]
struct Group {
    adapter: String,
    conversation: String,
    label: Option<String>,
    count: i64,
    last_at: i64,
}

impl Store {
    pub(crate) fn record_reply(
        &self,
        client: &str,
        adapter: &str,
        conversation: &str,
        event_id: &str,
        occurred_at: i64,
        label: Option<&str>,
    ) -> Result<bool> {
        let hash = Sha256::digest(event_id.as_bytes());
        Ok(self.db.execute(
            "INSERT INTO reply_activity(base,client,adapter,conversation,event_hash,occurred_at,label)
             VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(base,client,adapter,conversation,event_hash) DO NOTHING",
            params![self.namespace, client, adapter, conversation, &hash[..], occurred_at, label],
        )? == 1)
    }

    pub(crate) fn daily_replies(
        &self,
        sources: &[(String, String)],
        start: i64,
        end: i64,
    ) -> Result<Daily> {
        // Keep (client, adapter) paired. Select the latest available label in this
        // window only, even if a later confirmation was sent without a label.
        let mut stmt = self.db.prepare_cached(
            "WITH ranked AS (
                SELECT a.adapter,a.conversation,a.label,
                       count(*) OVER room AS replies,max(a.occurred_at) OVER room AS last_at,
                       row_number() OVER (room ORDER BY a.label IS NULL,a.occurred_at DESC,a.rowid DESC) AS pos
                FROM json_each(?1) s CROSS JOIN reply_activity a
                WHERE a.base=?2 AND a.client=json_extract(s.value,'$[0]')
                  AND a.adapter=json_extract(s.value,'$[1]') AND a.conversation GLOB 'group:?*'
                  AND a.occurred_at>=?3 AND a.occurred_at<?4 AND a.occurred_at<=unixepoch()
                WINDOW room AS (PARTITION BY a.adapter,a.conversation)
             )
             SELECT adapter,conversation,label,replies,last_at FROM ranked WHERE pos=1
             ORDER BY last_at DESC,adapter,conversation LIMIT ?5",
        )?;
        let mut items = stmt
            .query_map(
                params![
                    serde_json::to_string(sources)?,
                    self.namespace,
                    start,
                    end,
                    MAX_GROUPS as i64 + 1
                ],
                |row| {
                    Ok(Group {
                        adapter: row.get(0)?,
                        conversation: row.get(1)?,
                        label: row.get(2)?,
                        count: row.get(3)?,
                        last_at: row.get(4)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let truncated = items.len() > MAX_GROUPS;
        items.truncate(MAX_GROUPS);
        Ok(Daily { items, truncated })
    }
}

#[test]
fn isolates_base_and_limits_results_after_grouping() -> Result<()> {
    let mut store = Store::open(std::path::Path::new(":memory:"), "main".into())?;
    let sources = [("bot".into(), "chat".into())];
    for i in 1..=101 {
        let room = format!("group:{i}");
        assert!(store.record_reply("bot", "chat", &room, "same-id", i, None)?);
    }
    let page = store.daily_replies(&sources, 0, 102)?;
    assert!(page.truncated);
    assert_eq!(page.items.len(), 100);
    assert_eq!(page.items[0].conversation, "group:101");
    assert_eq!(page.items[99].conversation, "group:2");
    assert!(!store.daily_replies(&sources, 0, 101)?.truncated);
    store.namespace = "other".into();
    assert!(store.daily_replies(&sources, 0, 102)?.items.is_empty());
    assert!(store.record_reply("bot", "chat", "group:1", "same-id", 1, None)?);
    Ok(())
}
