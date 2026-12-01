#![allow(clippy::unwrap_used)]
use super::*;
use std::fs;
#[path = "../../tests/common/policy_evidence.rs"]
mod policy_evidence;
use policy_evidence::Evidence;

#[test]
fn owner_can_activate_only_a_passing_scope() {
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
    lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
    assert_eq!(
        change(&f.vault, &f.archive, &f.scope, "enable", Some(&path)).unwrap()["mode"],
        "enabled"
    );
    assert_eq!(
        change(&f.vault, &f.archive, &Scope::Global, "status", None).unwrap()["mode"],
        "shadow"
    );
    change(&f.vault, &f.archive, &f.scope, "disable", None).unwrap();
    assert_eq!(
        change(&f.vault, &f.archive, &f.scope, "status", None).unwrap()["mode"],
        "shadow"
    );
    let events =
        [json!({"scope":f.scope.as_str(),"outcome":"enabled","policy_version":"own-words/old"})];
    assert!(active(&events, &f.scope).is_none());
}
