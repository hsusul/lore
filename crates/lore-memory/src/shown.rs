//! Which notes an agent session has already been shown, so the hooks do not
//! repeat one within a session.
//!
//! One file per session at `<vault>/.lore/shown/<hash>`, where `<hash>` is
//! the BLAKE3 of the agent's session id cut to 32 hex digits, so the id
//! itself is not kept. Each new row holds the time and separate lists of
//! matched and shown note IDs. Legacy rows hold one shown ID each. The files
//! are derived and gitignored with the rest of `.lore/`. Detached collection
//! removes expired files after folding their positive observations.
//!
//! A record that cannot be read is treated as empty for deduplication. An
//! append failure marks a gap in the local usage evidence when possible.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::vault::Vault;

/// The folder under `.lore/` that holds the records.
pub const DIR: &str = "shown";
/// A record untouched this long belongs to a session that is over.
pub const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Stop accumulating repeated observations in unusually long sessions.
const MAX_RECEIPT_BYTES: u64 = 256 * 1024;

/// A repeat can be deferred only inside an interval covered by a durable
/// matched-only row. The collector keeps its upper bound apart from real use.
pub(crate) const REPEAT_WINDOW_SECONDS: u64 = 60;

#[derive(serde::Deserialize, serde::Serialize)]
pub struct DeferredMatch {
    session_hash: String,
    at_ns: u64,
    ids: String,
}

impl DeferredMatch {
    pub fn persist(&self, vault: &Vault) -> io::Result<()> {
        if self.session_hash.len() != 32
            || !self.session_hash.bytes().all(|b| b.is_ascii_hexdigit())
            || self.ids.is_empty()
            || self.ids.contains(['\t', '\r', '\n'])
            || !self
                .ids
                .split(' ')
                .all(|id| crate::note::NoteId::parse(id).is_ok())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        append(
            &vault.lore_dir().join(DIR).join(&self.session_hash),
            &format!("v2\t{}\t{}\t\n", self.at_ns, self.ids),
            Some(MAX_RECEIPT_BYTES),
        )
    }
}

/// The notes one session has been shown.
#[derive(Debug, Default)]
pub struct Shown {
    /// `None` when there is no session to record for.
    path: Option<PathBuf>,
    ids: HashMap<String, Option<SystemTime>>,
    last_match_only: Option<(u64, String)>,
}

impl Shown {
    /// Whether this note was already shown at the cutoff. Legacy rows
    /// only have the file's modification time as a conservative upper bound.
    pub fn contained_by(&self, id: &str, cutoff: SystemTime) -> bool {
        self.ids.get(id).is_some_and(|at| {
            at.or_else(|| fs::metadata(self.path.as_ref()?).ok()?.modified().ok())
                .is_some_and(|at| at <= cutoff)
        })
    }

    /// The record for `session_id` in `vault`. No session id gives an empty
    /// record that [`Shown::record`] never writes.
    #[must_use]
    pub fn open(vault: &Vault, session_id: Option<&str>) -> Self {
        let Some(id) = session_id.filter(|id| !id.is_empty()) else {
            return Self::default();
        };
        let hash = blake3::hash(id.as_bytes()).to_hex();
        let path = vault.lore_dir().join(DIR).join(&hash.as_str()[..32]);
        let mut ids = HashMap::new();
        let mut last_match_only = None;
        if let Ok(text) = read_record(&path) {
            let mut last = None;
            for row in text.split_terminator('\n').filter_map(parse_row) {
                for id in row.shown.split_ascii_whitespace() {
                    let known = ids.entry(id.to_owned()).or_insert(row.at);
                    if row.at.is_some() && (known.is_none() || row.at < *known) {
                        *known = row.at;
                    }
                }
                last = Some(row);
            }
            last_match_only = last
                .filter(|row| text.ends_with('\n') && row.shown.is_empty())
                .and_then(|row| {
                    let second = row.at?.duration_since(UNIX_EPOCH).ok()?.as_secs();
                    Some((second, row.matched.to_owned()))
                });
        }
        Self {
            path: Some(path),
            ids,
            last_match_only,
        }
    }

