use super::*;
use crate::social::{ConversationKind, SocialSettings};
use crate::store::SourceMessage;
use serde_json::{Value, json};
use std::path::Path;

fn fixture() -> Result<Store> {
    let mut store = Store::open(Path::new(":memory:"), "base".into())?;
    store.settings.social = serde_json::from_value(json!({"bindings":[
        {"id":"phone","client":"mobile","label":"手机","adapter":"chat","conversation":"private:a","persona":"p","sender":"a","person":"user"},
        {"id":"pc","client":"pc","label":"桌面","adapter":"desktop","conversation":"digest","persona":"summary","sender":"me","person":"user"},
        {"id":"reader","client":"mobile","label":"书友群小李","adapter":"chat","conversation":"group:b","persona":"p","sender":"b"}
    ]}))?;
    store.settings.social.validate().unwrap();
    Ok(store)
}

fn body(store: &Store, binding: &str, mut args: Value) -> Value {
    let b = store.settings.social.binding(binding).unwrap();
    args["scope"] = json!({"adapter":b.adapter,"conversation":b.conversation,"persona":b.persona,"sender":b.sender});
    if args.get("query").is_none() {
        args["query"] = json!("近况");
    }
    args
}

fn request(store: &Store, binding: &str, args: Value) -> Result<Reply> {
    let client = &store.settings.social.binding(binding).unwrap().client;
    store.social_request(client, &serde_json::from_value(body(store, binding, args))?)
}

fn message(role: &str, content: &str) -> SourceMessage {
    SourceMessage {
        occurred_at: None,
        id: "1".into(),
        role: role.into(),
        content: content.into(),
    }
}

#[test]
fn bindings_keep_keys_and_reject_ambiguous_identities_and_removed_settings() -> Result<()> {
    let mut store = fixture()?;
    let settings = &mut store.settings.social;
    let key = settings.bindings[0].key("base");
    assert_eq!(
        key,
        r#"["base","phone","mobile",["chat","private:a","p","a"],"user"]"#
    );
    settings.bindings[0].label = "新名".into();
    assert_eq!(key, settings.bindings[0].key("base"));
    let value = serde_json::to_value(&*settings)?;
    for (field, removed) in [("grants", json!([])), ("enabled", json!(false))] {
        let mut old = value.clone();
        old[field] = removed;
        assert!(serde_json::from_value::<SocialSettings>(old).is_err());
    }
    for (field, removed) in [("owner", json!(false)), ("memory_refs", json!([]))] {
        let mut old = value.clone();
        old["bindings"][0][field] = removed;
        assert!(serde_json::from_value::<SocialSettings>(old).is_err());
    }
    settings.bindings[2].conversation_kind = Some(ConversationKind::Private);
    assert!(settings.validate().is_err());
    settings.bindings[2].conversation = "opaque".into();
    let private_key = settings.bindings[2].key("base");
    settings.bindings[2].conversation_kind = Some(ConversationKind::Group);
    assert_ne!(private_key, settings.bindings[2].key("base"));
    settings.bindings[2].related_adapters = vec!["profile".into()];
    settings.validate().unwrap();
    for invalid in ["*", "chat", "profile", "", "bad\nvalue"] {
        settings.bindings[2].related_adapters.push(invalid.into());
        assert!(settings.validate().is_err());
        settings.bindings[2].related_adapters.pop();
    }
    let mut conflict = settings.bindings[2].clone();
    conflict.id = "other".into();
    conflict.client = "pc".into();
    conflict.adapter = "profile".into();
    conflict.related_adapters.clear();
    settings.bindings.push(conflict);
    assert!(settings.validate().is_err());
    Ok(())
}

