//! Publish a migrated copy of a stationary, standalone v1 vault.
use std::{
    error::Error,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const MARKER: &str = ".lore/migrated-v1";
const FORMAT: &[u8] = b"Lore v1 migration\n";

struct Slot {
    root: PathBuf,
    alternate: PathBuf,
    lock: File,
}

impl Slot {
    fn open(vault: &Path, create: bool) -> Result<Self> {
        if !fs::symlink_metadata(vault)?.is_dir()
            || !fs::symlink_metadata(vault.join(".git"))?.is_dir()
        {
            return Err("migration requires a standalone Git vault directory".into());
        }
        let mut name = vault.file_name().ok_or("missing vault name")?.to_owned();
        name.push(".lore-migration");
        let root = vault.with_file_name(name);
        if create {
            match fs::create_dir(&root) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !fs::symlink_metadata(&root)?.is_dir() {
            return Err("the migration directory is not a directory".into());
        }
        let lock = File::open(&root)?;
        lock.try_lock()?;
        let alternate = root.join("alternate");
        Ok(Self {
            root,
            alternate,
            lock,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

fn migrated(vault: &Path) -> Result<bool> {
    match fs::read(vault.join(MARKER)) {
        Ok(bytes) if bytes == FORMAT => Ok(true),
        Ok(_) => Err("unrecognized migration marker".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_file() {
            fs::copy(from, to)?;
        } else if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            return Err(format!("cannot isolate linked or special file {}", from.display()).into());
        }
    }
    fs::set_permissions(destination, fs::metadata(source)?.permissions())?;
    Ok(())
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    Ok(renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?)
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
)))]
fn exchange(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic vault exchange is unavailable",
    ))
}

/// Run the builder on a complete private copy. Exchange directories only after it succeeds.
pub fn publish(vault: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let slot = Slot::open(vault, true)?;
    if slot.root.join("rollback").try_exists()? {
        return Err("a rollback was requested; the retained v2 vault is preserved".into());
    }
    if migrated(vault)? {
        if !slot.alternate.is_dir() || migrated(&slot.alternate)? {
            return Err("missing original v1 vault".into());
        }
        return Ok(());
    }
    if slot.alternate.try_exists()? {
        if !migrated(&slot.alternate)? {
            return Err("migration destination is already occupied".into());
        }
        // A completed build can be left here if the process stopped before the exchange.
    } else {
        let temp = tempfile::tempdir_in(&slot.root)?;
        let stage = temp.path().join("vault");
        copy_tree(vault, &stage)?;
        build(&stage)?;
        fs::write(stage.join(MARKER), FORMAT)?;
        fs::rename(stage, &slot.alternate)?;
    }
    exchange(vault, &slot.alternate)?;
    Ok(())
}

/// Restore the original v1 tree, retaining every subsequent v2 edit in the returned directory.
pub fn rollback(vault: &Path) -> Result<PathBuf> {
    let slot = Slot::open(vault, false)?;
    let requested = slot.root.join("rollback");
    if migrated(vault)? && slot.alternate.is_dir() && !migrated(&slot.alternate)? {
        File::create(&requested)?;
        exchange(vault, &slot.alternate)?;
    } else if !(requested.try_exists()? && migrated(&slot.alternate)? && !migrated(vault)?) {
        return Err("no published migration to roll back".into());
    }
    Ok(slot.alternate.clone())
}