    /// Whether the session was shown the note with this id.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains_key(id)
    }

    /// Add these note ids to the record.
    pub fn record<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        let new: Vec<&str> = ids
            .into_iter()
            .filter(|id| !id.contains('\n') && self.ids.insert((*id).to_owned(), None).is_none())
            .collect();
        let Some(path) = self.path.as_ref().filter(|_| !new.is_empty()) else {
            return;
        };
        let text: String = new.iter().map(|id| format!("{id}\n")).collect();
        let _ = append(path, &text, None);
    }

    /// Defer a later ledger second only for the same previously recorded IDs.
    pub fn defer_repeat<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
        now: SystemTime,
    ) -> Option<DeferredMatch> {
        let (previous, known) = self.last_match_only.as_ref()?;
        let time = now.duration_since(UNIX_EPOCH).ok()?;
        let elapsed = time.as_secs().checked_sub(*previous)?;
        if !(1..=REPEAT_WINDOW_SECONDS).contains(&elapsed) {
            return None;
        }
        let mut matched: Vec<_> = ids.into_iter().collect();
        matched.sort_unstable();
        matched.dedup();
        let ids = matched.join(" ");
        if ids != *known || ids.is_empty() {
            return None;
        }
        Some(DeferredMatch {
            session_hash: self.path.as_ref()?.file_name()?.to_str()?.to_owned(),
            at_ns: u64::try_from(time.as_nanos()).ok()?,
            ids,
        })
    }

    /// Append the actual match and delivery observations in one receipt.
    /// Even when the hook has no native session ID, retain usage without
    /// participating in per-session deduplication or delivery counts.
    pub fn record_usage<'a>(
        &self,
        vault: &Vault,
        matched: impl IntoIterator<Item = &'a str>,
        shown: impl IntoIterator<Item = &'a str>,
    ) {
        self.record_usage_at(vault, matched, shown, SystemTime::now());
    }

    fn record_usage_at<'a>(
        &self,
        vault: &Vault,
        matched: impl IntoIterator<Item = &'a str>,
        shown: impl IntoIterator<Item = &'a str>,
        now: SystemTime,
    ) {
        let mut matched = matched.into_iter().collect::<Vec<_>>();
        matched.sort_unstable();
        matched.dedup();
        let matched = matched.join(" ");
        let shown = shown.into_iter().collect::<Vec<_>>().join(" ");
        if matched.is_empty() && shown.is_empty() {
            return;
        }
        let result = now
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)
            .and_then(|at| u64::try_from(at.as_nanos()).map_err(io::Error::other))
            .and_then(|at| {
                // The durable ledger records seconds. Repeating the same matched-only
                // row in that second cannot advance any note or add a delivery.
                if shown.is_empty()
                    && self.last_match_only.as_ref().is_some_and(|(second, ids)| {
                        *second == at / 1_000_000_000 && *ids == matched
                    })
                {
                    return Ok(());
                }
                let anonymous = vault.lore_dir().join(DIR).join(ANONYMOUS);
                let path = self.path.as_deref().unwrap_or(&anonymous);
                append(
                    path,
                    &format!("v2\t{at}\t{matched}\t{shown}\n"),
                    Some(MAX_RECEIPT_BYTES),
                )
            });
        if let Err(error) = result {
            crate::usage::record_gap(vault);
            if let Some(path) = self
                .path
                .as_ref()
                .filter(|_| error.kind() == io::ErrorKind::FileTooLarge)
            {
                let deliveries: String = shown
                    .split_ascii_whitespace()
                    .filter(|id| !self.contains(id))
                    .map(|id| format!("{id}\n"))
                    .collect();
                if !deliveries.is_empty() {
                    let _ = append(path, &deliveries, None);
                }
            }
        }
    }
}

pub(crate) const ANONYMOUS: &str = "unidentified";

pub(crate) struct Row<'a> {
    pub at: Option<SystemTime>,
    pub matched: &'a str,
    pub shown: &'a str,
}

