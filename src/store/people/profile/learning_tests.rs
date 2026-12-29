use super::*;
use crate::store::{MemType, SourceMessage, Validity, actors::Actor};
use serde_json::Value;
use std::path::Path;

const NS: &str = "\0astrbot:[\"main\",\"bot\",\"dm\",\"persona\",\"x\"]";

fn actor() -> Actor {
    Actor {
        provider: "demo".into(),
        account: "x".into(),
        display_name: "发言者".into(),
        alias: String::new(),
    }
}

fn target() -> Target {
    let id = account_id("main", "demo", "x");
    Target {
        person_id: id.clone(),
        target_id: id,
    }
}

fn edit(revision: Option<String>) -> Edit {
    Edit {
        target: target(),
        revision,
        personality: "手写偏好".into(),
        tone: "手写语气".into(),
        clients: vec!["bot".into()],
        mcp: true,
        learning: true,
    }
}

fn write(
    s: &Store,
    ns: &str,
    batch: &str,
    summary: &str,
    lines: &[&str],
    author: Option<Actor>,
) -> Result<i64> {
    let messages = lines
        .iter()
        .enumerate()
        .map(|(i, line)| SourceMessage {
            occurred_at: None,
            id: i.to_string(),
            role: "user".into(),
            content: (*line).to_owned(),
        })
        .collect::<Vec<_>>();
    Ok(s.remember_with_context(
        ns,
        batch,
        summary,
        &messages,
        None,
        Validity::default(),
        MemType::Factual,
        author.as_ref(),
    )?
    .0)
}

fn setup(s: &Store) -> Result<()> {
    write(
        s,
        NS,
        "first",
        "摘要",
        &["第一句", "第二句", "第三句"],
        Some(actor()),
    )?;
    assert!(s.save_profile(edit(None), &["bot".into()])?);
    Ok(())
}

fn profile(s: &Store) -> Result<Value> {
    Ok(s.people_list()?["people"][0]["profile_targets"][0]["profile"].take())
}

fn due(s: &Store) -> Result<()> {
    s.db.execute("UPDATE person_profile_learning SET next_at=0", [])?;
    Ok(())
}

fn learned() -> Option<(String, String)> {
    Some(("补充偏好".into(), "补充语气".into()))
}

#[test]
fn group_scene_controls_evidence_even_during_learning() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    let group = NS.replace("dm", "group:123");
    write(&s, NS, "pm", "私聊", &["私下发言"], Some(actor()))?;
    write(
        &s,
        &group,
        "group",
        "群聊",
        &["第一句", "第二句", "第三句"],
        Some(actor()),
    )?;
    write(&s, &group, "unknown", "群聊", &["未署名旧消息"], None)?;
    assert_eq!(s.profile_samples(target())?, ["私下发言"]);
    s.settings.profiles.learn_private = false;
    s.settings.profiles.learn_group = true;
    assert_eq!(s.profile_samples(target())?, ["第三句", "第二句", "第一句"]);
    // Without a recorded adapter the namespace's bot key is not sufficient
    // to rule out that the samples came through the disabled adapter.
    s.settings.profiles.scene_rules = serde_json::from_str(
        r#"[{"conversation":"group:123","adapter":"disabled","learn":false}]"#,
    )?;
    assert!(s.profile_samples(target())?.is_empty());
    s.settings.profiles.scene_rules.clear();
    assert!(s.save_profile(edit(None), &["bot".into()])?);
    let job = s.next_profile_learning()?.unwrap();
    s.settings.profiles.learn_group = false;
    assert!(!s.finish_profile_learning(job, learned())?);
    assert!(s.profile_samples(target())?.is_empty());
    s.settings.profiles.learn_group = true;
    due(&s)?;
    assert!(s.finish_profile_learning(s.next_profile_learning()?.unwrap(), learned())?);
    assert_eq!(profile(&s)?["learned_count"], 3);
    s.settings.profiles.learn_group = false;
    let manual = s.mcp_profile_prompt(&target().target_id)?.unwrap();
    assert!(manual.contains("手写偏好") && !manual.contains("补充偏好"));
    Ok(())
}

