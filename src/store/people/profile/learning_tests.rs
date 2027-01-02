use super::*;
use crate::store::{MemType, ProfileArchive, SourceMessage, Validity, actors::Actor};
use serde_json::Value;
use std::path::Path;

const NS: &str = "\0engram:[\"main\",\"bot\",\"dm\",\"persona\",\"x\"]";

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
    Ok(s.archive_batch(
        ns,
        batch,
        summary,
        &messages,
        None,
        Validity::default(),
        MemType::Factual,
        author.as_ref(),
        None,
        ProfileArchive {
            sample: true,
            ..Default::default()
        },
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
    assert!(s.save_profile(edit(None))?);
    Ok(())
}

fn profile(s: &Store) -> Result<Value> {
    Ok(s.people_with_profiles()?["people"][0]["profile_targets"][0]["profile"].take())
}

fn due(s: &Store) -> Result<()> {
    s.db.execute("UPDATE person_profile_learning SET next_at=0", [])?;
    Ok(())
}

fn learned() -> Option<Draft> {
    Some(Draft::Impression("补充偏好".into(), "补充语气".into()))
}

#[test]
fn inconclusive_drafts_wait_for_new_evidence_without_backoff_or_erasure() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    s.settings.profiles.auto_create = true;
    s.settings.profiles.min_messages = 1;
    s.settings.profiles.refresh_minutes = 0;
    let mut cursor = Discovery::default();
    let add = |id, text| s.observe_profile("owner", NS, &actor(), id, text, None);
    add("1", "好的")?;
    let job = cursor.next(&s)?.unwrap();
    assert!(s.finish_profile_learning(job, Some(Draft::Insufficient))?);
    assert!(s.actor_profile(&actor(), NS)?.is_none());
    let p = s.profile_progress_details(1, 10, "", "waiting")?;
    assert_eq!(p["details"][0]["inconclusive"], true);
    assert_eq!(p["details"][0]["missing"], 0);
    assert_eq!(p["waiting"], 1);
    assert_eq!(p["pending"], 0);
    assert_eq!(p["retrying"], 0);
    assert!(cursor.next(&s)?.is_none());
    due(&s)?;
    assert!(
        cursor.next(&s)?.is_none(),
        "skip unchanged evidence even after the wait"
    );
    add("2", "喜欢安静看书")?;
    let job = cursor.next(&s)?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    let first = s.actor_profile(&actor(), NS)?.unwrap();
    add("3", "等我一下")?;
    let job = cursor.next(&s)?.unwrap();
    assert!(s.finish_profile_learning(job, Some(Draft::Insufficient))?);
    assert_eq!(s.actor_profile(&actor(), NS)?.unwrap(), first);
    assert!(cursor.next(&s)?.is_none());
    add("4", "等等")?;
    let job = cursor.next(&s)?.unwrap();
    add("5", "下次直接说结论")?;
    assert!(s.finish_profile_learning(job, Some(Draft::Insufficient))?);
    let job = cursor.next(&s)?.expect("evidence arrived during inference");
    assert_eq!(job.samples[0], "下次直接说结论");
    assert!(s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 5);
    Ok(())
}

