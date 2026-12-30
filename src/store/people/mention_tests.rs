use super::*;
use std::path::Path;

fn target(id: &str) -> profile::Target {
    profile::Target {
        person_id: id.into(),
        target_id: id.into(),
    }
}

#[test]
fn confirming_a_name_never_confers_authorship_and_survives_a_temporary_merge() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "base".into())?;
    s.write("@Nori 和 @Mina", "fact", 0.5)?;
    let list = s.people_with_profiles()?;
    let people = list["people"].as_array().unwrap();
    assert_eq!(people.len(), 2);
    let mut ids = Vec::new();
    for p in people {
        assert_eq!(p["recognized"], false);
        assert_eq!(p["confirmed"], false);
        assert_eq!(p["mention_count"], 1);
        assert_eq!(p["mention_methods"], json!(["explicit"]));
        ids.push(p["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(s.confirm_mentions(&ids, true)?, json!({"ok":true}));
    for p in s.people_with_profiles()?["people"].as_array().unwrap() {
        assert_eq!(p["recognized"], true);
        assert_eq!(p["confirmed"], true);
        assert_eq!(p["memories"][0]["role"], "mention");
        assert!(
            s.profile_samples(target(p["id"].as_str().unwrap()))?
                .is_empty()
        );
    }
    s.people_link(&ids[0], &ids[1])?;
    let list = s.people_with_profiles()?;
    let merged = &list["people"][0];
    assert_eq!(merged["recognized"], true);
    assert_eq!(merged["confirmed"], false);
    assert_eq!(merged["mention_count"], 1);
    for id in &ids {
        assert!(
            s.confirm_mentions(std::slice::from_ref(id), false)
                .unwrap_err()
                .is::<PersonConflict>()
        );
    }
    s.people_unlink(merged["links"][0]["id"].as_i64().unwrap())?;
    assert!(
        s.people_with_profiles()?["people"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["confirmed"] == true)
    );
    s.confirm_mentions(&ids, false)?;
    assert!(
        s.people_with_profiles()?["people"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["recognized"] == false)
    );
    Ok(())
}

#[test]
fn batch_confirmation_rejects_foreign_stale_and_duplicate_tokens_atomically() -> Result<()> {
    let mut s = Store::open(Path::new(":memory:"), "other".into())?;
    s.write("@Mina", "fact", 0.5)?;
    let foreign = s.directory()?.people.into_keys().next().unwrap();
    s.namespace = "base".into();
    let old = s.write("@Mina", "fact", 0.5)?;
    let stale = s.directory()?.people.into_keys().next().unwrap();
    s.delete(old.id)?;
    s.write("@Mina", "fact", 0.5)?;
    let id = s.directory()?.people.into_keys().next().unwrap();
    assert_ne!(id, stale);
    for invalid in [foreign, stale, id.clone(), "invalid".into()] {
        let err = s
            .confirm_mentions(&[id.clone(), invalid], true)
            .unwrap_err();
        assert!(err.is::<PersonConflict>());
        assert_eq!(s.people_with_profiles()?["people"][0]["confirmed"], false);
    }
    Ok(())
}

#[test]
fn only_live_evidence_contributes_to_mentions_but_manual_profiles_survive() -> Result<()> {
    let s = Store::open(Path::new(":memory:"), "base".into())?;
    for (i, method) in [
        "legacy",
        "heuristic",
        "semantic",
        "explicit",
        "explicit",
        "explicit",
        "explicit",
        "explicit",
    ]
    .iter()
    .enumerate()
    {
        let memory = s.write(&format!("@Mina {i}"), "fact", 0.5)?;
        s.db.execute(
            "UPDATE graph_edges SET method=?2,weight=?3,confidence=?4,expires_at=?5,revision=revision+?6 WHERE memory_id=?1",
            params![memory.id, method, i != 3, i != 4, (i == 5).then_some(0), i == 6],
        )?;
        if i == 7 {
            s.db.execute(
                "UPDATE memories SET valid_until='2000-01-01' WHERE id=?1",
                [memory.id],
            )?;
        }
    }
    let list = s.people_with_profiles()?;
    let p = &list["people"][0];
    assert_eq!(p["mention_count"], 3);
    assert_eq!(
        p["mention_methods"],
        json!(["heuristic", "legacy", "semantic"])
    );
    assert_eq!(p["recognized"], false);
    let id = p["id"].as_str().unwrap();
    assert!(s.save_profile(profile::Edit {
        target: target(id),
        revision: None,
        personality: "安静".into(),
        tone: String::new(),
        learning: false,
    })?);
    assert_eq!(s.people_with_profiles()?["people"][0]["recognized"], true);
    s.db.execute("UPDATE graph_edges SET weight=0", [])?;
    assert!(s.directory()?.people.is_empty());
    assert!(
        s.confirm_mentions(&[id.to_owned()], true)
            .unwrap_err()
            .is::<PersonConflict>()
    );
    let list = s.people_with_profiles()?;
    let p = &list["people"][0];
    assert_eq!(p["recognized"], true);
    assert_eq!(p["confirmed"], false);
    assert_eq!(p["mention_count"], 0);
    assert_eq!(p["mention_methods"], json!([]));
    assert_eq!(p["memories"], json!([]));
    Ok(())
}
