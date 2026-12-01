//! Inventory v1 inputs without updating the archive, vault, or agent files.
use lore_memory::{
    inbox::{self, Proposal},
    note::{AgentKind, NoteId, Scope, SourceRef, Status},
    repo::repo_key,
    review,
    vault::Vault,
};
use lore_transcripts::{discovery, owner_blocks, Agent};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::{Path, PathBuf},
};
use time::OffsetDateTime;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Read a stationary snapshot, including committed SQLite pages still in its WAL.
/// SQLite creates any shared-memory sidecar beside the private copy only.
fn database(source: &Path, archive: bool) -> Result<(tempfile::TempDir, Connection)> {
    let temp = tempfile::tempdir()?;
    let copy = temp.path().join("snapshot.db");
    fs::copy(source, &copy)?;
    let mut wal = source.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    if wal.try_exists()? {
        fs::copy(wal, temp.path().join("snapshot.db-wal"))?;
    }
    let conn = if archive {
        lore_core::storage::open_read_only(&copy)?
    } else {
        Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)?
    };
    Ok((temp, conn))
}

fn closed(vault: &Vault, archive: &Path) -> Result<BTreeSet<String>> {
    let pointer = vault.lore_dir().join("policy-store.json");
    let db = if pointer.try_exists()? {
        let record: Value = serde_json::from_slice(&fs::read(pointer)?)?;
        let name = Path::new(record["path"].as_str().ok_or("invalid policy store path")?)
            .file_name()
            .ok_or("invalid policy store name")?;
        let store = archive.join(name);
        if record["version"] != 1
            || fs::read_to_string(store.join("vault-id"))?
                != record["id"]
                    .as_str()
                    .ok_or("missing policy store identity")?
        {
            return Err("policy store in archive snapshot has the wrong identity".into());
        }
        store.join("policy-history.db")
    } else {
        let local = vault.lore_dir().join("policy-history.db");
        if !local.try_exists()? {
            return Ok(BTreeSet::new());
        }
        local
    };
    let (_copy, conn) = database(&db, false)?;
    let mut stmt=conn.prepare("SELECT json_extract(body,'$.proposal_id') FROM event WHERE json_extract(body,'$.outcome') IN ('filed','expired','duplicate','dropped') AND json_type(body,'$.proposal_id')='text'")?;
    let ids = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

fn pending(vault: &Vault, archive: &Path, original: &Path) -> Result<(Vec<Proposal>, Vec<Value>)> {
    let (mut proposals, skipped) = inbox::proposals(vault)?;
    if !skipped.is_empty() {
        return Err(format!("invalid inbox line: {}", skipped[0].at).into());
    }
    let mut batches = Vec::new();
    let journal = archive.join("lesson-runs.db");
    if journal.try_exists()? {
        let (_copy, conn) = database(&journal, false)?;
        let mut stmt = conn.prepare(
            "SELECT id,candidates FROM run WHERE status='ready' AND vault=?1 ORDER BY id",
        )?;
        let runs = stmt.query_map(
            [original.to_str().ok_or("invalid original vault path")?],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?)),
        )?;
        for run in runs {
            let (id, count) = run?;
            NoteId::parse(&id)?;
            let batch = archive.join("lesson-runs").join(&id);
            let pins =
                lore_memory::considered::read_ids(&batch.join("find-lessons.candidates.txt"))?;
            if pins.is_empty() || pins.len() != count {
                return Err(format!("ready batch {id} has incomplete pinned corrections").into());
            }
            let published = vault.root().join("_inbox").join(format!("lessons-{id}"));
            if !published.try_exists()? {
                let stage = batch.join("staged");
                if !stage.is_dir() {
                    return Err(format!("ready batch {id} has no staging directory").into());
                }
                let (staged, invalid) = inbox::proposals_in(&stage)?;
                if !invalid.is_empty() {
                    return Err(
                        format!("invalid staged proposal in {id}: {}", invalid[0].at).into(),
                    );
                }
                proposals.extend(staged);
            }
            batches
                .push(json!({"id":id,"pins":pins.iter().map(|p|p.as_str()).collect::<Vec<_>>() }));
        }
    }
    let closed = closed(vault, archive)?;
    proposals.retain(|p| !closed.contains(p.id.as_str()));
    review::retain_unreviewed(vault, &mut proposals, |p| &p.id)?;
    let mut unique = BTreeMap::<NoteId, Proposal>::new();
    for p in proposals {
        if let Some(old) = unique.insert(p.id.clone(), p.clone()) {
            if old != p {
                return Err(format!("conflicting pending proposal {}", p.id.as_str()).into());
            }
        }
    }
    Ok((unique.into_values().collect(), batches))
}

