//! Prompt-time index access can give way to a writer at every lock boundary.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::time::{Duration, Instant};

use lore_memory::index::{Index, IndexError, INDEX_FILE};
use lore_memory::recall::try_related;
use lore_memory::vault::{Vault, VaultError};
use rusqlite::{Connection, ErrorCode};

fn busy(error: IndexError) {
    assert!(
        matches!(error, IndexError::Sqlite(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy))
    );
}

#[test]
fn prompt_index_yields_to_writers_and_refreshes_hand_edits_after_release() {
    let dir = tempfile::tempdir().unwrap();
    let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
    vault
        .add("---\ntype: pitfall\ntitle: Retry migrations\n---\nRetry migrations once.\n")
        .unwrap();
    let index = vault.index().unwrap();
    let hits = index
        .search_active_related("retry migrations", None, 1)
        .unwrap();
    let path = vault.root().join(&hits[0].path);
    let writer = Connection::open(vault.lore_dir().join(INDEX_FILE)).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let start = Instant::now();
    busy(Index::try_open(&vault.lore_dir()).unwrap_err());
    assert!(start.elapsed() < Duration::from_secs(3));
    writer.execute_batch("ROLLBACK; BEGIN IMMEDIATE").unwrap();

    let index = vault.try_index().unwrap();
    let start = Instant::now();
    busy(
        index
            .note_vectors(None, "uncached", |_| [0.; 64])
            .unwrap_err(),
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(
        try_related(&vault, "retry migrations", dir.path(), 1)
            .unwrap()
            .notes
            .len(),
        1
    );

    let text = fs::read_to_string(&path).unwrap().replace(
        "Retry migrations once.",
        "Vacuum after updating checkpoints.",
    );
    fs::write(&path, text).unwrap();
    let start = Instant::now();
    assert!(
        matches!(vault.try_index(), Err(VaultError::Index(IndexError::Sqlite(error))) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy))
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    writer.execute_batch("ROLLBACK").unwrap();
    let guard = vault.lock().unwrap();
    let start = Instant::now();
    assert!(matches!(vault.try_index(), Err(VaultError::Busy(_))));
    assert!(start.elapsed() < Duration::from_secs(3));
    drop(guard);
    assert_eq!(
        try_related(&vault, "vacuum checkpoints", dir.path(), 1)
            .unwrap()
            .notes[0]
            .path,
        hits[0].path
    );
}
