#![allow(clippy::unwrap_used)]
use super::*;
use lore_core::{
    adapters::{AdapterRegistry, DiscoveryRoots},
    discovery::{discover, DiscoveryConfig},
    ingest::ingest_discovered,
    storage::blob::BlobStore,
};
use lore_memory::{
    note::{AgentKind, NoteId, NoteType, SessionId},
    repo::repo_key,
    review,
};
use rusqlite::params;
use std::fs;
use time::Duration;

struct Fixture {
    _dir: tempfile::TempDir,
    vault: Vault,
    db: Connection,
    archive: PathBuf,
    ids: Vec<String>,
    rules: Vec<String>,
    times: Vec<OffsetDateTime>,
    scope: Scope,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codex/sessions");
        let day = root.join("2026/01/01");
        fs::create_dir_all(&day).unwrap();
        let archive = dir.path().join("archive");
        fs::create_dir(&archive).unwrap();
        let mut rules = Vec::new();
        let mut times = Vec::new();
        for i in 0..68 {
            let when = OffsetDateTime::now_utc() - Duration::days(2) + Duration::minutes(i);
            let ts = when.format(&Rfc3339).unwrap();
            let rule = if i == 67 {
                "Always verify reproducible binary signatures".into()
            } else {
                format!("Always check fixture procedure number {i}")
            };
            let id = format!("019e0000-0000-7000-8000-{i:012x}");
            let meta = json!({"type":"session_meta","timestamp":ts,"payload":{"id":id,"cwd":"/fixture","cli_version":"0.133.0","model_provider":"openai"}});
            let msg = json!({"type":"response_item","timestamp":ts,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":rule}]}});
            fs::write(
                day.join(format!("rollout-{id}.jsonl")),
                format!("{meta}\n{msg}\n"),
            )
            .unwrap();
            rules.push(rule);
            times.push(when + Duration::seconds(1));
        }
        let db = lore_core::storage::open(&archive.join(ARCHIVE_DB_FILENAME)).unwrap();
        let mut config = DiscoveryConfig::new();
        config.set_roots("codex", DiscoveryRoots::new(vec![root]));
        config.set_roots(
            "claude-code",
            DiscoveryRoots::new(vec![dir.path().join("none")]),
        );
        let adapters = AdapterRegistry::v0();
        let found = discover(&adapters, &config);
        let blobs = BlobStore::open(dir.path().join("blobs")).unwrap();
        assert!(ingest_discovered(&db, &adapters, &found.sessions, &blobs)
            .failures
            .is_empty());
        let origin = "https://example.test/fixture";
        let scope = Scope::Repo(repo_key(origin).unwrap());
        let mut ids = Vec::new();
        for i in 0..68 {
            let id: String = db
                .query_row(
                    "SELECT id FROM agent_session WHERE native_session_id=?1",
                    [format!("019e0000-0000-7000-8000-{i:012x}")],
                    |r| r.get(0),
                )
                .unwrap();
            let repo = if i < 5 {
                format!("{origin}{i}")
            } else {
                origin.to_owned()
            };
            db.execute("INSERT OR IGNORE INTO repository(id,identity_key,display_name,created_at,updated_at) VALUES(?1,?1,?1,0,0)",[&repo]).unwrap();
            db.execute("INSERT OR IGNORE INTO repository_identity_evidence(id,repository_id,kind,value_hash,display_value,confidence,first_seen_at,last_seen_at) VALUES(?1,?1,'remote',?1,?1,'high',0,0)",[&repo]).unwrap();
            db.execute("UPDATE session_segment SET repository_id=?1,resolution_confidence='high' WHERE session_id=?2",params![repo,&id]).unwrap();
            ids.push(id);
        }
        db.execute("UPDATE search_document SET created_at=0", [])
            .unwrap();
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        Self {
            _dir: dir,
            vault,
            db,
            archive,
            ids,
            rules,
            times,
            scope,
        }
    }
    fn proposal(&self, i: usize) -> Proposal {
        let scope = if i < 5 {
            Scope::Repo(repo_key(&format!("https://example.test/fixture{i}")).unwrap())
        } else {
            self.scope.clone()
        };
        Proposal {
            receipt_ids: Vec::new(),
            id: NoteId::generate(),
            agent: AgentKind::Codex,
            session: SessionId::parse(&self.ids[i]).unwrap(),
            source_verified: true,
            note_type: NoteType::Convention,
            scope,
            title: self.rules[i].clone(),
            body: self.rules[i].clone(),
            anchors: vec![],
            relation: None,
            enforce: vec![],
            proposed_at: self.times[i],
        }
    }
    fn seed_human_evidence(&self) {
        for i in 0..30 {
            let mut p = self.proposal(i % 5);
            if i >= 5 {
                p.title = format!("Unsubstantiated historical proposal {i}");
                p.body.clone_from(&p.title);
            }
            inbox::propose(&self.vault, p.clone()).unwrap();
            if i < 5 {
                review::accept(&self.vault, p.id.as_str(), None).unwrap();
            } else {
                review::reject(&self.vault, p.id.as_str(), "incorrect").unwrap();
            }
        }
        let mut shadow = shadow::Shadow::default();
        for i in 5..64 {
            let p = self.proposal(i);
            let until = i64::try_from(p.proposed_at.unix_timestamp_nanos() / 1_000_000).unwrap();
            let result = own_words::predict(Some(&self.db), &p, until, &[]);
            assert_eq!(result.verdict, "accept", "{i}: {}", result.reason);
            assert!(shadow.observe(&p, result.json(&p), p.proposed_at + Duration::SECOND));
            inbox::propose(&self.vault, p.clone()).unwrap();
            review::accept(&self.vault, p.id.as_str(), None).unwrap();
        }
        let lock = self.vault.lock().unwrap();
        shadow.save_locked(&self.vault, &lock).unwrap();
    }
    fn bundle(&self) -> Value {
        let row = |i: usize, base: u32, treated: u32| {
            json!({"case":format!("{}:2",self.ids[i]),"cells":[
            {"arm":"none","trials":4,"repeats":base,"same_as_none":false},{"arm":"lore","trials":4,"repeats":treated,"same_as_none":false}]})
        };
        json!({"scope":self.scope.as_str(),"policy_version":own_words::VERSION,"exception_cases":[format!("{}:2",self.ids[65])],
            "report":{"data":"real","stop":{"can_measure":true},"runs_excluded_unknown":0,"per_case":[row(64,4,1),row(65,0,0)]}})
    }
}

#[test]
fn owner_can_activate_only_a_passing_scope_and_only_new_batches_can_file() {
    let f = Fixture::new();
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
