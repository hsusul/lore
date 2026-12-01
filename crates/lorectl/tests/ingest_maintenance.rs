//! Catch-up maintenance for legacy archives and pending owner decisions.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use lore_core::{paths::ARCHIVE_DB_FILENAME, storage};
use lore_memory::{inbox, note::NoteId, policy_log, review, vault::Vault};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

struct Fixture {
    dir: tempfile::TempDir,
    archive: PathBuf,
    vault: Vault,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let archive = root.join("archive");
        fs::create_dir(&archive).unwrap();
        storage::open(&archive.join(ARCHIVE_DB_FILENAME)).unwrap();
        let (vault, _) = Vault::init(&root.join("vault")).unwrap();
        fs::create_dir_all(root.join("claude/projects/-repo")).unwrap();
        fs::create_dir_all(root.join("codex/sessions")).unwrap();
        Self {
            dir,
            archive,
            vault,
        }
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lorectl"));
        c.arg("--archive").arg(&self.archive).args(args);
        self.configure(&mut c);
        c
    }
    fn configure(&self, c: &mut Command) {
        c.current_dir(self.root())
            .env("HOME", self.root())
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_CONFIG_DIR", self.root().join("claude"))
            .env("CODEX_HOME", self.root().join("codex"))
            .env("LORE_VAULT_DIR", self.vault.root())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    fn ok(&self, args: &[&str]) -> Value {
        let o = self.cmd(args).output().unwrap();
        parse(&o)
    }
    fn hold(&self, title: &str, at: OffsetDateTime) -> NoteId {
        let p = inbox::Proposal::from_line(
            &json!({
                "id": NoteId::generate().as_str(), "agent":"codex", "session":"review",
                "scope":"global", "type":"convention", "title":title, "body":"Pending review.",
                "proposed_at":at.format(&Rfc3339).unwrap()
            })
            .to_string(),
        )
        .unwrap();
        let p = inbox::propose(&self.vault, p).unwrap();
        let proof = policy_log::FilingEvidence {
            version: lore_memory::own_words::VERSION.into(),
            receipts: vec![],
            reason: "unverified".into(),
        };
        policy_log::hold(&self.vault, &p, &proof, at).unwrap();
        p.id
    }
}

fn parse(o: &Output) -> Value {
    assert!(o.status.success(), "{o:?}");
    serde_json::from_slice(&o.stdout).unwrap()
}

#[test]
fn catch_up_recovers_a_withdrawal_committed_before_its_callback() {
    let f = Fixture::new();
    let repo = f.root().join("project");
    fs::create_dir(&repo).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", "https://example.invalid/scope"],
        vec![
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ],
    ] {
        let result = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    let (note, _) = f
        .vault
        .add("---\ntype: convention\ntitle: Use pnpm everywhere\n---\nRun pnpm locally.\n")
        .unwrap();
    let request = format!(
        "Stop applying Lore note {} in this repository.",
        note.id.as_str()
    );
    let path = f.root().join("claude/projects/-repo/withdrawal.jsonl");
    let row = json!({"type":"user","uuid":"human-correction","sessionId":"withdrawal","cwd":repo,
        "timestamp":"2026-11-30T08:00:00Z","message":{"role":"user","content":request}});
    fs::write(&path, format!("{row}\n")).unwrap();
    f.ok(&["ingest", "--file", path.to_str().unwrap(), "--json"]);
    let in_scope = || {
        lore_memory::recall::recall(&f.vault, "", &repo, 10)
            .unwrap()
            .notes
            .len()
    };
    // A dirty note blocks reconciliation and keeps policy maintenance pending.
    lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
    let held = f.hold(
        "An old proposal",
        OffsetDateTime::now_utc() - time::Duration::days(31),
    );
    let expirations = || {
        policy_log::events(&f.vault)
            .unwrap()
            .iter()
            .filter(|row| row["outcome"] == "expired" && row["proposal_id"] == held.as_str())
            .count()
    };
    let note_path = f.vault.root().join(f.vault.find(note.id.as_str()).unwrap());
    let original = fs::read_to_string(&note_path).unwrap();
    fs::write(&note_path, format!("{original}\nOwner draft.\n")).unwrap();
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(expirations(), 0);
    fs::write(&note_path, original).unwrap();

    assert_eq!(in_scope(), 1);
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(in_scope(), 0);
    assert_eq!(expirations(), 1);
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(in_scope(), 0);
    assert_eq!(expirations(), 1);
    assert!(!f.archive.join("lesson-runs.db").exists());
}

