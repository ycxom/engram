//! Private feedback is applied only to already-selected, budgeted local results.
use super::{Client, PersonalScope, RankedMemory, ScopedQuery, SearchResult};
use crate::{Store, store::actors::Actor};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Serialize)]
pub(super) struct Reply<T> {
    #[serde(flatten)]
    pub(super) response: T,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) feedback_ranking: Vec<&'static str>,
}

pub(super) fn apply(
    store: &Store,
    access: &Client,
    scoped: ScopedQuery,
    actor: Option<Actor>,
    result: &mut SearchResult,
    ranked: Option<&mut [RankedMemory]>,
) -> anyhow::Result<Vec<&'static str>> {
    let mut changed = Vec::new();
    let features = &store.settings().features;
    if !features.feedback
        || !features.feedback_ranking
        || scoped.options.as_of.is_some()
        || (result.hits.len() < 2 && ranked.as_ref().is_none_or(|rows| rows.len() < 2))
    {
        return Ok(changed);
    }
    let Some(actor) = actor else {
        return Ok(changed);
    };
    let personal = PersonalScope {
        scope: scoped.scope,
        channel: scoped.channel,
        actor,
    };
    // An ordinary search may have no individual speaker for feedback.
    if personal.validate().is_err() {
        return Ok(changed);
    }
    let (owner, namespace) = match personal.resolve(store, access) {
        Ok(resolved) => resolved,
        Err(error) if error.is::<crate::social::Forbidden>() => return Ok(changed),
        Err(error) => return Err(error),
    };
    let mut ids: Vec<_> = result.hits.iter().map(|hit| hit.memory.id()).collect();
    if let Some(rows) = ranked.as_ref() {
        ids.extend(rows.iter().map(|row| row.memory_id));
        ids.sort_unstable();
        ids.dedup();
    }
    let offsets = store.feedback_offsets(&namespace, &owner, &personal.actor, &ids)?;
    if reorder(&mut result.hits, &offsets, |hit| {
        (hit.memory.id(), hit.revision(), hit.coverage)
    }) {
        changed.push(if ranked.is_some() {
            "summaries.hits"
        } else {
            "hits"
        });
    }
    if let Some(rows) = ranked
        && reorder(rows, &offsets, |row| {
            (row.memory_id, row.revision(), row.coverage())
        })
    {
        changed.push("ranked");
    }
    Ok(changed)
}