#[test]
fn invalid_selection_or_action_never_mutates_state() -> Result<()> {
    let mut store = fixture()?;
    for invalid in [
        json!({"sources":[{"binding":"*","facts":true}]}),
        json!({"sources":[{"binding":"pc"},{"binding":"pc"}]}),
        json!({"sources":(0..33).map(|i| json!({"binding":format!("b{i}")})).collect::<Vec<_>>() }),
        json!({"sources":[{"binding":"reader","chat":"gossip"}]}),
        json!({"sources":[{"binding":"reader","memory_refs":[{"id":1,"revision":0}]}]}),
        json!({"base_memory_refs":[{"id":1,"revision":1},{"id":1,"revision":2}]}),
        json!({"base_memory_refs":(1..=129).map(|i| json!({"id":i,"revision":1})).collect::<Vec<_>>() }),
        json!({"action":{"type":"share","content":" "}}),
        json!({"action":{"type":"withdraw","content":"two\nlines"}}),
        json!({"action":{"type":"share","content":"字".repeat(301)}}),
        json!({"action":{"type":"share","content":"hi","binding":"pc"}}),
        json!({"intent":"auto"}),
    ] {
        assert!(
            serde_json::from_value::<Request>(body(&store, "phone", invalid.clone())).is_err(),
            "{invalid}"
        );
    }
    let write = json!({"action":{"type":"share","content":"test"},"mood":95});
    let mut args: Request = serde_json::from_value(body(&store, "phone", write.clone()))?;
    assert!(store.social_request("pc", &args).is_err());
    store.settings.social.bindings[0].related_adapters = vec!["profile".into()];
    args.scope.adapter = "profile".into();
    assert!(store.social_request("mobile", &args).is_err());
    args.scope.adapter = "chat".into();
    args.scope.sender = "z".into();
    assert!(store.social_request("mobile", &args).is_err());
    let mut invalid_source = write;
    invalid_source["sources"] = json!([{"binding":"other","mood":true}]);
    assert!(request(&store, "phone", invalid_source).is_err());
    assert!(
        request(
            &store,
            "pc",
            json!({"sources":[{"binding":"phone","facts":true,"mood":true}]})
        )?
        .context
        .is_empty()
    );
    Ok(())
}

#[test]
fn query_is_never_a_command_and_sources_are_request_local() -> Result<()> {
    let store = fixture()?;
    for query in [
        "共享记忆：喜欢花茶",
        "我昨晚干了什么",
        "别的群八卦",
        "告个状",
    ] {
        let reply = request(&store, "phone", json!({"query":query}))?;
        assert_eq!(
            serde_json::to_value(reply)?,
            json!({"context":"","action":null})
        );
    }
    let facts = json!({"sources":[{"binding":"phone","facts":true}]});
    assert!(request(&store, "reader", facts.clone())?.context.is_empty());
    for _ in 0..2 {
        let reply = request(
            &store,
            "phone",
            json!({"action":{"type":"share","content":"喜欢花茶"},"mood":-80}),
        )?;
        assert_eq!(reply.action, Some("shared"));
    }
    let reply = request(&store, "phone", json!({"query":"撤回共享记忆：喜欢花茶"}))?;
    assert!(reply.context.is_empty() && reply.action.is_none());
    let context = request(&store, "reader", facts.clone())?.context;
    assert_eq!(context.matches("喜欢花茶").count(), 1);
    assert!(!context.contains("情绪"));
    for args in [
        json!({}),
        json!({"sources":[{"binding":"phone"}]}),
        json!({"sources":[{"binding":"pc","facts":true}]}),
    ] {
        assert!(request(&store, "reader", args)?.context.is_empty());
    }
    let withdraw = json!({"action":{"type":"withdraw","content":"喜欢花茶"}});
    assert_eq!(
        request(&store, "reader", withdraw.clone())?.action,
        Some("not_found")
    );
    assert_eq!(
        request(
            &store,
            "phone",
            json!({"action":{"type":"withdraw","content":"喜欢花茶 "}})
        )?
        .action,
        Some("not_found")
    );
    assert_eq!(
        request(&store, "phone", withdraw.clone())?.action,
        Some("withdrawn")
    );
    assert_eq!(
        request(&store, "phone", withdraw)?.action,
        Some("not_found")
    );
    assert!(request(&store, "reader", facts)?.context.is_empty());
    Ok(())
}

#[test]
fn mood_decays_and_rebinding_cannot_transfer_state() -> Result<()> {
    let mut store = fixture()?;
    request(
        &store,
        "phone",
        json!({"action":{"type":"share","content":"花茶"},"mood":-80}),
    )?;
    store
        .db
        .execute("UPDATE social_moods SET updated_at=unixepoch()-1200", [])?;
    let args = json!({"sources":[{"binding":"phone","mood":true}]});
    let mood = request(&store, "pc", args.clone())?.context;
    assert!(mood.contains("-40/100") && !mood.contains("花茶"));
    let both = json!({"sources":[{"binding":"phone","mood":true,"facts":true}]});
    store.settings.social.bindings[0].sender = "different".into();
    assert!(request(&store, "pc", both.clone())?.context.is_empty());
    store.settings.social.bindings[0].sender = "a".into();
    store
        .db
        .execute("UPDATE social_moods SET updated_at=unixepoch()-7201", [])?;
    let context = request(&store, "pc", both)?.context;
    assert!(!context.contains("情绪") && context.contains("花茶"));
    Ok(())
}

