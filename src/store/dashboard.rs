//! 管理看板按当前基库与所属 会话作用域统计仍在库中的记录，包含已过期的记忆和边。

use super::{ALL_SCOPES, Store};
use anyhow::Result;
use rusqlite::params;
use serde_json::{Value, json};

impl Store {
    pub(crate) fn dashboard(&self, offset_minutes: i32) -> Result<Value> {
        let _snapshot = self.db.unchecked_transaction()?;
        let stats = self.stats_all()?;
        let (low, high) = self.conversation_bounds()?;
        let vector = &self.settings.vector;
        // 每条记忆只计一次。查向量键和边的索引，不读向量 BLOB，也不把多个模型和多条边相乘。
        let (base_memories, vectors, model_vectors, edges): (i64, i64, i64, i64) = self.db.query_row(
            &format!(
                "SELECT count(*) FILTER (WHERE namespace = ?1),
                        count(*) FILTER (WHERE EXISTS (SELECT 1 FROM vector_keys WHERE memory_id = m.id)),
                        count(*) FILTER (WHERE EXISTS (SELECT 1 FROM vector_keys WHERE memory_id = m.id AND model = ?4)),
                        coalesce(sum((SELECT count(*) FROM graph_edges WHERE memory_id = m.id AND suppressed_weight IS NULL)), 0)
                 FROM memories m WHERE {ALL_SCOPES}"
            ),
            params![self.namespace, low, high, vector.model],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let trend = self.creation_trend("now", offset_minutes)?;
        Ok(json!({
            "stats": stats,
            "base_memories": base_memories,
            "vectors": vectors,
            "model_vectors": model_vectors,
            "vector_enabled": vector.enabled,
            "edges": edges,
            "trend": trend,
        }))
    }

    /// `created_at` 是 UTC 秒。用同一个本地偏移计算日期和半开区间，先汇总再补齐空日。
    fn creation_trend(&self, utc_now: &str, offset_minutes: i32) -> Result<Vec<Value>> {
        let (low, high) = self.conversation_bounds()?;
        let mut statement = self.db.prepare(&format!(
            "WITH RECURSIVE local(today) AS (SELECT date(?4, ?5 || ' minutes')),
             days(day) AS (
                 SELECT date(today, '-13 days') FROM local
                 UNION ALL SELECT date(day, '+1 day') FROM days, local WHERE day < today
             ),
             counts AS (
                 SELECT date(created_at + ?5 * 60, 'unixepoch') AS day, count(*) AS n
                 FROM memories, local
                 WHERE created_at >= unixepoch(today, '-13 days') - ?5 * 60
                   AND created_at < unixepoch(today, '+1 day') - ?5 * 60 AND {ALL_SCOPES}
                 GROUP BY day
             )
             SELECT day, coalesce(n, 0) FROM days LEFT JOIN counts USING(day) ORDER BY day"
        ))?;
        let rows = statement.query_map(
            params![self.namespace, low, high, utc_now, offset_minutes],
            |row| Ok(json!({"day": row.get::<_, String>(0)?, "count": row.get::<_, i64>(1)?})),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn dashboard_counts_owned_memories_once_across_models_and_edges() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("report.db");
        let mut store = Store::open(&path, "team".into())?;
        store.settings.vector.model = "current".into();
        let reader = store.open_report_reader()?.unwrap();
        let empty = reader.dashboard(480)?;
        for field in ["base_memories", "vectors", "model_vectors", "edges"] {
            assert_eq!(empty[field], 0);
        }
        let days = empty["trend"].as_array().unwrap();
        assert_eq!(days.len(), 14);
        assert!(days.iter().all(|day| day["count"] == 0));

        let fact = store.write("@Nori #Tea", "fact", 0.5)?.id;
        store.write("🍵", "message", 0.5)?;
        let scope = "\0engram:[\"team\",\"a\",\"c\",\"p\",null]";
        let (summary, _) = store.remember(scope, "b", "#Book", &[])?;
        let other = Store::open(&path, "team2".into())?;
        let hidden = other.write("#Hidden", "fact", 0.5)?.id;
        let foreign_scope = "\0engram:[\"team2\",\"a\",\"c\",\"p\",null]";
        let (foreign, _) = other.remember(foreign_scope, "b", "@Other", &[])?;
        store.db.execute(
            "UPDATE memories SET valid_until='2000-01-01' WHERE id=?1",
            [fact],
        )?;
        store.db.execute(
            "UPDATE graph_edges SET expires_at=0 WHERE memory_id=?1",
            [summary],
        )?;
        for (id, model) in [
            (fact, "current"),
            (fact, "old"),
            (summary, "old"),
            (hidden, "current"),
            (foreign, "current"),
        ] {
            store.db.execute(
                "INSERT INTO memory_vectors(memory_id, model, dimensions, vector, updated_at)
                 VALUES (?1, ?2, 1, zeroblob(4), unixepoch())",
                params![id, model],
            )?;
        }

        let report = reader.dashboard(480)?;
        assert_eq!(
            report["stats"],
            json!({
                "namespace": "team", "memories": 3, "characters": 16, "facts": 1,
                "messages": 1, "summaries": 1, "batches": 1,
            })
        );
        assert_eq!(report["base_memories"], 2);
        assert_eq!(report["vectors"], 2);
        assert_eq!(report["model_vectors"], 1);
        assert_eq!(report["vector_enabled"], false);
        assert_eq!(report["edges"], 3);
        let days = report["trend"].as_array().unwrap();
        assert_eq!(
            days.iter()
                .map(|d| d["count"].as_i64().unwrap())
                .sum::<i64>(),
            3
        );
        store.settings.vector.enabled = true;
        store.settings.vector.model = "old".into();
        let changed = store.dashboard(0)?;
        assert_eq!(changed["vector_enabled"], true);
        assert_eq!(changed["model_vectors"], 2);

        Ok(())
    }

    #[test]
    fn trend_uses_creation_seconds_and_local_midnights_across_years() -> Result<()> {
        let store = Store::open(Path::new(":memory:"), "team".into())?;
        for timestamp in [
            "2026-12-18 15:59:59",
            "2026-12-18 16:00:00",
            "2026-12-31 03:29:59",
            "2026-12-31 03:30:00",
            "2026-12-31 15:59:59",
            "2026-12-31 16:00:00",
            "2026-12-31 16:00:01",
            "2027-01-01 16:00:00",
        ] {
            let id = store.write(timestamp, "message", 0.5)?.id;
            store.db.execute(
                "UPDATE memories SET created_at=unixepoch(?1), last_seen_at=0 WHERE id=?2",
                params![timestamp, id],
            )?;
        }
        let now = "2026-12-31 17:00:00";
        let east = store.creation_trend(now, 480)?;
        assert_eq!(east.len(), 14);
        assert_eq!(east[0], json!({"day":"2026-12-19", "count":1}));
        assert!(east[1..12].iter().all(|day| day["count"] == 0));
        assert_eq!(east[12], json!({"day":"2026-12-31", "count":3}));
        assert_eq!(east[13], json!({"day":"2027-01-01", "count":2}));

        let west = store.creation_trend(now, -210)?;
        assert_eq!(west.len(), 14);
        assert_eq!(west[0], json!({"day":"2026-12-18", "count":2}));
        assert_eq!(west[12], json!({"day":"2026-12-30", "count":1}));
        assert_eq!(west[13], json!({"day":"2026-12-31", "count":4}));
        Ok(())
    }
}
