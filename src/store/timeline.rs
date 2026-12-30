//! Chronological access to timestamped evidence in one namespace.
use super::{Date, MemType, SearchQuery, SourceHit, Store, source_hit};
use anyhow::Result;
use rusqlite::ToSql;
use serde::{Deserialize, Serialize};

// The end of the last representable UTC day is a valid exclusive bound.
pub(crate) const END: i64 = 253_402_300_800;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Order {
    TimeAsc,
    #[default]
    TimeDesc,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    pub occurred_at: i64,
    pub source_seq: i64,
}

pub(crate) struct Window {
    pub occurred_from: i64,
    pub occurred_until: i64,
    pub order: Order,
    pub cursor: Option<Cursor>,
    pub mem_type: Option<MemType>,
}

#[derive(Default, Serialize)]
pub(crate) struct Timeline {
    pub hits: Vec<SourceHit>,
    used_chars: usize,
    next_cursor: Option<Cursor>,
}

impl Store {
    pub(crate) fn timeline(
        &self,
        namespace: &str,
        query: &SearchQuery<'_>,
        window: Window,
        limit: usize,
        max_chars: usize,
    ) -> Result<Timeline> {
        let mut page = Timeline::default();
        if !query.text.is_empty() && query.terms.is_empty() {
            // A punctuation-only keyword must not turn into an unfiltered read.
            return Ok(page);
        }

        // AUTOINCREMENT seq is positive. Open tuple bounds at seq=0 implement
        // [from, until). Intersect, never replace, the requested time bounds.
        let mut lower = (window.occurred_from, 0);
        let mut upper = (window.occurred_until, 0);
        if let Some(cursor) = window.cursor {
            let key = (cursor.occurred_at, cursor.source_seq);
            match window.order {
                Order::TimeAsc => lower = lower.max(key),
                Order::TimeDesc => upper = upper.min(key),
            }
        }
        let direction = match window.order {
            Order::TimeAsc => "ASC",
            Order::TimeDesc => "DESC",
        };
        let as_of = query.options.as_of.as_ref().map(Date::as_str);
        let mem_type = window.mem_type.map(MemType::as_str);
        let fetch = limit as i64 + 1;
        let mut args: Vec<&dyn ToSql> = vec![
            &namespace, &lower.0, &lower.1, &upper.0, &upper.1, &as_of, &mem_type, &fetch,
        ];
        let active = self.typed_active_on("m", "?6", false);
        let (expression, required);
        let text_join = if query.terms.is_empty() {
            ""
        } else {
            (expression, required) = query.text_filter()?;
            args.push(&expression);
            args.push(&required);
            "JOIN memory_source_fts ON memory_source_fts.rowid = source.seq
               AND memory_source_fts MATCH ?9 AND (?10 IS NULL OR NOT EXISTS (
                   SELECT 1 FROM json_each(?10) term
                   WHERE instr(' ' || memory_source_fts.terms || ' ', ' ' || term.value || ' ') = 0))"
        };
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT batch.memory_id, source.seq, source.batch_id, source.message_id,
                    source.role, source.content, source.occurred_at
             FROM memory_sources AS source
             {text_join}
             JOIN memory_batches AS batch USING (namespace, batch_id)
             JOIN memories AS m ON m.id = batch.memory_id AND m.namespace = batch.namespace
             WHERE source.namespace = ?1 AND source.occurred_at IS NOT NULL
               AND (source.occurred_at, source.seq) > (?2, ?3)
               AND (source.occurred_at, source.seq) < (?4, ?5)
               AND ({active}) AND (?7 IS NULL OR m.mem_type = ?7)
             ORDER BY source.occurred_at {direction}, source.seq {direction} LIMIT ?8"
        ))?;
        let mut rows = stmt.query(args.as_slice())?;
        let mut last = None;
        while let Some(row) = rows.next()? {
            if page.hits.len() == limit || page.used_chars >= max_chars {
                page.next_cursor = last;
                break;
            }
            let hit = source_hit(
                row,
                &query.terms,
                max_chars - page.used_chars,
                query.options.strict && !query.terms.is_empty(),
            )?;
            last = Some(Cursor {
                occurred_at: row.get(6)?,
                source_seq: hit.source_seq,
            });
            page.used_chars += hit.snippet.chars().count();
            page.hits.push(hit);
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HttpRoutes, tools::MemoryTools};
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use std::path::Path;
    use tower::ServiceExt;

    fn scope() -> Value {
        json!({"adapter":"qq", "conversation":"private:88", "persona":"p", "sender":"88"})
    }

    fn app() -> Result<(MemoryTools, Router)> {
        let config = crate::parse_config(&json!({
            "http":{"adapter_tokens":[
                {"name":"reader", "token":"unit-a"}, {"name":"other", "token":"unit-b"}
            ]},
            "settings":{"social":{"bindings":[{
                "id":"local", "label":"Local", "client":"reader", "adapter":"qq",
                "conversation":"private:88", "persona":"p", "sender":"88"
            }]}}
        }))?;
        let service = MemoryTools::new(Store::open_with(
            Path::new(":memory:"),
            config.namespace,
            config.settings,
        )?);
        let http = HttpRoutes::new(&service, &config.http, &service.settings().body)?;
        let app = http.active.read().unwrap().router.clone();
        Ok((service, app))
    }

    async fn request(
        app: &Router,
        token: &str,
        path: &str,
        body: Value,
        status: StatusCode,
    ) -> Value {
        let response = app
            .clone()
            .oneshot(
                Request::post(path)
                    .header("host", "localhost")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let actual = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(
            actual,
            status,
            "{body}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    async fn page(app: &Router, mut args: Value) -> Value {
        if args.get("scope").is_none() {
            args["scope"] = scope();
        }
        request(app, "unit-a", "/engram/timeline", args, StatusCode::OK).await
    }

    async fn seed(app: &Router) -> Value {
        request(app, "unit-a", "/engram/remember", json!({
            "scope":scope(), "batch_id":"b", "summary":"summaryonly green light", "mem_type":"episodic",
            "messages":[
                {"id":"a","role":"user","content":"蓝色 green", "occurred_at":20},
                {"id":"b","role":"assistant","content":"灯光 light", "occurred_at":10},
                {"id":"c","role":"user","content":"绿色 green light QX123", "occurred_at":20},
                {"id":"d","role":"user","content":"新消息 green light", "occurred_at":30},
                {"id":"old","role":"user","content":"无时间 green light"}
            ]
        }), StatusCode::OK).await["id"].clone()
    }

    #[tokio::test]
    async fn time_and_keywords_match_one_source_and_record_its_parent() -> Result<()> {
        let (service, app) = app()?;
        let id = seed(&app).await;
        let hits = page(
            &app,
            json!({
                "occurred_from":10,"occurred_until":30,"mem_type":"episodic",
                "query":"GREEN light", "strict":true
            }),
        )
        .await;
        assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
        let hit = &hits["hits"][0];
        assert_eq!(hit["memory_id"], id);
        assert_eq!(hit["message_id"], "c");
        assert_eq!(hit["occurred_at"], 20);
        assert_eq!(hit["role"], "user");
        assert_eq!(hit["batch_id"], "b");
        assert_eq!(hit["snippet"], "绿色 green light QX123");
        assert_eq!(hit["matched_terms"]["source"], json!(["green", "light"]));
        assert!(hits["next_cursor"].is_null());
        for args in [
            json!({"query":"green light", "strict":true, "occurred_until":20}),
            json!({"query":"green QX456"}),
            json!({"query":"summaryonly"}),
            json!({"query":"!!!"}),
            json!({"mem_type":"planned"}),
        ] {
            assert_eq!(page(&app, args).await["hits"], json!([]));
        }
        assert_eq!(
            serde_json::to_value(service.activity.page(Some(0)))?["events"],
            json!([{"ids":[id]}])
        );
        let evidence = request(
            &app,
            "unit-a",
            "/engram/evidence",
            json!({
                "scope":scope(), "id":id, "source_seq":hit["source_seq"]
            }),
            StatusCode::OK,
        )
        .await;
        assert_eq!(evidence["messages"][0]["id"], "c");
        Ok(())
    }

    #[tokio::test]
    async fn both_orders_resume_at_the_last_returned_row_on_either_budget() -> Result<()> {
        let (_, app) = app()?;
        seed(&app).await;
        for (order, ids) in [
            ("time_asc", ["b", "a", "c", "d"]),
            ("time_desc", ["d", "c", "a", "b"]),
        ] {
            for (limit, budget) in [(1, 200), (8, 1)] {
                let mut cursor = Value::Null;
                for (i, id) in ids.into_iter().enumerate() {
                    let result = page(
                        &app,
                        json!({
                            "order":order, "cursor":cursor, "limit":limit, "max_chars":budget
                        }),
                    )
                    .await;
                    assert_eq!(result["hits"].as_array().unwrap().len(), 1);
                    let hit = &result["hits"][0];
                    assert_eq!(hit["message_id"], id);
                    let used = hit["snippet"].as_str().unwrap().chars().count();
                    assert!(used <= budget);
                    assert_eq!(result["used_chars"], used);
                    cursor = result["next_cursor"].clone();
                    if i + 1 == ids.len() {
                        assert_eq!(cursor, Value::Null);
                    } else {
                        assert_eq!(
                            cursor,
                            json!({"occurred_at":hit["occurred_at"],"source_seq":hit["source_seq"]})
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn keyword_pages_respect_configured_caps_at_the_upper_time_boundary() -> Result<()> {
        let (service, app) = app()?;
        let mut settings = (*service.settings()).clone();
        settings.limits.search_max_chars = 2;
        settings.limits.search_limit = 1;
        service.update_settings(settings, || Ok::<_, anyhow::Error>(()))?;
        request(
            &app,
            "unit-a",
            "/engram/remember",
            json!({
                "scope":scope(), "batch_id":"trip", "summary":"确认出行准备",
                "messages":[
                    {"id":"m1","role":"assistant","content":"记得带上车票。","occurred_at":END-1},
                    {"id":"m2","role":"user","content":"车票已经放在包里了。","occurred_at":END-1}
                ]
            }),
            StatusCode::OK,
        )
        .await;
        let mut args = json!({
            "order":"time_asc", "query":"车票", "occurred_from":END-1, "occurred_until":END,
            "limit":1000, "max_chars":10000
        });
        for id in ["m1", "m2"] {
            let result = page(&app, args.clone()).await;
            assert_eq!(result["hits"].as_array().unwrap().len(), 1);
            assert_eq!(result["hits"][0]["message_id"], id);
            assert_eq!(result["hits"][0]["snippet"], "车票");
            assert_eq!(result["used_chars"], 2);
            args["cursor"] = result["next_cursor"].clone();
        }
        assert!(args["cursor"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn cursor_never_overrides_the_requested_namespace_or_range() -> Result<()> {
        let (_, app) = app()?;
        seed(&app).await;
        let first = page(&app, json!({"limit":1})).await;
        assert_eq!(first["hits"][0]["message_id"], "d");
        let cursor = &first["next_cursor"];
        let next = json!({"scope":scope(),"cursor":cursor});
        request(
            &app,
            "invalid",
            "/engram/timeline",
            next.clone(),
            StatusCode::UNAUTHORIZED,
        )
        .await;
        let peer = request(
            &app,
            "unit-b",
            "/engram/timeline",
            next.clone(),
            StatusCode::OK,
        )
        .await;
        assert_eq!(peer, page(&app, next).await);
        assert_eq!(peer["hits"].as_array().unwrap().len(), 3);
        let mut other = scope();
        other["conversation"] = json!("private:99");
        for args in [
            json!({"scope":other,"cursor":cursor}),
            json!({"channel":true,"cursor":cursor}),
        ] {
            assert_eq!(page(&app, args).await["hits"], json!([]));
        }
        for (order, at) in [("time_desc", 100), ("time_asc", 0)] {
            let result = page(
                &app,
                json!({
                    "occurred_from":20,"occurred_until":30,"order":order,
                    "cursor":{"occurred_at":at,"source_seq":9999}
                }),
            )
            .await;
            let hits = result["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 2);
            assert!(hits.iter().all(|hit| hit["occurred_at"] == 20));
        }
        Ok(())
    }

    #[tokio::test]
    async fn parent_lifecycle_is_independent_of_the_source_timestamp() -> Result<()> {
        let (_, app) = app()?;
        request(
            &app,
            "unit-a",
            "/engram/remember",
            json!({
                "scope":scope(), "batch_id":"plan", "summary":"plan", "mem_type":"planned",
                "valid_from":"2024-01-01", "valid_until":"2024-01-02",
                "messages":[{"id":"epoch","role":"user","content":"plan","occurred_at":0}]
            }),
            StatusCode::OK,
        )
        .await;
        for (date, count) in [
            ("2023-12-31", 0),
            ("2024-01-01", 1),
            ("2024-01-05", 1),
            ("2024-01-06", 0),
        ] {
            let result = page(
                &app,
                json!({"as_of":date, "occurred_until":1, "mem_type":"planned"}),
            )
            .await;
            assert_eq!(result["hits"].as_array().unwrap().len(), count, "{date}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn malformed_ranges_cursors_and_budget_are_bad_requests() -> Result<()> {
        let (_, app) = app()?;
        for mut args in [
            json!({"occurred_from":1,"occurred_until":1}),
            json!({"occurred_from":-1}),
            json!({"occurred_until":END+1}),
            json!({"occurred_from":1700000000000_i64}),
            json!({"order":"recent"}),
            json!({"cursor":{"occurred_at":1,"source_seq":0}}),
            json!({"cursor":{"occurred_at":1,"source_seq":1,"namespace":"other"}}),
            json!({"cursor":[1,2]}),
            json!({"as_of":"2024-02-31"}),
            json!({"include_expired":true}),
            json!({"limit":0}),
            json!({"max_chars":0}),
            json!({"query":"a".repeat(1025)}),
        ] {
            args["scope"] = scope();
            request(
                &app,
                "unit-a",
                "/engram/timeline",
                args,
                StatusCode::BAD_REQUEST,
            )
            .await;
        }
        Ok(())
    }
}