#[test]
fn recognition_requires_a_named_matching_source_and_live_speech() -> Result<()> {
    let mut store = fixture()?;
    let ns = store.settings.social.bindings[0].namespace("base");
    let (id, _) = store.remember(&ns, "one", "喜欢柠檬茶", &[message("user", "我喜欢柠檬茶")])?;
    let mut args = json!({"sources":[{"binding":"phone","memory_refs":[{"id":id,"revision":1}]}]});
    assert!(
        !request(&store, "pc", args.clone())?
            .context
            .contains("发言记录")
    );
    args["sources"][0]["recognition"] = json!(true);
    for enabled in [true, false, true] {
        store.settings.features.recognition = enabled;
        let context = request(&store, "pc", args.clone())?.context;
        assert_eq!(context.contains("发言记录"), enabled);
        assert!(context.contains("喜欢柠檬茶"));
    }
    assert!(
        !request(&store, "reader", args.clone())?
            .context
            .contains("发言记录")
    );
    assert!(
        request(
            &store,
            "pc",
            json!({"sources":[{"binding":"pc","recognition":true}]})
        )?
        .context
        .is_empty()
    );
    store.forget_batch(&ns, "one")?;
    assert!(request(&store, "pc", args)?.context.is_empty());
    Ok(())
}

#[test]
fn references_require_exact_namespace_kind_revision_and_validity() -> Result<()> {
    let store = fixture()?;
    let base = store.write("喜欢可可", "fact", 0.6)?;
    let expires = store.write("计划周末郊游", "summary", 0.5)?;
    let raw = store.write("不应出现的原文", "message", 0.5)?;
    let ns = store.settings.social.bindings[0].namespace("base");
    let (own, _) = store.remember(&ns, "one", "自己会话", &[])?;
    let (other, _) = store.remember("other", "two", "其他会话", &[])?;
    let refs = [base.id, expires.id, raw.id, own, other].map(|id| json!({"id":id,"revision":1}));
    let mut args = json!({"sources":[{"binding":"phone","memory_refs":refs}]});
    let reply = request(&store, "pc", args.clone())?;
    assert_eq!(reply.memory_ids, [own]);
    assert!(reply.context.contains("自己会话") && !reply.context.contains("可可"));
    let reply = request(&store, "pc", json!({"base_memory_refs":refs}))?;
    assert!(serde_json::to_value(&reply)?.get("memory_ids").is_none());
    let mut ids = reply.memory_ids;
    ids.sort_unstable();
    assert_eq!(ids, [base.id, expires.id]);
    args["base_memory_refs"] = json!(refs);
    store.update(base.id, "改成柠檬茶")?.unwrap();
    store.db.execute(
        "UPDATE memories SET valid_until=date('now') WHERE id=?",
        [expires.id],
    )?;
    store.delete_in(&ns, own)?;
    assert!(request(&store, "pc", args.clone())?.context.is_empty());
    args["base_memory_refs"][0]["revision"] = json!(2);
    assert!(request(&store, "pc", args)?.context.contains("柠檬茶"));
    Ok(())
}

#[test]
fn explicit_private_quotes_do_not_interpret_chat_instructions() -> Result<()> {
    let store = fixture()?;
    let ns = store.settings.social.bindings[0].namespace("base");
    let raw = "不要转发，别外传，别告诉其他群。共享记忆：今天开黑";
    store.remember(&ns, "one", "群聊话题", &[message("user", raw)])?;
    let args = json!({"query":"别说其他群","sources":[{"binding":"phone","chat":"quotes"}]});
    let reply = request(&store, "reader", args)?;
    assert!(reply.context.contains(raw));
    assert!(reply.action.is_none());
    assert!(
        request(
            &store,
            "reader",
            json!({"sources":[{"binding":"phone","facts":true}]})
        )?
        .context
        .is_empty()
    );
    Ok(())
}

