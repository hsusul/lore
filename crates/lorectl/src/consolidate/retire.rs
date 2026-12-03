pub(super) use crate::learn::apply::consolidate as change;
use lore_memory::anchor::{Freshness, WorkTree};
use lore_memory::note::{Anchor, RepoKey, Scope, Status};
use lore_memory::repo::RepoContext;
use lore_memory::vault::Vault;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_NAMESPACE")
        .arg("--literal-pathspecs")
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

// A missing working file also covers sparse checkouts, uncommitted removals,
// inaccessible paths and missing history. Require a committed, non-rename deletion.
fn deleted_at(root: &Path, tree: &WorkTree, anchor: &Anchor) -> Option<i64> {
    if tree.locate(anchor).freshness != Freshness::Gone {
        return None;
    }
    let base = anchor.commit.as_ref()?.as_str();
    git(root, &["merge-base", "--is-ancestor", base, "HEAD"])?;
    let path = anchor.path.as_str();
    let changes = git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--find-renames",
            "-l0",
            "--name-status",
            "-z",
            "--diff-filter=D",
            base,
            "HEAD",
        ],
    )?;
    if !changes
        .split(|&b| b == 0)
        .collect::<Vec<_>>()
        .chunks_exact(2)
        .any(|pair| pair[0] == b"D" && pair[1] == path.as_bytes())
    {
        return None;
    }
    let deleted = git(
        root,
        &[
            "log",
            "-1",
            "--format=%ct",
            "--diff-filter=D",
            "HEAD",
            "--",
            path,
        ],
    )?;
    std::str::from_utf8(&deleted).ok()?.trim().parse().ok()
}

pub(super) fn run_due(vault: &Vault) -> Result<(), String> {
    let cwd = match std::env::var_os("LORE_CONSOLIDATE_CWD") {
        Some(path) if path.is_empty() => return Ok(()),
        Some(path) => std::path::PathBuf::from(path),
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    let RepoContext::Repo { root, key, .. } = RepoContext::discover(&cwd) else {
        return Ok(());
    };
    let dir = vault.lore_dir().join("consolidation").join(key.as_str());
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    super::scheduled(
        &dir,
        || time::OffsetDateTime::now_utc().unix_timestamp(),
        0,
        |_| run(vault, &root, key),
    )
}

const NO_USE_AFTER_DELETION: &str =
    "SELECT EXISTS(SELECT 1 FROM coverage WHERE since <= ?2 AND through >= ?2)
             AND NOT EXISTS(SELECT 1 FROM note_use WHERE id = ?1 AND last_seen >= ?2)
             AND NOT EXISTS(SELECT 1 FROM possible_match WHERE id = ?1 AND through >= ?2)";

fn run(vault: &Vault, root: &Path, key: RepoKey) -> Result<(), String> {
    {
        let lock = vault.lock().map_err(|e| e.to_string())?;
        crate::learn::apply::finish_pending(vault, &lock)?;
    }
    let tree = WorkTree::new(root);
    // A synced vault may have positive use on a machine this collector cannot see.
    let local = git(
        vault.root(),
        &["config", "--local", "--name-only", "--list", "-z"],
    );
    if !local.is_some_and(|keys| {
        !keys
            .split(|&c| c == 0)
            .any(|k| k.eq_ignore_ascii_case(b"lore.syncRemote"))
    }) || !git(vault.root(), &["remote"]).is_some_and(|remotes| remotes.is_empty())
    {
        return Ok(());
    }
    let now = SystemTime::now();
    if lore_memory::usage::collect(vault, now).is_err() {
        return Ok(());
    }
    let db = Connection::open_with_flags(
        vault.lore_dir().join("usage.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| e.to_string())?;
    let scope = Scope::Repo(key);
    for (path, note) in vault.notes().map_err(|e| e.to_string())? {
        if note.status != Status::Active
            || note.scope != scope
            || note.anchors.is_empty()
            || !note.enforce.is_empty()
            || !note.enforce_errors.is_empty()
            || !note.contested_scopes.is_empty()
        {
            continue;
        }
        let raw = vault.read(&path).map_err(|e| e.to_string())?;
        if lore_memory::note::Note::parse(&raw).ok().as_ref() != Some(&note) {
            continue;
        }
        let Some(dates) = note
            .anchors
            .iter()
            .map(|a| deleted_at(root, &tree, a))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let Some(latest) = dates.into_iter().max() else {
            continue;
        };
        let safe: bool = db
            .query_row(
                NO_USE_AFTER_DELETION,
                rusqlite::params![note.id.as_str(), latest],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if safe {
            let mut retired = note;
            retired.status = Status::Retired;
            change(
                vault,
                &path,
                &raw,
                &retired,
                "retire",
                "All anchors were deleted from tracked history",
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use lore_memory::note::RelPath;
    use std::fs;

    #[test]
    fn a_possible_repeat_after_deletion_vetoes_retirement() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE coverage(since INTEGER, through INTEGER);
            CREATE TABLE note_use(id TEXT, last_seen INTEGER);
            CREATE TABLE possible_match(id TEXT, through INTEGER);
            INSERT INTO coverage VALUES(0, 1000);
            INSERT INTO note_use VALUES('a', 100);
            INSERT INTO possible_match VALUES('a', 160);",
        )
        .unwrap();
        let eligible = |at| {
            db.query_row(NO_USE_AFTER_DELETION, rusqlite::params!["a", at], |r| {
                r.get::<_, bool>(0)
            })
            .unwrap()
        };
        assert!(!eligible(160));
        assert!(eligible(161));
    }

    #[test]
    fn only_a_committed_deletion_in_pinned_history_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let run = |args: &[&str]| git(repo, args).expect("fixture Git");
        run(&["init", "-q"]);
        run(&["config", "user.name", "Fixture"]);
        run(&["config", "user.email", "fixture@example.invalid"]);
        let path = repo.join("anchor");
        fs::write(&path, "kept receipt\n").unwrap();
        run(&["add", "anchor"]);
        run(&["commit", "-qm", "seed"]);
        let anchor = WorkTree::new(repo)
            .pin(&Anchor {
                path: RelPath::parse("anchor").unwrap(),
                commit: None,
                lines: None,
                hash: None,
            })
            .unwrap();
        fs::rename(&path, repo.join("renamed")).unwrap();
        assert_eq!(deleted_at(repo, &WorkTree::new(repo), &anchor), None);
        run(&["add", "-A"]);
        run(&["commit", "-qm", "move"]);
        assert_eq!(deleted_at(repo, &WorkTree::new(repo), &anchor), None);
        run(&["rm", "renamed"]);
        run(&["commit", "-qm", "remove"]);
        run(&[
            "checkout",
            "-qb",
            "independent",
            anchor.commit.as_ref().unwrap().as_str(),
        ]);
        run(&["rm", "anchor"]);
        run(&["commit", "-qm", "remove original"]);
        assert!(deleted_at(repo, &WorkTree::new(repo), &anchor).is_some());
    }
}