// Compare original positions, never the model's score. Offsets lie in [-1.5, 1.5],
// so a stable insertion cannot cross a gap of three or more places. A non-local
// item, stale revision or change in term coverage always ends the current run.
fn reorder<T>(
    rows: &mut [T],
    offsets: &HashMap<(i64, i64), f64>,
    key: impl Fn(&T) -> (i64, i64, usize),
) -> bool {
    let mut priorities = Vec::with_capacity(rows.len());
    let mut changed = false;
    for i in 0..rows.len() {
        let (id, revision, coverage) = key(&rows[i]);
        let Some(offset) = offsets.get(&(id, revision)) else {
            priorities.push(None);
            continue;
        };
        let priority = i as f64 - offset;
        let mut j = i;
        while j > 0 && priorities[j - 1].is_some_and(|(n, p)| n == coverage && p > priority) {
            j -= 1;
        }
        priorities.insert(j, Some((coverage, priority)));
        if j < i {
            rows[j..=i].rotate_right(1);
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HttpRoutes, settings::Settings, tools::MemoryTools};
    use axum::{Router, body::Body, http::Request};
    use serde_json::{Value, json};
    use std::path::Path;
    use tower::ServiceExt;

    #[test]
    fn ranks_stay_close_and_never_cross_history_revision_or_coverage_boundaries() {
        let offsets = HashMap::from([((1, 1), -1.5), ((2, 1), 0.0), ((3, 1), 1.5), ((4, 1), 1.5)]);
        let mut rows = [(1, 1, 1), (2, 1, 1), (3, 1, 1), (4, 1, 1)];
        assert!(reorder(&mut rows, &offsets, |row| *row));
        assert_eq!(rows.map(|r| r.0), [3, 2, 1, 4]);
        for barrier in [(42, 1, 1), (2, 2, 1), (2, 1, 2)] {
            let mut rows = [(1, 1, 1), barrier, (3, 1, 1)];
            assert!(!reorder(&mut rows, &offsets, |row| *row));
        }
    }

    async fn post(app: &Router, token: &str, path: &str, args: &Value) -> Value {
        let request = Request::post(format!("/engram/{path}"))
            .header("host", "localhost")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(args.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn service() -> (MemoryTools, Router) {
        let mut settings = Settings::default();
        settings.search.weight_freshness = 0.0;
        let store = Store::open_with(Path::new(":memory:"), "local".into(), settings).unwrap();
        let service = MemoryTools::new(store);
        let config = crate::parse_config(&json!({"http":{"adapter_tokens":[
            {"name":"demo", "token":"demo"},
            {"name":"other", "token":"other"}
        ]}}))
        .unwrap();
        let http = HttpRoutes::new(&service, &config.http, &service.settings().body).unwrap();
        let app = http.active.read().unwrap().router.clone();
        (service, app)
    }

    #[tokio::test]
    async fn facts_move_only_within_local_slots_and_never_expand_selected_history() {
        let (service, app) = service();
        service
            .run_store(|store| {
                for source in ["shared", "private"] {
                    store
                        .write_keyed(
                            &format!("livingmemory/{source}/1"),
                            None,
                            &format!("bronze {source}"),
                            "fact",
                            1.0,
                            None,
                        )?
                        .unwrap();
                }
                Ok(())
            })
            .await
            .unwrap();
        let scope = json!({"adapter":"bot", "conversation":"chat", "persona":"main", "sender":"7"});
        let actor = json!({"provider":"demo", "account":"7"});
        for content in ["bronze alpha", "bronze bravo"] {
            post(
                &app,
                "demo",
                "memorize",
                &json!({"scope":scope,"content":content}),
            )
            .await;
        }
        let mut query = json!({"scope":scope,"actor":actor,"query":"bronze","kinds":["fact"],"history":{"sources":["shared"]}});
        let mut expected = post(&app, "demo", "recall", &query).await;
        assert_eq!(expected["hits"].as_array().unwrap().len(), 3);
        assert_eq!(expected["hits"][0]["memory"]["content"], "bronze shared");
        let target = &expected["hits"][2]["memory"];
        let vote = json!({"scope":scope,"actor":actor,"memory_id":target["id"],
            "expected_revision":target["revision"],"action":"helpful"});
        post(&app, "demo", "feedback", &vote).await;
        expected["hits"].as_array_mut().unwrap().swap(1, 2);
        expected["feedback_ranking"] = json!(["hits"]);
        assert_eq!(post(&app, "demo", "recall", &query).await, expected);
        query.as_object_mut().unwrap().remove("history");
        let other = post(&app, "other", "recall", &query).await;
        assert_eq!(other["hits"].as_array().unwrap().len(), 2);
        assert_eq!(other["hits"][1]["memory"]["id"], vote["memory_id"]);
        assert!(other.get("feedback_ranking").is_none());
        query.as_object_mut().unwrap().remove("kinds");
        let joint = post(&app, "demo", "search", &query).await;
        assert_eq!(joint["ranked"][0]["memory_id"], vote["memory_id"]);
        assert_eq!(joint["feedback_ranking"], json!(["ranked"]));
    }

    #[tokio::test]
    async fn explicit_votes_only_reorder_authorized_results_after_budgeting() {
        let (service, app) = service();
        let scope = json!({"adapter":"bot", "conversation":"chat", "persona":"main", "sender":"7"});
        let actor = json!({"provider":"demo", "account":"7"});
        for name in ["alpha", "bravo"] {
            let request = json!({"scope":scope, "actor":actor, "batch_id":name,
                "summary":format!("violet {name}"),
                "messages":[{"id":name, "role":"user", "content":format!("violet {name}")}]});
            post(&app, "demo", "remember", &request).await;
        }
        let query =
            json!({"scope":scope,"actor":actor,"query":"violet","strict":true,"compact":true});
        let before = post(&app, "demo", "recall", &query).await;
        let joint = post(&app, "demo", "search", &query).await;
        let first = &before["hits"][0]["memory"]["id"];
        let second = &before["hits"][1]["memory"]["id"];
        assert_eq!(joint["ranked"][1]["memory_id"], *second);
        let mut vote = json!({"scope":scope,"actor":actor,"memory_id":second,
            "expected_revision":1,"action":"helpful","reason":"private"});
        post(&app, "demo", "feedback", &vote).await;
        let mut expected = before.clone();
        expected["hits"].as_array_mut().unwrap().reverse();
        expected["feedback_ranking"] = json!(["hits"]);
        assert_eq!(post(&app, "demo", "recall", &query).await, expected);
        let mut expected_joint = joint.clone();
        expected_joint["summaries"]["hits"]
            .as_array_mut()
            .unwrap()
            .reverse();
        expected_joint["ranked"].as_array_mut().unwrap().reverse();
        expected_joint["feedback_ranking"] = json!(["summaries.hits", "ranked"]);
        assert_eq!(post(&app, "demo", "search", &query).await, expected_joint);

        let mut limited = query.clone();
        limited["limit"] = json!(1);
        let top = post(&app, "demo", "recall", &limited).await;
        assert_eq!(top["hits"][0]["memory"]["id"], *first);
        assert!(top.get("feedback_ranking").is_none());
        let mut strict = query.clone();
        strict["query"] = json!("violet bravo");
        let only = post(&app, "demo", "recall", &strict).await;
        assert_eq!(only["hits"].as_array().unwrap().len(), 1);
        assert_eq!(only["hits"][0]["memory"]["id"], *first);

        assert_eq!(post(&app, "other", "recall", &query).await, before);
        assert_eq!(post(&app, "other", "search", &query).await, joint);
        for field in ["actor", "as_of"] {
            let mut ordinary = query.clone();
            ordinary[field] = if field == "as_of" {
                json!("2099-01-01")
            } else {
                Value::Null
            };
            assert_eq!(post(&app, "demo", "recall", &ordinary).await, before);
            assert_eq!(post(&app, "demo", "search", &ordinary).await, joint);
        }
        let mut mismatch = query.clone();
        mismatch["actor"]["provider"] = json!("other");
        assert_eq!(post(&app, "demo", "search", &mismatch).await, joint);
        for (feedback, ranking) in [(false, true), (true, false), (true, true)] {
            let mut settings = (*service.settings()).clone();
            settings.features.feedback = feedback;
            settings.features.feedback_ranking = ranking;
            service
                .update_settings(settings, || Ok::<_, ()>(()))
                .unwrap();
            let result = post(&app, "demo", "recall", &query).await;
            assert_eq!(
                &result,
                if feedback && ranking {
                    &expected
                } else {
                    &before
                }
            );
        }
        vote["action"] = json!("uncertain");
        post(&app, "demo", "feedback", &vote).await;
        assert_eq!(post(&app, "demo", "recall", &query).await, before);
        vote["memory_id"] = first.clone();
        vote["action"] = json!("irrelevant");
        post(&app, "demo", "feedback", &vote).await;
        assert_eq!(post(&app, "demo", "recall", &query).await, expected);
    }
}
