//! The agent write path: proposals land one line per session file, secrets
//! never reach the inbox, and accept, reject, and retire converge.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::process::Command;

use lore_memory::eval;
use lore_memory::inbox::{self, Proposal};
use lore_memory::note::{
    AgentKind, Anchor, LineRange, NoteDate, NoteId, NoteType, RelPath, Relation, Scope, SessionId,
};
use lore_memory::review::{self, ReviewError};
use lore_memory::vault::{Added, Vault, VaultError};
use time::OffsetDateTime;

const P1: &str = "01JC9V6Q4M8K2T7X3N5R0B1H6D";
const P2: &str = "01JC9V6Q4M8K2T7X3N5R0B1H6E";

fn isolate_git() {
    std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn subjects(root: &Path) -> Vec<String> {
    git(root, &["log", "--format=%s"])
        .lines()
        .map(str::to_string)
        .collect()
}

fn new_vault() -> (tempfile::TempDir, Vault) {
    isolate_git();
    let dir = tempfile::tempdir().unwrap();
    let (vault, _) = Vault::init(dir.path()).unwrap();
    (dir, vault)
}

fn proposal(id: &str, agent: AgentKind, session: &str, body: &str) -> Proposal {
    Proposal {
        source_agent: None,
        receipt_ids: Vec::new(),
        id: NoteId::parse(id).unwrap(),
        agent,
        session: SessionId::parse(session).unwrap(),
        source_verified: false,
        note_type: NoteType::Pitfall,
        scope: Scope::Global,
        title: "Worktrees share refs".into(),
        body: body.into(),
        anchors: Vec::new(),
        relation: None,
        enforce: Vec::new(),
        proposed_at: OffsetDateTime::from_unix_timestamp(1_793_534_400).unwrap(),
    }
}

const BODY: &str = "A fetch in one worktree is seen by all of them.\n";

fn today() -> String {
    NoteDate::today().to_string()
}

#[test]
fn two_sessions_proposing_at_once_write_two_files_of_one_line() {
    let (dir, vault) = new_vault();
    let root = dir.path().to_path_buf();
    let threads: Vec<_> = [
        (P1, AgentKind::ClaudeCode, "s1"),
        (P2, AgentKind::Codex, "s2"),
    ]
    .into_iter()
    .map(|(id, agent, session)| {
        let root = root.clone();
        std::thread::spawn(move || {
            let vault = Vault::open(&root).unwrap();
            inbox::propose(&vault, proposal(id, agent, session, BODY)).unwrap();
        })
    })
    .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let mut files: Vec<String> = fs::read_dir(root.join("_inbox"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(files, ["claude-code-s1.jsonl", "codex-s2.jsonl"]);
    assert_eq!(
        fs::read_to_string(root.join("_inbox/codex-s2.jsonl")).unwrap(),
        "{\"agent\":\"codex\",\"anchors\":[],\"body\":\"A fetch in one worktree is seen by all of them.\\n\",\"id\":\"01JC9V6Q4M8K2T7X3N5R0B1H6E\",\"proposed_at\":\"2026-11-01T12:00:00Z\",\"scope\":\"global\",\"session\":\"s2\",\"source_verified\":false,\"title\":\"Worktrees share refs\",\"type\":\"pitfall\"}\n"
    );
    assert_eq!(review::inbox(&vault).unwrap().proposals.len(), 2);
    assert!(git(&root, &["status", "--porcelain"]).is_empty());
}

#[test]
fn a_secret_in_a_proposal_is_redacted_before_it_is_written() {
    let (dir, vault) = new_vault();
    let key = concat!("AKIA", "Z7Q4R2T6Y8U1W3E5");
    let mut p = proposal(
        P1,
        AgentKind::ClaudeCode,
        "s1",
        &format!("Use {key} for staging.\n"),
    );
    p.anchors = vec![Anchor {
        path: RelPath::parse("deploy/staging.env").unwrap(),
        lines: Some(LineRange::new(3, 4).unwrap()),
        hash: None,
        commit: None,
    }];
    inbox::propose(&vault, p).unwrap();
    let line = fs::read_to_string(dir.path().join("_inbox/claude-code-s1.jsonl")).unwrap();
    assert_eq!(
        line,
        "{\"agent\":\"claude-code\",\"anchors\":[{\"lines\":\"3-4\",\"path\":\"deploy/staging.env\"}],\"body\":\"Use «redacted:aws-access-key-id» for staging.\\n\",\"id\":\"01JC9V6Q4M8K2T7X3N5R0B1H6D\",\"proposed_at\":\"2026-11-01T12:00:00Z\",\"scope\":\"global\",\"session\":\"s1\",\"source_verified\":false,\"title\":\"Worktrees share refs\",\"type\":\"pitfall\"}\n"
    );
    assert!(!line.contains(key));
}

#[test]
fn a_proposal_that_would_not_be_a_valid_note_is_refused() {
    let (dir, vault) = new_vault();
    for body in ["", "a\r\nb\n", "x\n\n## Timeline\n- forged\n"] {
        let error = inbox::propose(&vault, proposal(P1, AgentKind::Codex, "s", body)).unwrap_err();
        assert!(error.to_string().starts_with("`body`"), "{error}");
    }
    let mut p = proposal(P1, AgentKind::Codex, "s", BODY);
    p.title = "two\nlines".into();
    assert!(inbox::propose(&vault, p).is_err());
    assert!(!dir.path().join("_inbox").exists());
}

#[test]
fn accept_twice_is_one_note_and_one_commit() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let first = review::accept(&vault, P1, None).unwrap();
    let second = review::accept(&vault, P1, None).unwrap();
    assert_eq!(first.outcome, Added::Committed);
    assert_eq!(second.outcome, Added::Unchanged);
    assert_eq!(first.id, second.id);
    assert_eq!(first.rel, "global/worktrees-share-refs.md");
    let date = today();
    assert_eq!(
        vault.read(&first.rel).unwrap(),
        format!(
            "---\nid: {}\ntype: pitfall\ntitle: Worktrees share refs\nscope: global\nstatus: active\nsources:\n  - claude-code:s1\ncreated: {date}\n---\nA fetch in one worktree is seen by all of them.\n\n## Timeline\n- {date} accepted from claude-code:s1\n",
            first.id.as_str()
        )
    );
    assert_eq!(
        subjects(dir.path()),
        ["mem: accept worktrees-share-refs", "mem: init vault"]
    );
    assert_eq!(
        git(dir.path(), &["log", "-1", "--format=%b"]),
        "Lore-Proposal: 01JC9V6Q4M8K2T7X3N5R0B1H6D\nLore-Source: claude-code:s1\n\n"
    );
    assert!(review::inbox(&vault).unwrap().proposals.is_empty());
}

#[test]
fn accept_after_a_crash_before_the_commit_converges() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let first = review::accept(&vault, P1, None).unwrap();
    let bytes = vault.read(&first.rel).unwrap();
    git(dir.path(), &["reset", "-q", "--soft", "HEAD~1"]);
    git(dir.path(), &["reset", "-q", "--", "global"]);
    fs::remove_file(dir.path().join(".lore/decisions.jsonl")).unwrap();

    let again = review::accept(&vault, P1, None).unwrap();
    assert_eq!((again.outcome, &again.id), (Added::Committed, &first.id));
    assert_eq!(vault.read(&first.rel).unwrap(), bytes);
    fs::remove_file(dir.path().join(".lore/decisions.jsonl")).unwrap();
    let third = review::accept(&vault, P1, None).unwrap();
    assert_eq!(third.outcome, Added::Unchanged);
    assert_eq!(
        subjects(dir.path()),
        ["mem: accept worktrees-share-refs", "mem: init vault"]
    );
}

#[test]
fn accept_commits_only_its_own_path_and_refuses_a_hand_edited_target() {
    let (dir, vault) = new_vault();
    fs::write(dir.path().join("scratch.md"), "my notes\n").unwrap();
    git(dir.path(), &["add", "scratch.md"]);
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let accepted = review::accept(&vault, P1, None).unwrap();
    assert_eq!(
        git(dir.path(), &["show", "--name-only", "--format="]),
        "global/worktrees-share-refs.md\n"
    );
    assert_eq!(
        git(dir.path(), &["status", "--porcelain"]),
        "A  scratch.md\n"
    );

    let path = dir.path().join(&accepted.rel);
    let edited = vault
        .read(&accepted.rel)
        .unwrap()
        .replace("all of them", "all");
    fs::write(&path, &edited).unwrap();
    let mut update = proposal(P2, AgentKind::Codex, "s2", "Fetch once.\n");
    update.relation = Some(Relation::Updates(accepted.id.clone()));
    inbox::propose(&vault, update).unwrap();
    let error = review::accept(&vault, P2, None).unwrap_err();
    assert!(
        matches!(error, ReviewError::Dirty(ref rel) if rel == "global/worktrees-share-refs.md")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    assert_eq!(subjects(dir.path()).len(), 2);
}

#[test]
fn an_updates_proposal_rewrites_its_target() {
    let (dir, vault) = new_vault();
    let (target, _) = vault
        .add("---\ntitle: Worktrees share refs\nmood: calm\ntype: pitfall\nid: 01JC8Z0000000000000000000A\ncreated: 2026-10-01\n---\nA fetch in one worktree is seen by all of them.\n\n## Timeline\n- 2026-10-01 written by hand\n")
        .unwrap();
    let mut update = proposal(
        P2,
        AgentKind::Codex,
        "s2",
        "Fetch once; every worktree sees it.\n",
    );
    update.title = "ignored on update".into();
    update.relation = Some(Relation::Updates(target.id.clone()));
    update.anchors = vec![Anchor {
        path: RelPath::parse("crates/lore-core/src/git.rs").unwrap(),
        lines: Some(LineRange::new(210, 224).unwrap()),
        hash: None,
        commit: None,
    }];
    inbox::propose(&vault, update).unwrap();
    let first = review::accept(&vault, P2, None).unwrap();
    let second = review::accept(&vault, P2, None).unwrap();
    assert!(first.updated);
    assert_eq!(
        (first.outcome, second.outcome),
        (Added::Committed, Added::Unchanged)
    );
    let date = today();
    assert_eq!(
        vault.read("global/worktrees-share-refs.md").unwrap(),
        format!("---\ntitle: Worktrees share refs\naliases:\n  - Worktrees share refs\nmood: calm\ntype: pitfall\nid: 01JC8Z0000000000000000000A\nscope: global\nstatus: active\nanchors:\n  - path: crates/lore-core/src/git.rs\n    lines: 210-224\nsources:\n  - codex:s2\ncreated: 2026-10-01\n---\nFetch once; every worktree sees it.\n\n## Timeline\n- 2026-10-01 written by hand\n- {date} accepted from codex:s2\n")
    );
    assert_eq!(
        subjects(dir.path()),
        [
            "mem: update worktrees-share-refs",
            "mem: add worktrees-share-refs",
            "mem: init vault"
        ]
    );
}

#[test]
fn retire_sets_the_status_once() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let accepted = review::accept(&vault, P1, None).unwrap();
    let first = review::retire(&vault, "worktrees-share-refs", "fixed upstream").unwrap();
    let second = review::retire(&vault, "worktrees-share-refs", "fixed upstream").unwrap();
    assert_eq!(first, (accepted.rel.clone(), Added::Committed));
    assert_eq!(second, (accepted.rel.clone(), Added::Unchanged));
    let date = today();
    assert_eq!(
        vault.read(&accepted.rel).unwrap(),
        format!(
            "---\nid: {}\ntype: pitfall\ntitle: Worktrees share refs\nscope: global\nstatus: retired\nsources:\n  - claude-code:s1\ncreated: {date}\n---\nA fetch in one worktree is seen by all of them.\n\n## Timeline\n- {date} accepted from claude-code:s1\n- {date} retired: fixed upstream\n",
            accepted.id.as_str()
        )
    );
    assert_eq!(
        subjects(dir.path()),
        [
            "mem: retire worktrees-share-refs",
            "mem: accept worktrees-share-refs",
            "mem: init vault"
        ]
    );
}

#[test]
fn reject_leaves_the_vault_untouched() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    assert!(review::reject(&vault, P1, "not a pitfall").unwrap());
    assert!(!review::reject(&vault, P1, "not a pitfall").unwrap());
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head);
    assert!(git(dir.path(), &["status", "--porcelain", "--ignored=no"]).is_empty());
    assert!(!dir.path().join("global").exists());
    assert!(review::inbox(&vault).unwrap().proposals.is_empty());
    let error = review::accept(&vault, P1, None).unwrap_err();
    assert!(matches!(error, ReviewError::Decided(_, "rejected")));
}