#[test]
fn reconnect_expires_only_unreviewed_holds_after_an_interrupted_owner_acceptance() {
    let f = Fixture::new();
    f.ok(&["mem", "policy-store", f.archive.to_str().unwrap(), "--json"]);
    let now = OffsetDateTime::now_utc();
    let old = now - time::Duration::days(31);
    let recent = f.hold("Still pending", now);
    let unreviewed = f.hold("An older pending rule", old);
    let rejected = f.hold("Declined rule", old);
    let accepted = f.hold("Owner approved rule", old);
    review::reject(&f.vault, rejected.as_str(), "one-off").unwrap();
    let result = review::accept(&f.vault, accepted.as_str(), None).unwrap();
    let accepted_at = (old + time::Duration::days(1)).format(&Rfc3339).unwrap();
    let mut amend = Command::new("git");
    f.configure(&mut amend);
    let output = amend
        .current_dir(f.vault.root())
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["commit", "--amend", "--no-edit", "--date", &accepted_at])
        .env("GIT_COMMITTER_DATE", &accepted_at)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    // Crash after Git accepted the proposal but before its cache line finished.
    let decisions = f.vault.root().join(".lore/decisions.jsonl");
    let cache = fs::read(&decisions).unwrap();
    let torn = &cache[..cache.len() - 5];
    fs::write(&decisions, torn).unwrap();
    let note = f.vault.root().join(result.rel);
    let edited = format!(
        "{}\nOwner's later edit.\n",
        fs::read_to_string(&note).unwrap()
    );
    fs::write(&note, &edited).unwrap();

    for volume in [f.archive.as_path(), f.vault.root()] {
        let offline = volume.with_extension("offline");
        fs::rename(volume, &offline).unwrap();
        let output = f.cmd(&["ingest", "--catch-up", "--json"]).output().unwrap();
        assert_eq!(output.status.success(), volume == f.vault.root());
        assert!(!volume.exists());
        fs::rename(offline, volume).unwrap();
    }
    for _ in 0..2 {
        f.ok(&["ingest", "--catch-up", "--json"]);
    }
    let log = f.cmd(&["mem", "log", "--json"]).output().unwrap();
    assert!(log.status.success(), "{log:?}");
    let rows: Vec<Value> = std::str::from_utf8(&log.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let outcomes = |id: &NoteId| {
        rows.iter()
            .filter(|r| r["proposal_id"] == id.as_str())
            .map(|r| r["outcome"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(outcomes(&unreviewed), ["held", "expired"]);
    assert_eq!(outcomes(&rejected), ["held", "rejected"]);
    assert_eq!(outcomes(&recent), ["held"]);
    assert_eq!(outcomes(&accepted), ["held", "accepted"]);
    let recovered = rows.iter().find(|r| r["outcome"] == "accepted").unwrap();
    let at = OffsetDateTime::parse(recovered["at"].as_str().unwrap(), &Rfc3339).unwrap();
    assert_eq!(
        at.unix_timestamp(),
        (old + time::Duration::days(1)).unix_timestamp()
    );
    assert_eq!(recovered["actor"], "owner");
    let eval = f.ok(&["mem", "eval", "--policy", "own-words", "--json"]);
    assert_eq!(eval["accepts"], 0);
    assert_eq!(eval["rejects"], 1);
    let pending = review::inbox(&f.vault).unwrap();
    assert_eq!(pending.proposals.len(), 1);
    assert_eq!(pending.proposals[0].id, recent);
    assert_eq!(fs::read(&decisions).unwrap(), torn);
    assert_eq!(fs::read_to_string(note).unwrap(), edited);
    assert!(!f.archive.join("lesson-runs.db").exists());
}

#[test]
fn due_backup_runs_after_ingest_without_starting_a_lesson_run() {
    let f = Fixture::new();
    let conn = storage::open(&f.archive.join(ARCHIVE_DB_FILENAME)).unwrap();
    use lore_core::backup::{self, BackupInterval, BackupSchedule};
    backup::write_schedule(
        &conn,
        BackupSchedule {
            interval: BackupInterval::Daily,
            keep: 2,
        },
    )
    .unwrap();
    f.ok(&["ingest", "--catch-up", "--json"]);
    let dir = f.archive.join(lore_core::paths::BACKUPS_DIRNAME);
    assert_eq!(backup::list_backups(&dir).unwrap().len(), 1);
    assert!(!f.archive.join("lesson-runs.db").exists());
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(backup::list_backups(&dir).unwrap().len(), 1);
}
