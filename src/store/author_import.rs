use super::{FIELDS, Memory, Store, actors};
use anyhow::{Result, ensure};
use rusqlite::{TransactionBehavior, params};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    authors: Vec<AuthorEntry>,
    mentions: Vec<PersonLink>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonLink {
    node_key: String,
    actor: actors::Actor,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuthorEntry {
    id: i64,
    revision: i64,
    adapter: String,
    conversation: String,
    persona: String,
    actor: actors::Actor,
}

impl Store {
    pub(crate) fn bind_actors(&mut self, entries: Manifest) -> Result<usize> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut count = 0;
        for e in entries.authors {
            ensure!(e.actor.validate().is_ok(), "invalid author for #{}", e.id);
            let ns = super::conversation_namespace(
                &self.namespace,
                &e.adapter,
                Some(&e.conversation),
                &e.persona,
                Some(&e.actor.account),
            );
            let memory = tx.query_row(
                &format!(
                    "SELECT {FIELDS} FROM memories m WHERE id=?1 AND revision=?2 AND namespace=?3
                 AND kind='summary' AND EXISTS (SELECT 1 FROM memory_batches b JOIN memory_sources s
                 ON s.namespace=b.namespace AND s.batch_id=b.batch_id WHERE b.memory_id=m.id
                 AND b.namespace=m.namespace AND s.role='user')"
                ),
                params![e.id, e.revision, ns],
                Memory::from_row,
            )?;
            actors::check_scope(&tx, &ns, &e.actor)?;
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_actors WHERE memory_id=?1)",
                [memory.id],
                |r| r.get::<_, bool>(0),
            )? {
                continue;
            }
            actors::attach(&tx, &ns, &memory, &e.actor)?;
            count += 1;
        }
        for e in entries.mentions {
            let a = e.actor;
            ensure!(
                a.validate().is_ok() && !a.alias.trim().is_empty(),
                "invalid person link"
            );
            let node:i64=tx.query_row("SELECT id FROM graph_nodes WHERE namespace=?1 AND node_key=?2 AND kind='person' AND node_key NOT GLOB 'actor:*'",params![self.namespace,e.node_key],|r|r.get(0))?;
            let changed = tx.execute(
                "INSERT INTO person_links VALUES(?1,?2,?3,?4,?5) ON CONFLICT(node_id) DO NOTHING",
                params![
                    node,
                    a.provider,
                    a.account,
                    a.alias,
                    super::normalized_content(&a.alias)
                ],
            )?;
            if changed == 0 {
                ensure!(tx.query_row("SELECT provider=?2 AND account=?3 AND alias=?4 FROM person_links WHERE node_id=?1",params![node,a.provider,a.account,a.alias],|r|r.get::<_,bool>(0))?,"conflicting person link");
            }
            count += changed;
        }
        tx.commit()?;
        Ok(count)
    }
}