#[test]
fn first_impressions_grow_roll_and_retract_with_their_sources() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    s.settings.profiles.auto_create = true;
    s.settings.profiles.min_messages = 1;
    s.settings.profiles.max_messages = 13;
    s.settings.profiles.refresh_minutes = 0;
    let mut cursor = Discovery::default();
    assert!(cursor.next(&s)?.is_none());
    let add = |i: usize| {
        s.observe_profile(
            "owner",
            NS,
            &actor(),
            &i.to_string(),
            &format!("发言{i}"),
            None,
        )
    };
    let detail =
        || -> Result<Value> { Ok(s.profile_progress_details(1, 10, "", "")?["details"][0].take()) };
    for i in 1..=14 {
        assert_eq!(add(i)?, ObservationResult::Stored(true));
        let count = i.min(13);
        let before = detail()?;
        assert_eq!(before["samples"], count);
        assert_eq!(before["learned_count"], (i - 1).min(13));
        assert_eq!(before["changed"], i > 1);
        let job = cursor.next(&s)?.unwrap();
        let lines = (1..=i)
            .rev()
            .take(13)
            .map(|n| format!("发言{n}"))
            .collect::<Vec<_>>();
        assert_eq!(job.samples, lines);
        let result = Some(Draft::Impression(
            format!("第{i}次判断"),
            "先听对方说".into(),
        ));
        assert!(s.finish_profile_learning(job, result)?);
        let label = match i {
            1 | 2 => "初步印象",
            3..=11 => "逐步了解",
            _ => "多次观察",
        };
        let row = detail()?;
        assert_eq!(row["learned_count"], count);
        assert_eq!(row["learned_stage"], label);
        assert_eq!(row["changed"], false);
        let saved = profile(&s)?;
        assert_eq!(saved["learned_stage"], label);
        let prompt = s.actor_profile(&actor(), NS)?.unwrap();
        let draft = guidance(count).unwrap();
        assert!(draft.contains(label) && draft.contains(&format!("依据 {count} 条")));
        assert!(!prompt.contains("依据 ") && !prompt.contains("条发言"));
        assert!(prompt.contains("先接眼前这句") && prompt.contains("别透露画像"));
        assert_eq!(prompt.contains("初步印象"), i <= 2);
        assert!(prompt.contains(&format!("第{i}次判断")) && !prompt.contains("发言1"));
        if i <= 2 {
            assert!(draft.contains("好像") && draft.contains("别当成固定性格"));
        }
        assert_eq!(add(i)?, ObservationResult::Stored(false));
        assert!(cursor.next(&s)?.is_none(), "no inference without a change");
    }
    assert!(s.forget_observation("owner", "1")?);
    assert!(
        s.actor_profile(&actor(), NS)?.is_some(),
        "outside the window"
    );
    assert!(cursor.next(&s)?.is_none());
    assert!(s.forget_observation("owner", "14")?);
    assert!(s.actor_profile(&actor(), NS)?.is_none());
    let row = detail()?;
    assert!(row["learned_stage"].is_null());
    assert_eq!(row["learned_count"], 0);
    let refresh = cursor.next(&s)?.expect("retraction interrupts idle wait");
    assert_eq!(refresh.samples.len(), 12);
    assert!(s.finish_profile_learning(refresh, learned())?);
    Ok(())
}

#[test]
fn reconfiguring_the_window_preserves_evidence_and_respects_provider_backoff() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    let mut cursor = Discovery::default();
    write(&s, NS, "one", "摘要一", &["喜欢咖啡"], Some(actor()))?;
    assert!(s.save_profile(edit(None))?);
    assert!(cursor.next(&s)?.is_none());
    s.settings.profiles.min_messages = 1;
    s.settings.profiles.max_messages = 1;
    let job = cursor
        .next(&s)?
        .expect("new lower bound reaches a sleeping profile");
    assert!(s.finish_profile_learning(job, learned())?);
    let prompt = s.profile_prompt(&target().target_id)?.unwrap();
    assert!(prompt.contains("手写偏好") && prompt.contains("初步印象"));
    assert!(prompt.contains("手写偏好为准"));
    write(&s, NS, "two", "摘要二", &["换成茶了"], Some(actor()))?;
    s.settings.profiles.max_messages = 96;
    assert!(
        cursor.next(&s)?.is_none(),
        "positive cooldown still applies"
    );
    s.settings.profiles.refresh_minutes = 0;
    let job = cursor.next(&s)?.unwrap();
    assert_eq!(job.samples, ["换成茶了", "喜欢咖啡"]);
    assert!(s.finish_profile_learning(job, learned())?);
    s.settings.profiles.max_messages = 1;
    assert_eq!(profile(&s)?["learned_count"], 2, "new limit is prospective");
    let job = cursor.next(&s)?.unwrap();
    assert_eq!(job.samples, ["换成茶了"]);
    assert!(!s.finish_profile_learning(job, None)?);
    s.settings.profiles.max_messages = 8;
    write(&s, NS, "three", "摘要三", &["我在喝花茶"], Some(actor()))?;
    assert!(cursor.next(&s)?.is_none(), "retry delay not bypassed");
    assert_eq!(profile(&s)?["learned_count"], 2);
    Ok(())
}

#[test]
fn full_selection_is_persisted_and_rechecked_even_after_reopening() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("range.db");
    let mut s = Store::open(&path, "main".into())?;
    s.settings.profiles.auto_create = true;
    s.settings.profiles.min_messages = 96;
    s.settings.profiles.max_messages = 96;
    let lines: Vec<_> = (0..97).map(|n| format!("归档内容{n}")).collect();
    write(
        &s,
        NS,
        "full",
        "摘要",
        &lines.iter().map(String::as_str).collect::<Vec<_>>(),
        Some(actor()),
    )?;
    let job = Discovery::default().next(&s)?.unwrap();
    assert_eq!(job.samples.len(), 96);
    assert_eq!(job.samples[95], "归档内容1");
    assert!(s.finish_profile_learning(job, learned())?);
    drop(s);
    let s = Store::open(&path, "main".into())?;
    assert_eq!(profile(&s)?["learned_count"], 96);
    assert_eq!(s.profile_samples(target())?.len(), 12);
    s.db.execute("UPDATE memory_sources SET content='更正' WHERE seq=2", [])?;
    assert!(s.profile_prompt(&target().target_id)?.is_none());
    Ok(())
}