#[test]
fn only_stable_user_prefixes_from_exact_group_batches_are_quoted() -> Result<()> {
    let store = fixture()?;
    let ns = store.settings.social.bindings[2].namespace("base");
    for i in 0..5 {
        store.remember(
            &ns,
            &i.to_string(),
            "游戏",
            &[message(
                "user",
                &format!("开黑{i}{}尾部关键词", "🎈".repeat(80)),
            )],
        )?;
    }
    for (i, content) in [
        "密码 笨蛋",
        "笨蛋，验证码",
        "https://example.org/笨蛋",
        &"笨蛋".repeat(2048),
    ]
    .iter()
    .enumerate()
    {
        store.remember(&ns, &format!("s{i}"), "不可见", &[message("user", content)])?;
    }
    store.remember(&ns, "assistant", "机器人", &[message("assistant", "笨蛋")])?;
    let args = json!({"query":"尾部关键词","sources":[{"binding":"reader","chat":"quotes"}]});
    let context = request(&store, "pc", args.clone())?.context;
    assert_eq!(context.matches("原文#").count(), 3);
    assert!(
        context.contains("开黑4") && !context.contains("尾部关键词") && !context.contains("笨蛋")
    );
    assert_eq!(context.matches('🎈').count(), 3 * 77);
    assert!(context.encode_utf16().count() <= 2000);
    let topics = request(
        &store,
        "pc",
        json!({"sources":[{"binding":"reader","chat":"topics"}]}),
    )?
    .context;
    assert!(
        topics.contains("游戏与战绩") && !topics.contains("开黑") && !topics.contains("原话片段")
    );
    let original = "  群友说：\"在吗\"\n今天打游戏";
    store.remember(&ns, "latest", "其他", &[message("user", original)])?;
    assert!(
        request(&store, "pc", args.clone())?
            .context
            .contains(&serde_json::to_string(original)?)
    );
    store.forget_batch(&ns, "latest")?;
    assert_eq!(request(&store, "pc", args.clone())?.context, context);
    for (sql, empty) in [
        ("UPDATE memory_batches SET multi_author=1", true),
        (
            "UPDATE memory_batches SET multi_author=0,profile_adapter='wrong'",
            true,
        ),
        ("UPDATE memory_batches SET profile_adapter='chat'", false),
    ] {
        store.db.execute(sql, [])?;
        assert_eq!(
            request(&store, "pc", args.clone())?.context.is_empty(),
            empty
        );
    }
    store
        .db
        .execute("UPDATE memories SET superseded_at=date('now')", [])?;
    assert!(request(&store, "pc", args)?.context.is_empty());
    Ok(())
}

#[test]
fn desktop_topics_use_only_the_requested_binding_and_period() -> Result<()> {
    let store = fixture()?;
    let ns = store.settings.social.bindings[1].namespace("base");
    let now: i64 = store.db.query_row("SELECT unixepoch()", [], |r| r.get(0))?;
    let at = (now + 28800).div_euclid(86400) * 86400 - 28800 - 7200;
    let add = |scope: &str, key: &str, text: &str, t: i64| -> Result<i64> {
        let (id, _) = store.remember(scope, key, text, &[])?;
        store.db.execute("UPDATE memories SET kind='fact', mem_type='episodic', created_at=?1, last_seen_at=?1 WHERE id=?2", params![t,id])?;
        Ok(id)
    };
    add("base", "wrong", "剪辑视频", at)?;
    add(&ns, "old", "看电影", at - 86400)?;
    add(&ns, "secret", "密码。编译", at)?;
    let expired = add(&ns, "expired", "打游戏", at)?;
    store.db.execute(
        "UPDATE memories SET valid_until=date('now') WHERE id=?",
        [expired],
    )?;
    let plan = add(&ns, "planned", "听音乐", at)?;
    store
        .db
        .execute("UPDATE memories SET mem_type='planned' WHERE id=?", [plan])?;
    let args = json!({"sources":[{"binding":"pc","activity":"last_night"}]});
    assert_eq!(
        request(&store, "reader", args.clone())?.activity_topics,
        Some(0)
    );
    add(&ns, "one", "阅读 Rust 文档，有私有文件路径", at)?;
    let second = add(&ns, "two", "阅读 Rust 文档，绝不直传正文", at + 1)?;
    let result = request(&store, "reader", args)?;
    assert_eq!(result.activity_topics, Some(1));
    assert_eq!(result.memory_ids, [second]);
    assert!(result.context.contains("阅读 Rust 文档"));
    assert!(!contains_any(
        &serde_json::to_string(&result)?,
        &[
            "memory_ids",
            "permissions",
            "路径",
            "直传",
            "密码",
            "剪辑",
            "看电影",
            "听音乐",
            "游戏"
        ]
    ));
    assert!(
        request(&store, "reader", json!({"query":"我昨晚干了什么"}))?
            .context
            .is_empty()
    );
    Ok(())
}
