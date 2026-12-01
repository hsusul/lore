//! A person's review of the inbox: accept, reject, and retire.
//!
//! Accepting is the only path from a proposal into the vault's history. Each
//! accept or retire holds the vault's write lock, writes one note file, and
//! commits only that path, so a person's uncommitted edits elsewhere in the
//! vault are never swept into Lore's commit. A note path that already has
//! uncommitted changes Lore did not make is refused.
//!
//! Decisions are appended to `<vault>/.lore/decisions.jsonl`; inbox files are
//! never rewritten. A proposal is pending until a decision names it.
//!
//! Accept and retire converge: a run killed at any point, then run again,
//! leaves the same files and the same number of commits as one clean run. The
//! commit is the source of truth and the decision line is a cache of it, so a
//! lost decision line is recovered from the note file or from the commit's
//! `Lore-Proposal` trailer.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};

use serde_json::{json, Value};
use thiserror::Error;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::inbox::{self, append_timeline, InboxError, Proposal, Skipped, TIMELINE_HEADING};
use crate::index::Index;
use crate::note::{Note, NoteDate, NoteId, Relation, Scope, Status};
use crate::vault::{check_id_free, write_atomically, Added, Vault, VaultError};

const DECISIONS_FILE: &str = "decisions.jsonl";

#[derive(Debug, Error)]
pub enum ReviewError {
    #[error("no proposal `{0}` in the inbox")]
    NoProposal(String),
    #[error("proposal `{0}` was already {1}")]
    Decided(String, &'static str),
    #[error("proposal `{id}` at {at} is {reason}")]
    Refused {
        id: String,
        at: String,
        reason: String,
    },
    #[error("proposal `{0}` appears more than once in the inbox")]
    DuplicateProposal(String),
    #[error("{0} has uncommitted changes Lore did not make")]
    Dirty(String),
    #[error("`{0}` is not a valid slug: use lowercase letters, digits, and single `-`")]
    BadSlug(String),
    #[error(transparent)]
    Inbox(#[from] InboxError),
    #[error(transparent)]
    Vault(#[from] VaultError),
}

/// What a person decided about a proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Accepted { note: String, id: NoteId },
    Rejected { reason: String },
}

/// The proposals no decision names yet, oldest first, and the inbox lines
/// that are not valid proposals.
#[derive(Debug)]
pub struct Pending {
    pub proposals: Vec<Proposal>,
    pub skipped: Vec<Skipped>,
}

/// What `accept` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// The vault path of the note written or rewritten.
    pub rel: String,
    pub id: NoteId,
    /// True when the proposal rewrote an existing note (`relation: updates`).
    pub updated: bool,
    pub outcome: Added,
}

/// The pending proposals.
pub fn inbox(vault: &Vault) -> Result<Pending, ReviewError> {
    let (mut proposals, skipped) = inbox::proposals(vault)?;
    let closed = crate::policy_log::closed_ids(vault)?;
    proposals.retain(|p| !closed.contains(p.id.as_str()));
    retain_unreviewed(vault, &mut proposals, |p| &p.id)?;
    proposals.sort_by(|a, b| (a.proposed_at, &a.id).cmp(&(b.proposed_at, &b.id)));
    Ok(Pending { proposals, skipped })
}

/// Remove decided proposals, including accepts committed before the decision cache was updated.
pub fn retain_unreviewed<T>(
    vault: &Vault,
    pending: &mut Vec<T>,
    id: impl Fn(&T) -> &NoteId,
) -> Result<(), VaultError> {
    let decisions = decisions(vault)?;
    pending.retain(|p| !decisions.contains_key(id(p)));
    if !pending.is_empty() {
        let committed: HashSet<_> = proposal_commits(vault, None)?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        pending.retain(|p| !committed.contains(id(p)));
    }
    Ok(())
}

/// A person's changes to a proposal, applied as it is accepted. The inbox line
/// stays as the agent wrote it; the note gets the edited text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edits {
    pub title: Option<String>,
    pub body: Option<String>,
}