#[test]
fn accept_as_names_the_note_and_retire_finds_it_by_that_name() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    vault.reindex().unwrap();
    assert!(matches!(
        review::accept(&vault, P1, Some("Bad Slug")),
        Err(ReviewError::BadSlug(_))
    ));
    let accepted = review::accept(&vault, P1, Some("shared-refs")).unwrap();
    assert_eq!(accepted.rel, "global/shared-refs.md");
    let (rel, outcome) = review::retire(&vault, "shared-refs", "merged").unwrap();
    assert_eq!(
        (rel.as_str(), outcome),
        ("global/shared-refs.md", Added::Committed)
    );
    assert_eq!(subjects(dir.path()).len(), 3);
}

const TARGET: &str = "---\ntitle: Worktrees share refs\ntype: pitfall\n---\nA fetch in one worktree is seen by all of them.\n";

/// How many lines of the decision log name proposal `id`.
fn decision_lines(root: &Path, id: &str) -> usize {
    fs::read_to_string(root.join(".lore/decisions.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(id))
        .count()
}

fn lose_decisions(root: &Path) {
    fs::remove_file(root.join(".lore/decisions.jsonl")).unwrap();
}

fn update_of(target: &lore_memory::note::Note) -> Proposal {
    let mut update = proposal(P2, AgentKind::Codex, "s2", "Fetch once.\n");
    update.relation = Some(Relation::Updates(target.id.clone()));
    update
}

#[test]
fn accept_refuses_to_adopt_an_orphan_whose_id_another_file_has() {
    let (dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "s1", BODY);
    inbox::propose(&vault, p.clone()).unwrap();
    let note = p.note(NoteId::parse(P2).unwrap(), NoteDate::today());
    fs::create_dir_all(dir.path().join("global")).unwrap();
    fs::write(
        dir.path().join("global/worktrees-share-refs.md"),
        note.render(),
    )
    .unwrap();
    fs::write(dir.path().join("global/duplicate.md"), note.render()).unwrap();
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    let before = git(dir.path(), &["status", "--porcelain"]);
    let error = review::accept(&vault, P1, None).unwrap_err();
    assert!(
        matches!(error, ReviewError::Vault(VaultError::DuplicateId { .. })),
        "{error}"
    );
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(dir.path(), &["status", "--porcelain"]), before);
    assert_eq!(
        vault.read("global/worktrees-share-refs.md").unwrap(),
        note.render()
    );
    assert_eq!(decision_lines(dir.path(), P1), 0);
}

#[test]
fn accept_update_refuses_a_target_id_two_files_carry() {
    let (dir, vault) = new_vault();
    let (target, _) = vault.add(TARGET).unwrap();
    let text = vault.read(&target.rel_path()).unwrap();
    fs::write(dir.path().join("global/copy.md"), &text).unwrap();
    inbox::propose(&vault, update_of(&target)).unwrap();
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    let error = review::accept(&vault, P2, None).unwrap_err();
    assert!(
        matches!(error, ReviewError::Vault(VaultError::Ambiguous(..))),
        "{error}"
    );
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head);
    assert_eq!(vault.read(&target.rel_path()).unwrap(), text);
    assert_eq!(decision_lines(dir.path(), P2), 0);
}

#[test]
fn retire_by_path_refuses_a_duplicate_id_added_by_hand() {
    let (dir, vault) = new_vault();
    let (note, _) = vault
        .add("---\ntitle: Original\ntype: fact\n---\nKeep this.\n")
        .unwrap();
    let rel = note.rel_path();
    let text = vault.read(&rel).unwrap();
    fs::write(dir.path().join("global/duplicate.md"), &text).unwrap();
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    let error = review::retire(&vault, &rel, "superseded").unwrap_err();
    assert!(
        matches!(error, ReviewError::Vault(VaultError::DuplicateId { .. })),
        "{error}"
    );
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head);
    assert_eq!(vault.read(&rel).unwrap(), text);
}