#[test]
fn discovery_waits_for_distinct_sender_messages_and_respects_exclusion() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    let mut cursor = Discovery::default();
    let lines = ["第一句", "第二句", "第三句", "第三句 "];
    write(&s, NS, "first", "摘要", &lines, Some(actor()))?;
    // Neither another base nor a shared conversation can supply the fourth quote.
    for ns in [NS.replace("main", "main2"), NS.replace("\"x\"", "null")] {
        write(&s, &ns, "other", "旁人", &["旁人的话"], Some(actor()))?;
    }
    assert!(cursor.next(&s)?.is_none());
    s.settings.profiles.auto_create = true;
    s.settings.profiles.min_messages = 4;
    assert!(cursor.next(&s)?.is_none());
    assert!(profile(&s)?.is_null());
    assert!(s.exclude_profile(target(), true)?);
    write(&s, NS, "second", "新摘要", &["第四句"], Some(actor()))?;
    assert!(cursor.next(&s)?.is_none());
    assert!(profile(&s)?.is_null());
    assert!(s.exclude_profile(target(), false)?);
    s.settings.profiles.learning_enabled = false;
    assert!(cursor.next(&s)?.is_none());
    assert!(profile(&s)?.is_null());
    s.settings.profiles.learning_enabled = true;
    let job = cursor.next(&s)?.unwrap();
    assert_eq!(job.samples.len(), 4);
    assert!(job.samples.iter().all(|text| !text.contains("旁人")));
    assert!(profile(&s)?["prompt"].as_str().unwrap().is_empty());
    assert!(s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 4);
    assert!(s.mcp_profile_prompt(&target().target_id)?.is_none());
    assert!(s.actor_profile("bot", &actor(), NS)?.is_none());
    Ok(())
}

#[test]
fn taking_over_an_automatic_profile_revokes_inherited_grants_and_inflight_work() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    s.settings.profiles.auto_create = true;
    s.settings.profiles.auto_mcp = true;
    s.settings.profiles.auto_clients = vec!["bot".into()];
    write(&s, NS, "first", "摘要", &["甲", "乙", "丙"], Some(actor()))?;
    let mut cursor = Discovery::default();
    let job = cursor.next(&s)?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    assert!(s.mcp_profile_prompt(&target().target_id)?.is_some());
    assert!(s.actor_profile("bot", &actor(), NS)?.is_some());
    write(&s, NS, "second", "新摘要", &["丁"], Some(actor()))?;
    due(&s)?;
    let pending = cursor.next(&s)?.unwrap();
    let mut e = edit(Some(profile(&s)?["revision"].as_str().unwrap().into()));
    e.mcp = false;
    e.clients.clear();
    assert!(s.save_profile(e, &["bot".into()])?);
    assert!(!s.finish_profile_learning(pending, learned())?);
    assert_eq!(profile(&s)?["automatic"], false);
    assert_eq!(profile(&s)?["learned_count"], 0);
    let job = cursor.next(&s)?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    assert!(
        profile(&s)?["prompt"]
            .as_str()
            .unwrap()
            .contains("手写偏好")
    );
    assert!(s.mcp_profile_prompt(&target().target_id)?.is_none());
    assert!(s.actor_profile("bot", &actor(), NS)?.is_none());
    Ok(())
}

#[test]
fn sample_window_is_shared_across_scopes_before_deduplication() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    setup(&s)?;
    for (name, line) in [("room-a", "近况甲"), ("room-b", "近况乙")] {
        write(
            &s,
            &NS.replace("dm", name),
            name,
            name,
            &[line; 48],
            Some(actor()),
        )?;
    }
    assert_eq!(s.profile_samples(target())?, ["近况乙", "近况甲"]);
    assert!(s.next_profile_learning()?.is_none());
    Ok(())
}