/// Accept proposal `id`: write it as a new note at `<scope>/<slug>.md`, with
/// `as_slug` overriding the slug its title gives, or, for `relation: updates`,
/// rewrite the target note. One commit. Running it again changes nothing.
pub fn accept(vault: &Vault, id: &str, as_slug: Option<&str>) -> Result<Accepted, ReviewError> {
    accept_edited(vault, id, as_slug, &Edits::default())
}

/// [`accept`] with `edits` applied to the proposal first. Edited text is
/// redacted and validated the way a proposal is, so an edit cannot put a
/// secret or a malformed title into the vault. Once a proposal is accepted,
/// running this again returns that note and ignores `edits`.
pub fn accept_edited(
    vault: &Vault,
    id: &str,
    as_slug: Option<&str>,
    edits: &Edits,
) -> Result<Accepted, ReviewError> {
    if let Some(slug) = as_slug {
        check_slug(slug)?;
    }
    let mut proposal = find_proposal(vault, id)?;
    if edits != &Edits::default() {
        if let Some(title) = &edits.title {
            proposal.title.clone_from(title);
        }
        if let Some(body) = &edits.body {
            proposal.body.clone_from(body);
        }
        proposal = proposal.redacted()?;
        proposal.validate()?;
    }
    let updates = matches!(proposal.relation, Some(Relation::Updates(_)));
    // Check the log before looking for the target: an accepted update stays
    // accepted even when its target was deleted by hand since.
    let decided = |vault: &Vault| -> Result<Option<Accepted>, ReviewError> {
        match decisions(vault)?.remove(&proposal.id) {
            Some(Decision::Accepted { note, id: note_id }) => Ok(Some(Accepted {
                rel: note,
                id: note_id,
                updated: updates,
                outcome: Added::Unchanged,
            })),
            Some(Decision::Rejected { .. }) => {
                Err(ReviewError::Decided(id.to_string(), "rejected"))
            }
            None => Ok(None),
        }
    };
    if let Some(accepted) = decided(vault)? {
        return Ok(accepted);
    }
    // A commit already accepted it and only the decision line was lost. The
    // note may since be retired, updated, or deleted, so check before looking
    // for the target.
    if accepted_commit(vault, &proposal.id)?.is_some() {
        let _lock = vault.lock()?;
        if let Some(accepted) = decided(vault)? {
            return Ok(accepted);
        }
        if let Some(accepted) = recover_locked(vault, &proposal.id, updates)? {
            return Ok(accepted);
        }
    }
    let target = match &proposal.relation {
        Some(Relation::Updates(target)) => Some(vault.find(target.as_str())?),
        _ => None,
    };
    let _lock = vault.lock()?;
    if let Some(accepted) = decided(vault)? {
        return Ok(accepted);
    }
    if crate::policy_log::claimed(vault, id)? {
        return Err(ReviewError::Decided(id.into(), "closed by policy"));
    }
    // Again under the lock: another accept may have committed it since the
    // check above and been stopped before it recorded the decision.
    if let Some(accepted) = recover_locked(vault, &proposal.id, updates)? {
        return Ok(accepted);
    }
    let today = NoteDate::today();
    let (accepted, note) = match target {
        Some(rel) => update_locked(vault, &proposal, rel, today)?,
        None => create_locked(vault, &proposal, as_slug, today, false)?,
    };
    record(
        vault,
        &proposal.id,
        &Decision::Accepted {
            note: accepted.rel.clone(),
            id: accepted.id.clone(),
        },
    )?;
    upsert_index(vault, &accepted.rel, &note)?;
    Ok(accepted)
}

/// Record the decision for proposal `id` when a commit already accepted it,
/// and return that note. `None` when no commit did. Call with the lock held.
fn recover_locked(
    vault: &Vault,
    id: &NoteId,
    updated: bool,
) -> Result<Option<Accepted>, ReviewError> {
    let Some((rel, note_id)) = accepted_commit(vault, id)? else {
        return Ok(None);
    };
    let current = read_optional(vault, &rel)?.and_then(|text| Note::parse(&text).ok());
    let accepted = Accepted {
        rel,
        id: note_id,
        updated,
        outcome: Added::Unchanged,
    };
    record(
        vault,
        id,
        &Decision::Accepted {
            note: accepted.rel.clone(),
            id: accepted.id.clone(),
        },
    )?;
    if let Some(note) = &current {
        upsert_index(vault, &accepted.rel, note)?;
    }
    Ok(Some(accepted))
}