#[test]
fn accepted_and_retired_notes_reach_search_without_a_reindex() {
    let (_dir, vault) = new_vault();
    vault
        .add("---\ntitle: Other\ntype: fact\n---\nUnrelated.\n")
        .unwrap();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let accepted = review::accept(&vault, P1, None).unwrap();
    let hits = vault.search("fetch", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        (hits[0].path.as_str(), hits[0].status.as_str()),
        (accepted.rel.as_str(), "active")
    );
    review::retire(&vault, &accepted.rel, "fixed upstream").unwrap();
    let hits = vault.search("fetch", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].status, "retired");
}

#[test]
fn accept_update_finds_a_target_renamed_by_hand_and_refreshes_search() {
    let (dir, vault) = new_vault();
    let (note, _) = vault
        .add("---\ntitle: Original\ntype: fact\n---\nOld statement.\n")
        .unwrap();
    git(dir.path(), &["mv", &note.rel_path(), "global/renamed.md"]);
    git(
        dir.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "rename",
        ],
    );
    let mut update = proposal(P1, AgentKind::Codex, "s1", "Replacement statement.\n");
    update.relation = Some(Relation::Updates(note.id));
    inbox::propose(&vault, update).unwrap();
    let accepted = review::accept(&vault, P1, None).unwrap();
    assert_eq!(accepted.rel, "global/renamed.md");
    let hits = vault.search("Replacement", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].slug, "renamed");
    assert!(vault.search("Old", 10).unwrap().is_empty());
}

#[test]
fn accept_as_converges_when_its_decision_line_is_lost() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let first = review::accept(&vault, P1, Some("shared-refs")).unwrap();
    let bytes = vault.read(&first.rel).unwrap();
    lose_decisions(dir.path());
    let again = review::accept(&vault, P1, Some("shared-refs")).unwrap();
    assert_eq!(
        (again.outcome, &again.id, again.rel.as_str()),
        (Added::Unchanged, &first.id, "global/shared-refs.md")
    );
    assert_eq!(vault.read(&first.rel).unwrap(), bytes);
    assert_eq!(subjects(dir.path()).len(), 2);
    assert_eq!(decision_lines(dir.path(), P1), 1);
}

#[test]
fn an_update_converges_when_its_decision_line_is_lost() {
    let (dir, vault) = new_vault();
    let (target, _) = vault.add(TARGET).unwrap();
    inbox::propose(&vault, update_of(&target)).unwrap();
    let first = review::accept(&vault, P2, None).unwrap();
    let bytes = vault.read(&first.rel).unwrap();
    lose_decisions(dir.path());
    let again = review::accept(&vault, P2, None).unwrap();
    assert_eq!((again.outcome, again.updated), (Added::Unchanged, true));
    assert_eq!(vault.read(&first.rel).unwrap(), bytes);
    assert_eq!(subjects(dir.path()).len(), 3);
    assert_eq!(decision_lines(dir.path(), P2), 1);
}

#[test]
fn an_update_is_not_applied_again_after_a_lost_decision_and_a_retire() {
    let (dir, vault) = new_vault();
    let (target, _) = vault.add(TARGET).unwrap();
    inbox::propose(&vault, update_of(&target)).unwrap();
    let first = review::accept(&vault, P2, None).unwrap();
    lose_decisions(dir.path());
    review::retire(&vault, &first.rel, "superseded").unwrap();
    let retired = vault.read(&first.rel).unwrap();
    let again = review::accept(&vault, P2, None).unwrap();
    assert_eq!((again.outcome, again.updated), (Added::Unchanged, true));
    assert_eq!(vault.read(&first.rel).unwrap(), retired);
    assert_eq!(
        subjects(dir.path()),
        [
            "mem: retire worktrees-share-refs",
            "mem: update worktrees-share-refs",
            "mem: add worktrees-share-refs",
            "mem: init vault"
        ]
    );
    assert_eq!(decision_lines(dir.path(), P2), 1);
}

#[test]
fn an_update_converges_when_its_decision_line_is_lost_and_target_deleted() {
    let (dir, vault) = new_vault();
    let (target, _) = vault.add(TARGET).unwrap();
    inbox::propose(&vault, update_of(&target)).unwrap();
    let first = review::accept(&vault, P2, None).unwrap();
    lose_decisions(dir.path());
    fs::remove_file(dir.path().join(&first.rel)).unwrap();
    let again = review::accept(&vault, P2, None).unwrap();
    assert_eq!((again.outcome, again.updated), (Added::Unchanged, true));
    assert_eq!(again.rel, first.rel);
    assert_eq!(again.id, first.id);
    assert_eq!(decision_lines(dir.path(), P2), 1);
}

#[test]
fn an_update_committed_by_a_stopped_accept_is_not_applied_again() {
    let (dir, vault) = new_vault();
    let (target, _) = vault.add(TARGET).unwrap();
    let rel = target.rel_path();
    inbox::propose(&vault, update_of(&target)).unwrap();
    let lock = vault.lock().unwrap();
    std::thread::scope(|s| {
        // Finds no commit yet, then waits for the lock.
        let root = dir.path();
        let second = s.spawn(move || {
            let vault = Vault::open(root).unwrap();
            review::accept(&vault, P2, None).unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(500));
        // The first accept commits its update and is stopped before it
        // records the decision.
        let updated = format!(
            "{}\n## Timeline\n- {} updated by codex\n",
            vault.read(&rel).unwrap().replace(BODY, "Fetch once.\n"),
            today()
        );
        fs::write(dir.path().join(&rel), &updated).unwrap();
        let message = format!("mem: update worktrees-share-refs\n\nLore-Proposal: {P2}");
        // The test isolates git config, so the commit names its own author.
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Lore test",
                "-c",
                "user.email=test@lore.invalid",
                "commit",
                "-q",
                "-am",
                &message,
            ],
        );
        drop(lock);
        let again = second.join().unwrap();
        assert_eq!((again.outcome, again.updated), (Added::Unchanged, true));
        assert_eq!(again.rel, rel);
        assert_eq!(vault.read(&rel).unwrap(), updated);
    });
    assert_eq!(
        subjects(dir.path()),
        [
            "mem: update worktrees-share-refs",
            "mem: add worktrees-share-refs",
            "mem: init vault"
        ]
    );
    assert_eq!(decision_lines(dir.path(), P2), 1);
}

#[test]
fn a_decision_after_a_torn_line_is_still_read() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let mut other = proposal(P2, AgentKind::Codex, "s2", BODY);
    other.title = "Another note".into();
    inbox::propose(&vault, other).unwrap();
    // A reject of P2 killed halfway through its write.
    fs::write(
        dir.path().join(".lore/decisions.jsonl"),
        format!("{{\"id\":\"{P2}\",\"decision\":\"rej"),
    )
    .unwrap();
    let first = review::accept(&vault, P1, None).unwrap();
    assert_eq!(first.outcome, Added::Committed);
    assert!(review::decisions(&vault)
        .unwrap()
        .contains_key(&NoteId::parse(P1).unwrap()));
    let pending: Vec<String> = review::inbox(&vault)
        .unwrap()
        .proposals
        .iter()
        .map(|p| p.id.as_str().to_string())
        .collect();
    assert_eq!(pending, [P2]);
    let again = review::accept(&vault, P1, None).unwrap();
    assert_eq!(again.outcome, Added::Unchanged);
    assert_eq!(decision_lines(dir.path(), P1), 1);
    assert_eq!(subjects(dir.path()).len(), 2);
}

#[test]
fn a_session_id_that_is_a_secret_is_refused() {
    let (dir, vault) = new_vault();
    let token = concat!("ghp_", "Z7Q4R2T6Y8U1W3E5Z7Q4R2T6Y8U1W3E5abcd");
    let error = inbox::propose(&vault, proposal(P1, AgentKind::Codex, token, BODY)).unwrap_err();
    assert!(error.to_string().starts_with("`session`"), "{error}");
    assert!(!dir.path().join("_inbox").exists());

    // The same line written by hand is refused by accept.
    let line = proposal(P1, AgentKind::Codex, token, BODY).to_line();
    fs::create_dir_all(dir.path().join("_inbox")).unwrap();
    fs::write(
        dir.path().join(format!("_inbox/codex-{token}.jsonl")),
        format!("{line}\n"),
    )
    .unwrap();
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    let error = review::accept(&vault, P1, None).unwrap_err();
    assert!(matches!(error, ReviewError::Refused { .. }), "{error}");
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head);

    let uuid = "0199f5c2-7a4e-7c31-9b6d-2f8e1a3c5d7b";
    inbox::propose(&vault, proposal(P2, AgentKind::Codex, uuid, BODY)).unwrap();
}