pub(crate) fn parse_row(line: &str) -> Option<Row<'_>> {
    if !line.contains('\t') {
        let shown = line.trim();
        return (shown.split_ascii_whitespace().count() == 1).then_some(Row {
            at: None,
            matched: "",
            shown,
        });
    }
    let mut fields = line.split('\t');
    if fields.next()? != "v2" {
        return None;
    }
    let at = UNIX_EPOCH.checked_add(Duration::from_nanos(fields.next()?.parse().ok()?))?;
    let matched = fields.next()?;
    let shown = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    Some(Row {
        at: Some(at),
        matched,
        shown,
    })
}

pub(crate) fn open_regular(path: &Path, options: &mut OpenOptions) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn read_record(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_regular(path, OpenOptions::new().read(true))?.read_to_string(&mut text)?;
    Ok(text)
}

fn append(path: &std::path::Path, text: &str, limit: Option<u64>) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let mut file = open_regular(path, OpenOptions::new().create(true).append(true))?;
    // Pruning takes the exclusive lock instead. Foreground writes never wait.
    file.try_lock_shared().map_err(io::Error::from)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.nlink() == 0 {
            return Err(io::ErrorKind::NotFound.into());
        }
    }
    if limit.is_some_and(|limit| metadata.len().saturating_add(text.len() as u64) > limit) {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    // One short write per hook, so concurrent hooks append whole rows.
    file.write_all(text.as_bytes())
}