/// Reject proposal `id`. Writes only the decision log, never the vault's
/// files or history. Returns false when it was already rejected.
pub fn reject(vault: &Vault, id: &str, reason: &str) -> Result<bool, ReviewError> {
    inbox::check_line("reason", reason)?;
    let reason = inbox::redact(reason)?;
    let proposal = find_proposal(vault, id)?;
    let _lock = vault.lock()?;
    if crate::policy_log::claimed(vault, id)? {
        return Err(ReviewError::Decided(id.into(), "closed by policy"));
    }
    match decisions(vault)?.remove(&proposal.id) {
        Some(Decision::Rejected { .. }) => Ok(false),
        Some(Decision::Accepted { .. }) => Err(ReviewError::Decided(id.to_string(), "accepted")),
        None => {
            if let Some((note, note_id)) = accepted_commit(vault, &proposal.id)? {
                record(
                    vault,
                    &proposal.id,
                    &Decision::Accepted { note, id: note_id },
                )?;
                return Err(ReviewError::Decided(id.to_string(), "accepted"));
            }
            record(vault, &proposal.id, &Decision::Rejected { reason })?;
            Ok(true)
        }
    }
}

/// Suspend a note in a scope, or explicitly resolve that suspension. Only
/// this path removes a contest. Ordinary edits, reindexing and review of a
/// related proposal preserve the note's frontmatter.
pub fn set_contest(
    vault: &Vault,
    key: &str,
    scope: &Scope,
    reason: &str,
    suspend: bool,
) -> Result<(String, Added), ReviewError> {
    change_contest(vault, key, scope, reason, suspend, None)
}

pub(crate) fn change_contest(
    vault: &Vault,
    key: &str,
    scope: &Scope,
    reason: &str,
    suspend: bool,
    receipt_ms: Option<i64>,
) -> Result<(String, Added), ReviewError> {
    inbox::check_line("reason", reason)?;
    let reason = inbox::redact(reason)?;
    let rel = vault.find(key)?;
    let _lock = vault.lock()?;
    let text = vault.read(&rel)?;
    let current = Note::parse(&text).map_err(VaultError::from)?;
    if current.status != Status::Active
        || (current.scope != Scope::Global && current.scope != *scope)
    {
        return Err(InboxError::Field {
            field: "scope".into(),
            problem: "the active note must apply in the requested scope".into(),
        }
        .into());
    }
    if let Some(ms) = receipt_ms {
        let marker = format!(" resolved contest in {scope} at ");
        let resolved_after = current
            .body
            .lines()
            .filter(|s| s.starts_with("- "))
            .filter_map(|line| {
                let (_, tail) = line.split_once(&marker)?;
                tail.split_once(':')?.0.parse::<i64>().ok()
            })
            .any(|at| at >= ms);
        if resolved_after {
            return Ok((rel, Added::Unchanged));
        }
    }
    let verb = if suspend {
        "contested"
    } else {
        "resolved contest"
    };
    let apply = |mut note: Note, date: NoteDate, ms: i64| {
        if suspend {
            note.contested_scopes.push(scope.clone());
        } else {
            note.contested_scopes.retain(|s| s != scope);
        }
        note.body = append_timeline(
            &note.body,
            &format!("- {date} {verb} in {scope} at {ms}: {reason}"),
        );
        note
    };
    let note = if vault.is_committed(&rel)? {
        if current.contested_scopes.contains(scope) == suspend {
            upsert_index(vault, &rel, &current)?;
            return Ok((rel, Added::Unchanged));
        }
        let ms = i64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000)
            .unwrap_or(i64::MAX);
        let next = apply(current, NoteDate::today(), ms);
        write_atomically(&vault.root().join(&rel), &next.render())?;
        next
    } else {
        // Only finish a write interrupted after the atomic replacement if it
        // is exactly the requested change to the committed file.
        let base = committed_text(vault, &rel)?.ok_or_else(|| ReviewError::Dirty(rel.clone()))?;
        let base = Note::parse(&base).map_err(|_| ReviewError::Dirty(rel.clone()))?;
        // An earlier receipt may replay after the owner edited the body.
        // When both copies already have the requested state, leave the edit
        // untouched and continue with later withdrawals.
        let already_committed = base.contested_scopes.contains(scope) == suspend;
        if already_committed
            && current.contested_scopes.contains(scope) == suspend
            && base.id == current.id
            && base.scope == current.scope
            && base.status == current.status
        {
            return Ok((rel, Added::Unchanged));
        }
        if already_committed
            || apply(
                base,
                last_timeline_date(&text, NoteDate::today()),
                text.lines()
                    .last()
                    .and_then(|l| {
                        l.split_once(&format!(" {verb} in {scope} at "))?
                            .1
                            .split_once(':')?
                            .0
                            .parse()
                            .ok()
                    })
                    .unwrap_or(-1),
            )
            .render()
                != text
        {
            return Err(ReviewError::Dirty(rel));
        }
        current
    };
    commit(
        vault,
        &rel,
        &format!("mem: {verb} {} in {scope}", slug_of(&rel)),
    )?;
    upsert_index(vault, &rel, &note)?;
    Ok((rel, Added::Committed))
}

