//! The vault: a git repository of note files, and the only place notes live.
//!
//! Layout: `global/<slug>.md` and `repos/<repo name>-<repo key>/<slug>.md`
//! (`repos/<repo key>/` when a note does not name its repository). A person may
//! move or rename files; the vault finds notes by walking it. `.lore/` holds the
//! write lock and the index, and is gitignored with `_inbox/` and the
//! `.*.md.tmp` files of an interrupted write. Every write takes
//! `.lore/write.lock` (waiting at most [`LOCK_WAIT`]), writes one file, and
//! commits only that file, so two writers queue rather than interleave and the
//! history stays one note per commit.
//!
//! Lore's commits skip the person's git hooks and commit signing and never
//! prompt, so a hook or a pinentry can never hold the lock forever.

use std::cell::OnceCell;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use thiserror::Error;

use crate::anchor::PinError;
use crate::duplicates::{near_duplicates, NearDuplicate};
use crate::enforce::RuleError;
use crate::index::{fingerprint, FileStamp, Hit, Index, IndexError};
use crate::note::{Note, NoteDate, NoteError, NoteId, RelPath};

#[derive(Clone, Copy)]
enum IndexRefresh {
    InPlace,
    Snapshot,
}

/// Environment variable that overrides the vault location.
pub const VAULT_ENV: &str = "LORE_VAULT_DIR";
/// The default vault directory name, under the home directory.
pub const DEFAULT_DIR_NAME: &str = "Lore";
/// Lore's private directory inside the vault. Gitignored.
pub const LORE_DIR: &str = ".lore";
const LOCK_FILE: &str = "write.lock";
const IGNORED: [&str; 3] = [".lore/", "_inbox/", ".*.md.tmp"];
/// How long a writer waits for another to release the vault lock before it
/// gives up with [`VaultError::Busy`].
pub const LOCK_WAIT: Duration = Duration::from_secs(5);
/// Settings every git call carries: no hooks, no signing, no prompts, and
/// paths printed as they are, since a slug can hold letters of any script and
/// a quoted path read back from git names no file.
const GIT_SAFE: [&str; 10] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "commit.gpgsign=false",
    "-c",
    "tag.gpgsign=false",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotePath=false",
];

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("the vault location must be an absolute path, got `{0}`")]
    RelativeDir(PathBuf),
    #[error("no home directory to put the default vault in; set {VAULT_ENV}")]
    NoHome,
    #[error("no vault at {0}")]
    Missing(PathBuf),
    #[error(transparent)]
    Note(#[from] NoteError),
    #[error("`{0}` is not a valid note path: {1}")]
    BadPath(String, String),
    #[error("a different note already lives at {0}")]
    Conflict(String),
    #[error("id `{id}` is already used by {existing}")]
    DuplicateId { id: String, existing: String },
    #[error("another Lore process is writing to the vault at {}", .0.display())]
    Busy(PathBuf),
    #[error("no note matches `{0}`")]
    NotFound(String),
    #[error("`{0}` matches more than one note: {1}")]
    Ambiguous(String, String),
    #[error("{0}: {1}")]
    Io(String, #[source] io::Error),
    #[error("`git {0}` failed: {1}")]
    Git(String, String),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Pin(#[from] PinError),
}

fn io_error(what: impl Into<String>) -> impl FnOnce(io::Error) -> VaultError {
    let what = what.into();
    move |error| VaultError::Io(what, error)
}

/// Where the vault is: `flag`, else `$LORE_VAULT_DIR`, else `~/Lore`.
pub fn resolve_dir(flag: Option<&Path>) -> Result<PathBuf, VaultError> {
    let env = std::env::var_os(VAULT_ENV).filter(|v| !v.is_empty());
    let dir = match (flag, env) {
        (Some(flag), _) => flag.to_path_buf(),
        (None, Some(env)) => PathBuf::from(env),
        (None, None) => dirs::home_dir()
            .ok_or(VaultError::NoHome)?
            .join(DEFAULT_DIR_NAME),
    };
    if dir.is_absolute() {
        Ok(dir)
    } else {
        Err(VaultError::RelativeDir(dir))
    }
}

/// What `init` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Init {
    Created,
    AlreadyInitialized,
}

/// What `add` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    /// The note was written and committed.
    Committed,
    /// The same note was already in the vault. Nothing was written.
    Unchanged,
}

