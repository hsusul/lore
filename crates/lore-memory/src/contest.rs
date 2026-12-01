//! Suspend notes only on explicit, archived withdrawals. A deictic correction
//! ("this rule") also requires a matching prior delivery in the same session.

use crate::note::{NoteId, Scope, Status};
use crate::repo::repo_key;
use crate::review::{self, ReviewError};
use crate::shown::Shown;
use crate::vault::{Added, Vault, VaultError};
use rusqlite::Connection;
use std::time::{Duration, SystemTime};

/// Reconcile explicit withdrawals after ingest. Replaying a receipt after
/// an owner resolution leaves the resolution in force. No archive means no
/// new contests; existing suspensions live on the notes themselves.
pub fn apply_verified(vault: &Vault, db: &Connection) -> Result<usize, ReviewError> {
    let sql = |e| {
        VaultError::Io(
            "read contested-note receipts".into(),
            std::io::Error::other(e),
        )
    };
    let mut stmt=db.prepare(
        "SELECT m.id, m.ts, s.native_session_id, d.redacted_text, min(e.display_value)
         FROM search_fts f JOIN search_document d ON d.id=f.rowid AND d.source_kind='message_part'
         JOIN message_part p ON p.id=d.source_id AND p.kind='text'
         JOIN message m ON m.id=p.message_id AND m.session_id=d.session_id
         JOIN agent_session s ON s.id=m.session_id
         JOIN session_segment g ON g.id=m.segment_id AND g.resolution_confidence IN ('high','confirmed')
         JOIN repository_identity_evidence e ON e.repository_id=g.repository_id AND e.kind='remote'
         WHERE search_fts MATCH ?1 AND m.role='user' AND m.event_kind='message' AND m.is_sidechain=0
           AND m.ts>0 AND m.ts<=unixepoch('now','subsec')*1000 AND e.display_value IS NOT NULL
           AND s.parse_status='ok' AND coalesce(json_extract(s.metadata_json,'$.automated'),0)=0
           AND NOT EXISTS(SELECT 1 FROM message_part other WHERE other.message_id=m.id AND other.id<>p.id)
           AND NOT EXISTS(SELECT 1 FROM search_document other WHERE other.session_id=d.session_id AND other.source_kind=d.source_kind AND other.source_id=d.source_id AND other.id<>d.id)
         GROUP BY m.id HAVING count(DISTINCT e.display_value)=1 ORDER BY m.ts,m.id"
    ).map_err(sql)?;
    let receipts = stmt
        .query_map(
            ["\"stop applying lore note\" OR \"stop applying this rule\""],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .map_err(sql)?;
    let mut receipts = receipts.peekable();
    if receipts.peek().is_none() {
        return Ok(0);
    }
    let notes = vault.notes()?;
    let mut changes = 0;
    for row in receipts {
        let (message, time, session, text, remote) = row.map_err(sql)?;
        let Some(key) = repo_key(&remote) else {
            continue;
        };
        let scope = Scope::Repo(key);
        let text = text.trim();
        if text.contains(['\n', '\r']) || text.chars().count() > 300 {
            continue;
        }
        let target = if let Some(id) = text
            .strip_prefix("Stop applying Lore note ")
            .and_then(|tail| tail.strip_suffix(" in this repository."))
        {
            if id == "«redacted:high-entropy»" {
                // A randomly generated ULID can trigger the entropy scanner.
                // Compare known note IDs inside SQLite; never return raw text.
                let mut target = None;
                let mut check=db.prepare_cached("SELECT EXISTS(SELECT 1 FROM message_part_full WHERE message_id=?1 AND kind='text' AND trim(text)=?2)").map_err(sql)?;
                for (_, note) in &notes {
                    let exact = format!(
                        "Stop applying Lore note {} in this repository.",
                        note.id.as_str()
                    );
                    let matches: bool = check
                        .query_row(rusqlite::params![message, exact], |row| row.get(0))
                        .map_err(sql)?;
                    if matches {
                        target = Some(note.id.clone());
                        break;
                    }
                }
                target
            } else {
                NoteId::parse(id).ok()
            }
        } else if let Some(title) = text.strip_prefix("Stop applying this rule: ") {
            let Some(at) = u64::try_from(time)
                .ok()
                .and_then(|ms| SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
            else {
                continue;
            };
            let shown = Shown::open(vault, session.as_deref());
            let mut matches = notes.iter().map(|(_, n)| n).filter(|n| {
                n.status == Status::Active
                    && n.title == title
                    && (n.scope == Scope::Global || n.scope == scope)
                    && shown.contained_by(n.id.as_str(), at)
            });
            let first = matches.next();
            first
                .filter(|_| matches.next().is_none())
                .map(|n| n.id.clone())
        } else {
            None
        };
        let Some(id) = target else { continue };
        if !notes.iter().any(|(_, n)| {
            n.id == id
                && n.status == Status::Active
                && (n.scope == Scope::Global || n.scope == scope)
        }) {
            continue;
        }
        let reason = format!("withdrawn in archived message {message}");
        let (_, outcome) =
            review::change_contest(vault, id.as_str(), &scope, &reason, true, Some(time))?;
        changes += usize::from(outcome == Added::Committed);
    }
    Ok(changes)
}