/// Retire the note named by `key` (id, slug, or path): `status: retired` and a
/// Timeline line with the reason. One commit. Running it again changes nothing.
pub fn retire(vault: &Vault, key: &str, reason: &str) -> Result<(String, Added), ReviewError> {
    inbox::check_line("reason", reason)?;
    let reason = inbox::redact(reason)?;
    let rel = vault.find(key)?;
    let _lock = vault.lock()?;
    let text = vault.read(&rel)?;
    let current = Note::parse(&text).map_err(VaultError::from)?;
    check_id_free(&vault.refresh_locked()?, &current.id, &rel)?;
    let committed = vault.is_committed(&rel)?;
    let today = NoteDate::today();
    let retired = |note: Note, date: NoteDate| {
        let mut note = note;
        note.status = Status::Retired;
        note.body = append_timeline(&note.body, &format!("- {date} retired: {reason}"));
        note
    };
    let note = match (current.status, committed) {
        (Status::Retired, true) => {
            upsert_index(vault, &rel, &current)?;
            return Ok((rel, Added::Unchanged));
        }
        (Status::Active, true) => {
            let note = retired(current, today);
            write_atomically(&vault.root().join(&rel), &note.render())?;
            note
        }
        (_, false) => {
            let head =
                committed_text(vault, &rel)?.ok_or_else(|| ReviewError::Dirty(rel.clone()))?;
            let base = Note::parse(&head).map_err(|_| ReviewError::Dirty(rel.clone()))?;
            let date = last_timeline_date(&text, today);
            if base.status != Status::Active || retired(base, date).render() != text {
                return Err(ReviewError::Dirty(rel));
            }
            current
        }
    };
    commit(
        vault,
        &rel,
        &format!("mem: retire {}\n\n{reason}", slug_of(&rel)),
    )?;
    upsert_index(vault, &rel, &note)?;
    Ok((rel, Added::Committed))
}

pub(crate) fn create_locked(
    vault: &Vault,
    proposal: &Proposal,
    as_slug: Option<&str>,
    today: NoteDate,
    policy: bool,
) -> Result<(Accepted, Note), ReviewError> {
    let id = if policy {
        proposal.id.clone()
    } else {
        NoteId::generate()
    };
    let mut note = proposal.note(id, today);
    let rel = match as_slug {
        Some(slug) => format!("{}/{slug}.md", note.scope.dir()),
        None => note.rel_path(),
    };
    let path = vault.root().join(&rel);
    check_inside(vault, &rel)?;
    let outcome = match read_optional(vault, &rel)? {
        None => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| VaultError::Io(format!("create {rel}"), e))?;
            }
            write_atomically(&path, &note.render())?;
            None
        }
        Some(existing) => {
            let current = Note::parse(&existing).map_err(|_| VaultError::Conflict(rel.clone()))?;
            note = proposal.note(current.id.clone(), current.created);
            if note.render() != existing {
                return Err(VaultError::Conflict(rel).into());
            }
            check_id_free(&vault.refresh_locked()?, &note.id, &rel)?;
            vault.is_committed(&rel)?.then_some(Added::Unchanged)
        }
    };
    let outcome = match outcome {
        Some(unchanged) => unchanged,
        None => {
            let message = if policy {
                format!(
                    "mem: file {}\n\nLore-Policy-Filing: {}",
                    slug_of(&rel),
                    proposal.id.as_str()
                )
            } else {
                commit_message("accept", &rel, proposal)
            };
            commit(vault, &rel, &message)?;
            Added::Committed
        }
    };
    let accepted = Accepted {
        rel,
        id: note.id.clone(),
        updated: false,
        outcome,
    };
    Ok((accepted, note))
}