/// Every session's record in `vault`: when a hook last wrote to it, and the
/// note ids in it. Read only; a record that cannot be read is left out. The
/// records hold a hash of the session id, so they cannot be joined to an
/// archived session, and records older than [`MAX_AGE`] have been pruned.
#[must_use]
pub fn records(vault: &Vault) -> Vec<(SystemTime, Vec<String>)> {
    let Ok(entries) = fs::read_dir(vault.lore_dir().join(DIR)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if entry.file_name() == ANONYMOUS {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        let Ok(text) = read_record(&entry.path()) else {
            continue;
        };
        let mut ids: Vec<String> = Vec::new();
        for line in text
            .lines()
            .filter_map(parse_row)
            .flat_map(|row| row.shown.split_ascii_whitespace())
            .filter(|l| !l.is_empty())
        {
            if !ids.iter().any(|id| id == line) {
                ids.push(line.to_owned());
            }
        }
        out.push((modified, ids));
    }
    out
}

/// Discard a receipt after the detached collector has safely folded it.
pub(crate) fn prune(path: &std::path::Path, now: SystemTime) {
    let Ok(file) = open_regular(path, OpenOptions::new().write(true)) else {
        return;
    };
    if file.try_lock().is_err() {
        return;
    }
    let expired = file
        .metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age > MAX_AGE);
    if expired {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        let vault = Vault::open(dir.path()).unwrap();
        (dir, vault)
    }

    #[test]
    fn a_session_remembers_what_it_was_shown_and_another_does_not() {
        let (_dir, vault) = vault();
        Shown::open(&vault, Some("s-1")).record(["01A", "01B"]);
        Shown::open(&vault, Some("s-1")).record(["01B", "01C"]);
        let again = Shown::open(&vault, Some("s-1"));
        assert!(again.contains("01A") && again.contains("01C"));
        assert!(!Shown::open(&vault, Some("s-2")).contains("01A"));
        let files: Vec<_> = fs::read_dir(vault.lore_dir().join(DIR)).unwrap().collect();
        assert_eq!(files.len(), 1);
        let text = fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        assert_eq!(text, "01A\n01B\n01C\n");
    }

    #[test]
    fn repeated_matches_skip_only_equivalent_ledger_updates() {
        let (_dir, vault) = vault();
        let record = |delta, matched: &[&str], shown: &[&str]| {
            let session = Shown::open(&vault, Some("session"));
            session.record_usage_at(
                &vault,
                matched.iter().copied(),
                shown.iter().copied(),
                UNIX_EPOCH + Duration::from_millis(delta),
            );
            read_record(&session.path.unwrap()).unwrap().lines().count()
        };
        assert_eq!(record(1_000, &["b", "a"], &[]), 1);
        assert_eq!(record(1_999, &["a", "b"], &[]), 1);
        assert_eq!(record(2_000, &["a", "b"], &[]), 2);
        assert_eq!(record(2_001, &["a", "c"], &[]), 3);
        assert_eq!(record(2_002, &["a", "c"], &["a"]), 4);
    }

    #[test]
    fn interrupted_deferred_repeat_is_bounded_without_inventing_a_positive() {
        use crate::note::NoteId;
        use crate::usage::Observation;

        let (_dir, vault) = vault();
        let id = NoteId::parse("01JD0000000000000000000001").unwrap();
        let other = "01JD0000000000000000000002";
        let day = Duration::from_secs(86400);
        let first = UNIX_EPOCH + day * 20000;
        let session = || Shown::open(&vault, Some("session"));
        session().record_usage_at(&vault, [id.as_str()], [], first);
        let at = |seconds| first + Duration::from_secs(seconds);
        assert!(session().defer_repeat([other], at(30)).is_none());
        assert!(session().defer_repeat([id.as_str()], at(61)).is_none());
        let repeat = session().defer_repeat([id.as_str()], at(60)).unwrap();
        for days in (0..=90).step_by(6) {
            crate::usage::collect(&vault, first + day * days).unwrap();
        }
        let decision =
            Observation::collect(&vault, first + day * 90 + Duration::from_secs(61)).unwrap();
        assert!(!decision.unused_since(&id, at(60)));
        assert!(decision.unused_since(&id, at(61)));

        let last = || {
            let db = rusqlite::Connection::open(vault.lore_dir().join("usage.db")).unwrap();
            db.query_row(
                "SELECT matched, shown FROM note_observation WHERE id=?1",
                [id.as_str()],
                |r| Ok((r.get::<_, u64>(0)?, r.get::<_, Option<u64>>(1)?)),
            )
            .unwrap()
        };
        let seconds = first.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(last(), (seconds, None));
        repeat.persist(&vault).unwrap();
        crate::usage::collect(&vault, first + day * 91).unwrap();
        assert_eq!(last(), (seconds + 60, None));
    }

    #[test]
    fn an_unterminated_row_cannot_authorize_deferral() {
        let (_dir, vault) = vault();
        let session = Shown::open(&vault, Some("session"));
        let path = session.path.unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "v2\t1000000000\tA\t").unwrap();
        let reopened = Shown::open(&vault, Some("session"));
        assert!(reopened
            .defer_repeat(["A"], UNIX_EPOCH + Duration::from_secs(2))
            .is_none());
    }

    #[test]
    fn updating_the_gap_preserves_existing_bytes() {
        let (_dir, vault) = vault();
        let gap = vault.lore_dir().join("usage-gap");
        fs::create_dir_all(vault.lore_dir()).unwrap();
        fs::write(&gap, "preserve").unwrap();
        crate::usage::record_gap(&vault);
        assert_eq!(fs::read_to_string(gap).unwrap(), "preserve");
    }

    #[test]
    fn no_session_id_records_nothing() {
        let (_dir, vault) = vault();
        let mut shown = Shown::open(&vault, None);
        shown.record(["01A"]);
        assert!(!vault.lore_dir().join(DIR).exists());
        assert!(!Shown::open(&vault, Some("")).contains("01A"));
    }

    #[test]
    fn the_collector_can_prune_only_old_receipts() {
        let (_dir, vault) = vault();
        let dir = vault.lore_dir().join(DIR);
        fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("stale");
        fs::write(&stale, "01A\n").unwrap();
        let eight_days = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(eight_days)
            .unwrap();
        let recent = dir.join("recent");
        fs::write(&recent, "01B\n").unwrap();
        Shown::open(&vault, Some("s-1")).record(["01C"]);
        assert!(stale.exists());
        prune(&stale, SystemTime::now());
        prune(&recent, SystemTime::now());
        assert!(!stale.exists());
        assert!(recent.exists());
    }
}
