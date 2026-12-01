//! A directly usable archive snapshot. Callers hold the archive writer lock.
use std::fs;
use std::io::{self, BufRead};
use std::path::Path;

use rusqlite::{Connection, DatabaseName, OpenFlags};

use crate::backup::{BackupError, Result};
use crate::paths::{ARCHIVE_DB_FILENAME, BLOBS_DIRNAME};

/// Publish a complete database and all referenced blob files in a new directory.
/// The SQLite backup takes committed WAL pages into account. Never overwrite a
/// destination or publish a database whose referenced bytes could not be copied.
pub fn create(conn: &Connection, archive: &Path, destination: &Path) -> Result<()> {
    let parent = destination
        .parent()
        .ok_or(BackupError::Io)?
        .canonicalize()?;
    if !destination.is_absolute() || parent.starts_with(archive.canonicalize()?) {
        return Err(BackupError::Io);
    }
    // Keep the no-replace rename below: another process can claim the
    // destination after this inexpensive check.
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(BackupError::DestinationExists),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let stage = tempfile::Builder::new()
        .prefix(".lore-snapshot-")
        .tempdir_in(&parent)?;
    let database = stage.path().join(ARCHIVE_DB_FILENAME);
    let private = |path: &Path| -> io::Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(path)
    };
    private(&database)?;
    conn.backup(DatabaseName::Main, &database, None)?;
    let copy = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let valid: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if valid != "ok" {
        return Err(BackupError::Broken);
    }
    let source = archive.join(BLOBS_DIRNAME);
    let blobs = stage.path().join(BLOBS_DIRNAME);
    crate::storage::create_private_dir(&blobs)?;
    {
        let mut query =
            copy.prepare("SELECT storage_relpath, byte_len, content_hash, hash_algo FROM blob")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let rel: String = row.get(0)?;
            let size: u64 = row.get(1)?;
            let hash: String = row.get(2)?;
            let algo: String = row.get(3)?;
            if hash.len() < 2
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || rel != format!("{}/{}", &hash[..2], hash)
            {
                return Err(BackupError::Broken);
            }
            let src = source.join(&rel);
            if !src.canonicalize()?.starts_with(source.canonicalize()?) || !src.is_file() {
                return Err(BackupError::Broken);
            }
            crate::storage::create_private_dir(&blobs.join(&hash[..2]))?;
            let dst = blobs.join(&rel);
            let mut writer = private(&dst)?;
            if io::copy(&mut fs::File::open(&src)?, &mut writer)? != size {
                return Err(BackupError::Broken);
            }
            writer.sync_all()?;
            if copied_address(fs::File::open(&dst)?, &algo, size)? != hash {
                return Err(BackupError::Broken);
            }
        }
    }
    drop(copy);
    fs::File::open(&database)?.sync_all()?;
    publish(stage.path(), destination).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            BackupError::DestinationExists
        } else {
            e.into()
        }
    })
}

fn copied_address(file: fs::File, algorithm: &str, size: u64) -> Result<String> {
    let digest = match algorithm {
        "blake3" => blake3::Hasher::new()
            .update_reader(file)?
            .finalize()
            .to_string(),
        "fnv1a" => {
            let mut hasher = crate::hash::Fnv1a64::new();
            let mut reader = io::BufReader::new(file);
            loop {
                let chunk = reader.fill_buf()?;
                if chunk.is_empty() {
                    break;
                }
                hasher.update(chunk);
                let len = chunk.len();
                reader.consume(len);
            }
            hasher.finish_hex()
        }
        _ => return Err(BackupError::Broken),
    };
    Ok(format!("{size:016x}{digest}"))
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
fn publish(stage: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    Ok(renameat_with(
        CWD,
        stage,
        CWD,
        destination,
        RenameFlags::NOREPLACE,
    )?)
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
)))]
fn publish(stage: &Path, destination: &Path) -> io::Result<()> {
    // Reserve the name without replacement. Publish the database last so a
    // partial copy cannot be mistaken for an archive.
    fs::create_dir(destination)?;
    fs::rename(stage.join(BLOBS_DIRNAME), destination.join(BLOBS_DIRNAME))?;
    fs::rename(
        stage.join(ARCHIVE_DB_FILENAME),
        destination.join(ARCHIVE_DB_FILENAME),
    )
}
