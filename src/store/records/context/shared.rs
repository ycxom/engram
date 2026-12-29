use super::*;
use sha2::{Digest, Sha256};

// Keep a version slot after withdrawal without keeping the original expression.
fn term_key(owner: &str, term: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(owner)
        .chain_update([0])
        .chain_update(term)
        .finalize()
        .into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TermWrite {
    term: String,
    expected_revision: i64,
    meaning: Option<String>,
    evidence: Option<Evidence>,
    #[serde(default)]
    remove: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TermQuery {
    query: Option<String>,
    term: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersonaWrite {
    expected_revision: i64,
    state: Option<Persona>,
    ttl_seconds: Option<i64>,
    #[serde(default)]
    clear: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Persona {
    mood: String,
    interests: Vec<String>,
    topics: Vec<String>,
}

impl Context<'_> {
    pub(crate) fn save_term(&self, req: TermWrite) -> Result<Value> {
        check(
            valid_key(&req.term) && req.term.chars().count() <= 64,
            "invalid term",
        )?;
        let key = term_key(self.owner, &req.term);
        let tx = self.write()?;
        let current: i64 = tx
            .query_row(
                "SELECT revision FROM room_terms WHERE owner=?1 AND term_key=?2",
                params![self.owner, key],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let next = cas(req.expected_revision, current)?;
        match (req.remove, req.meaning, req.evidence) {
            (false, Some(meaning), Some(e)) if text(&meaning, 512) => {
                self.check_source(&e, Some(&req.term))?;
                tx.execute("INSERT INTO room_terms(owner,term_key,revision,meaning,source_seq,memory_id,memory_revision,term)
                    VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(owner,term_key) DO UPDATE SET
                    revision=excluded.revision, term=excluded.term, meaning=excluded.meaning, source_seq=excluded.source_seq,
                    memory_id=excluded.memory_id,memory_revision=excluded.memory_revision",
                    params![self.owner,key,next,meaning,e.source_seq,e.memory_id,e.revision,req.term])?;
            }
            (true, None, None) if current > 0 => {
                tx.execute(
                    "UPDATE room_terms SET revision=?3,term=NULL,meaning=NULL,source_seq=NULL
                            WHERE owner=?1 AND term_key=?2",
                    params![self.owner, key, next],
                )?;
            }
            _ => {
                return Err(RecordError::Invalid(
                    "provide meaning and evidence, or remove an existing term",
                )
                .into());
            }
        }
        tx.commit()?;
        Ok(json!({"revision":next,"removed":req.remove}))
    }

    pub(crate) fn terms(&self, req: TermQuery) -> Result<Value> {
        let n = limit(req.limit)?;
        check(
            matches!((&req.query,&req.term),(Some(q),None) if text(q,2048))
                || matches!((&req.query,&req.term),(None,Some(t)) if valid_key(t)),
            "provide either query or exact term",
        )?;
        let tx = self.store.db.unchecked_transaction()?;
        let key = req.term.as_deref().map(|t| term_key(self.owner, t));
        let mut stmt = tx.prepare_cached(
            "SELECT term,revision,meaning,source_seq,memory_id,memory_revision
            FROM room_terms WHERE owner=?1 AND (term_key=?2 OR instr(?3,term))
            ORDER BY length(term) DESC,term",
        )?;
        let mut rows = stmt.query(params![self.owner, key, req.query])?;
        let mut hits = Vec::new();
        let mut result = json!({});
        while let Some(row) = rows.next()? {
            let revision: i64 = row.get(1)?;
            if req.term.is_some() {
                result["revision"] = json!(revision);
            }
            let Some(source_seq) = row.get(3)? else {
                continue;
            };
            let term: String = row.get(0)?;
            let e = Evidence {
                source_seq,
                memory_id: row.get(4)?,
                revision: row.get(5)?,
            };
            if let Err(error) = self.check_source(&e, Some(&term)) {
                if error.downcast_ref::<RecordError>() == Some(&RecordError::Missing) {
                    continue;
                }
                return Err(error);
            }
            hits.push(json!({"term":term,"revision":revision,"meaning":row.get::<_,String>(2)?,"evidence":e}));
            if hits.len() == n {
                break;
            }
        }
        result["hits"] = json!(hits);
        Ok(result)
    }

    pub(crate) fn persona(&self, _: Empty) -> Result<Value> {
        let item = self
            .store
            .db
            .query_row(
                "SELECT revision,expires_at,CASE WHEN expires_at>unixepoch() THEN body END
             FROM persona_states WHERE owner=?1",
                [self.owner],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        let (revision, expires_at, body) = item.unwrap_or_default();
        let state = body
            .map(|v| serde_json::from_str::<Persona>(&v))
            .transpose()?;
        Ok(json!({"revision":revision,"state":state,"expires_at":expires_at}))
    }

    pub(crate) fn save_persona(&self, req: PersonaWrite) -> Result<Value> {
        let labels = |v: &[String]| {
            v.len() <= 8
                && v.iter()
                    .all(|label| valid_key(label) && label.chars().count() <= 64)
        };
        let (body, ttl) = match (req.clear, req.state, req.ttl_seconds) {
            (false, Some(state), Some(ttl))
                if text(&state.mood, 64)
                    && labels(&state.interests)
                    && labels(&state.topics)
                    && (1..=604800).contains(&ttl) =>
            {
                (Some(serde_json::to_string(&state)?), ttl)
            }
            (true, None, None) => (None, 0),
            _ => {
                return Err(RecordError::Invalid(
                    "provide state with ttl_seconds (1–604800) or clear",
                )
                .into());
            }
        };
        let tx = self.write()?;
        let current = tx
            .query_row(
                "SELECT revision FROM persona_states WHERE owner=?1",
                [self.owner],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let next = cas(req.expected_revision, current)?;
        tx.execute("INSERT INTO persona_states(owner,body,expires_at,revision) VALUES(?1,?2,unixepoch()+?3,?4)
            ON CONFLICT(owner) DO UPDATE SET body=excluded.body,expires_at=excluded.expires_at,revision=excluded.revision", params![self.owner,body,ttl,next])?;
        let result = self.persona(Empty {})?;
        tx.commit()?;
        Ok(result)
    }
}