#[test]
fn learning_requires_a_stable_endpoint_and_unchanged_sources() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    s.db.execute("INSERT INTO person_profiles(base,target_id,label,personality,tone,clients,mcp) VALUES('main','n_1','提及','手写','','[]',1)", [])?;
    let mut e = edit(Some(profile(&s)?["revision"].as_str().unwrap().to_owned()));
    e.target = Target {
        person_id: "n_1".into(),
        target_id: "n_1".into(),
    };
    e.clients.clear();
    assert!(s.save_profile(e, &[]).is_err());
    assert!(s.next_profile_learning()?.is_none());
    setup(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    s.db.execute(
        "UPDATE astrbot_sources SET content='修改后的发言' WHERE seq=2",
        [],
    )?;
    assert!(!s.finish_profile_learning(job, learned())?);
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    s.db.execute("UPDATE memories SET revision=revision+1", [])?;
    assert!(
        !s.mcp_profile_prompt(&target().target_id)?
            .unwrap()
            .contains("补充语气")
    );
    Ok(())
}

#[test]
fn opts_in_per_endpoint_and_persists_only_valid_guidance() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("test.db");
    let s = Store::open(&path, "main".into())?;
    let old: Edit = serde_json::from_value(
        json!({"person_id":"x","target_id":"x","personality":"手写","tone":"","clients":[],"mcp":false}),
    )?;
    assert!(!old.learning);
    let mut e = edit(None);
    e.personality = "文".repeat(300);
    e.tone = "语".repeat(300);
    write(
        &s,
        NS,
        "few",
        "摘要",
        &["ＡＢＣ", "abc ", "第二句"],
        Some(actor()),
    )?;
    assert!(s.save_profile(e, &["bot".into()])?);
    assert!(s.next_profile_learning()?.is_none());
    assert_eq!(profile(&s)?["learning_status"], "等待本人发言");
    write(
        &s,
        NS,
        "more",
        "另外一条",
        &[&"🌻".repeat(500)],
        Some(actor()),
    )?;
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples.len(), 3);
    assert_eq!(job.samples[0].chars().count(), 320);
    let before = profile(&s)?;
    assert_eq!(before["learning_status"], "学习中");
    assert!(s.finish_profile_learning(job, Some(("偏".repeat(300), "调".repeat(300))))?);
    assert!(s.next_profile_learning()?.is_none());
    drop(s);
    let s = Store::open(&path, "main".into())?;
    let p = profile(&s)?;
    assert_eq!(p["revision"], before["revision"]);
    assert_eq!(p["learned_count"], 3);
    assert!(p["learned_at"].as_i64().unwrap() > 0);
    assert_eq!(p["clients"], json!(["bot"]));
    let prompt = s.mcp_profile_prompt(&target().target_id)?.unwrap();
    assert_eq!(prompt, p["prompt"].as_str().unwrap());
    assert!(prompt.chars().count() <= 900 && prompt.contains("低优先级"));
    assert!(prompt.contains(&"文".repeat(300)) && prompt.contains(&"语".repeat(300)));
    assert!(prompt.contains("偏偏") && prompt.contains("调调") && !prompt.contains("🌻"));
    assert!(s.actor_profile("other", &actor(), NS)?.is_none());
    assert_eq!(s.actor_profile("bot", &actor(), NS)?, Some(prompt));
    due(&s)?;
    assert!(s.next_profile_learning()?.is_none(), "unchanged evidence");
    let mut e = edit(Some(p["revision"].as_str().unwrap().to_owned()));
    e.learning = false;
    assert!(s.save_profile(e, &["bot".into()])?);
    assert!(
        !s.db
            .prepare("SELECT 1 FROM person_profile_learning")?
            .exists([])?
    );
    let p = profile(&s)?;
    assert_eq!(p["learning"], false);
    assert_eq!(p["learned_count"], 0);
    assert!(!p["prompt"].as_str().unwrap().contains("低优先级"));
    Ok(())
}

#[test]
fn revocation_invalidates_learning_even_if_the_summary_remains() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    setup(&s)?;
    write(
        &s,
        NS,
        "second",
        "摘要",
        &["第四句", "第五句", "第六句"],
        Some(actor()),
    )?;
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 6);
    let removal = s.forget_batch(NS, "first")?;
    assert!(removal.deleted && !removal.summary_deleted);
    let p = profile(&s)?;
    assert_eq!(p["learned_count"], 0);
    assert_eq!(p["learned_personality"], "");
    assert!(p["learned_at"].is_null());
    let prompt = s.mcp_profile_prompt(&target().target_id)?.unwrap();
    assert!(prompt.contains("手写偏好") && !prompt.contains("补充偏好"));
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.forget_batch(NS, "second")?.summary_deleted);
    assert!(!s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 0);
    Ok(())
}