struct Native {
    fingerprint: String,
    rows: Vec<Value>,
    offsets: Vec<usize>,
}

struct Sources {
    by_name: BTreeMap<std::ffi::OsString, Vec<PathBuf>>,
    latest: Option<(PathBuf, Native)>,
}

impl Sources {
    fn records(
        &mut self,
        original: &str,
        fingerprint: &str,
        size: usize,
    ) -> Result<Option<&Native>> {
        let Some(name) = Path::new(original).file_name() else {
            return Ok(None);
        };
        let Some([path]) = self.by_name.get(name).map(Vec::as_slice) else {
            return Ok(None);
        };
        if self
            .latest
            .as_ref()
            .is_none_or(|(last, native)| last != path || native.fingerprint != fingerprint)
        {
            let raw = fs::read(path)?;
            let Some(raw) = raw.get(..size) else {
                return Ok(None);
            };
            let found = lore_core::hash::fnv1a64_hex(raw);
            if found != fingerprint {
                return Ok(None);
            }
            let mut native = Native {
                fingerprint: found,
                rows: vec![],
                offsets: vec![],
            };
            let mut offset = 0;
            for line in raw.split_inclusive(|b| *b == b'\n') {
                if !line.iter().all(u8::is_ascii_whitespace) {
                    native.offsets.push(offset);
                    native.rows.push(serde_json::from_slice(line)?);
                }
                offset += line.len();
            }
            self.latest = Some((path.clone(), native));
        }
        Ok(self.latest.as_ref().map(|(_, v)| v))
    }
}

struct Evidence<'a> {
    conn: &'a Connection,
    sources: Sources,
}

impl Evidence<'_> {
    fn receipts(
        &mut self,
        source: &SourceRef,
        scope: &Scope,
        body: &str,
        accepted_statements: Option<&BTreeSet<&str>>,
    ) -> Result<Vec<Value>> {
        let mut stmt=self.conn.prepare("SELECT a.native_session_id,sa.current_path,m.source_offset,m.ts,sd.redacted_text,p.ordinal,e.display_value,sa.full_hash,sa.size,
            (m.event_kind='message' AND m.metadata_json IS NULL AND p.metadata_json IS NULL AND
             p.content_json IS NULL AND a.parse_status='ok' AND p.searchable=1 AND
             NOT EXISTS (SELECT 1 FROM message_part sibling WHERE sibling.message_id=m.id AND sibling.id!=p.id))
            FROM agent_session a JOIN message m ON m.session_id=a.id
            JOIN message_part p ON p.message_id=m.id AND p.kind='text'
            JOIN search_document sd ON sd.session_id=a.id AND sd.source_id=p.id AND sd.source_kind='message_part'
            JOIN source_artifact sa ON sa.id=m.source_artifact_id
            JOIN session_segment seg ON seg.id=m.segment_id
            JOIN repository_identity_evidence e ON e.repository_id=seg.repository_id AND e.kind='remote'
            WHERE a.agent_id=?1 AND (a.id=?2 OR a.native_session_id=?2) AND m.role='user' AND m.is_sidechain=0 AND coalesce(json_extract(a.metadata_json,'$.automated'),0)=0
            ORDER BY m.seq,p.ordinal,e.display_value")?;
        let rows = stmt.query_map(
            params![source.agent.as_str(), source.session.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, usize>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, usize>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<usize>>(8)?,
                    r.get::<_, bool>(9)?,
                ))
            },
        )?;
        let mut receipts = Vec::new();
        for row in rows {
            let (session, path, offset, ts, archived, ordinal, remote, fingerprint, size, ordinary) =
                row?;
            let Some(repo) = remote.as_deref().and_then(repo_key) else {
                continue;
            };
            if matches!(scope,Scope::Repo(key) if key!=&repo) {
                continue;
            }
            let Some(ts) = ts else { continue };
            let date = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ts) * 1_000_000)?
                .date()
                .to_string();
            let agent = match source.agent {
                AgentKind::ClaudeCode => Agent::Claude,
                AgentKind::Codex => Agent::Codex,
            };
            let quote = archived.trim();
            if quote != body.trim()
                && !accepted_statements.is_some_and(|s| s.len() == 1 && s.contains(quote))
            {
                continue;
            }
            let archive_match = ordinary
                && accepted_statements.is_some()
                && lore_transcripts::eligible_archive_prose(agent, &archived);
            let records = match (fingerprint, size) {
                (Some(hash), Some(size)) => self.sources.records(&path, &hash, size)?,
                _ => None,
            };
            let verified = if let Some(records) = records {
                let rows = &records.rows;
                let header_ok = agent == Agent::Claude
                    || rows.first().is_some_and(|v| {
                        v["type"] == "session_meta" && v["payload"]["id"] == session
                    });
                header_ok
                    && owner_blocks(agent, rows).iter().any(|b| {
                        records.offsets[b.line] == offset
                            && b.block == ordinal
                            && (agent != Agent::Claude || rows[b.line]["sessionId"] == session)
                            && b.text.trim() == quote
                            && b.exact_range(quote).is_some()
                    })
            } else {
                false
            };
            let provenance = if verified {
                "native_owner_span"
            } else if archive_match
                && !Path::new(&path)
                    .file_name()
                    .is_some_and(|name| self.sources.by_name.contains_key(name))
            {
                "archive_user_projection"
            } else {
                continue;
            };
            let receipt = json!({"agent":source.agent.as_str(),"session":session,"scope":format!("repo:{}",repo.as_str()),"date":date,"quote":quote,"provenance":provenance,"offset":offset,"block":ordinal});
            if !receipts.contains(&receipt) {
                receipts.push(receipt);
            }
        }
        Ok(receipts)
    }
}