#[test]
fn reject_after_an_accept_that_lost_its_decision_line_is_refused() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let first = review::accept(&vault, P1, None).unwrap();
    lose_decisions(dir.path());
    assert!(review::inbox(&vault).unwrap().proposals.is_empty());
    let error = review::reject(&vault, P1, "not a pitfall").unwrap_err();
    assert!(
        matches!(error, ReviewError::Decided(_, "accepted")),
        "{error}"
    );
    assert_eq!(
        review::decisions(&vault)
            .unwrap()
            .remove(&NoteId::parse(P1).unwrap()),
        Some(review::Decision::Accepted {
            note: first.rel.clone(),
            id: first.id.clone(),
        })
    );
    let again = review::accept(&vault, P1, None).unwrap();
    assert_eq!((again.outcome, again.id), (Added::Unchanged, first.id));
    assert_eq!(subjects(dir.path()).len(), 2);
}

#[test]
fn accept_converges_after_a_lost_decision_line_and_a_retire() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let first = review::accept(&vault, P1, None).unwrap();
    lose_decisions(dir.path());
    review::retire(&vault, &first.rel, "fixed upstream").unwrap();
    let retired = vault.read(&first.rel).unwrap();
    let again = review::accept(&vault, P1, None).unwrap();
    assert_eq!(
        (again.outcome, &again.id, again.rel.as_str()),
        (
            Added::Unchanged,
            &first.id,
            "global/worktrees-share-refs.md"
        )
    );
    assert_eq!(vault.read(&first.rel).unwrap(), retired);
    assert_eq!(subjects(dir.path()).len(), 3);
    assert_eq!(decision_lines(dir.path(), P1), 1);
}

#[test]
fn accept_without_as_after_a_lost_decision_line_keeps_the_as_note() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let first = review::accept(&vault, P1, Some("shared-refs")).unwrap();
    lose_decisions(dir.path());
    let again = review::accept(&vault, P1, None).unwrap();
    assert_eq!(
        (again.outcome, &again.id, again.rel.as_str()),
        (Added::Unchanged, &first.id, "global/shared-refs.md")
    );
    assert!(!dir.path().join("global/worktrees-share-refs.md").exists());
    assert_eq!(subjects(dir.path()).len(), 2);
}

fn commit_all(root: &Path, message: &str) {
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            message,
        ],
    );
}

#[test]
fn retire_of_a_glob_named_note_commits_only_that_file() {
    let (dir, vault) = new_vault();
    let (note, _) = vault.add(TARGET).unwrap();
    git(dir.path(), &["mv", &note.rel_path(), "global/[ab].md"]);
    fs::write(dir.path().join("global/a.md"), "my notes\n").unwrap();
    git(dir.path(), &["add", "global/a.md"]);
    commit_all(dir.path(), "by hand");
    fs::write(dir.path().join("global/a.md"), "my edited notes\n").unwrap();
    let retired = review::retire(&vault, "global/[ab].md", "superseded").unwrap();
    assert_eq!(retired, ("global/[ab].md".to_string(), Added::Committed));
    assert_eq!(
        git(dir.path(), &["show", "--name-only", "--format="]),
        "global/[ab].md\n"
    );
    assert_eq!(
        git(dir.path(), &["status", "--porcelain"]),
        " M global/a.md\n"
    );
}

#[test]
fn a_symlinked_temp_file_is_not_written_through() {
    let (dir, vault) = new_vault();
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("zshrc");
    fs::write(&victim, "keep\n").unwrap();
    fs::create_dir_all(dir.path().join("global")).unwrap();
    let temp = dir.path().join("global/.worktrees-share-refs.md.tmp");
    std::os::unix::fs::symlink(&victim, &temp).unwrap();
    let (note, _) = vault.add(TARGET).unwrap();
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep\n");
    let path = dir.path().join(note.rel_path());
    assert!(fs::symlink_metadata(&path).unwrap().file_type().is_file());
    assert_eq!(vault.read(&note.rel_path()).unwrap(), note.render());
}

#[test]
fn sessions_that_differ_only_in_case_can_both_be_accepted() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::Codex, "Ab1", BODY)).unwrap();
    let mut other = proposal(P2, AgentKind::Codex, "ab1", BODY);
    other.title = "Another note".into();
    inbox::propose(&vault, other).unwrap();
    let pending = review::inbox(&vault).unwrap();
    assert!(pending.skipped.is_empty(), "{:?}", pending.skipped);
    assert_eq!(pending.proposals.len(), 2);
    review::accept(&vault, P1, None).unwrap();
    review::accept(&vault, P2, None).unwrap();
    assert_eq!(subjects(dir.path()).len(), 3);
}

#[test]
fn a_proposal_after_a_torn_inbox_line_is_still_read() {
    let (dir, vault) = new_vault();
    fs::create_dir_all(dir.path().join("_inbox")).unwrap();
    // A propose of P2 killed halfway through its write.
    fs::write(
        dir.path().join("_inbox/codex-s1.jsonl"),
        format!("{{\"id\":\"{P2}\",\"agen"),
    )
    .unwrap();
    inbox::propose(&vault, proposal(P1, AgentKind::Codex, "s1", BODY)).unwrap();
    let pending = review::inbox(&vault).unwrap();
    let ids: Vec<&str> = pending.proposals.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, [P1]);
    assert_eq!(pending.skipped.len(), 1);
    assert_eq!(
        review::accept(&vault, P1, None).unwrap().outcome,
        Added::Committed
    );
}

#[test]
fn an_accepted_update_stays_accepted_after_its_target_is_deleted() {
    let (dir, vault) = new_vault();
    let (target, _) = vault.add(TARGET).unwrap();
    inbox::propose(&vault, update_of(&target)).unwrap();
    let first = review::accept(&vault, P2, None).unwrap();
    fs::remove_file(dir.path().join(&first.rel)).unwrap();
    let again = review::accept(&vault, P2, None).unwrap();
    assert_eq!(
        (again.outcome, again.updated, again.rel, again.id),
        (Added::Unchanged, true, first.rel, first.id)
    );
}

#[test]
fn accept_refuses_a_scope_folder_that_links_outside_the_vault() {
    let (dir, vault) = new_vault();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("global")).unwrap();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    let error = review::accept(&vault, P1, None).unwrap_err();
    assert!(
        matches!(error, ReviewError::Vault(VaultError::BadPath(..))),
        "{error}"
    );
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head);
}

/// Undo the last commit but keep its file, as if the process died after the
/// write and before the commit, and move that write's Timeline date to
/// `date`, as if it happened before midnight.
fn uncommit_from(root: &Path, rel: &str, date: &str) {
    git(root, &["reset", "-q", "--soft", "HEAD~1"]);
    git(root, &["reset", "-q", "--", rel]);
    let path = root.join(rel);
    let text = fs::read_to_string(&path).unwrap();
    let (head, last) = text.trim_end().rsplit_once('\n').unwrap();
    let moved = last.replacen(&today(), date, 1);
    fs::write(&path, format!("{head}\n{moved}\n")).unwrap();
}

#[test]
fn an_update_written_before_midnight_commits_after_it() {
    let (dir, vault) = new_vault();
    let (target, _) = vault.add(TARGET).unwrap();
    inbox::propose(&vault, update_of(&target)).unwrap();
    let first = review::accept(&vault, P2, None).unwrap();
    uncommit_from(dir.path(), &first.rel, "2020-01-01");
    lose_decisions(dir.path());
    let written = vault.read(&first.rel).unwrap();
    assert!(written.ends_with("- 2020-01-01 accepted from codex:s2\n"));
    let again = review::accept(&vault, P2, None).unwrap();
    assert_eq!(again.outcome, Added::Committed);
    assert_eq!(vault.read(&first.rel).unwrap(), written);
    assert_eq!(subjects(dir.path()).len(), 3);
}

#[test]
fn a_retire_written_before_midnight_commits_after_it() {
    let (dir, vault) = new_vault();
    let (note, _) = vault.add(TARGET).unwrap();
    let rel = note.rel_path();
    review::retire(&vault, &rel, "superseded").unwrap();
    uncommit_from(dir.path(), &rel, "2020-01-01");
    let written = vault.read(&rel).unwrap();
    assert!(written.ends_with("- 2020-01-01 retired: superseded\n"));
    let again = review::retire(&vault, &rel, "superseded").unwrap();
    assert_eq!(again, (rel.clone(), Added::Committed));
    assert_eq!(vault.read(&rel).unwrap(), written);
    assert_eq!(subjects(dir.path()).len(), 3);
}