#[test]
fn changing_authorization_deleting_or_expiring_lease_rejects_old_jobs() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    setup(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.next_profile_learning()?.is_none());
    due(&s)?;
    let live = s.next_profile_learning()?.unwrap();
    assert!(!s.finish_profile_learning(job, learned())?);
    assert!(s.finish_profile_learning(live, learned())?);
    write(&s, NS, "new", "新摘要", &["新增发言"], Some(actor()))?;
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    let mut e = edit(Some(profile(&s)?["revision"].as_str().unwrap().into()));
    e.mcp = false;
    assert!(s.save_profile(e, &["bot".into()])?);
    assert!(!s.finish_profile_learning(job, learned())?);
    assert!(s.mcp_profile_prompt(&target().target_id)?.is_none());
    assert!(
        !s.actor_profile("bot", &actor(), NS)?
            .unwrap()
            .contains("低优先级")
    );
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.delete_profile(target(), profile(&s)?["revision"].as_str().unwrap())?);
    assert!(s.save_profile(edit(None), &["bot".into()])?);
    assert!(!s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 0);
    Ok(())
}

#[test]
fn failed_attempts_back_off_and_keep_valid_previous_result() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    setup(&s)?;
    assert!(s.finish_profile_learning(s.next_profile_learning()?.unwrap(), learned())?);
    write(&s, NS, "new", "新摘要", &["新内容"], Some(actor()))?;
    for seconds in [900, 1800, 3600, 7200, 14400, 21600, 21600] {
        due(&s)?;
        assert!(!s.finish_profile_learning(s.next_profile_learning()?.unwrap(), None)?);
        assert!(s.next_profile_learning()?.is_none());
        let p = profile(&s)?;
        assert_eq!(p["learning_status"], "更新失败，稍后重试");
        assert_eq!(p["learned_personality"], "补充偏好");
        let delay = s.db.query_row(
            "SELECT next_at-unixepoch() FROM person_profile_learning",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        assert!((seconds - 2..=seconds).contains(&delay));
    }
    s.db.execute("UPDATE memories SET valid_until='2000-01-01'", [])?;
    assert_eq!(profile(&s)?["learned_count"], 0);
    Ok(())
}

#[test]
fn bindings_only_learn_their_sender_and_actors_require_authored_sources() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    let binding: crate::social::Binding = serde_json::from_value(
        json!({"id":"mybinding","client":"bot","label":"绑定","adapter":"bot","conversation":"dm","persona":"persona","sender":"x"}),
    )?;
    let id = binding_id(s.namespace(), &binding);
    s.settings.social.bindings.push(binding.clone());
    write(&s, NS, "first", "原文", &["旧版发言"], None)?;
    write(
        &s,
        NS,
        "second",
        "有作者",
        &["第二句", "第三句"],
        Some(actor()),
    )?;
    write(
        &s,
        &NS.replace("dm", "other"),
        "other",
        "另一会话",
        &["别处的发言"],
        Some(actor()),
    )?;
    write(
        &s,
        &NS.replace("\"x\"", "null"),
        "shared",
        "共享",
        &["共享发言"],
        Some(actor()),
    )?;
    assert_eq!(
        s.profile_samples(target())?,
        ["别处的发言", "第三句", "第二句"]
    );
    let mut e = edit(None);
    e.target = Target {
        person_id: id.clone(),
        target_id: id.clone(),
    };
    assert!(s.save_profile(e, &["bot".into()])?);
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, ["第三句", "第二句", "旧版发言"]);
    assert!(s.finish_profile_learning(job, learned())?);
    assert!(s.binding_profile(&binding)?.unwrap().contains("补充语气"));
    s.settings.social.bindings.clear();
    assert!(!s.mcp_profile_prompt(&id)?.unwrap().contains("补充语气"));
    Ok(())
}