/// The target with the proposal's statement in place of its own, the
/// proposal's anchors and `enforce` rules when it has any, its source added,
/// and a Timeline line.
/// Title, type, path, relations, unknown keys, and the Timeline so far stay.
fn apply_update(target: Note, proposal: &Proposal, date: NoteDate) -> Note {
    let mut note = target;
    let history = note
        .body
        .split_inclusive('\n')
        .position(|l| l.trim_end() == TIMELINE_HEADING)
        .map(|at| note.body.split_inclusive('\n').skip(at).collect::<String>())
        .unwrap_or_default();
    let mut body = proposal.body.clone();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    if !history.is_empty() {
        body.push('\n');
        body.push_str(&history);
    }
    note.body = append_timeline(&body, &proposal.timeline_line(date));
    if !proposal.anchors.is_empty() {
        note.anchors = proposal.anchors.clone();
    }
    if !proposal.enforce.is_empty() {
        note.enforce = proposal.enforce.clone();
        note.enforce_errors = Vec::new();
    }
    let source = proposal.source();
    if !note.sources.contains(&source) {
        note.sources.push(source);
    }
    note
}

fn update_locked(
    vault: &Vault,
    proposal: &Proposal,
    rel: String,
    today: NoteDate,
) -> Result<(Accepted, Note), ReviewError> {
    let same_scope = |target: &Note| {
        if target.scope == proposal.scope {
            Ok(())
        } else {
            Err(InboxError::Field {
                field: "scope".into(),
                problem: format!("the target {rel} is in scope {}", target.scope),
            })
        }
    };
    let text = vault.read(&rel)?;
    let note = if vault.is_committed(&rel)? {
        let current = Note::parse(&text).map_err(VaultError::from)?;
        same_scope(&current)?;
        let note = apply_update(current, proposal, today);
        write_atomically(&vault.root().join(&rel), &note.render())?;
        note
    } else {
        let head = committed_text(vault, &rel)?.ok_or_else(|| ReviewError::Dirty(rel.clone()))?;
        let base = Note::parse(&head).map_err(|_| ReviewError::Dirty(rel.clone()))?;
        same_scope(&base)?;
        let note = apply_update(base, proposal, last_timeline_date(&text, today));
        if note.render() != text {
            return Err(ReviewError::Dirty(rel));
        }
        note
    };
    commit(vault, &rel, &commit_message("update", &rel, proposal))?;
    let accepted = Accepted {
        rel,
        id: note.id.clone(),
        updated: true,
        outcome: Added::Committed,
    };
    Ok((accepted, note))
}

/// The date of the last `- YYYY-MM-DD` line in `text`, which is the Timeline
/// line an interrupted write added. A write from before midnight is then
/// still recognised after it. `today` when there is none.
fn last_timeline_date(text: &str, today: NoteDate) -> NoteDate {
    text.lines()
        .rev()
        .find_map(|line| {
            let date = line.strip_prefix("- ")?.get(..10)?;
            NoteDate::parse(date).ok()
        })
        .unwrap_or(today)
}

fn commit_message(verb: &str, rel: &str, proposal: &Proposal) -> String {
    format!(
        "mem: {verb} {}\n\nLore-Proposal: {}\nLore-Source: {}",
        slug_of(rel),
        proposal.id.as_str(),
        proposal.source()
    )
}

pub(crate) fn commit(vault: &Vault, rel: &str, message: &str) -> Result<(), VaultError> {
    commit_renamed(vault, rel, None, message)
}