#[test]
fn long_archives_keep_recent_and_early_quotes_in_descending_order() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    let lines: Vec<_> = (1..=4096).map(|n| format!("发言{n}")).collect();
    write(
        &s,
        NS,
        "history",
        "长期对话",
        &lines.iter().map(String::as_str).collect::<Vec<_>>(),
        Some(actor()),
    )?;
    s.db.execute("UPDATE memory_batches SET profile_sample=0", [])?;
    s.settings.profiles.min_messages = 1;
    for limit in [1, 2, 12, 96] {
        s.settings.profiles.max_messages = limit;
        let sample = s.profile_samples(target())?;
        assert_eq!(sample.len(), limit);
        assert_eq!(sample[0], "发言4096");
        let numbers = sample
            .iter()
            .map(|text| text.strip_prefix("发言").unwrap().parse::<usize>())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert!(numbers.windows(2).all(|pair| pair[0] > pair[1]));
        if limit > 1 {
            assert!(
                numbers[limit - 1] <= 96,
                "must reach beyond the newest window"
            );
        }
        assert_eq!(sample, s.profile_samples(target())?);
    }
    assert!(s.save_profile(edit(None))?);
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, s.profile_samples(target())?);
    let oldest = job.samples.last().unwrap().clone();
    assert!(s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 96);
    assert_eq!(
        s.db.execute(
            "UPDATE memory_sources SET content='更正' WHERE content=?1",
            [oldest]
        )?,
        1
    );
    assert_eq!(profile(&s)?["learned_count"], 0);
    Ok(())
}

