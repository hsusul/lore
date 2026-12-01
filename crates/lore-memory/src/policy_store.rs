//! Optional removable storage for one vault's policy journal and shadow sample.
//! The local pointer is published only after both copies have been verified.
use crate::{
    note::NoteId,
    vault::{Vault, VaultError},
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const POINTER: &str = "policy-store.json";
const MARKER: &str = "vault-id";
pub(crate) const DATABASE: &str = "policy-history.db";
pub(crate) const SHADOW: &str = "own-words-shadow-v1.json";
pub(crate) const SCHEMA: &str = "PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS event(seq INTEGER PRIMARY KEY, unique_key TEXT UNIQUE, body TEXT NOT NULL);";

fn error(e: impl std::fmt::Display) -> VaultError {
    VaultError::Io("policy store".into(), io::Error::other(e.to_string()))
}

fn pointer(vault: &Vault) -> Result<Option<(PathBuf, String)>, VaultError> {
    let pointer = vault.lore_dir().join(POINTER);
    match fs::symlink_metadata(&pointer) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(error("policy-store pointer must be a regular file")),
        Err(e) => return Err(error(e)),
    }
    let record: Value =
        serde_json::from_slice(&fs::read(pointer).map_err(error)?).map_err(error)?;
    let path = PathBuf::from(record["path"].as_str().unwrap_or_default());
    let id = record["id"].as_str().unwrap_or_default();
    if record["version"] != 1
        || !path.is_absolute()
        || NoteId::parse(id).is_err()
        || fs::read_to_string(path.join(MARKER)).map_err(error)? != id
        || !path.join(DATABASE).is_file()
        || !path.join(SHADOW).is_file()
    {
        return Err(error(
            "configured policy store is unavailable or has the wrong identity",
        ));
    }
    Ok(Some((path, id.to_owned())))
}

/// Returns an error while a configured volume is unavailable.
pub fn configured(vault: &Vault) -> Result<bool, VaultError> {
    Ok(pointer(vault)?.is_some())
}

pub fn dir(vault: &Vault) -> Result<PathBuf, VaultError> {
    Ok(pointer(vault)?.map_or_else(|| vault.lore_dir(), |(path, _)| path))
}

pub(crate) fn database(vault: &Vault, write: bool) -> Result<Option<Connection>, VaultError> {
    let (path, external) =
        pointer(vault)?.map_or_else(|| (vault.lore_dir(), false), |(p, _)| (p, true));
    let path = path.join(DATABASE);
    if !external && !write && !path.try_exists().map_err(error)? {
        return Ok(None);
    }
    let flags = match (write, external) {
        (false, _) => OpenFlags::SQLITE_OPEN_READ_ONLY,
        (true, true) => OpenFlags::SQLITE_OPEN_READ_WRITE,
        (true, false) => OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    };
    Connection::open_with_flags(path, flags)
        .map(Some)
        .map_err(error)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(error)?;
    file.write_all(bytes).map_err(error)?;
    file.sync_all().map_err(error)
}

fn sync_dir(path: &Path) -> Result<(), VaultError> {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(error)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(crate) fn replace(path: &Path, contents: &[u8]) -> Result<(), VaultError> {
    let parent = path
        .parent()
        .ok_or_else(|| error("file has no parent directory"))?;
    let temp = parent.join(format!(".policy-tmp-{}", NoteId::generate().as_str()));
    write_new(&temp, contents)?;
    fs::rename(temp, path).map_err(error)?;
    sync_dir(parent)
}

fn copy_database(source: &Path, target: &Path, allow_empty: bool) -> Result<(), VaultError> {
    let has_source = !allow_empty || source.try_exists().map_err(error)?;
    if has_source {
        let db =
            Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(error)?;
        db.execute(
            "VACUUM INTO ?1",
            [target
                .to_str()
                .ok_or_else(|| error("database path must be UTF-8"))?],
        )
        .map_err(error)?;
    } else {
        Connection::open(target)
            .map_err(error)?
            .execute_batch(SCHEMA)
            .map_err(error)?;
    }
    let copy =
        Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(error)?;
    let check: String = copy
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(error)?;
    if check != "ok" {
        return Err(error(check));
    }
    if has_source {
        copy.execute(
            "ATTACH DATABASE ?1 AS original",
            [source
                .to_str()
                .ok_or_else(|| error("database path must be UTF-8"))?],
        )
        .map_err(error)?;
        for table in ["event", "learned"] {
            let exists: bool = copy.query_row("SELECT EXISTS(SELECT 1 FROM original.sqlite_schema WHERE type='table' AND name=?1)", [table], |r| r.get(0)).map_err(error)?;
            if !exists && table == "learned" {
                continue;
            }
            for (a, b) in [("original", "main"), ("main", "original")] {
                let query = format!(
                    "SELECT EXISTS(SELECT * FROM {a}.{table} EXCEPT SELECT * FROM {b}.{table})"
                );
                if copy
                    .query_row(&query, [], |r| r.get::<_, bool>(0))
                    .map_err(error)?
                {
                    return Err(error("policy database copy differs"));
                }
            }
        }
    }
    drop(copy);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(target, fs::Permissions::from_mode(0o600)).map_err(error)?;
    }
    fs::File::open(target)
        .and_then(|f| f.sync_all())
        .map_err(error)
}

/// Bind the vault to its own private directory under an existing mounted base.
/// Legacy originals remain readable recovery snapshots. Repeating with the
/// same base never creates another store or replays a stale snapshot.
pub fn relocate(vault: &Vault, base: &Path) -> Result<PathBuf, VaultError> {
    let _lock = vault.lock()?;
    if !base.is_absolute() || !base.is_dir() {
        return Err(error(
            "supply an existing absolute directory on the mounted volume",
        ));
    }
    let base = base.canonicalize().map_err(error)?;
    let previous = pointer(vault)?;
    if let Some((path, _)) = &previous {
        if path.parent() == Some(&base) {
            return Ok(path.clone());
        }
    }
    let source = previous
        .as_ref()
        .map_or_else(|| vault.lore_dir(), |(p, _)| p.clone());
    let allow_empty = previous.is_none();
    let id = previous.map_or_else(|| NoteId::generate().as_str().to_owned(), |(_, id)| id);
    // A fresh path allows a retry after power loss before the pointer was published.
    let target = base.join(format!("lore-policy-{}", NoteId::generate().as_str()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&target).map_err(error)?;
    copy_database(&source.join(DATABASE), &target.join(DATABASE), allow_empty)?;
    let shadow = match fs::read(source.join(SHADOW)) {
        Ok(bytes) => bytes,
        Err(e) if allow_empty && e.kind() == io::ErrorKind::NotFound => b"{}".to_vec(),
        Err(e) => return Err(error(e)),
    };
    let _: serde_json::Map<String, Value> = serde_json::from_slice(&shadow).map_err(error)?;
    write_new(&target.join(SHADOW), &shadow)?;
    if fs::read(target.join(SHADOW)).map_err(error)? != shadow {
        return Err(error("shadow sample copy differs"));
    }
    write_new(&target.join(MARKER), id.as_bytes())?;
    sync_dir(&target)?;
    sync_dir(&base)?;
    replace(
        &vault.lore_dir().join(POINTER),
        &serde_json::to_vec(&json!({"version":1,"id":id,"path":target})).map_err(error)?,
    )?;
    Ok(target)
}