/// Commit only the changed note and the optional deleted side of its rename.
pub(crate) fn commit_renamed(
    vault: &Vault,
    rel: &str,
    old: Option<&str>,
    message: &str,
) -> Result<(), VaultError> {
    vault.git(&["add", "--", rel])?;
    let mut args = vec!["commit", "-q", "-m", message, "--", rel];
    args.extend(old);
    vault.git(&args)?;
    Ok(())
}

/// Each commit whose message carries a `Lore-Proposal:` trailer, oldest first:
/// the proposal id and the commit. Only proposal `id` when it is given.
pub(crate) fn proposal_commits(
    vault: &Vault,
    id: Option<&NoteId>,
) -> Result<Vec<(NoteId, String)>, VaultError> {
    const TRAILER: &str = "Lore-Proposal: ";
    let grep = format!("--grep={TRAILER}{}", id.map_or("", NoteId::as_str));
    let log = vault.git(&["log", "--reverse", "-F", &grep, "--format=%x1e%H%n%B"])?;
    let mut out = Vec::new();
    for record in log.split('\x1e') {
        let Some((sha, body)) = record.split_once('\n') else {
            continue;
        };
        for line in body.lines() {
            let found = line
                .strip_prefix(TRAILER)
                .and_then(|v| NoteId::parse(v).ok());
            if let Some(found) = found.filter(|f| id.is_none_or(|id| id == f)) {
                out.push((found, sha.to_string()));
            }
        }
    }
    Ok(out)
}

/// The path and note id of the first commit that accepted proposal `id`, as
/// that commit left them. `None` when no commit names it.
fn accepted_commit(vault: &Vault, id: &NoteId) -> Result<Option<(String, NoteId)>, VaultError> {
    let Some((_, sha)) = proposal_commits(vault, Some(id))?.into_iter().next() else {
        return Ok(None);
    };
    accepted_note_at(vault, &sha).map(Some)
}

pub(crate) fn accepted_note_at(vault: &Vault, sha: &str) -> Result<(String, NoteId), VaultError> {
    let names = vault.git(&["show", "--name-only", "--format=", sha])?;
    let rel = names.lines().next().unwrap_or_default().to_string();
    let note = Note::parse(&vault.git(&["show", &format!("{sha}:{rel}")])?)?;
    Ok((rel, note.id))
}

/// The committed text of `rel`, or `None` when it was never committed.
fn committed_text(vault: &Vault, rel: &str) -> Result<Option<String>, VaultError> {
    if vault
        .git(&["ls-files", "--error-unmatch", "--", rel])
        .is_err()
    {
        return Ok(None);
    }
    vault.git(&["show", &format!("HEAD:{rel}")]).map(Some)
}

/// Refuse `rel` when its folder, through a symlink, leads outside the vault.
/// The nearest folder that exists must resolve inside the vault's real root.
pub(crate) fn check_inside(vault: &Vault, rel: &str) -> Result<(), VaultError> {
    let real = |p: &std::path::Path| {
        p.canonicalize()
            .map_err(|e| VaultError::Io(format!("resolve {}", p.display()), e))
    };
    let root = real(vault.root())?;
    let path = vault.root().join(rel);
    let existing = path
        .ancestors()
        .skip(1)
        .find(|dir| dir.exists())
        .unwrap_or(vault.root());
    if real(existing)?.starts_with(&root) {
        Ok(())
    } else {
        Err(VaultError::BadPath(
            rel.to_string(),
            "its folder leads outside the vault".into(),
        ))
    }
}

fn read_optional(vault: &Vault, rel: &str) -> Result<Option<String>, VaultError> {
    match fs::read_to_string(vault.root().join(rel)) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(VaultError::Io(format!("read {rel}"), e)),
    }
}

pub(crate) fn upsert_index(vault: &Vault, rel: &str, note: &Note) -> Result<(), VaultError> {
    if let Some(index) = Index::open(&vault.lore_dir())? {
        index.upsert(rel, note)?;
    }
    Ok(())
}

fn slug_of(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.strip_suffix(".md").unwrap_or(name)
}

fn check_slug(slug: &str) -> Result<(), ReviewError> {
    let ok = (1..=64).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--");
    if ok {
        Ok(())
    } else {
        Err(ReviewError::BadSlug(slug.to_string()))
    }
}