#[test]
fn observations_refresh_changed_samples_and_preserve_current_evidence() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    s.settings.profiles.min_messages = 12;
    s.settings.profiles.auto_create = true;
    let add = |n: usize| -> Result<()> {
        let text = format!("喜欢阅读第{n}本书");
        assert_eq!(
            s.observe_profile("sender", NS, &actor(), &n.to_string(), &text, None)?,
            ObservationResult::Stored(true)
        );
        Ok(())
    };
    let id = target().target_id;
    for n in 1..=11 {
        add(n)?;
    }
    assert!(Discovery::default().next(&s)?.is_none());
    write(&s, NS, "batch", "摘要", &["喜欢阅读第1本书"], Some(actor()))?;
    assert!(Discovery::default().next(&s)?.is_none());
    add(12)?;
    let initial = Discovery::default().next(&s)?.unwrap();
    assert_eq!(initial.samples.len(), 12);
    assert_eq!(initial.samples[0], "喜欢阅读第12本书");
    assert_eq!(initial.samples[1], "喜欢阅读第1本书");
    assert!(s.finish_profile_learning(initial, learned())?);
    add(13)?;
    assert!(
        s.next_profile_learning()?.is_none(),
        "successful model cooldown"
    );
    for n in 14..=125 {
        add(n)?;
    }
    let count = || {
        s.db.query_row("SELECT count(*) FROM profile_observations", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    assert_eq!(count()?, 96 + 11);
    assert!(s.profile_prompt(&id)?.is_some());
    due(&s)?;
    let refresh = s.next_profile_learning()?.unwrap();
    let numbers = refresh
        .samples
        .iter()
        .map(|text| {
            text.trim_start_matches("喜欢阅读第")
                .trim_end_matches("本书")
                .parse::<usize>()
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(numbers.len(), 12);
    assert_eq!(numbers[0], 125);
    assert!(numbers.windows(2).all(|pair| pair[0] > pair[1]));
    // The separately archived first quote may also be sampled. Old observations
    // retained solely as proof of the previous result are outside the pool.
    assert!(numbers.iter().all(|&n| n == 1 || (30..=125).contains(&n)));
    let protected = numbers.contains(&30);
    assert!(
        s.finish_profile_learning(refresh, Some(Draft::Impression("新偏好".into(), "".into())))?
    );
    assert!(s.profile_prompt(&id)?.unwrap().contains("新偏好"));
    due(&s)?;
    assert!(s.next_profile_learning()?.is_none(), "unchanged samples");
    s.db.execute(
        "UPDATE person_profile_learning SET learned_at=unixepoch()-86400",
        [],
    )?;
    add(126)?;
    assert_eq!(count()?, 96 + i64::from(protected));
    let job = s
        .next_profile_learning()?
        .expect("a new sample wakes an idle check");
    assert!(s.forget_observation("sender", "126")?);
    assert!(!s.finish_profile_learning(job, learned())?);
    assert!(s.profile_prompt(&id)?.unwrap().contains("新偏好"));
    add(127)?;
    let retry = s.next_profile_learning()?.unwrap();
    assert!(!s.finish_profile_learning(retry, None)?);
    add(128)?;
    assert!(
        s.next_profile_learning()?.is_none(),
        "provider retry deadline"
    );
    Ok(())
}

#[test]
fn legacy_inference_requires_an_unambiguous_original_batch_and_live_actor_edge() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    setup(&s)?;
    s.db.execute("UPDATE memory_batches SET profile_sample=0", [])?;
    s.db.execute("UPDATE memory_sources SET actor_node_id=NULL", [])?;
    let expected = ["第三句", "第二句", "第一句"];
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, expected);
    assert!(s.finish_profile_learning(job, learned())?);
    // Each change in isolation must prevent both re-sampling and use of a
    // previously committed impression. Keep the actor and source text intact.
    for (invalidate, restore) in [
        (
            "UPDATE memory_batches SET origin='new'",
            "UPDATE memory_batches SET origin=NULL",
        ),
        (
            "UPDATE memory_batches SET profile_adapter='bot'",
            "UPDATE memory_batches SET profile_adapter=NULL",
        ),
        (
            "UPDATE memory_batches SET multi_author=1",
            "UPDATE memory_batches SET multi_author=0",
        ),
        (
            "UPDATE graph_edges SET origin='livingmemory'",
            "UPDATE graph_edges SET origin='auto'",
        ),
        (
            "UPDATE graph_edges SET expires_at=unixepoch()-1",
            "UPDATE graph_edges SET expires_at=NULL",
        ),
        (
            "UPDATE graph_edges SET revision=2",
            "UPDATE graph_edges SET revision=1",
        ),
    ] {
        assert!(s.db.execute(invalidate, [])? > 0);
        assert!(s.profile_samples(target())?.is_empty(), "{invalidate}");
        assert_eq!(profile(&s)?["learned_count"], 0, "{invalidate}");
        assert!(s.db.execute(restore, [])? > 0);
        assert_eq!(s.profile_samples(target())?, expected);
        assert_eq!(profile(&s)?["learned_count"], 3);
    }
    write(&s, NS, "second", "摘要", &["明确作者"], Some(actor()))?;
    assert_eq!(s.profile_samples(target())?, ["明确作者"]);
    assert_eq!(profile(&s)?["learned_count"], 0);
    assert!(!s.forget_batch(NS, "second")?.summary_deleted);
    assert_eq!(s.profile_samples(target())?, expected);

    // Even a fresh, matching edge for revision two cannot prove who wrote
    // this unmarked batch at revision one.
    s.db.execute("UPDATE memories SET revision=2", [])?;
    write(&s, NS, "fresh", "摘要", &["修订后的发言"], Some(actor()))?;
    assert_eq!(s.profile_samples(target())?, ["修订后的发言"]);
    assert!(!s.forget_batch(NS, "fresh")?.summary_deleted);
    assert!(s.profile_samples(target())?.is_empty());
    Ok(())
}

#[test]
fn sender_provider_and_actor_node_conflicts_never_fall_back_to_legacy_inference() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    let own = NS.replace("\"x\"", "\"demo:x\"");
    let wrong = NS.replace("\"x\"", "\"other:x\"");
    write(&s, &own, "old", "本人", &["本人的旧发言"], Some(actor()))?;
    write(
        &s,
        &wrong,
        "wrong",
        "账号同名",
        &["平台不符"],
        Some(actor()),
    )?;
    s.db.execute("UPDATE memory_sources SET actor_node_id=NULL", [])?;
    assert_eq!(s.profile_samples(target())?, ["本人的旧发言"]);
    write(
        &s,
        NS,
        "new",
        "本人近况",
        &["近况一", "近况二"],
        Some(actor()),
    )?;
    assert!(s.save_profile(edit(None))?);
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, ["近况二", "近况一", "本人的旧发言"]);
    // This is a real node belonging to the same account in another scope.
    // Its presence must prevent fallback even when a valid local edge exists.
    assert_eq!(s.db.execute(
        "UPDATE memory_sources SET actor_node_id=(SELECT node_id FROM actors WHERE namespace=?1) WHERE batch_id='old'",
        [NS],
    )?, 1);
    assert_eq!(s.profile_samples(target())?, ["近况二", "近况一"]);
    assert!(!s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 0);
    Ok(())
}

