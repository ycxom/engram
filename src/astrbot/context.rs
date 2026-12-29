use super::{
    ApiError, Client, Extension, Json, JsonRejection, MemoryTools, Object, PersonalScope, Router,
    Scope, State, post, records::record_error, require,
};
use crate::{
    Store,
    settings::FeatureSettings,
    store::{actors::Actor, records::context::*},
};
use axum::routing::MethodRouter;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

impl Scope {
    fn room_owner(&self, client: &str, base: &str) -> String {
        json!([
            "room",
            client,
            base,
            self.adapter,
            self.bot,
            self.conversation,
            self.persona
        ])
        .to_string()
    }

    // Written in the batch transaction, never supplied by the caller or backfilled on retry.
    pub(super) fn archive_origin(
        &self,
        store: &Store,
        access: &Client,
        namespace: &str,
        channel: bool,
        actor: Option<&Actor>,
    ) -> Option<String> {
        let Extension(grant) = access.as_ref()?;
        let accounts = &store.settings().accounts;
        if !grant.unique_client
            || !self.individual(accounts)
            || self
                .bot
                .as_deref()
                .is_some_and(|b| accounts.group_of(b).is_some())
        {
            return None;
        }
        if channel {
            Some(self.room_owner(&grant.client, store.namespace()))
        } else {
            Some(self.owner(&grant.client, namespace, actor?))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request<T> {
    scope: Scope,
    #[serde(default)]
    channel: bool,
    actor: Option<Actor>,
    #[serde(flatten)]
    args: T,
}

#[derive(Clone, Copy)]
enum Access {
    Personal,
    Room,
    Either,
}

fn endpoint<T: DeserializeOwned + Send + 'static>(
    mode: Access,
    enabled: fn(&FeatureSettings) -> bool,
    read: bool,
    operation: fn(&Context<'_>, T) -> anyhow::Result<Value>,
) -> MethodRouter<MemoryTools> {
    post(
        move |State(service): State<MemoryTools>,
              access: Client,
              body: Result<Json<Object<Request<T>>>, JsonRejection>| async move {
            let Json(Object(Request {
                scope,
                channel,
                actor,
                args,
            })) = body.map_err(|e| ApiError(e.status(), "invalid conversation request"))?;
            scope.validate()?;
            require(
                if channel {
                    !matches!(mode, Access::Personal) && actor.is_none()
                } else {
                    !matches!(mode, Access::Room)
                        && actor.as_ref().is_some_and(|a| scope.matches_actor(a))
                },
                "expected a personal sender with actor or an explicit shared channel without actor",
            )?;
            let execute = move |store: &Store| {
                let Extension(grant) = access
                    .as_ref()
                    .filter(|Extension(g)| g.unique_client && enabled(&store.settings().features))
                    .ok_or(crate::social::Forbidden)?;
                let room = scope.room_owner(&grant.client, store.namespace());
                if let Some(actor) = actor {
                    let personal = PersonalScope {
                        scope,
                        channel,
                        actor,
                    };
                    let (owner, namespace) = personal.resolve(store, &access)?;
                    operation(
                        &Context {
                            store,
                            owner: &owner,
                            room: &room,
                            namespace: &namespace,
                            actor: Some(&personal.actor),
                        },
                        args,
                    )
                } else {
                    let ns = scope.checked_namespace(store, true, &access)?;
                    let owner = scope
                        .archive_origin(store, &access, &ns, true, None)
                        .ok_or(crate::social::Forbidden)?;
                    operation(
                        &Context {
                            store,
                            owner: &owner,
                            room: &room,
                            namespace: &ns,
                            actor: None,
                        },
                        args,
                    )
                }
            };
            if read {
                service.run_read(execute).await
            } else {
                service.run_store(execute).await
            }
            .map(Json)
            .map_err(record_error)
        },
    )
}

pub(super) fn routes() -> Router<MemoryTools> {
    use Access::*;
    let policy = |f: &FeatureSettings| f.conversation_policy;
    let topics = |f: &FeatureSettings| f.conversation_policy && f.episodes && f.followups;
    Router::new()
        .route(
            "/astrbot/source/resolve",
            endpoint(Either, |_| true, true, |db, req| db.resolve(req)),
        )
        .route(
            "/astrbot/relationship/event",
            endpoint(
                Personal,
                |f| f.relationship && f.relationship_events,
                false,
                |db, req| db.event(req),
            ),
        )
        .route(
            "/astrbot/room_terms/search",
            endpoint(Room, |f| f.room_terms, true, |db, req| db.terms(req)),
        )
        .route(
            "/astrbot/room_terms/upsert",
            endpoint(Room, |f| f.room_terms, false, |db, req| db.save_term(req)),
        )
        .route(
            "/astrbot/persona/get",
            endpoint(Either, |f| f.persona_state, true, |db, req| db.persona(req)),
        )
        .route(
            "/astrbot/persona/upsert",
            endpoint(
                Either,
                |f| f.persona_state,
                false,
                |db, req| db.save_persona(req),
            ),
        )
        .route(
            "/astrbot/conversation/get",
            endpoint(Personal, policy, true, |db, req| db.get_policy(req)),
        )
        .route(
            "/astrbot/conversation/upsert",
            endpoint(Personal, policy, false, |db, req| db.save_policy(req)),
        )
        .route(
            "/astrbot/conversation/check",
            endpoint(Personal, policy, true, |db, req| db.decide(req, false)),
        )
        .route(
            "/astrbot/conversation/claim",
            endpoint(Personal, policy, false, |db, req| db.decide(req, true)),
        )
        .route(
            "/astrbot/followups/upsert",
            endpoint(Personal, topics, false, |db, req| db.schedule(req)),
        )
        .route(
            "/astrbot/followups/cancel",
            endpoint(Personal, topics, false, |db, req| db.cancel(req)),
        )
        .route(
            "/astrbot/followups/due",
            endpoint(Personal, topics, true, |db, req| db.due(req)),
        )
}