pub fn preview(
    root: &Path,
    archive: &Path,
    claude: &Path,
    codex: &Path,
    original: &Path,
) -> Result<Value> {
    let vault = Vault::open(root)?;
    let (_copy, conn) = database(&archive.join("lore.db"), true)?;
    let scan = discovery::scan(claude, codex);
    let mut sources = Sources {
        by_name: BTreeMap::new(),
        latest: None,
    };
    for file in scan.files {
        if let Some(name) = file.file_name() {
            sources
                .by_name
                .entry(name.to_owned())
                .or_default()
                .push(file);
        }
    }
    let mut evidence = Evidence {
        conn: &conn,
        sources,
    };
    let (proposals, batches) = pending(&vault, archive, original)?;
    let mut active = Vec::new();
    for (path, note) in vault.notes()? {
        if note.status != Status::Active {
            continue;
        }
        let (statement, _) = lore_memory::index::split_timeline(&note.body);
        let statement = lore_memory::index::without_receipts(statement);
        let mut receipts = Vec::new();
        let mut unresolved_sources = Vec::new();
        for source in &note.sources {
            let statements: BTreeSet<_> = proposals
                .iter()
                .filter(|p| {
                    p.source() == *source
                        && p.scope == note.scope
                        && p.title == note.title
                        && p.note_type == note.note_type
                })
                .map(|p| p.body.trim())
                .collect();
            let found = evidence.receipts(source, &note.scope, statement, Some(&statements))?;
            if found.is_empty() {
                unresolved_sources.push(source.to_string());
            }
            receipts.extend(found);
        }
        active.push(json!({"path":path,"id":note.id.as_str(),"title":note.title,"scope":note.scope.to_string(),"receipts":receipts,"unresolved_sources":unresolved_sources}));
    }
    let mut pending = Vec::new();
    for p in proposals {
        let receipts = evidence.receipts(&p.source(), &p.scope, &p.body, None)?;
        let verified = !receipts.is_empty();
        let input: Value = serde_json::from_str(&p.to_line())?;
        pending.push(json!({"proposal":input,"has_native_receipt":verified,"receipts":receipts}));
    }
    Ok(
        json!({"active":active,"pending":pending,"ready_batches":batches,"unavailable_sources":scan.unavailable}),
    )
}