#[test]
fn restored_quotes_are_target_specific_and_revoked_by_source_changes() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    setup(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    // A shared summary cannot establish the authorship of either unsigned batch.
    write(&s, NS, "unapproved", "摘要", &["未核准的原文"], None)?;
    s.db.execute("UPDATE memory_batches SET profile_sample=0", [])?;
    s.db.execute("UPDATE memory_sources SET actor_node_id=NULL", [])?;
    assert_eq!(profile(&s)?["learned_count"], 0);
    assert!(s.profile_samples(target())?.is_empty());
    s.db.execute("INSERT INTO profile_restored_evidence SELECT l.base,l.target_id,
        json_extract(j.value,'$[0]'),json_extract(j.value,'$[1]'),json_extract(j.value,'$[2]'),json_extract(j.value,'$[3]')
        FROM person_profile_learning l, json_each(l.evidence) j",[])?;
    assert_eq!(profile(&s)?["learned_count"], 3);
    assert_eq!(s.profile_samples(target())?, ["第三句", "第二句", "第一句"]);
    s.db.execute(
        "UPDATE profile_restored_evidence SET digest=?1 WHERE seq=1",
        [evidence::digest("别人的话")],
    )?;
    assert_eq!(s.profile_samples(target())?, ["第三句", "第二句"]);
    assert_eq!(profile(&s)?["learned_count"], 0);
    s.db.execute(
        "UPDATE profile_restored_evidence SET digest=?1 WHERE seq=1",
        [evidence::digest("第一句")],
    )?;
    assert_eq!(profile(&s)?["learned_count"], 3);
    s.db.execute("UPDATE memory_sources SET content='更正' WHERE seq=1", [])?;
    assert_eq!(s.profile_samples(target())?, ["第三句", "第二句"]);
    assert_eq!(profile(&s)?["learned_count"], 0);
    assert!(
        s.profile_prompt(&target().target_id)?
            .unwrap()
            .contains("手写偏好")
    );
    Ok(())
}

#[test]
fn ordinary_authored_batches_are_sampled_and_replay_never_replaces_the_original() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    s.settings.profiles.auto_create = true;
    let ordinary = |batch: &str| {
        let messages = (0..100)
            .map(|i| SourceMessage {
                occurred_at: None,
                id: i.to_string(),
                role: "user".into(),
                content: format!("{batch}普通发言{i}"),
            })
            .collect::<Vec<_>>();
        s.remember_with_context(
            NS,
            batch,
            "摘要",
            &messages,
            None,
            Validity::default(),
            MemType::Factual,
            Some(&actor()),
        )
    };
    let (memory, created, _) = ordinary("first")?;
    assert!(created);
    assert_eq!(s.account_person("demo", "x")?, Some(target().target_id));
    assert_eq!(s.recognition("demo", "x")?, (true, true));
    assert_eq!(
        write(&s, NS, "first", "重试", &["被替换"], Some(actor()))?,
        memory
    );
    let first = s.profile_samples(target())?;
    assert_eq!(first.len(), 12);
    assert_eq!(first[0], "first普通发言99");
    assert!(first.iter().all(|line| line.starts_with("first普通发言")));
    let original_count: i64 = s.db.query_row("SELECT count(*) FROM memory_sources s JOIN memory_batches b USING(namespace,batch_id)
        WHERE b.profile_sample=0 AND s.actor_node_id IS NOT NULL AND s.content LIKE 'first普通发言%'", [], |r| r.get(0))?;
    assert_eq!(original_count, 100);
    let job = Discovery::default().next(&s)?.unwrap();
    assert_eq!(job.samples, first);
    assert!(s.finish_profile_learning(job, learned())?);
    assert_eq!(ordinary("later")?.0, memory);
    let later = s.profile_samples(target())?;
    assert_eq!(later[0], "later普通发言99");
    assert_eq!(profile(&s)?["learned_count"], 12);
    let lines = ["第一句", "第二句", "第三句"];
    assert_eq!(
        write(&s, NS, "selected", "摘要", &lines, Some(actor()))?,
        memory
    );
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, s.profile_samples(target())?);
    assert_eq!(&job.samples[..3], ["第三句", "第二句", "第一句"]);
    assert!(s.finish_profile_learning(job, learned())?);
    assert!(!s.forget_batch(NS, "selected")?.summary_deleted);
    assert!(s.profile_prompt(&target().target_id)?.is_none());
    assert_eq!(s.profile_samples(target())?, later);
    assert!(!s.forget_batch(NS, "later")?.summary_deleted);
    assert_eq!(s.profile_samples(target())?, first);
    assert!(s.forget_batch(NS, "first")?.summary_deleted);
    assert!(s.profile_samples(target())?.is_empty());
    Ok(())
}