/// What `reindex` read.
#[derive(Debug)]
pub struct Reindexed {
    pub indexed: usize,
    /// Markdown files that are not valid notes, with the reason.
    pub skipped: Vec<(String, NoteError)>,
    /// `enforce` rules that did not parse, with their note's path. The note
    /// is still indexed; only the rule blocks nothing.
    pub bad_rules: Vec<(String, RuleError)>,
    /// Ids that more than one file carries. Every such file is still indexed.
    pub duplicates: Vec<DuplicateId>,
    /// Active notes whose titles are near-identical, so a person can retire
    /// one; see [`crate::duplicates`]. Both stay indexed and active.
    pub near_duplicates: Vec<NearDuplicate>,
}

/// One id carried by several note files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateId {
    pub id: NoteId,
    /// The files, sorted.
    pub paths: Vec<String>,
}

/// An exclusive hold on the vault's write lock. Released on drop.
#[derive(Debug)]
pub struct WriteLock {
    _file: File,
}

/// A vault on disk.
#[derive(Debug)]
pub struct Vault {
    root: PathBuf,
    /// Whether git has a `user.name` and a `user.email`.
    identity: OnceCell<(bool, bool)>,
}

impl Vault {
    /// Open an existing vault. Fails with [`VaultError::Missing`] when `root`
    /// is not a git repository.
    pub fn open(root: &Path) -> Result<Self, VaultError> {
        if root.join(".git").exists() {
            Ok(Self::at(root))
        } else {
            Err(VaultError::Missing(root.to_path_buf()))
        }
    }

    /// Create the vault, or finish creating it. Safe to run again.
    pub fn init(root: &Path) -> Result<(Self, Init), VaultError> {
        let vault = Self::at(root);
        fs::create_dir_all(vault.lore_dir()).map_err(io_error("create the vault"))?;
        let _lock = vault.lock()?;
        let fresh_repo = !root.join(".git").exists();
        if fresh_repo {
            vault.git(&["init", "-q"])?;
        }
        let ignore_path = root.join(".gitignore");
        let mut ignore = match fs::read_to_string(&ignore_path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(io_error("read .gitignore")(e)),
        };
        let missing: Vec<&str> = IGNORED
            .into_iter()
            .filter(|entry| !ignore.lines().any(|line| line.trim() == *entry))
            .collect();
        if missing.is_empty() && !fresh_repo {
            return Ok((vault, Init::AlreadyInitialized));
        }
        if !ignore.is_empty() && !ignore.ends_with('\n') {
            ignore.push('\n');
        }
        for entry in missing {
            ignore.push_str(entry);
            ignore.push('\n');
        }
        write_atomically(&ignore_path, &ignore)?;
        vault.git(&["add", "--", ".gitignore"])?;
        vault.git(&["commit", "-q", "-m", "mem: init vault", "--", ".gitignore"])?;
        Ok((vault, Init::Created))
    }

