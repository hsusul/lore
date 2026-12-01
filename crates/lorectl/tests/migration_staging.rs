#![allow(clippy::unwrap_used)]

#[path = "../src/migration/staging.rs"]
mod staging;

use lore_memory::vault::Vault;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                collect(root, &path, files);
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().into(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    files
}

fn init_snapshot_vault(vault: &Path) {
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(vault)
        .status()
        .unwrap();
    assert!(status.success());

    // Vault commits during init. Disable its detached Git maintenance before
    // that commit so the fixture can compare the full tree, including .git.
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(vault)
        .args(["config", "--local", "maintenance.auto", "false"])
        .status()
        .unwrap();
    assert!(status.success());
    Vault::init(vault).unwrap();
}

#[test]
fn rollback_restores_the_entire_original_and_preserves_later_v2_edits() {
    let root = tempfile::tempdir().unwrap();
    let vault = root.path().join("Lore");
    init_snapshot_vault(&vault);
    fs::write(vault.join(".lore/seen.json"), b"v1 ignored state").unwrap();
    fs::write(vault.join("untracked.md"), b"v1 hand edit").unwrap();
    let original = tree(&vault);
    let alternate = root.path().join("Lore.lore-migration/alternate");

    let failed = staging::publish(&vault, |stage| {
        fs::write(stage.join("untracked.md"), "partial build")?;
        Err("builder failed".into())
    });
    assert_eq!(failed.unwrap_err().to_string(), "builder failed");
    assert_eq!(tree(&vault), original);
    assert!(!alternate.exists());

    staging::publish(&vault, |stage| {
        assert_eq!(tree(stage), original);
        assert!(staging::publish(&vault, |_| panic!("parallel migration started")).is_err());
        fs::write(stage.join("untracked.md"), b"migrated")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(tree(&alternate), original);
    staging::publish(&vault, |_| panic!("migration ran twice")).unwrap();
    fs::write(vault.join("untracked.md"), b"v2 hand edit").unwrap();
    fs::write(vault.join(".lore/seen.json"), b"later v2 state").unwrap();
    let (v2, _) = Vault::init(&vault).unwrap();
    v2.add("---\ntype: fact\ntitle: Later v2 note\nscope: global\n---\nAfter migration.\n")
        .unwrap();
    let later = tree(&vault);

    // Resume after the intent was recorded but before the directory exchange.
    fs::write(
        alternate.with_file_name("rollback"),
        b"Lore v1 rollback requested\n",
    )
    .unwrap();
    assert_eq!(staging::rollback(&vault).unwrap(), alternate);
    assert_eq!(tree(&vault), original);
    assert_eq!(tree(&alternate), later);
    assert!(staging::publish(&vault, |_| panic!("saved v2 overwritten")).is_err());
    assert_eq!(staging::rollback(&vault).unwrap(), alternate);
    assert_eq!(tree(&alternate), later);
    assert_eq!(tree(&vault), original);
}

#[cfg(unix)]
#[test]
fn rollback_refuses_foreign_intent_and_linked_alternates() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let vault = root.path().join("Lore");
    init_snapshot_vault(&vault);
    let original = tree(&vault);
    staging::publish(&vault, |_| Ok(())).unwrap();
    let published = tree(&vault);
    let slot = root.path().join("Lore.lore-migration");
    let alternate = slot.join("alternate");
    let requested = slot.join("rollback");
    let outside = root.path().join("outside");
    fs::write(&outside, b"outside data").unwrap();
    for linked in [false, true] {
        if linked {
            symlink(&outside, &requested).unwrap();
        } else {
            fs::write(&requested, b"keep this").unwrap();
        }
        assert!(staging::rollback(&vault).is_err());
        assert_eq!(tree(&vault), published);
        assert_eq!(tree(&alternate), original);
        assert_eq!(fs::read(&outside).unwrap(), b"outside data");
        if !linked {
            assert_eq!(fs::read(&requested).unwrap(), b"keep this");
        }
        fs::remove_file(&requested).unwrap();
    }

    let displaced = root.path().join("original");
    fs::rename(&alternate, &displaced).unwrap();
    symlink(&displaced, &alternate).unwrap();
    assert!(staging::publish(&vault, |_| panic!("rebuilt")).is_err());
    assert!(staging::rollback(&vault).is_err());
    assert_eq!(tree(&vault), published);
    assert_eq!(tree(&displaced), original);
    assert!(!requested.exists());
    fs::remove_file(&alternate).unwrap();
    fs::rename(&displaced, &alternate).unwrap();
    assert_eq!(staging::rollback(&vault).unwrap(), alternate);
    assert_eq!(staging::rollback(&vault).unwrap(), alternate);
    assert_eq!(tree(&vault), original);
    assert_eq!(tree(&alternate), published);
}

#[test]
fn linked_git_worktree_cannot_be_staged() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repository");
    Vault::init(&repository).unwrap();
    let linked = root.path().join("linked");
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&repository)
        .args(["worktree", "add", "--detach"])
        .arg(&linked)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(linked.join(".git").is_file());
    let git = tree(&repository.join(".git"));
    let files = tree(&linked);
    assert!(staging::publish(&linked, |_| panic!("staged external Git metadata")).is_err());
    assert!(staging::publish(&repository, |_| panic!("staged shared Git metadata")).is_err());
    assert_eq!(tree(&linked), files);
    assert_eq!(tree(&repository.join(".git")), git);
}