#[test]
fn a_proposal_line_keeps_whether_its_session_was_verified() {
    let (dir, vault) = new_vault();
    let mut verified = proposal(P1, AgentKind::Codex, "s_0123456789abcdef", BODY);
    verified.source_verified = true;
    inbox::propose(&vault, verified).unwrap();
    // A line written before the field existed.
    let old = proposal(P2, AgentKind::Codex, "s2", BODY).to_line();
    let old = old.replace(",\"source_verified\":false", "");
    assert!(!old.contains("source_verified"), "{old}");
    fs::write(dir.path().join("_inbox/codex-s2.jsonl"), format!("{old}\n")).unwrap();

    let (found, skipped) = inbox::proposals(&vault).unwrap();
    assert!(skipped.is_empty(), "{skipped:?}");
    let flags: Vec<(&str, bool)> = found
        .iter()
        .map(|p| (p.session.as_str(), p.source_verified))
        .collect();
    assert_eq!(flags, [("s2", false), ("s_0123456789abcdef", true)]);

    let bad = old.replace("\"id\":", "\"source_verified\":\"yes\",\"id\":");
    assert_eq!(
        Proposal::from_line(&bad).unwrap_err().to_string(),
        "`source_verified`: expected true or false"
    );
}

#[test]
fn update_labels_compare_the_body_that_review_actually_applies() {
    for edit_body in [false, true] {
        let (_dir, vault) = new_vault();
        inbox::propose(&vault, proposal(P1, AgentKind::Codex, "s1", BODY)).unwrap();
        let target = review::accept(&vault, P1, None).unwrap();
        let mut update = proposal(P2, AgentKind::Codex, "s2", "Fetch once in any worktree.");
        update.title = "A different title".into();
        update.note_type = NoteType::Fact;
        update.relation = Some(Relation::Updates(target.id));
        inbox::propose(&vault, update).unwrap();
        let edits = review::Edits {
            title: None,
            body: edit_body.then(|| "Fetch once after reviewing the remote.".into()),
        };
        review::accept_edited(&vault, P2, None, &edits).unwrap();

        let cases = lore_memory::shadow::human_cases(&vault, eval::cases(&vault).unwrap()).unwrap();
        let (case, _) = cases
            .iter()
            .find(|(case, _)| case.proposal.id.as_str() == P2)
            .unwrap();
        assert_eq!(
            case.label,
            if edit_body {
                eval::Label::Reject
            } else {
                eval::Label::Accept
            }
        );
    }
}

#[test]
fn an_edited_accept_writes_the_edited_text_and_keeps_the_inbox_line() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let edits = review::Edits {
        title: Some("Worktrees share one ref store".into()),
        body: Some("A fetch in one worktree updates every worktree's refs.\n".into()),
    };
    let accepted = review::accept_edited(&vault, P1, None, &edits).unwrap();
    assert_eq!(accepted.rel, "global/worktrees-share-one-ref-store.md");
    let date = today();
    assert_eq!(
        vault.read(&accepted.rel).unwrap(),
        format!(
            "---\nid: {}\ntype: pitfall\ntitle: Worktrees share one ref store\nscope: global\nstatus: active\nsources:\n  - claude-code:s1\ncreated: {date}\n---\nA fetch in one worktree updates every worktree's refs.\n\n## Timeline\n- {date} accepted from claude-code:s1\n",
            accepted.id.as_str()
        )
    );
    let (filed, _) = inbox::proposals(&vault).unwrap();
    assert_eq!(
        filed[0].title, "Worktrees share refs",
        "the agent's line is kept"
    );

    let again = review::accept_edited(&vault, P1, None, &review::Edits::default()).unwrap();
    assert_eq!(again.rel, accepted.rel);
    assert_eq!(again.outcome, Added::Unchanged);
    assert_eq!(subjects(dir.path()).len(), 2, "one accept commit");
}

