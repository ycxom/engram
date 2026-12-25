use super::*;
use crate::store::actors::Actor;

#[derive(Serialize)]
pub(crate) struct IdentityCandidate {
    id: String,
    provider: String,
    label: String,
    linked: bool,
    #[serde(skip)]
    key: String,
}

impl Store {
    // Allow exactly one speculative edge per endpoint. A guess cannot pull an
    // administrator-confirmed group into another person's projection.
    pub(crate) fn identity_candidates(
        &self,
        actor: &Actor,
        providers: &[String],
    ) -> Result<Vec<IdentityCandidate>> {
        let _snapshot = self
            .db
            .is_autocommit()
            .then(|| self.db.unchecked_transaction())
            .transpose()?;
        let base = self.namespace();
        let key = account_id(base, &actor.provider, &actor.account);
        let mut dir = self.directory()?;
        let Some(root) = dir.roots.get(&key) else {
            return Ok(vec![]);
        };
        let (nodes, _) = self.evidence_keys(dir.people.values())?;
        let active = self.typed_active_on("m", "NULL", false);
        let mut stmt = self.db.prepare(&format!("SELECT j.value,l.label FROM json_each(?1) j
            CROSS JOIN actor_labels l ON l.node_id=CAST(j.key AS INTEGER)
            JOIN graph_edges e ON e.id=l.edge_id JOIN memories m ON m.id=e.memory_id AND m.revision=e.revision
            WHERE (e.expires_at IS NULL OR e.expires_at>unixepoch()) AND {active}"))?;
        let mut rows = stmt.query([nodes])?;
        while let Some(row) = rows.next()? {
            if let Some(p) = dir.people.get_mut(row.get_ref(0)?.as_str()?) {
                p.aliases.insert(row.get(1)?);
            }
        }
        let own = &dir.people[root];
        if !own.bindings.is_empty() || own.links.iter().any(|l| l.id > 0) {
            return Ok(vec![]);
        }
        let blocked = self
            .db
            .prepare(
                "SELECT CASE WHEN left_id=?2 THEN right_id ELSE left_id END
            FROM inferred_people WHERE base=?1 AND rejected=1 AND (left_id=?2 OR right_id=?2)",
            )?
            .query_map(params![base, key], |r| r.get(0))?
            .collect::<rusqlite::Result<HashSet<String>>>()?;
        let names = own
            .aliases
            .iter()
            .chain([&actor.display_name, &actor.alias])
            .map(|s| normalized_content(s))
            .filter(|n| {
                n.chars().count() >= 2
                    && !matches!(n.as_str(), "用户" | "匿名" | "unknown" | "默认用户")
            })
            .collect::<HashSet<_>>();
        let mut out = Vec::new();
        for p in dir.people.values() {
            let linked = p.id == *root && !own.links.is_empty();
            if !linked
                && (!own.links.is_empty()
                    || p.id == *root
                    || !p.links.is_empty()
                    || !p.bindings.is_empty()
                    || !p
                        .aliases
                        .iter()
                        .any(|s| names.contains(&normalized_content(s))))
            {
                continue;
            }
            for a in &p.accounts {
                if a.provider == actor.provider || !providers.contains(&a.provider) {
                    continue;
                }
                let target = account_id(base, &a.provider, &a.account);
                if blocked.contains(&target) {
                    continue;
                }
                let label = if linked {
                    let edge = &own.links[0];
                    let text = if edge.left == target {
                        &edge.left_label
                    } else {
                        &edge.right_label
                    };
                    text.split(" · ").next().unwrap_or_default().to_owned()
                } else {
                    p.aliases
                        .iter()
                        .find(|s| names.contains(&normalized_content(s)))
                        .cloned()
                        .unwrap_or_default()
                };
                out.push(IdentityCandidate {
                    id: identity("c", &json!([key, target]).to_string()),
                    provider: a.provider.clone(),
                    label,
                    linked,
                    key: target,
                });
                if out.len() == 8 {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn identity_decide(
        &self,
        actor: &Actor,
        providers: &[String],
        id: &str,
        action: &str,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let key = account_id(self.namespace(), &actor.provider, &actor.account);
        if action == "deny" {
            let changed=tx.execute("UPDATE inferred_people SET rejected=1 WHERE base=?1 AND rejected=0 AND (left_id=?2 OR right_id=?2)",params![self.namespace(),key])?;
            tx.commit()?;
            return Ok(changed > 0);
        }
        let choices = self.identity_candidates(actor, providers)?;
        let Some(other) = choices.iter().find(|c| c.id == id) else {
            return Ok(false);
        };
        let (left, right) = if key < other.key {
            (&key, &other.key)
        } else {
            (&other.key, &key)
        };
        let sql = match (action, other.linked) {
            ("link", false) => {
                "INSERT INTO inferred_people(base,left_id,right_id) SELECT ?1,?2,?3 WHERE NOT EXISTS (
                 SELECT 1 FROM inferred_people WHERE base=?1 AND rejected=0 AND (left_id IN (?2,?3) OR right_id IN (?2,?3))
                 UNION ALL SELECT 1 FROM people_links WHERE base=?1 AND (left_id IN (?2,?3) OR right_id IN (?2,?3)))"
            }
            ("unlink", true) => {
                "UPDATE inferred_people SET rejected=1 WHERE base=?1 AND left_id=?2 AND right_id=?3 AND rejected=0"
            }
            _ => return Ok(false),
        };
        let changed = tx.execute(sql, params![self.namespace(), left, right])? == 1;
        tx.commit()?;
        Ok(changed)
    }
}