#[test]
fn mixed_batches_need_an_exact_user_author_for_each_sample() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    let binding: crate::social::Binding = serde_json::from_value(
        json!({"id":"mybinding","client":"bot","label":"绑定","adapter":"bot","conversation":"group:42","persona":"persona","sender":"x"}),
    )?;
    let ns = binding.namespace("main");
    let bound = binding_id("main", &binding);
    s.settings.social.bindings.push(binding);
    let mut authors = HashMap::new();
    let mut messages = Vec::new();
    for (i, (account, role, text)) in [
        ("x", "user", "甲"),
        ("y", "user", "别人的话"),
        ("x", "user", "乙"),
        ("", "user", "未知发言"),
        ("x", "assistant", "助手回复"),
        ("x", "user", "丙"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = i.to_string();
        if !account.is_empty() {
            authors.insert(
                id.clone(),
                Actor {
                    account: account.into(),
                    ..actor()
                },
            );
        }
        messages.push(SourceMessage {
            occurred_at: None,
            id,
            role: role.into(),
            content: text.into(),
        });
    }
    for (batch, sample) in [("selected", true), ("ordinary", false)] {
        if !sample {
            messages.clear();
            authors.clear();
            for i in 0..100 {
                let id = i.to_string();
                authors.insert(
                    id.clone(),
                    Actor {
                        account: if i == 0 { "x" } else { "z" }.into(),
                        ..actor()
                    },
                );
                messages.push(SourceMessage {
                    occurred_at: None,
                    id,
                    role: "user".into(),
                    content: format!("普通发言{i}"),
                });
            }
        }
        s.archive_batch(
            &ns,
            batch,
            "同一摘要",
            &messages,
            None,
            Validity::default(),
            MemType::Factual,
            None,
            None,
            ProfileArchive {
                adapter: Some("bot"),
                multi_author: true,
                authors: Some(("group:42", &authors)),
                sample,
                cognition: false,
            },
        )?;
    }
    let other = account_id("main", "demo", "y");
    assert_eq!(
        s.profile_samples(target())?,
        ["普通发言0", "丙", "乙", "甲"]
    );
    assert_eq!(
        s.profile_samples(Target {
            person_id: other.clone(),
            target_id: other.clone()
        })?,
        ["别人的话"]
    );
    assert!(
        s.profile_samples(Target {
            person_id: bound.clone(),
            target_id: bound
        })?
        .is_empty()
    );
    assert!(s.save_profile(edit(None))?);
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, ["普通发言0", "丙", "乙", "甲"]);
    s.db.execute("UPDATE profile_authors SET account='y' WHERE seq=1", [])?;
    assert!(!s.finish_profile_learning(job, learned())?);
    assert_eq!(s.profile_samples(target())?, ["普通发言0", "丙", "乙"]);
    s.db.execute("UPDATE profile_authors SET account='x' WHERE seq=1", [])?;
    due(&s)?;
    assert!(s.finish_profile_learning(s.next_profile_learning()?.unwrap(), learned())?);
    assert!(
        s.actor_profile(&actor(), &ns)?
            .unwrap()
            .contains("补充偏好")
    );
    s.db.execute(
        "UPDATE profile_authors SET revision=revision+1 WHERE seq=1",
        [],
    )?;
    assert!(
        !s.actor_profile(&actor(), &ns)?
            .unwrap()
            .contains("补充偏好")
    );
    Ok(())
}

#[test]
fn legacy_sample_flags_do_not_revoke_drafts_but_missing_authors_do() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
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
    assert_eq!(
        s.profile_samples(target())?,
        ["第三句", "第二句", "第一句", "私下发言"]
    );
    assert!(s.save_profile(edit(None))?);
    let job = s.next_profile_learning()?.unwrap();
    s.db.execute(
        "UPDATE memory_batches SET profile_sample=0 WHERE batch_id='group'",
        [],
    )?;
    assert!(s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 4);
    s.db.execute("UPDATE memory_batches SET profile_sample=0", [])?;
    assert_eq!(
        s.profile_samples(target())?,
        ["第三句", "第二句", "第一句", "私下发言"]
    );
    assert_eq!(profile(&s)?["learned_count"], 4);
    due(&s)?;
    assert!(s.next_profile_learning()?.is_none(), "unchanged evidence");
    s.db.execute(
        "UPDATE memory_sources SET actor_node_id=NULL WHERE batch_id='group'",
        [],
    )?;
    assert_eq!(s.profile_samples(target())?, ["私下发言"]);
    assert_eq!(profile(&s)?["learned_count"], 0);
    let manual = s.profile_prompt(&target().target_id)?.unwrap();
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
    s.settings.profiles.auto_create = false;
    s.settings.profiles.learning_enabled = false;
    assert!(
        s.profile_prompt(&target().target_id)?
            .unwrap()
            .contains("补充偏好")
    );
    assert!(s.actor_profile(&actor(), NS)?.unwrap().contains("补充语气"));
    s.settings.profiles.learning_enabled = true;
    s.settings.profiles.auto_create = true;
    assert!(s.delete_profile(target(), profile(&s)?["revision"].as_str().unwrap())?);
    write(&s, NS, "third", "再新增", &["第五句"], Some(actor()))?;
    assert!(Discovery::default().next(&s)?.is_none());
    assert!(profile(&s)?.is_null());
    assert!(s.actor_profile(&actor(), NS)?.is_none());
    Ok(())
}

