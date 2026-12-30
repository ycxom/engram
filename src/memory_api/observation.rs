//! Adapter-selected speaker samples have no assistant turn, summary or retrieval side effects.
use super::*;
use crate::store::people::profile::ObservationResult;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    scope: Scope,
    actor: crate::store::actors::Actor,
    message_id: String,
    content: String,
    occurred_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Retraction {
    scope: Scope,
    actor: crate::store::actors::Actor,
    message_id: String,
}

impl Retraction {
    fn validate(self) -> Result<(PersonalScope, String), ApiError> {
        let personal = PersonalScope {
            scope: self.scope,
            actor: self.actor,
            channel: false,
        };
        personal.validate()?;
        require(
            personal.scope.individual()
                && personal.scope.bot.as_ref()
                    != Some(&format!(
                        "{}:{}",
                        personal.actor.provider, personal.actor.account
                    )),
            "observation requires a single human sender",
        )?;
        require(
            valid_identifier(&self.message_id, 256),
            "invalid observation message_id",
        )?;
        Ok((personal, self.message_id))
    }
}

pub(super) async fn observe(
    State(service): State<MemoryTools>,
    access: Client,
    Json(Object(args)): Json<Object<Observation>>,
) -> Result<Json<Value>, ApiError> {
    let Observation {
        scope,
        actor,
        message_id,
        content,
        occurred_at,
    } = args;
    let (personal, id) = Retraction {
        scope,
        actor,
        message_id,
    }
    .validate()?;
    require(
        valid_text(&content, service.settings().conversation.message_chars),
        "invalid observation content",
    )?;
    require(
        occurred_at.is_none_or(|t| (0..=253402300799).contains(&t)),
        "occurred_at must be Unix seconds in 1970–9999",
    )?;
    let result = service
        .run_store(move |store| {
            let (owner, ns) = personal.resolve(store, &access)?;
            store.observe_profile(&owner, &ns, &personal.actor, &id, &content, occurred_at)
        })
        .await?;
    match result {
        ObservationResult::Conflict => Err(ApiError(
            StatusCode::CONFLICT,
            "message_id already has different content",
        )),
        ObservationResult::Stored(created) => Ok(Json(json!({"created":created}))),
    }
}

pub(super) async fn forget(
    State(service): State<MemoryTools>,
    access: Client,
    Json(Object(args)): Json<Object<Retraction>>,
) -> Result<Json<Value>, ApiError> {
    let (personal, id) = args.validate()?;
    let deleted = service
        .run_store(move |store| {
            let (owner, _) = personal.resolve(store, &access)?;
            store.forget_observation(&owner, &id)
        })
        .await?;
    Ok(Json(json!({"deleted":deleted})))
}
