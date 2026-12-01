//! Materialize the preview into a private copy of the v1 vault.
use lore_memory::{
    inbox::Proposal,
    learner_write,
    note::{Note, NoteDate, Scope, SourceRef, Status},
    review::{self, Decision},
    vault::{Vault, WriteLock},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    error::Error,
    fs,
    io::{ErrorKind, Write},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct Preview {
    active: Vec<Active>,
    pending: Vec<Pending>,
}

#[derive(Deserialize)]
struct Active {
    path: String,
    id: String,
    unresolved_sources: Vec<String>,
    receipts: Vec<Receipt>,
}

#[derive(Deserialize)]
struct Pending {
    proposal: Value,
    has_native_receipt: bool,
    receipts: Vec<Receipt>,
}

#[derive(Deserialize)]
struct Receipt {
    agent: String,
    session: String,
    date: String,
    scope: String,
    quote: String,
    provenance: String,
    offset: usize,
    block: usize,
}

impl Receipt {
    fn source(&self) -> Result<SourceRef> {
        Ok(SourceRef::parse(&format!(
            "{}:{}",
            self.agent, self.session
        ))?)
    }

    fn append(&self, text: &mut String) -> Result<()> {
        self.source()?;
        NoteDate::parse(&self.date)?;
        if !matches!(Scope::parse(&self.scope)?, Scope::Repo(_))
            || self.quote.trim().is_empty()
            || !matches!(
                self.provenance.as_str(),
                "archive_user_projection" | "native_owner_span"
            )
        {
            return Err("invalid migration receipt".into());
        }
        let quote = self
            .quote
            .lines()
            .map(|l| format!("  > {l}\n"))
            .collect::<String>();
        let entry = format!(
            "- {} | {}:{} | {} | {} | record {}, block {}\n{quote}",
            self.date,
            self.agent,
            self.session,
            self.scope,
            self.provenance,
            self.offset,
            self.block
        );
        if !text.contains(&entry) {
            if !text.contains("\n## Learner receipts\n") {
                text.push_str("\n\n## Learner receipts\n\n");
            }
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&entry);
        }
        Ok(())
    }
}

fn add_existing_receipts(vault: &Vault, lock: &WriteLock, active: &[Active]) -> Result<()> {
    if let Some(item) = active
        .iter()
        .find(|item| !item.unresolved_sources.is_empty())
    {
        return Err(format!(
            "cannot recover receipt for {} from {}",
            item.path,
            item.unresolved_sources.join(", ")
        )
        .into());
    }
    for item in active {
        if item.receipts.is_empty() {
            continue;
        }
        let before = vault.read(&item.path)?;
        let note = Note::parse(&before)?;
        if note.id.as_str() != item.id || note.status != Status::Active {
            return Err(format!("preview does not match staged note {}", item.path).into());
        }
        let mut after = before.clone();
        for r in &item.receipts {
            if note.scope != Scope::Global && note.scope.as_str() != r.scope {
                return Err("existing receipt scope mismatch".into());
            }
            r.append(&mut after)?;
        }
        if before != after {
            learner_write::publish(
                vault,
                lock,
                &item.path,
                Some(&before),
                &after,
                &format!("migration-receipts-{}", item.id),
            )?;
        }
    }
    Ok(())
}

