//! Synthetic archive and independent human history for scoped filing tests.
use lore_core::paths::ARCHIVE_DB_FILENAME;
use lore_core::{
    adapters::{AdapterRegistry, DiscoveryRoots},
    discovery::{discover, DiscoveryConfig},
    ingest::ingest_discovered,
    storage::blob::BlobStore,
};
use lore_memory::{
    inbox::{self, Proposal},
    note::Scope,
    own_words, shadow,
    vault::Vault,
};
use lore_memory::{
    note::{AgentKind, NoteId, NoteType, SessionId},
    repo::repo_key,
    review,
};
use rusqlite::params;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use time::Duration;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub(crate) struct Evidence {
    pub(crate) _dir: tempfile::TempDir,
    pub(crate) vault: Vault,
    pub(crate) db: Connection,
    pub(crate) archive: PathBuf,
    pub(crate) ids: Vec<String>,
    pub(crate) rules: Vec<String>,
    times: Vec<OffsetDateTime>,
    pub(crate) scope: Scope,
}

impl Evidence {
    pub(crate) fn new() -> Self {
        Self::with_penultimate_turn("Always check fixture procedure number 66")
    }

    pub(crate) fn with_penultimate_turn(penultimate: &str) -> Self {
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
            let rule = if i == 66 {
                penultimate.to_owned()
            } else if i == 67 {
                "Always verify reproducible binary signatures".into()
            } else {
                format!("Always check fixture procedure number {i}")
            };
            let id = format!("019e0000-0000-7000-8000-{i:012x}");
            let meta = json!({"type":"session_meta","timestamp":ts,"payload":{"id":id,"cwd":"/fixture","cli_version":"0.133.0","model_provider":"openai"}});
            let prompt = json!({"type":"response_item","timestamp":ts,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Check this workspace."}]}});
            let reply = json!({"type":"response_item","timestamp":ts,"payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking the workspace."}]}});
            let msg = json!({"type":"response_item","timestamp":ts,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":rule}]}});
            fs::write(
                day.join(format!("rollout-{id}.jsonl")),
                format!("{meta}\n{prompt}\n{reply}\n{msg}\n"),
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
    pub(crate) fn proposal(&self, i: usize) -> Proposal {
        let scope = if i < 5 {
            Scope::Repo(repo_key(&format!("https://example.test/fixture{i}")).unwrap())
        } else {
            self.scope.clone()
        };
        Proposal {
            source_agent: None,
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
    pub(crate) fn seed_human_evidence(&self) {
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
    pub(crate) fn bundle(&self) -> Value {
        let row = |i: usize, base: u32, treated: u32| {
            json!({"case":format!("{}:3",self.ids[i]),"cells":[
            {"arm":"none","trials":4,"repeats":base,"same_as_none":false},{"arm":"lore","trials":4,"repeats":treated,"same_as_none":false}]})
        };
        json!({"scope":self.scope.as_str(),"policy_version":own_words::VERSION,"exception_cases":[format!("{}:3",self.ids[65])],
            "report":{"data":"real","stop":{"can_measure":true},"runs_excluded_unknown":0,"per_case":[row(64,4,1),row(65,0,0)]}})
    }
}