#[test]
fn taking_over_an_automatic_profile_keeps_valid_results_and_cancels_inflight_work() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "main".into())?;
    s.settings.profiles.auto_create = true;
    write(&s, NS, "first", "摘要", &["甲", "乙", "丙"], Some(actor()))?;
    let mut cursor = Discovery::default();
    let job = cursor.next(&s)?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    assert!(s.profile_prompt(&target().target_id)?.is_some());
    assert!(s.actor_profile(&actor(), NS)?.is_some());
    write(&s, NS, "second", "新摘要", &["丁"], Some(actor()))?;
    due(&s)?;
    let pending = cursor.next(&s)?.unwrap();
    let e = edit(Some(profile(&s)?["revision"].as_str().unwrap().into()));
    assert!(s.save_profile(e)?);
    assert!(!s.finish_profile_learning(pending, learned())?);
    assert_eq!(profile(&s)?["automatic"], false);
    assert_eq!(profile(&s)?["learned_count"], 3);
    let job = cursor.next(&s)?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    assert!(
        profile(&s)?["prompt"]
            .as_str()
            .unwrap()
            .contains("手写偏好")
    );
    assert_eq!(profile(&s)?["learned_count"], 4);
    assert_eq!(
        s.profile_prompt(&target().target_id)?,
        s.actor_profile(&actor(), NS)?
    );
    let mut paused = edit(Some(profile(&s)?["revision"].as_str().unwrap().into()));
    paused.personality.clear();
    paused.tone.clear();
    paused.learning = false;
    assert!(s.save_profile(paused)?);
    let prompt = s.actor_profile(&actor(), NS)?.unwrap();
    assert!(!prompt.contains("手写偏好") && prompt.contains("补充语气"));
    Ok(())
}

#[test]
fn repeated_messages_cannot_crowd_other_scopes_out_of_the_sample() -> Result<()> {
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
    let expected = ["近况乙", "近况甲", "第三句", "第二句", "第一句"];
    assert_eq!(s.profile_samples(target())?, expected);
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, expected);
    assert!(s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 5);
    Ok(())
}

#[test]
fn learning_requires_a_stable_endpoint_and_unchanged_sources() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    s.db.execute("INSERT INTO person_profiles(base,target_id,label,personality,tone) VALUES('main','n_1','提及','手写','')", [])?;
    let mut e = edit(Some(profile(&s)?["revision"].as_str().unwrap().to_owned()));
    e.target = Target {
        person_id: "n_1".into(),
        target_id: "n_1".into(),
    };
    assert!(s.save_profile(e).is_err());
    assert!(s.next_profile_learning()?.is_none());
    setup(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    s.db.execute(
        "UPDATE memory_sources SET content='修改后的发言' WHERE seq=2",
        [],
    )?;
    assert!(!s.finish_profile_learning(job, learned())?);
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.finish_profile_learning(job, learned())?);
    s.db.execute("UPDATE memories SET revision=revision+1", [])?;
    assert!(
        !s.profile_prompt(&target().target_id)?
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
        json!({"person_id":"x","target_id":"x","personality":"手写","tone":""}),
    )?;
    assert!(!old.learning);
    let mut e = edit(None);
    e.personality = "文".repeat(2_000);
    e.tone = "语".repeat(2_000);
    write(
        &s,
        NS,
        "few",
        "摘要",
        &["ＡＢＣ", "abc ", "第二句"],
        Some(actor()),
    )?;
    assert!(s.save_profile(e)?);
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
    assert!(s.finish_profile_learning(
        job,
        Some(Draft::Impression("偏".repeat(2_000), "调".repeat(2_000)))
    )?);
    assert!(s.next_profile_learning()?.is_none());
    drop(s);
    let s = Store::open(&path, "main".into())?;
    let p = profile(&s)?;
    assert_eq!(p["revision"], before["revision"]);
    assert_eq!(p["learned_count"], 3);
    assert!(p["learned_at"].as_i64().unwrap() > 0);
    let prompt = s.profile_prompt(&target().target_id)?.unwrap();
    assert_eq!(prompt, p["prompt"].as_str().unwrap());
    assert!(prompt.chars().count() <= 4_600 && prompt.contains("手写偏好为准"));
    assert!(prompt.contains(&"文".repeat(2_000)) && prompt.contains(&"语".repeat(2_000)));
    assert!(prompt.contains("偏偏") && prompt.contains("调调") && !prompt.contains("🌻"));
    for limit in [512, 1200, 4600] {
        let compact = s.actor_profile_with_limit(&actor(), NS, limit)?.unwrap();
        assert_eq!(compact.chars().count(), limit);
        assert!(
            ["文文", "语语", "偏偏", "调调"]
                .iter()
                .all(|part| compact.contains(part))
        );
        let sections = compact
            .lines()
            .filter(|line| line.starts_with('{'))
            .collect::<Vec<_>>();
        assert_eq!(sections.len(), 2);
        for line in sections {
            serde_json::from_str::<serde_json::Value>(line)?;
        }
    }
    assert_eq!(s.actor_profile(&actor(), NS)?, Some(prompt));
    due(&s)?;
    assert!(s.next_profile_learning()?.is_none(), "unchanged evidence");
    let mut e = edit(Some(p["revision"].as_str().unwrap().to_owned()));
    e.learning = false;
    assert!(s.save_profile(e)?);
    let p = profile(&s)?;
    assert_eq!(p["learning"], false);
    assert_eq!(p["learning_status"], "已关闭");
    assert_eq!(p["learned_count"], 3);
    assert!(p["prompt"].as_str().unwrap().contains("手写偏好为准"));
    write(&s, NS, "paused", "暂停时发言", &["新消息"], Some(actor()))?;
    assert!(s.next_profile_learning()?.is_none());
    assert_eq!(s.profile_progress()?["pending"], 0);
    assert!(s.save_profile(edit(Some(p["revision"].as_str().unwrap().to_owned())))?);
    assert_eq!(s.next_profile_learning()?.unwrap().samples.len(), 4);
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
    let prompt = s.profile_prompt(&target().target_id)?.unwrap();
    assert!(prompt.contains("手写偏好") && !prompt.contains("补充偏好"));
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.forget_batch(NS, "second")?.summary_deleted);
    assert!(!s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 0);
    Ok(())
}

