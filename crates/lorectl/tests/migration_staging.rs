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

#[test]
fn rollback_restores_the_entire_original_and_preserves_later_v2_edits() {
    let root = tempfile::tempdir().unwrap();
    let vault = root.path().join("Lore");
    Vault::init(&vault).unwrap();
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

    assert_eq!(staging::rollback(&vault).unwrap(), alternate);
    assert_eq!(tree(&vault), original);
    assert_eq!(tree(&alternate), later);
    assert!(staging::publish(&vault, |_| panic!("saved v2 overwritten")).is_err());
    assert_eq!(staging::rollback(&vault).unwrap(), alternate);
    assert_eq!(tree(&alternate), later);
    assert_eq!(tree(&vault), original);
}