fn resolve(
    vault: &Vault,
    lock: &WriteLock,
    active: &[Active],
    notes: &mut Vec<(String, Note)>,
    row: Pending,
    p: &Proposal,
) -> Result<(&'static str, Decision)> {
    let original = p.source();
    let verified: Vec<_> = row
        .receipts
        .iter()
        .filter(|r| r.provenance == "native_owner_span")
        .collect();
    for (path, note) in notes
        .iter()
        .filter(|(_, n)| n.id != p.id && n.status == Status::Active && n.scope == p.scope)
    {
        let same_statement = lore_memory::duplicates::agrees_with_note(note, &p.body);
        let same_archived_words = active.iter().any(|a| {
            a.id == note.id.as_str()
                && a.receipts.iter().any(|r| {
                    r.agent == original.agent.as_str()
                        && r.session == original.session.as_str()
                        && r.scope == p.scope.as_str()
                        && r.quote.trim() == p.body.trim()
                })
        });
        if note.title == p.title && (same_statement || same_archived_words) {
            return Ok((
                "duplicate",
                Decision::Accepted {
                    note: path.clone(),
                    id: note.id.clone(),
                },
            ));
        }
    }

    let Some(first) = verified.first().filter(|r| {
        row.has_native_receipt
            && verified
                .iter()
                .all(|v| v.scope == r.scope && v.session == r.session && v.agent == r.agent)
    }) else {
        return Ok((
            "dropped",
            Decision::Rejected {
                reason: "No unambiguous native owner receipt for this proposal.".into(),
            },
        ));
    };
    let scope = Scope::parse(&first.scope)?;
    if matches!(scope, Scope::Global)
        || (p.scope != Scope::Global && p.scope != scope)
        || first.agent != original.agent.as_str()
    {
        return Err("proposal and verified receipt scope or agent mismatch".into());
    }
    let mut note = p.note(p.id.clone(), NoteDate::parse(&first.date)?);
    note.scope = scope;
    note.sources = vec![first.source()?];
    note.enforce.clear();
    note.body = first.quote.clone();
    for r in verified {
        r.append(&mut note.body)?;
    }
    let path = if let Some((existing, _)) = notes.iter().find(|(_, n)| n.id == note.id) {
        existing.clone()
    } else {
        let path = note.rel_path();
        if vault.root().join(&path).try_exists()? {
            format!("{}-{}.md", path.trim_end_matches(".md"), note.id.as_str())
        } else {
            path
        }
    };
    learner_write::publish(
        vault,
        lock,
        &path,
        None,
        &note.render(),
        &format!("migration-file-{}", p.id.as_str()),
    )?;
    let accepted = Decision::Accepted {
        note: path.clone(),
        id: note.id.clone(),
    };
    if !notes.iter().any(|(_, n)| n.id == note.id) {
        notes.push((path, note));
    }
    Ok(("filed", accepted))
}

pub fn apply(vault: &Vault, preview: &Value) -> Result<()> {
    let preview: Preview = serde_json::from_value(preview.clone())?;
    let lock = vault.lock()?;
    add_existing_receipts(vault, &lock, &preview.active)?;
    let mut notes = vault.notes()?;
    let mut decisions = review::decisions(vault)?;
    let path = vault.lore_dir().join("log.jsonl");
    let mut journal = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    for row in preview.pending {
        let p = Proposal::from_line(&row.proposal.to_string())?;
        if decisions.contains_key(&p.id) {
            continue;
        }
        let (outcome, decision) = resolve(vault, &lock, &preview.active, &mut notes, row, &p)?;
        let reason = match &decision {
            Decision::Accepted { note, .. } => format!("{outcome}: {note}"),
            Decision::Rejected { reason } => format!("{outcome}: {reason}"),
        };
        let event = json!({"op":"migration","id":p.id.as_str(),"title":p.title,
            "key":format!("migration-proposal-{}",p.id.as_str()),"outcome":outcome,"reason":reason});
        let encoded = event.to_string();
        if !journal.lines().any(|line| line == encoded) {
            if !journal.is_empty() && !journal.ends_with('\n') {
                journal.push('\n');
            }
            journal.push_str(&encoded);
            journal.push('\n');
            let mut temp = tempfile::NamedTempFile::new_in(vault.lore_dir())?;
            temp.write_all(journal.as_bytes())?;
            temp.as_file().sync_all()?;
            temp.persist(&path)?;
        }
        review::record_locked(vault, &lock, &p.id, &decision)?;
        decisions.insert(p.id, decision);
    }
    Ok(())
}
