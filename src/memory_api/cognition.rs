use super::*;
use crate::store::{
    actors::Actor,
    cognition::{Context, Rating},
};
use serde_json::{Value, json};

impl ScopedQuery {
    pub(super) fn cognitive_context(
        &self,
        store: &crate::Store,
        access: &Client,
        actor: Option<&Actor>,
        namespace: &str,
        hits: (&SearchResult, &[i64]),
    ) -> anyhow::Result<Option<Context>> {
        if !self.cognition
            || self.channel
            || self.profile_group.is_some()
            || self.profile_actor.is_some()
            || !self.scope.individual()
            || self.mem_type.is_some()
            || crate::store::contains_identifier(&self.query)
        {
            return Ok(None);
        }
        let (Some(Extension(identity)), Some(actor)) = (access, actor) else {
            return Ok(None);
        };
        if !self.scope.matches_actor(actor) {
            return Err(crate::social::Forbidden.into());
        }
        store.check_personal_actor(namespace, actor)?;
        let owner = self.scope.owner(&identity.client, namespace, actor);
        store.cognition(
            &owner,
            self.cognition_query.as_deref().unwrap_or(&self.query),
            self.cognition_hint.as_deref(),
            hits,
            self.options,
        )
    }
}

pub(super) fn routes() -> Router<MemoryTools> {
    Router::new()
        .route("/cognition/feedback", post(feedback))
        .route("/cognition/consolidate", post(consolidate))
        .route("/cognition/timeline", post(timeline))
}
#[derive(Deserialize)]
struct Timeline {
    #[serde(flatten)]
    personal: PersonalScope,
    before: Option<(i64, i64)>,
    #[serde(default)]
    history: History,
    history_before: Option<(i64, i64)>,
}
async fn timeline(
    State(service): State<MemoryTools>,
    access: Client,
    Json(q): Json<Timeline>,
) -> Result<Json<Value>, ApiError> {
    q.personal.validate()?;
    q.history.validate()?;
    require(
        q.history_before.is_none() || q.history.selected(),
        "history_before requires explicit history selection",
    )?;
    Ok(Json(
        service
            .run_read(move |s| {
                let (who, namespace) = q.personal.resolve(s, &access)?;
                if !s.settings().cognition.enabled || !s.settings().features.timeline {
                    return Err(crate::social::Forbidden.into());
                }
                let mut page = s.autobiography(&who, q.before)?;
                if q.history.selected() {
                    let linked = q.personal.scope.linked_scope(s, &q.history);
                    let scope = q.history.read_scope(&namespace, linked.as_deref());
                    page["history"] = s.archive_timeline(scope, q.history_before)?;
                }
                Ok(page)
            })
            .await?,
    ))
}
async fn consolidate(
    State(service): State<MemoryTools>,
    access: Client,
    Json(q): Json<PersonalScope>,
) -> Result<Json<Value>, ApiError> {
    q.validate()?;
    let count = service
        .run_store(move |s| {
            let (who, _) = q.resolve(s, &access)?;
            if !s.settings().cognition.enabled {
                return Err(crate::social::Forbidden.into());
            }
            s.consolidate(Some(&who))
        })
        .await?;
    Ok(Json(json!({"processed":count})))
}
#[derive(Deserialize)]
struct Feedback {
    #[serde(flatten)]
    personal: PersonalScope,
    #[serde(flatten)]
    rating: Rating,
}
async fn feedback(
    State(service): State<MemoryTools>,
    access: Client,
    Json(q): Json<Feedback>,
) -> Result<Json<Value>, ApiError> {
    q.personal.validate()?;
    require(q.rating.valid(), "invalid feedback or missing source_seq")?;
    let result = service
        .run_store(move |s| {
            let (who, _) = q.personal.resolve(s, &access)?;
            if !s.settings().cognition.enabled || !s.settings().features.feedback {
                return Err(crate::social::Forbidden.into());
            }
            s.rate_event(&who, &q.rating)
        })
        .await?;
    match result {
        Some(created) => Ok(Json(json!({"created":created}))),
        None => Err(ApiError(
            StatusCode::CONFLICT,
            "event, revision, evidence or request id mismatch",
        )),
    }
}