    fn at(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            identity: OnceCell::new(),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<vault>/.lore`, where the lock and the index live.
    #[must_use]
    pub fn lore_dir(&self) -> PathBuf {
        self.root.join(LORE_DIR)
    }

    /// Hold the vault's write lock, waiting at most [`LOCK_WAIT`] for another
    /// writer to release it.
    pub fn lock(&self) -> Result<WriteLock, VaultError> {
        self.lock_with_timeout(LOCK_WAIT)
    }

    fn lock_with_timeout(&self, timeout: Duration) -> Result<WriteLock, VaultError> {
        fs::create_dir_all(self.lore_dir()).map_err(io_error("create .lore"))?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.lore_dir().join(LOCK_FILE))
            .map_err(io_error("open the write lock"))?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(WriteLock { _file: file }),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => return Err(VaultError::Busy(self.root.clone())),
                Err(TryLockError::Error(e)) => return Err(io_error("take the write lock")(e)),
            }
        }
    }

    /// Add a note from its file text. `id`, `created`, `status`, and `scope`
    /// may be left out; a new note also gets its title as an Obsidian alias.
    /// Adding the same text twice writes and commits once.
    ///
    /// Nothing is written unless the whole note is valid and its id is not
    /// already used by another file.
    pub fn add(&self, text: &str) -> Result<(Note, Added), VaultError> {
        self.add_with(text, |_| Ok(()))
    }

    /// [`Vault::add`], with `prepare` run on the parsed note before it is
    /// compared with the vault and written. A `prepare` error writes nothing.
    pub fn add_with(
        &self,
        text: &str,
        prepare: impl FnOnce(&mut Note) -> Result<(), VaultError>,
    ) -> Result<(Note, Added), VaultError> {
        let draft = Note::parse_draft(text, NoteId::generate(), NoteDate::today())?;
        let mut note = draft.note;
        prepare(&mut note)?;
        let rel = note.rel_path();
        let path = self.root.join(&rel);
        let _lock = self.lock()?;
        let index = self.refresh_locked()?;

        let existing = match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(format!("read {rel}"))(e)),
        };
        if let Some(existing) = existing {
            let current = Note::parse(&existing).map_err(|_| VaultError::Conflict(rel.clone()))?;
            if draft.id_filled {
                note.id = current.id;
            }
            if draft.created_filled {
                note.created = current.created;
            }
            if note.render() != existing {
                return Err(VaultError::Conflict(rel));
            }
            check_id_free(&index, &note.id, &rel)?;
            if self.is_committed(&rel)? {
                return Ok((note, Added::Unchanged));
            }
        } else {
            check_id_free(&index, &note.id, &rel)?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(io_error(format!("create {rel}")))?;
            }
            write_atomically(&path, &note.render())?;
        }
        drop(index);
        self.commit(&rel, &format!("mem: add {}", note.slug()))?;
        Ok((note, Added::Committed))
    }

    /// Write `note` over the note file at `rel` and commit it. The file must
    /// exist and hold the same id; it stays where it is, even when a person
    /// renamed or moved it. Writing what the file already holds is
    /// [`Added::Unchanged`].
    pub fn write(&self, rel: &str, note: &Note) -> Result<Added, VaultError> {
        let rel = RelPath::parse(rel)
            .ok()
            .filter(|r| r.as_str().ends_with(".md"))
            .ok_or_else(|| VaultError::BadPath(rel.into(), "expected a `.md` file".into()))?;
        let rel = rel.as_str();
        let path = self.root.join(rel);
        let _lock = self.lock()?;
        let existing = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(VaultError::NotFound(rel.into()))
            }
            Err(e) => return Err(io_error(format!("read {rel}"))(e)),
        };
        let current = Note::parse(&existing).map_err(|_| VaultError::Conflict(rel.into()))?;
        if current.id != note.id {
            return Err(VaultError::Conflict(rel.into()));
        }
        let index = self.refresh_locked()?;
        check_id_free(&index, &note.id, rel)?;
        drop(index);
        let text = note.render();
        if text == existing {
            if self.is_committed(rel)? {
                return Ok(Added::Unchanged);
            }
        } else {
            write_atomically(&path, &text)?;
        }
        let stem = rel.rsplit('/').next().unwrap_or(rel);
        let stem = stem.strip_suffix(".md").unwrap_or(stem);
        self.commit(rel, &format!("mem: update {stem}"))?;
        Ok(Added::Committed)
    }

    /// Stage and commit one file, then bring the index up to date.
    fn commit(&self, rel: &str, message: &str) -> Result<(), VaultError> {
        self.git(&["add", "--", rel])?;
        self.git(&["commit", "-q", "-m", message, "--", rel])?;
        self.refresh_locked()?;
        Ok(())
    }

    /// Rebuild the index from the vault files alone.
    pub fn reindex(&self) -> Result<Reindexed, VaultError> {
        let _lock = self.lock()?;
        self.build_locked(self.stamps()?)
    }

    fn build_locked(&self, stamps: Vec<FileStamp>) -> Result<Reindexed, VaultError> {
        let mut notes = Vec::with_capacity(stamps.len());
        let mut skipped = Vec::new();
        for stamp in &stamps {
            match self.parse_indexed(&stamp.path)? {
                Ok(note) => notes.push((stamp.path.as_str(), note)),
                Err(error) => skipped.push((stamp.path.clone(), error)),
            }
        }
        let mut by_id: std::collections::HashMap<&NoteId, Vec<&str>> =
            std::collections::HashMap::with_capacity(notes.len());
        for (rel, note) in &notes {
            by_id.entry(&note.id).or_default().push(*rel);
        }
        let mut duplicates: Vec<DuplicateId> = by_id
            .into_iter()
            .filter(|(_, paths)| paths.len() > 1)
            .map(|(id, paths)| DuplicateId {
                id: id.clone(),
                paths: paths.into_iter().map(str::to_string).collect(),
            })
            .collect();
        duplicates.sort_by(|a, b| a.id.cmp(&b.id));
        let bad_rules = notes
            .iter()
            .flat_map(|(rel, note)| {
                note.enforce_errors
                    .iter()
                    .map(|error| ((*rel).to_string(), error.clone()))
            })
            .collect();
        let indexed = Index::build(
            &self.lore_dir(),
            notes.iter().map(|(rel, note)| (*rel, note)),
            &stamps,
        )?;
        let near_duplicates = near_duplicates(notes.iter().map(|(rel, note)| (*rel, note)));
        Ok(Reindexed {
            indexed,
            skipped,
            bad_rules,
            duplicates,
            near_duplicates,
        })
    }

    /// The index, brought up to date with the vault files first.
    ///
    /// The common case costs one directory walk with a stat per file and one
    /// read of the stored fingerprint. When a person edited, renamed, added, or
    /// deleted a file, only those files are read again, under the write lock.
    pub fn index(&self) -> Result<Index, VaultError> {
        self.index_with_timeout(LOCK_WAIT, IndexRefresh::InPlace)
    }

    /// Bring the index up to date without waiting on another vault or SQLite writer.
    pub fn try_index(&self) -> Result<Index, VaultError> {
        self.index_with_timeout(Duration::ZERO, IndexRefresh::InPlace)
    }

    /// Refresh the prompt index from a detached worker while readers keep
    /// access to the last published snapshot.
    pub fn refresh_prompt_index(&self) -> Result<(), VaultError> {
        self.index_with_timeout(LOCK_WAIT, IndexRefresh::Snapshot)?;
        Ok(())
    }

    /// The existing index for the prompt hook. Refresh belongs to its detached worker.
    pub(crate) fn cached_index(&self) -> Result<Index, VaultError> {
        let dir = self.lore_dir();
        Index::try_open(&dir)?
            .ok_or_else(|| VaultError::Missing(dir.join(crate::index::INDEX_FILE)))
    }

    pub(crate) fn indexed_file_is_current(
        &self,
        index: &Index,
        rel: &str,
    ) -> Result<bool, VaultError> {
        let metadata = match fs::symlink_metadata(self.root.join(rel)) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(io_error(format!("stat {rel}"))(error)),
        };
        Ok(index.file_stamp(rel)? == Some((metadata.len(), modified_ns(&metadata))))
    }

    fn index_with_timeout(
        &self,
        timeout: Duration,
        refresh: IndexRefresh,
    ) -> Result<Index, VaultError> {
        let stamps = self.stamps()?;
        if let Some(index) = Index::open_with_timeout(&self.lore_dir(), timeout)? {
            if index.fingerprint()?.as_deref() == Some(fingerprint(&stamps).as_str()) {
                return Ok(index);
            }
        }
        let _lock = self.lock_with_timeout(timeout)?;
        self.refresh_locked_with_timeout(timeout, refresh)
    }

    /// [`Vault::index`] for a caller that holds the write lock.
    pub(crate) fn refresh_locked(&self) -> Result<Index, VaultError> {
        self.refresh_locked_with_timeout(LOCK_WAIT, IndexRefresh::InPlace)
    }

    fn refresh_locked_with_timeout(
        &self,
        timeout: Duration,
        refresh: IndexRefresh,
    ) -> Result<Index, VaultError> {
        let stamps = self.stamps()?;
        let print = fingerprint(&stamps);
        let lore_dir = self.lore_dir();
        let open_published_index = || {
            Index::open_with_timeout(&lore_dir, timeout)?
                .ok_or_else(|| VaultError::Missing(lore_dir.join(crate::index::INDEX_FILE)))
        };
        let mut index = match Index::open_with_timeout(&lore_dir, timeout)? {
            Some(index) => index,
            None => {
                self.build_locked(stamps)?;
                return open_published_index();
            }
        };
        if index.fingerprint()?.as_deref() == Some(print.as_str()) {
            return Ok(index);
        }
        let mut stored = index.stamps()?;
        let mut changed = Vec::new();
        for stamp in stamps {
            let same = stored
                .remove(&stamp.path)
                .is_some_and(|old| old == (stamp.size, stamp.mtime_ns));
            if !same {
                let note = self.parse_indexed(&stamp.path)?.ok();
                changed.push((stamp, note));
            }
        }
        let removed: Vec<String> = stored.into_keys().collect();
        match refresh {
            IndexRefresh::InPlace => {
                index.refresh(&changed, &removed, &print)?;
                Ok(index)
            }
            IndexRefresh::Snapshot => {
                index.refresh_snapshot(&lore_dir, &changed, &removed, &print)?;
                open_published_index()
            }
        }
    }

    /// Read and parse one vault file. The outer error is a failed read.
    fn parse_file(&self, rel: &str) -> Result<Result<Note, NoteError>, VaultError> {
        let text =
            fs::read_to_string(self.root.join(rel)).map_err(io_error(format!("read {rel}")))?;
        Ok(Note::parse(&text))
    }

    /// [`Vault::parse_file`] for the index. A file that is not UTF-8 is not a
    /// note, so it is skipped like any other unparseable file and one bad file
    /// does not fail a rebuild or a refresh. Other read errors still fail.
    fn parse_indexed(&self, rel: &str) -> Result<Result<Note, NoteError>, VaultError> {
        match self.parse_file(rel) {
            Err(VaultError::Io(_, error)) if error.kind() == io::ErrorKind::InvalidData => {
                Ok(Err(NoteError::NotANote("the file is not valid UTF-8")))
            }
            other => other,
        }
    }

    /// A stamp for every `.md` file in the vault outside `.lore`, `.git`,
    /// other dot directories, and `_inbox`, sorted by path.
    pub(crate) fn stamps(&self) -> Result<Vec<FileStamp>, VaultError> {
        let mut stamps = Vec::new();
        collect_markdown(&self.root, &self.root, &mut stamps)?;
        stamps.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(stamps)
    }

    /// Every note file in the vault that parses, by path, read straight from
    /// the files. Writes nothing, not even the index, so a read-only report
    /// can use it; files that are not notes are left out.
    pub fn notes(&self) -> Result<Vec<(String, Note)>, VaultError> {
        let mut notes = Vec::new();
        for stamp in self.stamps()? {
            if let Ok(note) = self.parse_indexed(&stamp.path)? {
                notes.push((stamp.path, note));
            }
        }
        Ok(notes)
    }

    /// Notes matching every word of `query`, best first.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>, VaultError> {
        Ok(self.index()?.search(query, limit)?)
    }

    /// The vault-relative path of the note named by `key`: a path, an id, or a
    /// slug that only one note has.
    pub fn find(&self, key: &str) -> Result<String, VaultError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(VaultError::NotFound(key.into()));
        }

        let stripped_key: std::borrow::Cow<'_, str> = if Path::new(trimmed).is_absolute() {
            if let Ok(rel) = Path::new(trimmed).strip_prefix(&self.root) {
                rel.to_str().map(Into::into)
            } else if let (Ok(canon_root), Ok(canon_path)) = (
                fs::canonicalize(&self.root),
                fs::canonicalize(trimmed).or_else(|e| {
                    if trimmed.ends_with(".md") {
                        Err(e)
                    } else {
                        fs::canonicalize(format!("{trimmed}.md"))
                    }
                }),
            ) {
                canon_path
                    .strip_prefix(&canon_root)
                    .ok()
                    .and_then(|p| p.to_str().map(|s| s.to_string().into()))
            } else {
                None
            }
            .ok_or_else(|| {
                VaultError::BadPath(
                    key.into(),
                    format!("absolute paths outside the vault are not allowed, got `{key}`"),
                )
            })?
        } else {
            trimmed.into()
        };

        let normalized = stripped_key.replace('\\', "/");
        let segments: Vec<&str> = normalized
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();

        if segments.is_empty() {
            return Err(VaultError::NotFound(key.into()));
        }
        if segments.contains(&"..") {
            return Err(VaultError::BadPath(
                key.into(),
                format!("`..` is not allowed, got `{key}`"),
            ));
        }

        if segments.len() > 1 {
            let path = segments.join("/");
            let rel = RelPath::parse(&path)
                .map_err(|e| VaultError::BadPath(key.into(), e.to_string()))?;
            if self.root.join(rel.as_str()).is_file() {
                return Ok(rel.as_str().to_string());
            }
            let with_md = format!("{}.md", rel.as_str());
            if self.root.join(&with_md).is_file() {
                return Ok(with_md);
            }
            return Err(VaultError::NotFound(key.into()));
        }

        let single = segments[0];
        let slug = single.strip_suffix(".md").unwrap_or(single);
        let mut paths = self.index()?.lookup(slug)?;
        if paths.is_empty() && slug != single {
            paths = self.index()?.lookup(single)?;
        }
        if paths.is_empty() {
            if let Ok(rel) = RelPath::parse(single) {
                if self.root.join(rel.as_str()).is_file() {
                    return Ok(rel.as_str().to_string());
                }
                let with_md = format!("{}.md", rel.as_str());
                if self.root.join(&with_md).is_file() {
                    return Ok(with_md);
                }
            }
        }
        match paths.len() {
            0 => Err(VaultError::NotFound(key.into())),
            1 => Ok(paths.remove(0)),
            _ => Err(VaultError::Ambiguous(key.into(), paths.join(", "))),
        }
    }

    /// Read a note file by its vault-relative path.
    pub fn read(&self, rel: &str) -> Result<String, VaultError> {
        let rel =
            RelPath::parse(rel).map_err(|e| VaultError::BadPath(rel.into(), e.to_string()))?;
        fs::read_to_string(self.root.join(rel.as_str()))
            .map_err(io_error(format!("read {}", rel.as_str())))
    }

    pub(crate) fn is_committed(&self, rel: &str) -> Result<bool, VaultError> {
        let status = self.git(&["status", "--porcelain", "--", rel])?;
        Ok(status.trim().is_empty())
    }

    pub(crate) fn git(&self, args: &[&str]) -> Result<String, VaultError> {
        self.git_with_index(None, args)
    }

    pub(crate) fn git_with_index(
        &self,
        index: Option<&Path>,
        args: &[&str],
    ) -> Result<String, VaultError> {
        let mut command = Command::new("git");
        // `lorectl` can run inside a git hook, where GIT_DIR and GIT_INDEX_FILE
        // name the repo being committed to and would win over `-C`.
        for name in crate::repo::REDIRECTING_ENV {
            command.env_remove(name);
        }
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        command.arg("-C").arg(&self.root).args(GIT_SAFE);
        let (has_name, has_email) = self.identity();
        if !has_name {
            command.args(["-c", "user.name=Lore"]);
        }
        if !has_email {
            command.args(["-c", "user.email=lore@localhost"]);
        }
        let output = command
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            // A note path is a file name, never a glob: `global/[ab].md`
            // must not match `global/a.md`.
            .env("GIT_LITERAL_PATHSPECS", "1")
            .stdin(Stdio::null())
            .output()
            .map_err(io_error("run git"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(VaultError::Git(
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ))
        }
    }

    /// Whether git has a `user.name` and a `user.email`. A person's own
    /// identity is used when set; a fallback is passed only for what is missing.
    fn identity(&self) -> (bool, bool) {
        *self.identity.get_or_init(|| {
            let mut command = Command::new("git");
            for name in crate::repo::REDIRECTING_ENV {
                command.env_remove(name);
            }
            let output = command
                .arg("-C")
                .arg(&self.root)
                .args(["config", "--get-regexp", r"^user\.(name|email)$"])
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .output();
            let text = output
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let has = |key: &str| {
                text.lines().any(|line| {
                    line.split_once(' ')
                        .is_some_and(|(k, v)| k == key && !v.trim().is_empty())
                })
            };
            (has("user.name"), has("user.email"))
        })
    }
}

/// Refuse `id` when a file other than `rel` already carries it.
pub(crate) fn check_id_free(index: &Index, id: &NoteId, rel: &str) -> Result<(), VaultError> {
    match index
        .paths_with_id(id.as_str())?
        .into_iter()
        .find(|p| p != rel)
    {
        Some(existing) => Err(VaultError::DuplicateId {
            id: id.as_str().to_string(),
            existing,
        }),
        None => Ok(()),
    }
}

fn modified_ns(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| {
            i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
        })
}

fn collect_markdown(dir: &Path, root: &Path, out: &mut Vec<FileStamp>) -> Result<(), VaultError> {
    let entries = fs::read_dir(dir).map_err(io_error(format!("list {}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(io_error(format!("list {}", dir.display())))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || (dir == root && name == "_inbox") {
            continue;
        }
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(io_error(format!("stat {}", path.display())))?;
        if kind.is_dir() {
            collect_markdown(&path, root, out)?;
        } else if kind.is_file() && name.ends_with(".md") {
            if let Ok(rel) = path.strip_prefix(root) {
                let meta = entry
                    .metadata()
                    .map_err(io_error(format!("stat {}", path.display())))?;
                out.push(FileStamp {
                    path: rel.to_string_lossy().replace('\\', "/"),
                    size: meta.len(),
                    mtime_ns: modified_ns(&meta),
                });
            }
        }
    }
    Ok(())
}

/// Write through a dot-prefixed temporary file and a rename, so a reader never
/// sees half a note.
pub(crate) fn write_atomically(path: &Path, text: &str) -> Result<(), VaultError> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.tmp"));
    let what = || format!("write {}", temp.display());
    // A stale temp file may be a symlink, for example one a pulled commit
    // checked out. Remove it and create a new file, never following a link.
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(what())(e)),
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(io_error(what()))?;
    fs::rename(&temp, path).map_err(io_error(format!("write {}", path.display())))
}
