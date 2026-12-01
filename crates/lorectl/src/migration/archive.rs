//! Read the pinned v1 archive schema from a disposable migration snapshot.
use rusqlite::Connection;
use std::path::Path;
#[path = "archive/codec.rs"]
mod codec;

#[derive(Debug, thiserror::Error)]
pub(super) enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("no archive at that path")]
    ArchiveMissing,
    #[error("not a Lore archive")]
    NotAnArchive,
    #[error(
        "archive schema version {archive} is newer than this build supports \
         (up to {supported}); upgrade Lore to open it"
    )]
    SchemaTooNew { archive: i64, supported: i64 },
    #[error(
        "archive schema version {archive} predates this build (up to {supported}); \
         open it once with an archive-capable Lore release to upgrade it"
    )]
    SchemaNeedsUpgrade { archive: i64, supported: i64 },
    #[error("archive migration ledger is inconsistent: {0}")]
    SchemaInconsistent(&'static str),
}

type Result<T> = std::result::Result<T, StorageError>;

pub(super) fn open_read_only(path: &Path) -> Result<Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // SQLite defers reading the file header until the first statement.
    let conn = match Connection::open_with_flags(path, flags) {
        Ok(conn) => conn,
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::CannotOpen && !path.exists() =>
        {
            return Err(StorageError::ArchiveMissing);
        }
        Err(error) => return Err(error.into()),
    };

    configure_reader(&conn).map_err(reclassify_not_a_database)?;
    check_schema_compatibility(&conn).map_err(reclassify_not_a_database)?;
    Ok(conn)
}

fn reclassify_not_a_database(error: StorageError) -> StorageError {
    match error {
        StorageError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::NotADatabase =>
        {
            StorageError::NotAnArchive
        }
        other => other,
    }
}

fn configure_reader(conn: &Connection) -> Result<()> {
    codec::register(conn)?;
    conn.execute_batch(
        "PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 268435456;",
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(1))?;
    Ok(())
}

// FNV-1a checksums of the v1 migration SQL, in applied version order.
// Pinned from lore-core at dcfb037b16266ff59e6eda00fa1d696588324df5.
const CHECKSUMS: [&str; 21] = [
    "ee0c2a8decbe1e63",
    "4551bd5935776af3",
    "3c9e5f93f26b5583",
    "856c20e83e785e3f",
    "410f8be3a098ed2a",
    "a13b52d375836d5b",
    "3d6e0c6364b5f6ef",
    "c02cce55f74559b1",
    "55659e44ab4d0b01",
    "4aa4229a97df454b",
    "ae1d6de9861dbcf6",
    "fda883bbd6481738",
    "59727b33a519bfe4",
    "b0cfc30d43704641",
    "9f08a487297d6cf3",
    "0984ebb437f115df",
    "ee5fb2143341cf10",
    "d9287f3e29335534",
    "580fd935b93555bc",
    "16e5073a932c1969",
    "c30351c863ab2ce1",
];
const COUNT: i64 = CHECKSUMS.len() as i64;

fn check_schema_compatibility(conn: &Connection) -> Result<()> {
    let ledger_exists = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
        [],
        |row| row.get::<_, i64>(0),
    )? > 0;
    if !ledger_exists || !ledger_shape_matches(conn)? {
        return Err(StorageError::NotAnArchive);
    }

    let mut stmt =
        conn.prepare("SELECT version, checksum FROM schema_migrations ORDER BY version ASC")?;
    let recorded = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if recorded.is_empty() {
        return Err(StorageError::NotAnArchive);
    }

    for (index, (version, _)) in recorded.iter().enumerate() {
        if *version != (index + 1) as i64 {
            return Err(StorageError::SchemaInconsistent(
                "recorded versions are not contiguous from 1",
            ));
        }
    }

    let archive = recorded.len() as i64;
    if archive > COUNT {
        return Err(StorageError::SchemaTooNew {
            archive,
            supported: COUNT,
        });
    }

    // Contiguity and the upper bound above align the ledger with this prefix.
    for ((_, checksum), expected) in recorded.iter().zip(CHECKSUMS) {
        if checksum != expected {
            return Err(StorageError::SchemaInconsistent(
                "an applied migration's checksum does not match this build",
            ));
        }
    }

    if archive < COUNT {
        return Err(StorageError::SchemaNeedsUpgrade {
            archive,
            supported: COUNT,
        });
    }

    Ok(())
}

fn ledger_shape_matches(conn: &Connection) -> Result<bool> {
    let mut stmt = conn.prepare("PRAGMA table_info(schema_migrations)")?;
    let columns = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let has = |name: &str, ty: &str| {
        columns
            .iter()
            .any(|(n, t)| n == name && t.eq_ignore_ascii_case(ty))
    };
    Ok(has("version", "INTEGER") && has("checksum", "TEXT"))
}