#[test]
fn an_edit_is_redacted_and_validated_like_a_proposal() {
    let (_dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    let blank = review::Edits {
        title: Some("  ".into()),
        body: None,
    };
    assert!(review::accept_edited(&vault, P1, None, &blank).is_err());

    let secret = review::Edits {
        title: None,
        body: Some("Use token ghp_0123456789abcdefghijklmnopqrstuvwxyzAB to fetch.\n".into()),
    };
    let accepted = review::accept_edited(&vault, P1, None, &secret).unwrap();
    let note = vault.read(&accepted.rel).unwrap();
    assert!(!note.contains("ghp_0123456789"), "{note}");
}

#[test]
fn eval_cases_recovers_accepted_proposals_when_decisions_log_is_lost() {
    let (dir, vault) = new_vault();
    inbox::propose(&vault, proposal(P1, AgentKind::ClaudeCode, "s1", BODY)).unwrap();
    review::accept(&vault, P1, None).unwrap();
    lose_decisions(dir.path());
    let cases = eval::cases(&vault).unwrap();
    assert_eq!(cases.len(), 1);
    assert_eq!(cases[0].proposal.id, NoteId::parse(P1).unwrap());
    assert_eq!(cases[0].label, eval::Label::Accept);
}

fn policy_evidence(receipt: &str) -> lore_memory::policy_log::FilingEvidence {
    lore_memory::policy_log::FilingEvidence {
        version: "fixture-policy-v1".into(),
        receipts: vec![receipt.into()],
        reason: "Verified fixture instruction".into(),
    }
}

#[test]
fn policy_filing_recovers_after_commit_and_keeps_human_labels_separate() {
    use lore_memory::policy_log;
    let (dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    let first = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt-a"))).unwrap();
    assert_eq!(first.id.as_str(), P1);
    assert!(review::decisions(&vault).unwrap().is_empty());
    assert!(review::inbox(&vault).unwrap().proposals.is_empty());
    let before = subjects(dir.path());
    let db = rusqlite::Connection::open(vault.lore_dir().join("policy-history.db")).unwrap();
    db.execute(
        "DELETE FROM event WHERE unique_key=?1",
        [format!("filed:{P1}")],
    )
    .unwrap();
    drop(db);
    let recovered_at = now + time::Duration::days(30);
    policy_log::recover(&vault, recovered_at).unwrap();
    assert!(policy_log::undo(&vault, Some(P1), "global", false, recovered_at).is_err());
    let retried = policy_log::file(&vault, P1, now, |_| {
        panic!("committed filing must not be scored again")
    })
    .unwrap();
    assert_eq!(retried.outcome, Added::Unchanged);
    assert_eq!(subjects(dir.path()), before);
    let history = policy_log::events(&vault).unwrap();
    assert_eq!(
        history.iter().filter(|r| r["outcome"] == "filed").count(),
        1
    );
    assert!(history[1]["filed_revision"]
        .as_str()
        .is_some_and(|h| h.len() == 40));
    assert_eq!(
        policy_log::learned(&vault, &lore_memory::repo::RepoContext::NoRepo)
            .unwrap()
            .len(),
        1
    );
    assert!(
        policy_log::learned(&vault, &lore_memory::repo::RepoContext::NoRepo)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn recovery_after_the_withdrawal_commit_preserves_newer_owner_work() {
    use lore_memory::policy_log;
    for legacy in [false, true] {
        let (dir, vault) = new_vault();
        let p = proposal(P1, AgentKind::Codex, "one", BODY);
        let now = p.proposed_at;
        inbox::propose(&vault, p).unwrap();
        let filed = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt"))).unwrap();
        let renamed = "global/owner renamed.md";
        fs::rename(dir.path().join(&filed.rel), dir.path().join(renamed)).unwrap();
        let original = vault.read(renamed).unwrap();
        let before = original.replace(BODY, "Owner changed the guidance before withdrawal.\n");
        fs::write(dir.path().join(renamed), before).unwrap();

        // The intent and Git commit succeed. Stop the independent audit append.
        let db = rusqlite::Connection::open(vault.lore_dir().join("policy-history.db")).unwrap();
        db.execute_batch("CREATE TRIGGER stop_undo BEFORE INSERT ON event
        WHEN NEW.unique_key LIKE 'undone:%' BEGIN SELECT RAISE(ABORT,'test audit unavailable'); END;").unwrap();
        assert!(policy_log::undo(&vault, Some(P1), "global", false, now).is_err());
        if legacy {
            // Old journals and commits contain neither the starting revision nor
            // the overlap result. Both must still recover without guessing.
            db.execute(
                "UPDATE event SET body=json_remove(body,'$.undo_base') WHERE unique_key=?1",
                [format!("undoing:{P1}")],
            )
            .unwrap();
            git(
                dir.path(),
                &[
                    "-c",
                    "user.name=Lore",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--amend",
                    "-qm",
                    &format!("mem: withdraw policy filing {P1}\n\nLore-Policy-Undo: {P1}"),
                ],
            );
        }
        let withdrawal = git(dir.path(), &["rev-parse", "HEAD"]);
        assert!(git(dir.path(), &["show", "-s", "--format=%B", "HEAD"])
            .contains(&format!("Lore-Policy-Undo: {P1}")));
        assert!(vault.read(renamed).unwrap().contains("status: retired"));
        owner_commit(dir.path(), "independent commit after withdrawal");
        let owner_head = git(dir.path(), &["rev-parse", "HEAD"]);
        let moved = "global/after the crash.md";
        fs::rename(dir.path().join(renamed), dir.path().join(moved)).unwrap();
        let staged = original.replace(BODY, "Owner restored this after withdrawal.\n");
        fs::write(dir.path().join(moved), &staged).unwrap();
        git(dir.path(), &["add", "--", moved]);
        let working = staged.replace("restored", "revised");
        fs::write(dir.path().join(moved), &working).unwrap();
        db.execute_batch("DROP TRIGGER stop_undo").unwrap();

        if legacy {
            policy_log::undo(
                &vault,
                Some(P1),
                "global",
                false,
                now + time::Duration::days(1),
            )
            .unwrap();
        }
        for _ in 0..2 {
            policy_log::recover(&vault, now + time::Duration::days(7)).unwrap();
        }
        assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), owner_head);
        assert_eq!(vault.read(moved).unwrap(), working);
        assert_eq!(git(dir.path(), &["show", &format!(":{moved}")]), staged);
        let events = policy_log::events(&vault).unwrap();
        let done: Vec<_> = events.iter().filter(|r| r["outcome"] == "undone").collect();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["current_path"], renamed);
        assert_eq!(done[0]["undo_commit"], withdrawal.trim());
        assert_eq!(done[0]["overlap"].as_bool(), (!legacy).then_some(true));
        assert!(review::decisions(&vault).unwrap().is_empty());
    }
}

fn interrupted_before_undo_commit() -> (tempfile::TempDir, Vault, String, OffsetDateTime) {
    use lore_memory::policy_log;
    let (dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    let filed = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt"))).unwrap();
    let duplicate = dir.path().join("global/duplicate.md");
    fs::copy(dir.path().join(&filed.rel), &duplicate).unwrap();
    let error = policy_log::undo(&vault, Some(P1), "global", false, now).unwrap_err();
    assert!(error.to_string().contains("duplicate note ID"));
    fs::remove_file(duplicate).unwrap();
    (dir, vault, filed.rel, now)
}

fn owner_commit(root: &Path, message: &str) {
    git(
        root,
        &[
            "-c",
            "user.name=Owner",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            message,
        ],
    );
}

#[test]
fn a_quoted_marker_or_a_rename_that_kept_the_note_active_cannot_complete_undo() {
    use lore_memory::policy_log;
    let (dir, vault, rel, now) = interrupted_before_undo_commit();
    let marker = format!("Lore-Policy-Undo: {P1}");
    let moved = "global/Same active note.md";
    git(dir.path(), &["mv", &rel, moved]);
    owner_commit(
        dir.path(),
        &format!("move the still-active note\n\n{marker}"),
    );
    let original = vault.read(moved).unwrap();
    fs::write(dir.path().join(moved), original.replace(P1, P2)).unwrap();
    git(dir.path(), &["add", "--", moved]);
    owner_commit(
        dir.path(),
        &format!("different note at the same path\n\n{marker}"),
    );
    fs::write(dir.path().join(moved), &original).unwrap();
    git(dir.path(), &["add", "--", moved]);
    owner_commit(dir.path(), "recover original note ID");
    fs::write(
        dir.path().join(moved),
        original.replace("status: active", "status: retired"),
    )
    .unwrap();
    git(dir.path(), &["add", "--", moved]);
    owner_commit(
        dir.path(),
        &format!(
            "manual retirement\n\nExample: the log previously mentioned {marker} in a discussion."
        ),
    );
    fs::write(dir.path().join(moved), &original).unwrap();
    git(dir.path(), &["add", "--", moved]);
    owner_commit(dir.path(), "owner restored the note");
    owner_commit(
        dir.path(),
        &format!("an unrelated empty commit\n\n{marker}"),
    );
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    policy_log::recover(&vault, now).unwrap();
    let new = git(dir.path(), &["rev-parse", "HEAD"]);
    assert_ne!(head, new);
    assert!(vault.read(moved).unwrap().contains("status: retired"));
    let row = policy_log::events(&vault).unwrap().pop().unwrap();
    assert_eq!(row["undo_commit"], new.trim());
    assert_eq!(row["current_path"], moved);
}

#[test]
fn a_legacy_committed_deletion_keeps_the_later_restoration_and_audits_its_path() {
    use lore_memory::policy_log;
    let (dir, vault, rel, now) = interrupted_before_undo_commit();
    let db = rusqlite::Connection::open(vault.lore_dir().join("policy-history.db")).unwrap();
    db.execute(
        "UPDATE event SET body=json_remove(body,'$.undo_base') WHERE unique_key=?1",
        [format!("undoing:{P1}")],
    )
    .unwrap();
    let original = vault.read(&rel).unwrap();
    git(dir.path(), &["rm", "--", &rel]);
    owner_commit(
        dir.path(),
        &format!("mem: withdraw policy filing {P1}\n\nLore-Policy-Undo: {P1}"),
    );
    let withdrawal = git(dir.path(), &["rev-parse", "HEAD"]);
    let edited = original.replace(BODY, "Owner restored independently.\n");
    fs::create_dir_all(dir.path().join("global")).unwrap();
    fs::write(dir.path().join(&rel), &edited).unwrap();
    for _ in 0..2 {
        policy_log::recover(&vault, now).unwrap();
    }
    let row = policy_log::events(&vault).unwrap().pop().unwrap();
    assert_eq!(row["undo_commit"], withdrawal.trim());
    assert_eq!(row["current_path"], rel);
    assert!(row["overlap"].is_null());
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), withdrawal);
    assert_eq!(vault.read(&rel).unwrap(), edited);
    assert!(review::decisions(&vault).unwrap().is_empty());
}

#[test]
fn policy_undo_preserves_a_renamed_note_and_its_owner_edits() {
    use lore_memory::policy_log;
    for overlap in [false, true] {
        let (dir, vault) = new_vault();
        let p = proposal(P1, AgentKind::Codex, "one", BODY);
        let now = p.proposed_at;
        inbox::propose(&vault, p.clone()).unwrap();
        let accepted =
            policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt-a"))).unwrap();
        let new = "global/owner-renamed.md";
        git(dir.path(), &["mv", &accepted.rel, new]);
        let old = fs::read_to_string(dir.path().join(new)).unwrap();
        let edited = if overlap {
            old.replace(BODY, "Owner rewrote the instruction completely.\n")
        } else {
            old.replace(
                BODY,
                &format!("{BODY}\nOwner added an independent paragraph.\n"),
            )
        };
        fs::write(dir.path().join(new), edited).unwrap();
        git(dir.path(), &["add", new]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "owner rename and edit",
            ],
        );
        let row = policy_log::undo(
            &vault,
            None,
            "global",
            false,
            now + time::Duration::days(13),
        )
        .unwrap();
        assert_eq!(row["current_path"], new);
        assert_eq!(row["overlap"], overlap);
        let text = fs::read_to_string(dir.path().join(new)).unwrap();
        assert!(text.contains("status: retired") && text.contains("Owner "));
        assert!(!text.contains(BODY));
        let before = subjects(dir.path());
        policy_log::undo(&vault, Some(P1), "global", false, now).unwrap();
        assert_eq!(subjects(dir.path()), before);
        let mut equivalent = p;
        equivalent.id = NoteId::parse(P2).unwrap();
        equivalent.title = "One branch fetch updates every checkout".into();
        assert!(
            policy_log::suppression(&vault, &equivalent, &policy_evidence("new-receipt"))
                .unwrap()
                .is_some()
        );
        assert!(policy_log::reinstate(&vault, P1, false, now).is_err());
        policy_log::reinstate(&vault, P1, true, now).unwrap();
        assert!(
            policy_log::suppression(&vault, &equivalent, &policy_evidence("new-receipt"))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn undo_of_a_pending_rename_leaves_no_active_copy_in_git() {
    use lore_memory::policy_log;
    for staged in [false, true] {
        let (dir, vault) = new_vault();
        let p = proposal(P1, AgentKind::Codex, "one", BODY);
        let now = p.proposed_at;
        inbox::propose(&vault, p).unwrap();
        let filed =
            policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt-a"))).unwrap();
        let new = "global/my revised guidance.md";
        if staged {
            git(dir.path(), &["mv", &filed.rel, new]);
        } else {
            fs::rename(dir.path().join(&filed.rel), dir.path().join(new)).unwrap();
        }
        let revised = vault
            .read(new)
            .unwrap()
            .replace(BODY, "My replacement wording.\n");
        fs::write(dir.path().join(new), revised).unwrap();
        fs::write(dir.path().join("scratch.txt"), "unrelated owner work").unwrap();
        git(dir.path(), &["add", "scratch.txt"]);

        let context = lore_memory::repo::RepoContext::NoRepo;
        assert_eq!(policy_log::learned(&vault, &context).unwrap().len(), 1);
        assert_eq!(
            lore_memory::recall::recall(&vault, "replacement wording", dir.path(), 10)
                .unwrap()
                .notes[0]
                .path,
            new
        );

        let undone = policy_log::undo(&vault, Some(P1), "global", false, now).unwrap();
        assert_eq!(undone["current_path"], new);
        let in_head = git(
            dir.path(),
            &["ls-tree", "-r", "--name-only", "HEAD", "--", "global"],
        );
        assert_eq!(in_head, format!("{new}\n"));
        let committed = git(dir.path(), &["show", &format!("HEAD:{new}")]);
        assert!(
            committed.contains("status: retired") && committed.contains("My replacement wording.")
        );
        assert_eq!(
            git(dir.path(), &["diff", "--cached", "--name-only"]),
            "scratch.txt\n"
        );
    }
}

#[test]
fn undo_commits_only_the_pending_deletion_of_the_filed_note() {
    use lore_memory::policy_log;
    for staged in [false, true] {
        let (dir, vault) = new_vault();
        let p = proposal(P1, AgentKind::Codex, "one", BODY);
        let now = p.proposed_at;
        inbox::propose(&vault, p).unwrap();
        let filed = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt"))).unwrap();
        fs::write(dir.path().join("owner.txt"), "independent work").unwrap();
        git(dir.path(), &["add", "owner.txt"]);
        if staged {
            git(dir.path(), &["rm", "--", &filed.rel]);
        } else {
            fs::remove_file(dir.path().join(&filed.rel)).unwrap();
        }

        let row = policy_log::undo(&vault, Some(P1), "global", false, now).unwrap();
        let tracked = git(
            dir.path(),
            &["ls-tree", "-r", "--name-only", "HEAD", "--", &filed.rel],
        );
        assert!(
            tracked.is_empty(),
            "a fresh checkout would recall the withdrawn rule"
        );
        let head = git(dir.path(), &["rev-parse", "HEAD"]);
        assert_eq!(row["undo_commit"], head.trim());
        assert_eq!(
            git(dir.path(), &["diff", "--cached", "--name-only"]),
            "owner.txt\n"
        );
        assert!(!dir.path().join(&filed.rel).exists());
        assert_eq!(
            policy_log::undo(&vault, Some(P1), "global", false, now).unwrap(),
            row
        );
    }
}

#[test]
fn undo_preserves_a_staged_note_edit_when_the_working_copy_is_missing() {
    use lore_memory::policy_log;
    let (dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    let filed = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt"))).unwrap();
    let path = dir.path().join(&filed.rel);
    let staged = fs::read_to_string(&path)
        .unwrap()
        .replace(BODY, "My later wording.\n");
    fs::write(&path, &staged).unwrap();
    git(dir.path(), &["add", "--", &filed.rel]);
    fs::remove_file(&path).unwrap();
    let before = subjects(dir.path());

    assert!(
        matches!(policy_log::undo(&vault, Some(P1), "global", false, now),
        Err(ReviewError::Dirty(path)) if path == filed.rel)
    );
    assert_eq!(
        git(dir.path(), &["show", &format!(":{}", filed.rel)]),
        staged
    );
    assert_eq!(subjects(dir.path()), before);
    assert!(!path.exists());
}

#[test]
fn undo_preserves_a_staged_rename_with_another_working_tree_version() {
    use lore_memory::policy_log;
    for missing in [false, true] {
        let (dir, vault) = new_vault();
        let p = proposal(P1, AgentKind::Codex, "one", BODY);
        let now = p.proposed_at;
        inbox::propose(&vault, p).unwrap();
        let filed = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt"))).unwrap();
        let new = "global/renamed.md";
        git(dir.path(), &["mv", &filed.rel, new]);
        let path = dir.path().join(new);
        let staged = fs::read_to_string(&path)
            .unwrap()
            .replace(BODY, "My staged wording.\n");
        fs::write(&path, &staged).unwrap();
        git(dir.path(), &["add", new]);
        let working = staged.replace("My staged wording.", "My later wording.");
        if missing {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, &working).unwrap();
        }
        let before = subjects(dir.path());

        assert!(
            matches!(policy_log::undo(&vault, Some(P1), "global", false, now),
            Err(ReviewError::Dirty(rel)) if rel == new)
        );
        assert_eq!(git(dir.path(), &["show", &format!(":{new}")]), staged);
        assert_eq!(subjects(dir.path()), before);
        if missing {
            assert!(!path.exists());
        } else {
            assert_eq!(fs::read_to_string(path).unwrap(), working);
        }
    }
}

#[test]
fn undo_leaves_the_pending_deletion_of_an_already_retired_note_to_the_owner() {
    use lore_memory::policy_log;
    let (dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    let filed = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt"))).unwrap();
    review::retire(&vault, P1, "owner retired it").unwrap();
    git(dir.path(), &["rm", "--", &filed.rel]);
    let before = subjects(dir.path());

    let row = policy_log::undo(&vault, Some(P1), "global", false, now).unwrap();
    assert!(row["undo_commit"].is_null());
    assert_eq!(subjects(dir.path()), before);
    assert_eq!(
        git(dir.path(), &["diff", "--cached", "--name-only"]).trim(),
        filed.rel
    );
}

#[test]
fn undo_preserves_an_uncommitted_replacement_at_the_old_path() {
    use lore_memory::policy_log;
    let (dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    let filed = policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt-a"))).unwrap();
    let new = "global/moved.md";
    fs::rename(dir.path().join(&filed.rel), dir.path().join(new)).unwrap();
    let replacement =
        format!("---\nid: {P2}\ntitle: Independent note\ntype: fact\n---\nOwner text.\n");
    fs::write(dir.path().join(&filed.rel), &replacement).unwrap();
    let before = subjects(dir.path());

    assert!(
        matches!(policy_log::undo(&vault, Some(P1), "global", false, now), Err(ReviewError::Dirty(path)) if path == filed.rel)
    );
    assert_eq!(vault.read(&filed.rel).unwrap(), replacement);
    assert_eq!(subjects(dir.path()), before);
    assert!(vault.read(new).unwrap().contains("status: active"));
}

#[test]
fn undo_window_and_hold_expiry_use_exact_deadlines() {
    use lore_memory::policy_log;
    let (_dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "same", BODY);
    let sibling = proposal(P2, AgentKind::Codex, "same", "independent note");
    let now = p.proposed_at;
    inbox::propose(&vault, p.clone()).unwrap();
    inbox::propose(&vault, sibling.clone()).unwrap();
    policy_log::hold(&vault, &p, &policy_evidence("receipt-a"), now).unwrap();
    policy_log::hold(
        &vault,
        &p,
        &policy_evidence("receipt-a"),
        now + time::Duration::days(29),
    )
    .unwrap();
    policy_log::expire(
        &vault,
        now + time::Duration::days(30) - time::Duration::nanoseconds(1),
    )
    .unwrap();
    assert_eq!(review::inbox(&vault).unwrap().proposals.len(), 2);
    policy_log::expire(&vault, now + time::Duration::days(30)).unwrap();
    policy_log::expire(&vault, now + time::Duration::days(31)).unwrap();
    assert_eq!(review::inbox(&vault).unwrap().proposals, vec![sibling]);
    assert_eq!(
        policy_log::events(&vault)
            .unwrap()
            .iter()
            .filter(|e| e["outcome"] == "expired")
            .count(),
        1
    );
    assert!(
        policy_log::file(&vault, P1, now + time::Duration::days(31), |_| Ok(
            policy_evidence("x")
        ))
        .is_err()
    );
    policy_log::file(&vault, P2, now, |_| Ok(policy_evidence("receipt-b"))).unwrap();
    assert!(policy_log::undo(
        &vault,
        Some(P2),
        "global",
        false,
        now + time::Duration::days(14)
    )
    .is_err());
    policy_log::undo(
        &vault,
        Some(P2),
        "global",
        true,
        now + time::Duration::days(14),
    )
    .unwrap();
}

#[test]
fn policy_filing_defers_when_audit_cannot_be_written() {
    use lore_memory::policy_log;
    let (dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    fs::create_dir(vault.lore_dir().join("policy-history.db")).unwrap();
    let before = subjects(dir.path());
    assert!(policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("x"))).is_err());
    assert_eq!(before, subjects(dir.path()));
    assert!(vault.notes().unwrap().is_empty());
}

#[test]
fn learned_lines_read_current_contests_and_the_log_traces_human_decisions() {
    use lore_memory::policy_log;
    let (_dir, vault) = new_vault();
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt-one"))).unwrap();
    review::set_contest(&vault, P1, &Scope::Global, "fixture correction", true).unwrap();
    assert!(
        policy_log::learned(&vault, &lore_memory::repo::RepoContext::NoRepo)
            .unwrap()
            .is_empty()
    );
    review::set_contest(&vault, P1, &Scope::Global, "owner resolved", false).unwrap();
    assert_eq!(
        policy_log::learned(&vault, &lore_memory::repo::RepoContext::NoRepo)
            .unwrap()
            .len(),
        1
    );
    inbox::propose(&vault, proposal(P2, AgentKind::ClaudeCode, "second", BODY)).unwrap();
    review::reject(&vault, P2, "declined fixture rule").unwrap();
    let history = policy_log::history(&vault).unwrap();
    assert!(history.iter().any(|e| e["outcome"] == "contested"
        && e["note_id"] == P1
        && e["reason"] == "fixture correction"));
    assert!(history
        .iter()
        .any(|e| e["outcome"] == "resolved contest" && e["note_id"] == P1));
    assert!(history
        .iter()
        .any(|e| e["outcome"] == "rejected" && e["actor"] == "owner" && e["decision_id"] == P2));
    assert_eq!(review::decisions(&vault).unwrap().len(), 1);
}

#[test]
fn renamed_proposals_and_scope_changes_cannot_restart_an_expired_receipt_set() {
    use lore_memory::policy_log;
    let (_dir, vault) = new_vault();
    let mut old = proposal(P1, AgentKind::Codex, "one", BODY);
    old.scope = Scope::parse("repo:0123456789abcdef").unwrap();
    let now = old.proposed_at;
    inbox::propose(&vault, old.clone()).unwrap();
    policy_log::hold(&vault, &old, &policy_evidence("same-receipt"), now).unwrap();
    policy_log::expire(&vault, now + time::Duration::days(30)).unwrap();
    let mut alias = proposal(P2, AgentKind::Codex, "second", BODY);
    alias.title = "A new title for an old receipt".into();
    inbox::propose(&vault, alias).unwrap();
    assert!(
        policy_log::file(&vault, P2, now + time::Duration::days(31), |_| Ok(
            policy_evidence("same-receipt")
        ))
        .is_err()
    );
}

#[test]
fn a_repository_undo_also_suppresses_a_broader_global_paraphrase() {
    use lore_memory::policy_log;
    let (_dir, vault) = new_vault();
    let mut p = proposal(P1, AgentKind::Codex, "one", BODY);
    p.scope = Scope::parse("repo:0123456789abcdef").unwrap();
    let now = p.proposed_at;
    inbox::propose(&vault, p.clone()).unwrap();
    policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("receipt-one"))).unwrap();
    policy_log::undo(&vault, Some(P1), &p.scope.as_str(), false, now).unwrap();
    p.id = NoteId::parse(P2).unwrap();
    p.scope = Scope::Global;
    p.title = "One fetch updates every checkout".into();
    assert!(
        policy_log::suppression(&vault, &p, &policy_evidence("different-receipt"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn external_policy_store_preserves_history_shadow_and_read_only_recall_offline() {
    use lore_memory::{policy_log, policy_store, recall, repo::RepoContext, shadow::Shadow};
    let (_dir, vault) = new_vault();
    let device = tempfile::tempdir().unwrap();
    let mount = device.path().join("mounted");
    fs::create_dir(&mount).unwrap();
    let offline = device.path().join("offline");
    let p = proposal(P1, AgentKind::Codex, "one", BODY);
    let now = p.proposed_at;
    inbox::propose(&vault, p).unwrap();
    policy_log::file(&vault, P1, now, |_| Ok(policy_evidence("message-1"))).unwrap();
    policy_log::learned(&vault, &RepoContext::NoRepo).unwrap();
    let mut next = proposal(P2, AgentKind::Codex, "two", "A second note.\n");
    next.title = "Another note".into();
    inbox::propose(&vault, next).unwrap();
    let old_db = vault.lore_dir().join("policy-history.db");
    let old_bytes = fs::read(&old_db).unwrap();
    let history = policy_log::events(&vault).unwrap();
    let sample = br#"{"a":{"proposal_id":"p"}}"#;
    let shadow = "own-words-shadow-v1.json";
    fs::write(vault.lore_dir().join(shadow), sample).unwrap();
    assert!(!policy_store::configured(&vault).unwrap());
    let target = policy_store::relocate(&vault, &mount).unwrap();
    assert!(policy_store::configured(&vault).unwrap());
    assert_eq!(policy_store::relocate(&vault, &mount).unwrap(), target);
    assert_eq!(fs::read(target.join(shadow)).unwrap(), sample);
    assert_eq!(fs::read(vault.lore_dir().join(shadow)).unwrap(), sample);
    assert_eq!(policy_log::events(&vault).unwrap(), history);
    assert!(policy_log::learned(&vault, &RepoContext::NoRepo)
        .unwrap()
        .is_empty());

    let (_dir2, other) = new_vault();
    let second = policy_store::relocate(&other, &mount).unwrap();
    assert_ne!(target, second);
    assert!(policy_log::events(&other).unwrap().is_empty());
    assert!(!other.lore_dir().join("policy-history.db").exists());
    fs::rename(&mount, &offline).unwrap();
    assert!(policy_store::configured(&vault).is_err());
    assert!(policy_store::dir(&vault).is_err());
    assert!(Shadow::read(&vault).is_err());
    assert!(policy_log::events(&vault).is_err());
    assert!(policy_log::file(&vault, P2, now, |_| panic!(
        "unavailable state cannot authorize filing"
    ))
    .is_err());
    assert!(policy_log::record(
        &other,
        "shadow",
        "global",
        None,
        &policy_evidence("receipt-b"),
        now
    )
    .is_err());
    assert!(policy_store::relocate(&vault, &mount).is_err());
    assert!(!mount.exists());
    assert!(!other.lore_dir().join("policy-history.db").exists());
    assert_eq!(fs::read(&old_db).unwrap(), old_bytes);
    assert_eq!(
        recall::recall(&vault, "", device.path(), 10).unwrap().notes[0]
            .note
            .id
            .as_str(),
        P1
    );

    fs::rename(&offline, &mount).unwrap();
    assert_eq!(policy_log::events(&vault).unwrap(), history);
    policy_log::file(&vault, P2, now, |_| Ok(policy_evidence("message-2"))).unwrap();
    policy_log::undo(&vault, Some(P2), "global", false, now).unwrap();
    assert_eq!(fs::read(&old_db).unwrap(), old_bytes);
    let third = device.path().join("new-base");
    fs::create_dir(&third).unwrap();
    let moved_history = policy_log::events(&vault).unwrap();
    let moved = policy_store::relocate(&vault, &third).unwrap();
    assert_eq!(policy_log::events(&vault).unwrap(), moved_history);
    assert_eq!(
        fs::read(moved.join("vault-id")).unwrap(),
        fs::read(target.join("vault-id")).unwrap()
    );
    assert_eq!(fs::read(moved.join(shadow)).unwrap(), sample);
    fs::write(moved.join("vault-id"), "wrong-device").unwrap();
    assert!(policy_log::events(&vault).is_err());
    assert!(policy_log::events(&other).unwrap().is_empty());
}