#[test]
fn editing_deleting_or_expiring_lease_rejects_old_jobs() -> Result<()> {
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
    let previous = profile(&s)?["revision"].as_str().unwrap().to_owned();
    let mut e = edit(Some(previous.clone()));
    e.tone = "新语气".into();
    assert!(s.save_profile(e)?);
    assert!(!s.save_profile(edit(Some(previous.clone())))?);
    assert!(!s.delete_profile(target(), &previous)?);
    assert!(!s.finish_profile_learning(job, learned())?);
    let current = s.actor_profile(&actor(), NS)?.unwrap();
    assert!(current.contains("新语气") && current.contains("补充偏好"));
    let job = s.next_profile_learning()?.unwrap();
    assert!(s.delete_profile(target(), profile(&s)?["revision"].as_str().unwrap())?);
    assert!(s.save_profile(edit(None))?);
    assert!(!s.finish_profile_learning(job, learned())?);
    assert_eq!(profile(&s)?["learned_count"], 0);
    Ok(())
}

#[test]
fn failed_refresh_commit_preserves_the_previous_impression_and_its_evidence() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "main".into())?;
    setup(&s)?;
    assert!(s.finish_profile_learning(s.next_profile_learning()?.unwrap(), learned())?);
    let original = s.profile_prompt(&target().target_id)?.unwrap();
    write(&s, NS, "new", "新摘要", &["新发言"], Some(actor()))?;
    due(&s)?;
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples.len(), 4);
    s.db.execute_batch(
        "CREATE TEMP TRIGGER reject_refresh AFTER UPDATE OF evidence ON person_profile_learning
         BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
    )?;
    let err = s
        .finish_profile_learning(job, Some(Draft::Impression("未保存".into(), String::new())))
        .unwrap_err();
    assert!(err.to_string().contains("simulated write failure"));
    assert_eq!(s.profile_prompt(&target().target_id)?, Some(original));
    assert_eq!(profile(&s)?["learned_count"], 3);
    s.db.execute_batch("DROP TRIGGER reject_refresh;")?;
    due(&s)?;
    assert!(s.finish_profile_learning(s.next_profile_learning()?.unwrap(), learned())?);
    assert_eq!(profile(&s)?["learned_count"], 4);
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
    s.db.execute("UPDATE memory_batches SET profile_sample=0", [])?;
    assert_eq!(
        s.profile_samples(target())?,
        ["别处的发言", "第三句", "第二句"]
    );
    let mut e = edit(None);
    e.target = Target {
        person_id: id.clone(),
        target_id: id.clone(),
    };
    assert!(s.save_profile(e)?);
    let job = s.next_profile_learning()?.unwrap();
    assert_eq!(job.samples, ["第三句", "第二句", "旧版发言"]);
    assert!(s.finish_profile_learning(job, learned())?);
    assert!(
        s.binding_profile(&binding, 512)?
            .unwrap()
            .contains("补充语气")
    );
    s.settings.social.bindings.clear();
    assert!(!s.profile_prompt(&id)?.unwrap().contains("补充语气"));
    Ok(())
}
