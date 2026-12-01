#![allow(clippy::unwrap_used)]
use super::*;
use lore_memory::note::NoteId;
use std::fs;
#[path = "../../tests/common/policy_evidence.rs"]
mod policy_evidence;
use policy_evidence::Evidence;

#[test]
fn owner_can_activate_only_a_passing_scope_and_only_new_batches_can_file() {
    let f = Evidence::new();
    let bundle = f.bundle();
    let path = f._dir.path().join("replay.json");
    fs::write(&path, bundle.to_string()).unwrap();
    assert!(change(&f.vault, &f.archive, &f.scope, "enable", Some(&path)).is_err());
    f.seed_human_evidence();
    let evaluation = shadow::evaluate(&f.vault, Some(&f.db)).unwrap();
    assert!(
        evaluation
            .eligible_scopes()
            .contains(f.scope.as_str().as_ref()),
        "{} {:?}",
        evaluation.scopes,
        evaluation.report
    );
    for variant in [
        "regressed",
        "overlap",
        "no_improvement",
        "other_scope",
        "old_version",
        "synthetic",
    ] {
        let mut bad = bundle.clone();
        match variant {
            "regressed" => bad["report"]["per_case"][1]["cells"][1]["repeats"] = json!(1),
            "overlap" => bad["report"]["per_case"][0]["case"] = json!(format!("{}:2", f.ids[5])),
            "no_improvement" => bad["report"]["per_case"][0]["cells"][1]["repeats"] = json!(4),
            "other_scope" => bad["scope"] = json!("global"),
            "old_version" => bad["policy_version"] = json!("old"),
            _ => bad["report"]["data"] = json!("synthetic"),
        }
        assert!(
            check_replay(&bad, &f.scope, &evaluation, &f.vault, &f.db).is_err(),
            "{variant}"
        );
    }
    let unbound = change(&f.vault, &f.archive, &f.scope, "enable", Some(&path)).unwrap_err();
    assert!(unbound.to_string().contains("policy-store"));
    let store = lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
    assert_eq!(
        change(&f.vault, &f.archive, &f.scope, "enable", Some(&path)).unwrap()["mode"],
        "enabled"
    );
    assert_eq!(
        change(&f.vault, &f.archive, &Scope::Global, "status", None).unwrap()["mode"],
        "shadow"
    );
    assert!(
        !current(&f.vault, &f.proposal(67)).unwrap(),
        "activation must not bulk-file older predictions"
    );
    let id = NoteId::generate();
    let batch = f
        .vault
        .root()
        .join(inbox::INBOX_DIR)
        .join(format!("lessons-{}", id.as_str()));
    fs::create_dir_all(&batch).unwrap();
    let mut p = f.proposal(67);
    p.proposed_at = OffsetDateTime::now_utc();
    inbox::append_in(&batch, p.clone()).unwrap();
    let mut risky = p.clone();
    risky.id = NoteId::generate();
    risky.enforce =
        vec![lore_memory::enforce::Enforcement::parse("bash", "npm install", None).unwrap()];
    inbox::append_in(&batch, risky.clone()).unwrap();
    let removed = f._dir.path().join("unmounted-store");
    fs::rename(&store, &removed).unwrap();
    assert!(apply_batch(&f.vault, &f.archive, id.as_str()).is_err());
    assert!(!f
        .vault
        .notes()
        .unwrap()
        .iter()
        .any(|(_, n)| n.title == p.title));
    fs::rename(removed, &store).unwrap();
    apply_batch(&f.vault, &f.archive, id.as_str()).unwrap();
    apply_batch(&f.vault, &f.archive, id.as_str()).unwrap();
    let history = policy_log::events(&f.vault).unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|r| r["outcome"] == "filed" && r["proposal_id"] == p.id.as_str())
            .count(),
        1
    );
    assert!(f
        .vault
        .notes()
        .unwrap()
        .iter()
        .any(|(_, n)| n.title == p.title));
    assert!(history
        .iter()
        .any(|e| e["outcome"] == "held" && e["proposal_id"] == risky.id.as_str()));
    assert!(!history
        .iter()
        .any(|e| e["outcome"] == "dropped" && e["proposal_id"] == p.id.as_str()));
    // A caller may have observed an enabled scope, then lose the lock before
    // it actually files. Exercise that second half after disable commits.
    let mut late = f.proposal(66);
    late.proposed_at = OffsetDateTime::now_utc();
    inbox::propose(&f.vault, late.clone()).unwrap();
    change(&f.vault, &f.archive, &f.scope, "disable", None).unwrap();
    assert!(!current(&f.vault, &p).unwrap());
    file_current(&f.vault, &f.archive, &late, OffsetDateTime::now_utc()).unwrap();
    assert!(!f
        .vault
        .notes()
        .unwrap()
        .iter()
        .any(|(_, n)| n.title == late.title));
    let events =
        [json!({"scope":f.scope.as_str(),"outcome":"enabled","policy_version":"own-words/old"})];
    assert!(active(&events, &f.scope).is_none());
}

#[test]
fn final_filing_check_reconciles_a_withdrawal_committed_during_the_run() {
    let id = "01JC8Z0000000000000000000A";
    let f = Evidence::with_penultimate_turn(&format!(
        "Stop applying Lore note {id} in this repository."
    ));
    lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
    let (note, _) = f.vault.add(&format!("---\nid: {id}\ntype: convention\ntitle: Use staged releases\n---\nUse staged releases.\n")).unwrap();
    assert!(note.contested_scopes.is_empty());
    let p = f.proposal(67);
    inbox::propose(&f.vault, p.clone()).unwrap();

    file_current(&f.vault, &f.archive, &p, OffsetDateTime::now_utc()).unwrap();

    let notes = f.vault.notes().unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].1.contested_scopes, vec![f.scope]);
}