pub(crate) fn find_proposal(vault: &Vault, id: &str) -> Result<Proposal, ReviewError> {
    let wanted = NoteId::parse(id).map_err(|e| InboxError::Field {
        field: "id".into(),
        problem: e.to_string(),
    })?;
    let (proposals, skipped) = inbox::proposals(vault)?;
    if let Some(refused) = skipped.into_iter().find(|s| s.id.as_ref() == Some(&wanted)) {
        return Err(ReviewError::Refused {
            id: id.to_string(),
            at: refused.at,
            reason: refused.reason,
        });
    }
    let mut matches = proposals.into_iter().filter(|p| p.id == wanted);
    match (matches.next(), matches.next()) {
        (Some(proposal), None) => Ok(proposal),
        (Some(_), Some(_)) => Err(ReviewError::DuplicateProposal(id.to_string())),
        (None, _) => Err(ReviewError::NoProposal(id.to_string())),
    }
}

/// Every decision, last one per proposal winning. A line that does not parse,
/// or is not UTF-8, such as one torn by a crash, is ignored: the commit it
/// would describe is found again from the vault.
pub fn decisions(vault: &Vault) -> Result<HashMap<NoteId, Decision>, VaultError> {
    Ok(decisions_at(vault)?
        .into_iter()
        .map(|(id, (decision, _))| (id, decision))
        .collect())
}

/// [`decisions`], each with when it was made, when the line says.
pub fn decisions_at(
    vault: &Vault,
) -> Result<HashMap<NoteId, (Decision, Option<OffsetDateTime>)>, VaultError> {
    let path = vault.lore_dir().join(DECISIONS_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(VaultError::Io(format!("read {DECISIONS_FILE}"), e)),
    };
    let mut out = HashMap::new();
    let lines = bytes
        .split(|b| *b == b'\n')
        .filter_map(|raw| std::str::from_utf8(raw).ok());
    for line in lines {
        if let Some((id, decision)) = parse_decision(line) {
            let at = serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|v| v.get("at")?.as_str().map(str::to_owned))
                .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok());
            out.insert(id, (decision, at));
        }
    }
    Ok(out)
}

fn parse_decision(line: &str) -> Option<(NoteId, Decision)> {
    let value: Value = serde_json::from_str(line).ok()?;
    let get = |key: &str| value.get(key).and_then(Value::as_str);
    let id = NoteId::parse(get("id")?).ok()?;
    let decision = match get("decision")? {
        "accepted" => Decision::Accepted {
            note: get("note")?.to_string(),
            id: NoteId::parse(get("note_id")?).ok()?,
        },
        "rejected" => Decision::Rejected {
            reason: get("reason")?.to_string(),
        },
        _ => return None,
    };
    Some((id, decision))
}

/// Record a migration decision while the caller holds the staged vault lock.
pub fn record_locked(
    vault: &Vault,
    _lock: &crate::vault::WriteLock,
    id: &NoteId,
    decision: &Decision,
) -> Result<(), VaultError> {
    record(vault, id, decision)
}

fn record(vault: &Vault, id: &NoteId, decision: &Decision) -> Result<(), VaultError> {
    let at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    let value = match decision {
        Decision::Accepted { note, id: note_id } => json!({
            "id": id.as_str(), "decision": "accepted", "note": note,
            "note_id": note_id.as_str(), "at": at,
        }),
        Decision::Rejected { reason } => json!({
            "id": id.as_str(), "decision": "rejected", "reason": reason, "at": at,
        }),
    };
    let io = |e| VaultError::Io(format!("append to {DECISIONS_FILE}"), e);
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(vault.lore_dir().join(DECISIONS_FILE))
        .map_err(io)?;
    // A line torn by a crash has no newline. Start a fresh line after it, so
    // this decision is not glued onto the torn one and lost with it.
    let mut line = if ends_torn(&mut file).map_err(io)? {
        String::from("\n")
    } else {
        String::new()
    };
    line.push_str(&value.to_string());
    line.push('\n');
    file.write_all(line.as_bytes()).map_err(io)
}

/// Whether the file is not empty and its last byte is not a newline.
pub(crate) fn ends_torn(file: &mut fs::File) -> io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}
