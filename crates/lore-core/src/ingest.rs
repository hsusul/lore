//! Ingest: persist a normalized [`ParsedSession`] into the SQLite schema.
//!
//! Persistence is one transaction and is **idempotent**: re-persisting the same
//! logical session replaces its rows (delete-cascade then insert), so re-ingest
//! after an append/rewrite never duplicates. Row ids are deterministic
//! functions of stable natural keys, which is what makes replacement safe.
//! Message `parent_id` is resolved from `parent_native_uuid` against a map built
//! over *all* messages first, so out-of-order parents resolve correctly.
//!
//! Every cleartext field is secret-scanned before it can be indexed or
//! exported: findings are recorded and searchable fields get a **redacted**
//! `SearchDocument` projection, so a flagged span never reaches FTS
//! (`SECRET_SCANNING.md`, `SEARCH.md`). Recorded-patch blobs finalize their
//! `scan_state` here.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::adapters::{AdapterRegistry, AgentAdapter, ArchivedSession, SessionRef};
use crate::model::{ParseCheckpoint, ParsedAppend, ParsedSession};
use crate::storage::blob::{BlobStore, StagedBlob};
use crate::storage::{Result, StorageError};

/// Bumped when parser output for a source could change; drives re-ingest.
///
/// v3: file events carry `content_oid` (migration 0013), and Claude `Write`
/// events carry the content they wrote. Both change what a re-parse produces,
/// so sources ingested at v2 must be parsed again — without this bump the
/// landing feature can never turn on for an existing archive, because
/// unchanged v2 sources are skipped.
///
/// v4: a Claude subagent or resumed transcript gets its own session id, so
/// sources whose rows replaced another transcript's session at v3 must be
/// parsed again.
///
/// v5: a Codex tool output whose text carries a nonzero exit code is a failed
/// call, so `has:error` finds sessions ingested at v4 only after a re-parse.
///
/// v6: inline base64 payloads (screenshots, attachments, PDFs) move out of
/// `content_json` into the blob store, so archives shrink only after a re-parse.
///
/// v7: Codex tool payloads drop `internal_chat_message_metadata_passthrough`,
/// so archives shed it only after a re-parse.
///
/// v8: a tool call's output is stored once, as its result part's text, not
/// again in `tool_call.output_text`.
///
/// v9: the high-entropy rule skips paths and code identifiers, so archives
/// drop those false findings only after a re-parse.
///
/// v10: a Claude subagent transcript, sidechain from its first line, is titled
/// by its task prompt, so the subagent sessions ingested untitled at v9 get a
/// title only after a re-parse.
///
/// v11: the high-entropy rule also skips generated ids (MCP tool names, tool
/// use and call ids, mangled symbols, build hashes), again only after a
/// re-parse.
///
/// v12: Claude Code's bookkeeping events (`api-request`, `atis-latch`,
/// `file-history-snapshot` and the like) no longer mark a session partially
/// parsed, so sessions flagged for them at v11 clear only after a re-parse.
///
/// v13: Codex messages between agents are kept as tool output, and Claude
/// image blocks are attachments, so archives gain them only after a re-parse.
///
/// v14: Codex `token_usage_record` lines no longer mark a session partially
/// parsed, so sessions flagged for them at v13 clear only after a re-parse.
///
/// v15: Codex `developer` messages and user-role messages that are only
/// injected context (AGENTS.md, `<environment_context>`) are system text,
/// so archives stop reading them as the person's turns only after a re-parse.
///
/// v16: a message the person typed while Claude Code was busy (a `human`
/// `queued_command` attachment) is a user turn with its text, so archives
/// gain those turns only after a re-parse.
///
/// v17: Claude `document` blocks are attachments, not unknown parts, so
/// archives gain them only after a re-parse.
///
/// v18: the `generic-assignment` rule also masks values after secret keywords
/// inside longer names (`DB_PASSWORD`, `AUTH_TOKEN`), so stored text is
/// re-redacted only after a re-parse.
///
/// v19: sessions a program started (`claude -p`, `codex exec`, a Codex
/// subagent thread) are marked automated, so the miner skips them only
/// after a re-parse.
pub const PARSER_VERSION: &str = "19";

/// `agent_session.metadata_json` for a session a program started; see
/// [`ParsedSession::automated`].
pub const AUTOMATED_METADATA: &str = r#"{"automated":true}"#;
/// `ingest_state.state` of a source whose session the user forgot.
pub(crate) const FORGOTTEN: &str = "forgotten";
/// Bytes of a source file hashed to distinguish append from rewrite.
const PREFIX_BYTES: usize = 4096;
/// Media type recorded for agent-recorded patch/diff blobs.
const PATCH_MEDIA_TYPE: &str = "text/x-patch";

/// Persist a parsed session in its own transaction. Idempotent.
pub fn persist_session(
    conn: &Connection,
    agent_id: &str,
    agent_name: &str,
    parsed: &ParsedSession,
    blobs: &BlobStore,
) -> Result<String> {
    // Blob files are content-addressed and finalized on disk before the write
    // transaction opens (DATA_MODEL.md §3); the row that references them commits
    // atomically with the normalized rows below.
    let mut parsed = parsed.clone();
    let patch_blobs = stage_blobs(blobs, &mut parsed)?;
    let parsed = &parsed;
    // Serialize with other archive writers (e.g. UI folder writes) so the two
    // connections never contend on SQLite's write lock. Taken after blob staging
    // so file I/O stays outside the lock.
    let _write = crate::storage::write_lock();
    let tx = conn.unchecked_transaction()?;
    let session_id = persist_rows(&tx, agent_id, agent_name, parsed, None, &patch_blobs)?;
    tx.commit()?;
    Ok(session_id)
}

/// Durably stage the recorded patch payload for every file event that carries
/// one, keeping the result index-aligned with `parsed.file_events`. Staging is
/// done before any transaction opens so the write lock is not held during file
/// I/O.
fn stage_blobs(blobs: &BlobStore, parsed: &mut ParsedSession) -> Result<Staged> {
    let payloads = crate::payloads::externalize(parsed, blobs)?;
    let patches = parsed
        .file_events
        .iter()
        .map(|fe| match &fe.patch_text {
            Some(text) => blobs.stage(text.as_bytes()).map(Some),
            None => Ok(None),
        })
        .collect::<Result<_>>()?;
    Ok(Staged { patches, payloads })
}

/// Blob files written before a session's transaction opens: recorded patches,
/// index-aligned with `file_events`, and inline payloads moved out of part
/// JSON ([`crate::payloads`]).
struct Staged {
    patches: Vec<Option<StagedBlob>>,
    payloads: Vec<crate::payloads::Moved>,
}

/// Record a row for each payload moved out of part JSON, and link it to the
/// part that holds its reference. A payload is never scanned or indexed, so
/// its row is `opaque_excluded` from the start.
fn link_payloads(tx: &Connection, session_id: &str, staged: &Staged) -> Result<()> {
    for moved in &staged.payloads {
        let blob_id = BlobStore::reference(tx, &moved.staged, &moved.media_type)?;
        tx.execute(
            "UPDATE blob SET scan_state = 'opaque_excluded' WHERE id = ?1",
            [&blob_id],
        )?;
        let (seq, ordinal) = moved.part;
        let message_id = det_id("m", &[session_id, &seq.to_string()]);
        let part_id = det_id("p", &[&message_id, &ordinal.to_string()]);
        tx.execute(
            "INSERT OR IGNORE INTO part_blob (part_id, blob_id) VALUES (?1, ?2)",
            params![part_id, blob_id],
        )?;
    }
    Ok(())
}

/// Write all normalized rows for a session into the caller-owned transaction
/// `tx`. Separating this from transaction management lets the ingest service
/// bundle source-artifact tracking and the checkpoint atomically with the rows.
/// `source_artifact_id` stamps message provenance when known.
fn persist_rows(
    tx: &Connection,
    agent_id: &str,
    agent_name: &str,
    parsed: &ParsedSession,
    source_artifact_id: Option<&str>,
    staged: &Staged,
) -> Result<String> {
    let patch_blobs = &staged.patches[..];
    // Defer FK checks to commit so forward self-references (a child message whose
    // parent is inserted later) and other out-of-order links are legal mid-txn.
    tx.execute_batch("PRAGMA defer_foreign_keys = ON;")?;

    tx.execute(
        "INSERT INTO agent (id, display_name, detected) VALUES (?1, ?2, 1)
         ON CONFLICT(id) DO UPDATE SET display_name = excluded.display_name",
        params![agent_id, agent_name],
    )?;

    let session_id = session_id_for(agent_id, parsed);
    let mut check_existing =
        tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM agent_session WHERE id = ?1)")?;
    let is_existing: bool = check_existing.query_row([&session_id], |r| r.get(0))?;

    let (existing_sources, kept, old_bodies) = if is_existing {
        let existing_sources = session_sources(tx, &session_id)?;
        let kept = KeptRows::save(tx, &session_id)?;
        // The attachment bodies the old rows used. Those the new rows do not
        // reuse are deleted below, so a re-ingest leaves no orphaned body.
        let old_bodies = crate::compact::session_body_hashes(tx, &session_id)?;

        // Explicitly delete search projections first so the FTS external-content
        // delete trigger fires (an FK cascade would not fire it), then cascade-delete
        // the rest of the session's rows. Idempotent replace.
        tx.execute(
            "DELETE FROM search_document WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM agent_session WHERE id = ?1",
            params![session_id],
        )?;
        (existing_sources, kept, old_bodies)
    } else {
        (Vec::new(), KeptRows::empty(), Vec::new())
    };
    let high_water = search_high_water(tx)?;

    // Deleting the logical session above cascades its source links. Preserve
    // links from copies/continued artifacts so replaying one source does not
    // orphan the others.
    for source in existing_sources {
        tx.execute(
            "INSERT INTO session_source (session_id, source_artifact_id, first_seq, last_seq)
             VALUES (?1,?2,?3,?4)",
            params![
                session_id,
                source.artifact_id,
                source.first_seq,
                source.last_seq
            ],
        )?;
    }

    let total_tokens = session_token_totals(parsed);
    tx.execute(
        "INSERT INTO agent_session
            (id, agent_id, native_session_id, dedupe_key, title, started_at, ended_at,
             primary_model, message_count, tool_call_count, total_input_tokens,
             total_output_tokens, total_cache_tokens, parse_status, parse_note, agent_version,
             metadata_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
        params![
            session_id,
            agent_id,
            parsed.native_session_id,
            parsed.dedupe_key,
            parsed.title,
            parsed.started_at,
            parsed.ended_at,
            parsed.primary_model,
            parsed.messages.len() as i64,
            parsed.tool_calls.len() as i64,
            total_tokens.input,
            total_tokens.output,
            total_tokens.cache,
            parsed.status.as_str(),
            parse_note(parsed),
            parsed.agent_version,
            parsed.automated.then_some(AUTOMATED_METADATA),
        ],
    )?;

    project_title(tx, &session_id, agent_id, parsed)?;
    insert_rows(
        tx,
        &session_id,
        agent_id,
        parsed,
        source_artifact_id,
        patch_blobs,
        RowBase::default(),
    )?;
    link_payloads(tx, &session_id, staged)?;
    kept.restore(tx, &session_id)?;
    index_search_rows(tx, high_water)?;
    crate::compact::delete_orphan_bodies(tx, &old_bodies)?;
    Ok(session_id)
}

/// Rows about a session that no source holds, so replacing the session's
/// parsed rows must keep them: the folder the user filed it in (migration
/// 0008 promises it survives a re-scan), and the git evidence Lore recorded,
/// whose `observed_at` says when it was first observed and is never rewritten
/// (`enrich::write_outcomes`). The evidence waits in temp tables, since
/// `git_observation` rows are wide and restored whole.
struct KeptRows {
    folder: Option<(String, i64)>,
    has_temp: bool,
}

impl KeptRows {
    fn empty() -> Self {
        Self {
            folder: None,
            has_temp: false,
        }
    }

    fn save(tx: &Connection, session_id: &str) -> Result<Self> {
        let mut folder_stmt = tx.prepare_cached(
            "SELECT folder_id, added_at FROM session_folder WHERE session_id = ?1",
        )?;
        let folder = folder_stmt
            .query_row([session_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;

        let mut check_evidence = tx.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM git_observation WHERE session_id = ?1) \
             OR EXISTS(SELECT 1 FROM session_segment WHERE session_id = ?1 AND repository_id IS NOT NULL)",
        )?;
        let has_evidence: bool = check_evidence.query_row([session_id], |r| r.get(0))?;

        if !has_evidence {
            return Ok(Self {
                folder,
                has_temp: false,
            });
        }

        tx.execute_batch(
            "DROP TABLE IF EXISTS temp.kept_git_observation;
             DROP TABLE IF EXISTS temp.kept_segment;",
        )?;
        tx.execute(
            "CREATE TEMP TABLE kept_git_observation AS
             SELECT * FROM git_observation WHERE session_id = ?1",
            [session_id],
        )?;
        tx.execute(
            "CREATE TEMP TABLE kept_segment AS
             SELECT id, cwd, repository_id, worktree_id, resolution_confidence
             FROM session_segment WHERE session_id = ?1",
            [session_id],
        )?;
        Ok(Self {
            folder,
            has_temp: true,
        })
    }

    /// Restore after the parsed rows are inserted. A segment keeps its
    /// resolved repository while its cwd is unchanged, so enrichment does not
    /// capture it again. An agent-recorded observation the parse wrote again
    /// keeps its first `observed_at` while it records the same branch and
    /// commit. Lore's own observations come back whole while their segment's
    /// cwd is unchanged. Segment ids are positional, so a segment whose cwd
    /// changed may now describe another repository.
    fn restore(&self, tx: &Connection, session_id: &str) -> Result<()> {
        if let Some((folder_id, added_at)) = &self.folder {
            let mut insert_folder = tx.prepare_cached(
                "INSERT INTO session_folder (session_id, folder_id, added_at) VALUES (?1,?2,?3)",
            )?;
            insert_folder.execute(params![session_id, folder_id, added_at])?;
        }
        if self.has_temp {
            tx.execute(
                "UPDATE session_segment SET
                    repository_id = (SELECT k.repository_id FROM temp.kept_segment k
                                     WHERE k.id = session_segment.id),
                    worktree_id = (SELECT k.worktree_id FROM temp.kept_segment k
                                   WHERE k.id = session_segment.id),
                    resolution_confidence = (SELECT k.resolution_confidence
                                             FROM temp.kept_segment k
                                             WHERE k.id = session_segment.id)
                 WHERE session_id = ?1 AND EXISTS (
                    SELECT 1 FROM temp.kept_segment k
                    WHERE k.id = session_segment.id AND k.cwd IS session_segment.cwd
                      AND k.repository_id IS NOT NULL)",
                [session_id],
            )?;
            tx.execute(
                "UPDATE git_observation SET observed_at = (
                    SELECT k.observed_at FROM temp.kept_git_observation k
                    WHERE k.id = git_observation.id)
                 WHERE session_id = ?1 AND EXISTS (
                    SELECT 1 FROM temp.kept_git_observation k
                    WHERE k.id = git_observation.id AND k.source = git_observation.source
                      AND k.branch IS git_observation.branch
                      AND k.commit_sha IS git_observation.commit_sha)",
                [session_id],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO git_observation
                 SELECT * FROM temp.kept_git_observation k
                 WHERE k.source IN ('lore_captured', 'lore_reflog', 'lore_reverified')
                   AND (k.segment_id IS NULL
                        OR EXISTS (
                            SELECT 1 FROM session_segment seg
                            JOIN temp.kept_segment ks ON ks.id = seg.id
                            WHERE seg.id = k.segment_id AND seg.session_id = ?1
                              AND ks.cwd IS seg.cwd))",
                [session_id],
            )?;
            tx.execute_batch(
                "DROP TABLE temp.kept_git_observation;
                 DROP TABLE temp.kept_segment;",
            )?;
        }
        crate::search::project_session_git(tx, session_id)
    }
}

/// The highest search row id. Rows inserted after reading it get higher ids,
/// since a new INTEGER PRIMARY KEY is one past the largest. Read it after the
/// transaction's deletes, which can free the largest id for reuse.
fn search_high_water(tx: &Connection) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT coalesce(max(id), 0) FROM search_document",
        [],
        |r| r.get(0),
    )?)
}

/// Index the search rows above `high_water` with one statement, in rowid
/// order. FTS5 flushes at each statement that writes it, and ingest inserts
/// one search row per statement, so migration 0015 dropped the insert trigger
/// that indexed each row as it landed. A rowid below the last one also forces
/// a flush, hence the order.
fn index_search_rows(tx: &Connection, high_water: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO search_fts(rowid, redacted_text)
         SELECT id, redacted_text FROM search_document WHERE id > ?1 ORDER BY id",
        [high_water],
    )?;
    Ok(())
}

/// A native title (custom/ai) is distinct content, so it is scanned and
/// indexed like any cleartext. A synthetic fallback title merely echoes the
/// first user message — already scanned and indexed — so re-scanning or
/// re-indexing it would duplicate both secret findings and search hits
/// (`SEARCH.md` §6). It is kept only in `agent_session.title` for display.
fn project_title(
    tx: &Connection,
    session_id: &str,
    agent_id: &str,
    parsed: &ParsedSession,
) -> Result<()> {
    if let Some(title) = &parsed.title {
        if !parsed.title_is_synthetic {
            scan_and_project(
                tx,
                session_id,
                None,
                "session",
                session_id,
                "title",
                title,
                true,
                parsed.started_at,
                agent_id,
            )?;
        }
    }
    Ok(())
}

/// How many segments and file events the session already holds below the
/// rows being inserted. Zero for a whole session.
#[derive(Debug, Clone, Copy, Default)]
struct RowBase {
    segments: usize,
    file_events: usize,
}

/// Insert the rows `parsed` carries. `base` says where its segments and file
/// events start among the session's. A reference to a message or tool call
/// that `parsed` lacks resolves against rows already in the archive.
fn insert_rows(
    tx: &Connection,
    session_id: &str,
    agent_id: &str,
    parsed: &ParsedSession,
    source_artifact_id: Option<&str>,
    patch_blobs: &[Option<StagedBlob>],
    base: RowBase,
) -> Result<()> {
    let segment_count = base.segments + parsed.segments.len();
    let segment_id =
        |ix: usize| (ix < segment_count).then(|| det_id("seg", &[session_id, &ix.to_string()]));
    // Bodies are written compressed in every column that has a dictionary.
    let packer = crate::codec::Packer::load(tx)?;

    // Segments. The first may be the open segment an append extends.
    for (i, seg) in parsed.segments.iter().enumerate() {
        tx.execute(
            "INSERT INTO session_segment
                (id, session_id, seq_start, seq_end, cwd, model, provider,
                 context_source, resolution_confidence)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'event','unresolved')
             ON CONFLICT(id) DO UPDATE SET seq_end = excluded.seq_end",
            params![
                segment_id(base.segments + i),
                session_id,
                seg.seq_start,
                seg.seq_end,
                seg.cwd,
                seg.model,
                seg.provider
            ],
        )?;
    }

    // Pre-assign message ids and build the uuid->id map for parent resolution.
    let mut msg_ids = Vec::with_capacity(parsed.messages.len());
    let mut uuid_to_id: HashMap<String, String> = HashMap::new();
    for m in &parsed.messages {
        let mid = det_id("m", &[session_id, &m.seq.to_string()]);
        if let Some(u) = &m.native_uuid {
            uuid_to_id.insert(u.clone(), mid.clone());
        }
        msg_ids.push(mid);
    }

    // Messages + parts.
    let mut part_ids: HashMap<(i64, i64), String> = HashMap::new();
    for (mi, m) in parsed.messages.iter().enumerate() {
        let mid = &msg_ids[mi];
        let segment_id = segment_id(m.segment_ix);
        let parent_id = match &m.parent_native_uuid {
            Some(u) => match uuid_to_id.get(u) {
                Some(id) => Some(id.clone()),
                None => archived_message_id(tx, session_id, u)?,
            },
            None => None,
        };
        tx.execute(
            "INSERT INTO message
                (id, session_id, segment_id, native_uuid, parent_id, parent_native_uuid, seq,
                 role, event_kind, is_sidechain, ts, model, token_input, token_output,
                 token_cache, stop_reason, source_artifact_id, source_offset)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
            params![
                mid,
                session_id,
                segment_id,
                m.native_uuid,
                parent_id,
                m.parent_native_uuid,
                m.seq,
                m.role.as_str(),
                m.event_kind.as_str(),
                m.is_sidechain,
                m.ts,
                m.model,
                m.tokens.input,
                m.tokens.output,
                m.tokens.cache,
                m.stop_reason,
                source_artifact_id,
                m.source_offset,
            ],
        )?;
        for p in &m.parts {
            let pid = det_id("p", &[mid, &p.ordinal.to_string()]);
            // An attachment body is stored once, in part_body, and the part
            // points at it; readers get it back through message_part_full.
            let body_hash = match (&p.content_json, p.kind.as_str()) {
                (Some(body), crate::compact::ATTACHMENT) => {
                    crate::compact::store_body(tx, &packer, body)?
                }
                _ => None,
            };
            // A tool result's payload is stored without the output it repeats
            // from `text` when the rule holds; checked below.
            let slim_json = match (p.kind.as_str(), &p.text, &p.content_json) {
                (crate::compact::TOOL_RESULT, Some(text), Some(content)) => {
                    crate::compact::slim_tool_output(text, content)
                }
                _ => None,
            };
            let inline_json = if body_hash.is_some() {
                None
            } else {
                slim_json.as_deref().or(p.content_json.as_deref())
            };
            tx.prepare_cached(
                "INSERT INTO message_part
                    (id, message_id, ordinal, kind, text, content_json, body_hash,
                     searchable, metadata_json)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            )?
            .execute(params![
                pid,
                mid,
                p.ordinal,
                p.kind.as_str(),
                packer.pack_opt(&crate::codec::PART_TEXT, p.text.as_deref()),
                packer.pack_opt(&crate::codec::PART_CONTENT, inline_json),
                body_hash,
                p.searchable,
                p.metadata_json,
            ])?;
            // Lossless is checked, not assumed: a slim payload that does not
            // read back byte-equal through message_part_full is stored whole.
            if let (Some(_), Some(original)) = (&slim_json, &p.content_json) {
                if !crate::compact::serves_exactly(tx, &pid, original)? {
                    tx.prepare_cached("UPDATE message_part SET content_json = ?2 WHERE id = ?1")?
                        .execute(params![
                            pid,
                            packer.pack(&crate::codec::PART_CONTENT, original)
                        ])?;
                }
            }

            // Scan every cleartext part for secrets. Index the text projection
            // only when the part is searchable (thinking is scanned, not
            // indexed); tool payload JSON is scanned but never indexed.
            let seg = segment_id.as_deref();
            if let Some(text) = &p.text {
                scan_and_project(
                    tx,
                    session_id,
                    seg,
                    "message_part",
                    &pid,
                    "text",
                    text,
                    p.searchable,
                    parsed.started_at,
                    agent_id,
                )?;
            }
            if let Some(content) = &p.content_json {
                scan_and_project(
                    tx,
                    session_id,
                    seg,
                    "message_part",
                    &pid,
                    "content_json",
                    content,
                    false,
                    parsed.started_at,
                    agent_id,
                )?;
            }
            part_ids.insert((m.seq, p.ordinal), pid);
        }
    }

    // Tool calls (the invocation part must exist to satisfy the NOT NULL FK).
    for tc in &parsed.tool_calls {
        let Some(call_part_id) = part_ids.get(&tc.call_ref) else {
            continue;
        };
        let result_part_id = tc.result_ref.as_ref().and_then(|r| part_ids.get(r));
        let tid = det_id("t", &[session_id, &tc.native_call_id]);
        tx.execute(
            "INSERT INTO tool_call
                (id, session_id, call_part_id, result_part_id, native_call_id, name,
                 input_json, output_text, is_error, duration_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                tid,
                session_id,
                call_part_id,
                result_part_id,
                tc.native_call_id,
                tc.name,
                packer.pack_opt(&crate::codec::TOOL_INPUT, tc.input_json.as_deref()),
                // The output is the result part's text; keep a copy only
                // when there is no result part to hold it.
                tc.output_text.as_ref().filter(|_| result_part_id.is_none()),
                tc.is_error,
                tc.duration_ms,
            ],
        )?;
    }

    // File events. A recorded patch payload is referenced from its staged blob
    // (byte-faithful; the diff itself lives in the content-addressed store).
    for (i, fe) in parsed.file_events.iter().enumerate() {
        let fid = det_id("f", &[session_id, &(base.file_events + i).to_string()]);
        // An event belongs to its call's segment. The call is in the archive
        // whether this pass inserted it or an earlier ingest did.
        let call = match &fe.tool_native_call_id {
            Some(native) => archived_call(tx, &det_id("t", &[session_id, native]))?,
            None => None,
        };
        let (tool_call_id, segment_id) = match call {
            Some((id, segment_id)) => (Some(id), segment_id),
            None => (None, segment_id(fe.segment_ix)),
        };
        let patch_blob_id = match patch_blobs.get(i).and_then(Option::as_ref) {
            Some(staged) => Some(BlobStore::reference(tx, staged, PATCH_MEDIA_TYPE)?),
            None => None,
        };
        // Content identity, for later landing lookups (`crate::landing`).
        //
        // Only for `create`, whose recorded payload *is* the resulting file, so
        // the oid genuinely addresses what the agent produced. An `edit` records
        // a diff or an old/new fragment; reconstructing its post-image needs the
        // pre-image, and hashing the file from disk here would address whatever
        // it contains now — attributing later human edits to the agent. Those
        // stay NULL, which the query side reads as "not assessed", never as
        // "did not land".
        let content_oid = match (fe.change_kind, fe.patch_text.as_deref()) {
            // `Create` (Codex) and `Write` (Claude Code) both record the whole
            // resulting file, so the oid genuinely addresses what the agent
            // produced. Claude never emits `Create`, so without `Write` here
            // every Claude file change would be invisible to landing forever.
            (
                crate::model::FileChangeKind::Create | crate::model::FileChangeKind::Write,
                Some(content),
            ) => Some(crate::landing::blob_oid(content.as_bytes())),
            _ => None,
        };
        tx.execute(
            "INSERT INTO file_event
                (id, session_id, segment_id, tool_call_id, path, change_kind, old_path,
                 lines_added, lines_removed, patch_blob_id, source, event_ts,
                 content_oid, content_oid_algo)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                fid,
                session_id,
                segment_id,
                tool_call_id,
                fe.path,
                fe.change_kind.as_str(),
                fe.old_path,
                fe.lines_added,
                fe.lines_removed,
                patch_blob_id,
                fe.source.as_str(),
                fe.event_ts,
                content_oid,
                content_oid
                    .as_ref()
                    .map(|_| crate::landing::CONTENT_OID_ALGO),
            ],
        )?;

        // Scan the recorded patch, index a redacted projection, and finalize the
        // blob's scan_state so it becomes available to search/export. A scanner
        // failure quarantines the patch: no projection, blob marked
        // `failed_quarantined` (SECRET_SCANNING.md §6).
        if let Some(patch) = &fe.patch_text {
            let outcome = scan_and_project(
                tx,
                session_id,
                segment_id.as_deref(),
                "file_event",
                &fid,
                "patch",
                patch,
                true,
                parsed.started_at,
                agent_id,
            )?;
            if let Some(blob_id) = &patch_blob_id {
                let state = match outcome {
                    ScanOutcome::Failed => "failed_quarantined",
                    ScanOutcome::Findings => "findings",
                    ScanOutcome::Clean => "clean",
                };
                tx.execute(
                    "UPDATE blob SET scan_state = ?2 WHERE id = ?1",
                    params![blob_id, state],
                )?;
            }
        }
    }

    // Agent-recorded git observations from segment context (branch/commit as the
    // agent stamped them; never labeled a captured session-time snapshot).
    // An open segment an append extends already has its observation.
    for (i, seg) in parsed.segments.iter().enumerate() {
        if seg.git_branch.is_none() && seg.git_commit_sha.is_none() {
            continue;
        }
        let ix = (base.segments + i).to_string();
        let gid = det_id("g", &[session_id, &ix]);
        // Store only the credential-free normalized remote; a recorded URL may
        // carry an embedded token and must never be persisted verbatim.
        let remote_url_norm = seg
            .git_remote_url
            .as_deref()
            .and_then(crate::git::normalize_remote_url);
        tx.execute(
            "INSERT INTO git_observation
                (id, session_id, segment_id, source, observed_at, temporal_confidence,
                 branch, commit_sha, remote_url_norm)
             VALUES (?1,?2,?3,'agent_recorded', unixepoch('now')*1000, 'near_event', ?4,?5,?6)
             ON CONFLICT(id) DO NOTHING",
            params![
                gid,
                session_id,
                det_id("seg", &[session_id, &ix]),
                seg.git_branch,
                seg.git_commit_sha,
                remote_url_norm,
            ],
        )?;
    }

    // Git filter projection, in the same transaction as the evidence it
    // projects (migration 0011). Enrichment refreshes it again once repository
    // identity is resolved; this pass makes agent-recorded branches and commits
    // searchable even for a session Lore never manages to enrich.
    crate::search::project_session_git(tx, session_id)?;
    Ok(())
}

/// The id of a message already in the archive, by its native uuid.
fn archived_message_id(tx: &Connection, session_id: &str, uuid: &str) -> Result<Option<String>> {
    Ok(tx
        .prepare_cached("SELECT id FROM message WHERE session_id = ?1 AND native_uuid = ?2")?
        .query_row(params![session_id, uuid], |r| r.get(0))
        .optional()?)
}

/// Persist lines appended after `from`: add their rows, fill in results for
/// calls parsed before them, and bring the session's aggregates to the new end.
fn append_rows(
    tx: &Connection,
    session_id: &str,
    agent_id: &str,
    from: &ParseCheckpoint,
    append: &ParsedAppend,
    source_artifact_id: &str,
    staged: &Staged,
) -> Result<()> {
    tx.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
    let patch_blobs = &staged.patches[..];
    let parsed = &append.session;
    let end = &append.checkpoint;
    tx.execute(
        "UPDATE agent_session SET
            title = ?2, ended_at = ?3, primary_model = ?4, message_count = ?5,
            tool_call_count = ?6, total_input_tokens = ?7, total_output_tokens = ?8,
            total_cache_tokens = ?9, parse_status = ?10, parse_note = ?11, agent_version = ?12,
            metadata_json = coalesce(?13, metadata_json)
         WHERE id = ?1",
        params![
            session_id,
            parsed.title,
            parsed.ended_at,
            parsed.primary_model,
            end.next_seq,
            i64::try_from(end.tool_call_count).unwrap_or(i64::MAX),
            end.total_tokens.input.or(end.message_tokens.input),
            end.total_tokens.output.or(end.message_tokens.output),
            end.total_tokens.cache.or(end.message_tokens.cache),
            parsed.status.as_str(),
            note_summary(end.note_count, end.first_note.as_deref()),
            parsed.agent_version,
            // A session a person started and a program resumed (`claude -p
            // --resume`) is marked from the appended lines; a mark is never
            // cleared.
            parsed.automated.then_some(AUTOMATED_METADATA),
        ],
    )?;

    // Only a native title is projected, so only a new one changes the index.
    let title_changed = from.native_title != end.native_title;
    if title_changed {
        tx.execute(
            "DELETE FROM search_document
             WHERE session_id = ?1 AND source_kind = 'session' AND source_id = ?1
               AND field = 'title'",
            [session_id],
        )?;
        tx.execute(
            "DELETE FROM secret_finding
             WHERE source_kind = 'session' AND source_id = ?1 AND field = 'title'",
            [session_id],
        )?;
    }
    let high_water = search_high_water(tx)?;
    if title_changed {
        project_title(tx, session_id, agent_id, parsed)?;
    }

    insert_rows(
        tx,
        session_id,
        agent_id,
        parsed,
        Some(source_artifact_id),
        patch_blobs,
        RowBase {
            segments: end.segment_count.saturating_sub(parsed.segments.len()),
            file_events: from.file_event_count,
        },
    )?;
    link_payloads(tx, session_id, staged)?;
    index_search_rows(tx, high_water)?;

    for result in &append.earlier_results {
        let (seq, ordinal) = result.result_ref;
        let message_id = det_id("m", &[session_id, &seq.to_string()]);
        tx.execute(
            "UPDATE tool_call SET result_part_id = ?2, output_text = NULL, is_error = ?3
             WHERE id = ?1",
            params![
                det_id("t", &[session_id, &result.native_call_id]),
                det_id("p", &[&message_id, &ordinal.to_string()]),
                result.is_error,
            ],
        )?;
    }

    tx.execute(
        "UPDATE session_source SET last_seq = COALESCE(?3, last_seq)
         WHERE session_id = ?1 AND source_artifact_id = ?2",
        params![
            session_id,
            source_artifact_id,
            parsed.messages.last().map(|m| m.seq)
        ],
    )?;
    Ok(())
}

/// Rows a session already has, answered from the archive. A query error marks
/// the answers unreliable so the caller parses the whole file instead.
struct ArchivedRows<'a> {
    conn: &'a Connection,
    session_id: &'a str,
    failed: Cell<bool>,
}

impl ArchivedRows<'_> {
    fn found<T>(&self, lookup: Result<Option<T>>) -> bool {
        lookup
            .unwrap_or_else(|_| {
                self.failed.set(true);
                None
            })
            .is_some()
    }
}

impl ArchivedSession for ArchivedRows<'_> {
    fn has_message(&self, native_uuid: &str) -> bool {
        self.found(archived_message_id(self.conn, self.session_id, native_uuid))
    }

    fn has_tool_call(&self, native_call_id: &str) -> bool {
        let id = det_id("t", &[self.session_id, native_call_id]);
        self.found(archived_call(self.conn, &id))
    }
}

/// An archived tool call's id and the segment of the message that invoked it.
fn archived_call(tx: &Connection, call_id: &str) -> Result<Option<(String, Option<String>)>> {
    Ok(tx
        .prepare_cached(
            "SELECT t.id, m.segment_id FROM tool_call t
             JOIN message_part p ON p.id = t.call_part_id
             JOIN message m ON m.id = p.message_id
             WHERE t.id = ?1",
        )?
        .query_row([call_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

fn session_token_totals(parsed: &ParsedSession) -> crate::model::Tokens {
    crate::model::Tokens {
        input: parsed
            .total_tokens
            .input
            .or_else(|| sum_message_tokens(parsed, |tokens| tokens.input)),
        output: parsed
            .total_tokens
            .output
            .or_else(|| sum_message_tokens(parsed, |tokens| tokens.output)),
        cache: parsed
            .total_tokens
            .cache
            .or_else(|| sum_message_tokens(parsed, |tokens| tokens.cache)),
    }
}

fn sum_message_tokens(
    parsed: &ParsedSession,
    field: impl Fn(crate::model::Tokens) -> Option<i64>,
) -> Option<i64> {
    let mut seen = false;
    let total = parsed.messages.iter().fold(0_i64, |sum, message| {
        let value = field(message.tokens);
        if value.is_some() {
            seen = true;
        }
        sum.saturating_add(value.unwrap_or(0))
    });
    seen.then_some(total)
}

/// A bounded, content-free note summarizing parser diagnostics.
fn parse_note(parsed: &ParsedSession) -> Option<String> {
    if let Some(n) = &parsed.note {
        return Some(bounded(n));
    }
    note_summary(
        parsed.notes.len(),
        parsed.notes.first().map(|n| n.message.as_str()),
    )
}

fn note_summary(count: usize, first: Option<&str>) -> Option<String> {
    let first = first.filter(|_| count > 0)?;
    Some(bounded(&format!("{count} parser note(s); first: {first}")))
}

fn bounded(s: &str) -> String {
    s.chars().take(500).collect()
}

/// What a secret scan of one cleartext field concluded. A `Failed` scan
/// quarantines the content (SECRET_SCANNING.md §6): no findings are recorded,
/// no projection is indexed, and a recorded-patch blob is marked
/// `failed_quarantined` — the field is unavailable to search/export but the
/// rest of the session persists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanOutcome {
    Clean,
    Findings,
    Failed,
}

/// Scan one cleartext field for secrets before it can be indexed or exported.
/// Records a `secret_finding` per detection (offsets + rule + severity + a keyed
/// fingerprint — never a second cleartext copy) and, when `index` is set, writes
/// a **redacted** `SearchDocument` projection so a flagged span never reaches
/// FTS. On a scanner failure the field is quarantined and [`ScanOutcome::Failed`]
/// is returned; the session is not failed.
#[allow(clippy::too_many_arguments)] // a projection target is naturally several fields
fn scan_and_project(
    tx: &Connection,
    session_id: &str,
    segment_id: Option<&str>,
    source_kind: &str,
    source_id: &str,
    field: &str,
    text: &str,
    index: bool,
    // Session-level sort/filter keys denormalized onto the projection so the
    // ranked search page can order/limit before joining agent_session (0007).
    started_at: Option<i64>,
    agent_id: &str,
) -> Result<ScanOutcome> {
    let findings = match crate::secrets::scan(text) {
        Ok(findings) => findings,
        Err(_) => return Ok(ScanOutcome::Failed),
    };
    for (i, finding) in findings.iter().enumerate() {
        let fid = det_id("sf", &[source_id, field, &i.to_string()]);
        tx.execute(
            "INSERT INTO secret_finding
                (id, session_id, source_kind, source_id, field, rule, span_start, span_end,
                 severity, value_fingerprint, disposition, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'redacted', unixepoch('now')*1000)",
            params![
                fid,
                session_id,
                source_kind,
                source_id,
                field,
                finding.rule,
                i64::try_from(finding.start).unwrap_or(i64::MAX),
                i64::try_from(finding.end).unwrap_or(i64::MAX),
                finding.severity.as_str(),
                finding.fingerprint(text),
            ],
        )?;
    }
    if index {
        let redacted = crate::secrets::redact(text, &findings);
        tx.execute(
            "INSERT INTO search_document
                (session_id, segment_id, source_kind, source_id, field, ordinal, redacted_text,
                 started_at, agent_id, created_at)
             VALUES (?1,?2,?3,?4,?5,0,?6,?7,?8, unixepoch('now')*1000)",
            params![
                session_id,
                segment_id,
                source_kind,
                source_id,
                field,
                redacted,
                started_at,
                agent_id
            ],
        )?;
    }
    Ok(if findings.is_empty() {
        ScanOutcome::Clean
    } else {
        ScanOutcome::Findings
    })
}

/// Deterministic opaque id from a prefix and stable natural-key parts.
pub(crate) fn det_id(prefix: &str, parts: &[&str]) -> String {
    crate::hash::det_id(prefix, parts)
}

// ── Recoverable source-file ingest ──────────────────────────────────────────

/// How a source file changed since the last successful ingest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeClass {
    New,
    Unchanged,
    Appended,
    Rewritten,
    Truncated,
}

/// Outcome of ingesting one source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// Content hash unchanged; nothing re-parsed.
    Skipped,
    Ingested {
        session_id: String,
        source_artifact_id: String,
        generation: i64,
        change: ChangeClass,
    },
}

/// Content-free classification for a source that could not be ingested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestFailureKind {
    AdapterNotRegistered,
    SourceFailed,
}

/// One failed source. The local path is retained for an actionable UI; no
/// source content or parser/SQLite detail is copied into the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestFailure {
    pub agent_id: &'static str,
    pub path: PathBuf,
    pub kind: IngestFailureKind,
}

/// Result of one sequential discovery-to-ingest pass. M3 replaces the
/// sequential loop with a bounded durable job queue while preserving this
/// per-source failure isolation contract.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    pub ingested: Vec<IngestOutcome>,
    pub skipped: usize,
    pub failures: Vec<IngestFailure>,
}

impl IngestReport {
    #[must_use]
    pub fn processed(&self) -> usize {
        self.ingested.len() + self.skipped + self.failures.len()
    }
}

/// Route discovered sessions to their registered adapters and ingest each in
/// its own transaction. One unreadable or malformed source does not stop peers.
#[must_use]
pub fn ingest_discovered(
    conn: &Connection,
    registry: &AdapterRegistry,
    sessions: &[SessionRef],
    blobs: &BlobStore,
) -> IngestReport {
    let mut report = IngestReport::default();
    for source in sessions {
        let Some(adapter) = registry.get(source.agent.0) else {
            report.failures.push(IngestFailure {
                agent_id: source.agent.0,
                path: source.path.clone(),
                kind: IngestFailureKind::AdapterNotRegistered,
            });
            continue;
        };
        match ingest_file(conn, adapter, &source.path, blobs) {
            Ok(IngestOutcome::Skipped) => report.skipped += 1,
            Ok(outcome) => report.ingested.push(outcome),
            Err(_) => report.failures.push(IngestFailure {
                agent_id: source.agent.0,
                path: source.path.clone(),
                kind: IngestFailureKind::SourceFailed,
            }),
        }
    }
    report
}

struct SourceRow {
    id: String,
    size: i64,
    full_hash: Option<String>,
    prefix_hash: Option<String>,
    generation: i64,
    parser_version: Option<String>,
    ingest_state: Option<String>,
    resume_json: Option<String>,
    /// The source supports at least one session.
    linked: bool,
}

impl SourceRow {
    /// The user forgot the session this source supported. Forget marks the
    /// source; an archive forgotten before it did shows an `ok` source that
    /// supports no session, since ingest links every source it parses.
    fn forgotten(&self) -> bool {
        match self.ingest_state.as_deref() {
            Some(FORGOTTEN) => true,
            Some("ok") => !self.linked,
            _ => false,
        }
    }
}

struct SourceSnapshot {
    path: String,
    native_file_id: Option<String>,
    size: i64,
    mtime: Option<i64>,
    full_hash: String,
    prefix_hash: String,
    last_offset: i64,
    last_line: i64,
    /// `full_hash` of the bytes the last ingest saw, when the file still has
    /// that many. Equal to that ingest's `full_hash` only if they are unchanged.
    hash_through_previous_size: Option<String>,
}

struct SessionSourceRow {
    artifact_id: String,
    first_seq: Option<i64>,
    last_seq: Option<i64>,
}

/// Maximum source file size in bytes (64 MiB) that Lore will load into memory for full parsing.
/// Files exceeding this cap degrade gracefully to `partial` with a content-free note.
pub const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// Discover, classify, parse, and persist one source file recoverably.
///
/// Idempotent by construction: a changed file is fully re-parsed and its session
/// rows are replaced, so append / truncate / rewrite all converge to the correct
/// state. The exception is an append whose earlier bytes are provably the ones
/// the last ingest parsed: only the new lines are parsed and only their rows
/// are added, from the parser checkpoint that ingest stored. Classification
/// (via size + a prefix hash) drives generation bumps and lets an unchanged
/// file be skipped without re-parsing. Source-artifact tracking, the session
/// rows, the session↔source link, and the checkpoint all commit in one
/// transaction.
pub fn ingest_file(
    conn: &Connection,
    adapter: &dyn AgentAdapter,
    path: &Path,
    blobs: &BlobStore,
) -> Result<IngestOutcome> {
    let meta = std::fs::metadata(path).map_err(|_| StorageError::Io)?;
    let is_oversized = meta.len() > MAX_SOURCE_BYTES;
    let agent_id = adapter.id().0;
    let path_str = path.to_string_lossy();
    let by_path = find_source_by_path(conn, agent_id, &path_str)?;

    let (content, snapshot, partial_note) = if is_oversized {
        // Parse a bounded prefix (cut at a complete line) so a multi-hundred-MiB
        // rollout still yields its earliest messages rather than nothing; the
        // session is marked partial and the note says how much was left out (F6).
        let content = read_bounded_content(path, MAX_SOURCE_BYTES).map_err(|_| StorageError::Io)?;
        let snap = oversized_source_snapshot(path, &meta, content.as_bytes());
        let note = oversized_note(&meta, content.len());
        (content, snap, Some(note))
    } else {
        let bytes = std::fs::read(path).map_err(|_| StorageError::Io)?;
        let previous_size = by_path.as_ref().and_then(|r| usize::try_from(r.size).ok());
        let snap = source_snapshot(path, &meta, &bytes, previous_size);
        match String::from_utf8(bytes) {
            Ok(content) => (content, snap, None),
            Err(error) if error.utf8_error().error_len().is_none() && snap.last_offset > 0 => {
                // A writer may stop between the bytes of a character. Keep complete
                // records visible and fingerprint every byte for the next wake.
                let mut bytes = error.into_bytes();
                bytes.truncate(usize::try_from(snap.last_offset).map_err(|_| StorageError::Io)?);
                let records = String::from_utf8(bytes).map_err(|_| StorageError::Io)?;
                (
                    records,
                    snap,
                    Some("incomplete UTF-8 in final record".into()),
                )
            }
            Err(_) => return Err(StorageError::Io),
        }
    };

    let prev = match by_path {
        Some(row) => Some(row),
        None => find_source_by_native_id(
            conn,
            agent_id,
            snapshot.native_file_id.as_deref(),
            &snapshot.full_hash,
        )?,
    };

    let (artifact_id, generation, change) = match &prev {
        None => (
            det_id(
                "sa",
                &[
                    agent_id,
                    snapshot.native_file_id.as_deref().unwrap_or(&snapshot.path),
                    &snapshot.path,
                ],
            ),
            0,
            ChangeClass::New,
        ),
        // A forgotten source stays skipped while it exists, at any parser
        // version and whatever the agent writes to it after the forget
        // (`forget::forget_session`). Skipping leaves its state forgotten.
        Some(row)
            if row.forgotten()
                || (row.full_hash.as_deref() == Some(snapshot.full_hash.as_str())
                    && row.parser_version.as_deref() == Some(PARSER_VERSION)
                    && row.ingest_state.as_deref() == Some("ok")) =>
        {
            // Forgotten or unchanged: refresh stat/alias only, no re-parse.
            let _write = crate::storage::write_lock();
            let tx = conn.unchecked_transaction()?;
            update_source(&tx, &row.id, &snapshot, row.generation)?;
            add_path_alias(&tx, &row.id, &snapshot.path)?;
            tx.commit()?;
            return Ok(IngestOutcome::Skipped);
        }
        Some(row) => {
            let same_content = row.full_hash.as_deref() == Some(snapshot.full_hash.as_str());
            let appended = !same_content && is_append(row, content.as_bytes());
            let change = if same_content {
                ChangeClass::Unchanged
            } else if appended {
                ChangeClass::Appended
            } else if snapshot.size < row.size {
                ChangeClass::Truncated
            } else {
                ChangeClass::Rewritten
            };
            let generation = if same_content || appended {
                row.generation
            } else {
                row.generation + 1
            };
            (row.id.clone(), generation, change)
        }
    };

    let fallback = adapter.session_key(path);

    if let (Some(row), ChangeClass::Appended, None) = (&prev, change, &partial_note) {
        let source = AppendSource {
            row,
            content: &content,
            snapshot: &snapshot,
            fallback: &fallback,
        };
        if let Some(outcome) = ingest_append(conn, adapter, &source, blobs)? {
            return Ok(outcome);
        }
    }

    let (mut parsed, checkpoint) = adapter.parse_checkpointed(&content, &fallback);
    if let Some(note) = partial_note {
        parsed.note_partial(note);
    }
    let resume = checkpoint.filter(|_| ends_on_line(&snapshot));

    // Stage blob files before opening the transaction (DATA_MODEL.md §3).
    let patch_blobs = stage_blobs(blobs, &mut parsed)?;

    // Serialize with other archive writers (UI folder writes, forget, settings)
    // so the two connections never contend on SQLite's write lock. Taken after
    // parse and blob staging so file I/O stays outside the lock.
    let _write = crate::storage::write_lock();
    let tx = conn.unchecked_transaction()?;
    if forgotten_since_read(&tx, &artifact_id)? {
        discard_staged(&tx, blobs, &patch_blobs)?;
        return Ok(IngestOutcome::Skipped);
    }
    let target_session_id = session_id_for(agent_id, &parsed);
    let left_folder = if prev.is_some() {
        save_left_captures(&tx, &artifact_id, &target_session_id)?;
        detach_reassigned_source(&tx, &artifact_id, &target_session_id)?
    } else {
        None
    };
    let session_id = persist_rows(
        &tx,
        agent_id,
        adapter.metadata().display_name,
        &parsed,
        Some(&artifact_id),
        &patch_blobs,
    )?;
    // The session this source left is gone; keep what it held filed unless
    // the session it moved to has a folder of its own.
    if let Some((folder_id, added_at)) = left_folder {
        tx.execute(
            "INSERT OR IGNORE INTO session_folder (session_id, folder_id, added_at)
             VALUES (?1,?2,?3)",
            params![session_id, folder_id, added_at],
        )?;
    }
    if prev.is_some() {
        carry_left_captures(&tx, &session_id)?;
    }

    if prev.is_none() {
        insert_source(&tx, &artifact_id, agent_id, &snapshot, generation)?;
    } else {
        update_source(&tx, &artifact_id, &snapshot, generation)?;
    }
    add_path_alias(&tx, &artifact_id, &snapshot.path)?;

    tx.execute(
        "INSERT INTO session_source (session_id, source_artifact_id, first_seq, last_seq)
         VALUES (?1,?2,?3,?4)
         ON CONFLICT(session_id, source_artifact_id) DO UPDATE SET
            first_seq = excluded.first_seq, last_seq = excluded.last_seq",
        params![
            session_id,
            artifact_id,
            parsed.messages.first().map(|m| m.seq),
            parsed.messages.last().map(|m| m.seq),
        ],
    )?;
    write_ingest_state(&tx, &artifact_id, generation, &snapshot, resume.as_ref())?;
    tx.commit()?;

    Ok(IngestOutcome::Ingested {
        session_id,
        source_artifact_id: artifact_id,
        generation,
        change,
    })
}

/// An appended source and what the last ingest recorded for it.
struct AppendSource<'a> {
    row: &'a SourceRow,
    content: &'a str,
    snapshot: &'a SourceSnapshot,
    fallback: &'a str,
}

/// Parse and persist only the lines appended since the last ingest. Returns
/// the outcome, or `None` when the archive does not provably hold what that
/// ingest's checkpoint describes, or the new lines change earlier rows; the
/// caller then parses the whole file.
fn ingest_append(
    conn: &Connection,
    adapter: &dyn AgentAdapter,
    source: &AppendSource<'_>,
    blobs: &BlobStore,
) -> Result<Option<IngestOutcome>> {
    let row = source.row;
    let Some(from) = row
        .resume_json
        .as_deref()
        .and_then(ParseCheckpoint::from_json)
    else {
        return Ok(None);
    };
    // The checkpoint must sit at the end of exactly the bytes it parsed, and
    // those bytes must be unchanged, not just their 4 KiB prefix.
    let parsed_bytes_unchanged = row.parser_version.as_deref() == Some(PARSER_VERSION)
        && row.ingest_state.as_deref() == Some("ok")
        && from.offset == row.size
        && row.full_hash.is_some()
        && row.full_hash == source.snapshot.hash_through_previous_size;
    let tail = usize::try_from(row.size)
        .ok()
        .and_then(|n| source.content.get(n..));
    let (true, Some(tail)) = (parsed_bytes_unchanged, tail) else {
        return Ok(None);
    };
    let Some(session_id) = sole_session(conn, &row.id, from.next_seq)? else {
        return Ok(None);
    };

    let archived = ArchivedRows {
        conn,
        session_id: &session_id,
        failed: Cell::new(false),
    };
    let Some(append) = adapter.parse_append(&from, tail, source.fallback, &archived) else {
        return Ok(None);
    };
    // Search rows carry the session start, and the session id names the rows.
    let agent_id = adapter.id().0;
    if archived.failed.get()
        || session_id_for(agent_id, &append.session) != session_id
        || append.session.started_at != from.started_at
    {
        return Ok(None);
    }

    let mut append = append;
    let patch_blobs = stage_blobs(blobs, &mut append.session)?;
    let _write = crate::storage::write_lock();
    let tx = conn.unchecked_transaction()?;
    if forgotten_since_read(&tx, &row.id)? {
        discard_staged(&tx, blobs, &patch_blobs)?;
        return Ok(Some(IngestOutcome::Skipped));
    }
    append_rows(
        &tx,
        &session_id,
        agent_id,
        &from,
        &append,
        &row.id,
        &patch_blobs,
    )?;
    update_source(&tx, &row.id, source.snapshot, row.generation)?;
    add_path_alias(&tx, &row.id, &source.snapshot.path)?;
    let resume = ends_on_line(source.snapshot).then_some(&append.checkpoint);
    write_ingest_state(&tx, &row.id, row.generation, source.snapshot, resume)?;
    tx.commit()?;
    Ok(Some(IngestOutcome::Ingested {
        session_id,
        source_artifact_id: row.id.clone(),
        generation: row.generation,
        change: ChangeClass::Appended,
    }))
}

/// The session `source_artifact_id` alone feeds, when it holds `message_count`
/// messages. A session another source also feeds may hold that source's rows.
fn sole_session(
    conn: &Connection,
    source_artifact_id: &str,
    message_count: i64,
) -> Result<Option<String>> {
    let mut statement = conn.prepare(
        "SELECT s.id FROM session_source ss
         JOIN agent_session s ON s.id = ss.session_id
         WHERE ss.source_artifact_id = ?1 AND s.message_count = ?2
           AND (SELECT count(*) FROM session_source o WHERE o.session_id = s.id) = 1",
    )?;
    let mut sessions = statement
        .query_map(params![source_artifact_id, message_count], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(if sessions.len() == 1 {
        sessions.pop()
    } else {
        None
    })
}

/// Whether a forget marked the source after ingest read its state. That read
/// and the parse run outside the write lock, so a forget can commit between
/// them and the write that would bring the session back.
fn forgotten_since_read(tx: &Connection, source_artifact_id: &str) -> Result<bool> {
    let state: Option<String> = tx
        .query_row(
            "SELECT state FROM ingest_state WHERE source_artifact_id = ?1",
            [source_artifact_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(state.as_deref() == Some(FORGOTTEN))
}

/// Delete the files staged for a write a forget preempted, except those a
/// `blob` row names: the same content may belong to another session. The
/// caller holds the write lock, so no row can appear while this checks.
fn discard_staged(tx: &Connection, blobs: &BlobStore, staged: &Staged) -> Result<()> {
    let payloads = staged.payloads.iter().map(|moved| &moved.staged);
    for file in staged.patches.iter().flatten().chain(payloads) {
        let referenced: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM blob WHERE content_hash = ?1)",
            [file.content_hash()],
            |r| r.get(0),
        )?;
        if !referenced {
            blobs.remove(file.relpath())?;
        }
    }
    Ok(())
}

/// A checkpoint is only resumable at a line boundary: a partial last line is
/// parsed again whole once the agent finishes writing it.
fn ends_on_line(snapshot: &SourceSnapshot) -> bool {
    snapshot.last_offset == snapshot.size
}

fn write_ingest_state(
    tx: &Connection,
    source_artifact_id: &str,
    generation: i64,
    snapshot: &SourceSnapshot,
    resume: Option<&ParseCheckpoint>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO ingest_state
            (source_artifact_id, generation, last_offset, last_line, prefix_hash,
             parser_version, state, updated_at, resume_json)
         VALUES (?1,?2,?3,?4,?5,?6,'ok', unixepoch('now')*1000, ?7)
         ON CONFLICT(source_artifact_id) DO UPDATE SET
            generation = excluded.generation, last_offset = excluded.last_offset,
            last_line = excluded.last_line, prefix_hash = excluded.prefix_hash,
            parser_version = excluded.parser_version, state = 'ok',
            updated_at = excluded.updated_at, resume_json = excluded.resume_json",
        params![
            source_artifact_id,
            generation,
            snapshot.last_offset,
            snapshot.last_line,
            snapshot.prefix_hash,
            PARSER_VERSION,
            resume.map(ParseCheckpoint::to_json),
        ],
    )?;
    Ok(())
}

fn session_id_for(agent_id: &str, parsed: &ParsedSession) -> String {
    let natural_key = parsed
        .native_session_id
        .as_deref()
        .unwrap_or(&parsed.dedupe_key);
    det_id("s", &[agent_id, natural_key])
}

fn session_sources(tx: &Connection, session_id: &str) -> Result<Vec<SessionSourceRow>> {
    let mut statement = tx.prepare_cached(
        "SELECT source_artifact_id, first_seq, last_seq
         FROM session_source WHERE session_id = ?1",
    )?;
    let rows = statement
        .query_map([session_id], |row| {
            Ok(SessionSourceRow {
                artifact_id: row.get(0)?,
                first_seq: row.get(1)?,
                last_seq: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Save Lore's git captures on the sessions a source is about to leave, with
/// the cwd of the segment each one describes. Detaching can delete those
/// sessions and their evidence.
fn save_left_captures(
    tx: &Connection,
    source_artifact_id: &str,
    target_session_id: &str,
) -> Result<()> {
    tx.execute_batch("DROP TABLE IF EXISTS temp.left_capture;")?;
    tx.execute(
        "CREATE TEMP TABLE left_capture AS
         SELECT g.*, seg.cwd AS cwd FROM git_observation g
         JOIN session_segment seg ON seg.id = g.segment_id
         JOIN session_source ss ON ss.session_id = g.session_id
         WHERE ss.source_artifact_id = ?1 AND ss.session_id <> ?2
           AND g.source = 'lore_captured'",
        params![source_artifact_id, target_session_id],
    )?;
    Ok(())
}

/// Carry a saved capture to each segment of `session_id` that runs in the same
/// cwd and has no repository yet, under the id enrichment gives that segment.
/// Enrichment then keeps its first `observed_at` while it finds the same
/// branch and commit.
fn carry_left_captures(tx: &Connection, session_id: &str) -> Result<()> {
    let pairs = {
        let mut stmt = tx.prepare(
            "SELECT seg.id, k.id FROM session_segment seg
             JOIN temp.left_capture k ON k.cwd = seg.cwd
             WHERE seg.session_id = ?1 AND seg.repository_id IS NULL
             ORDER BY k.observed_at, k.id",
        )?;
        let rows = stmt
            .query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        rows
    };
    for (segment_id, kept_id) in &pairs {
        tx.execute(
            "INSERT OR IGNORE INTO git_observation
                (id, session_id, segment_id, source, observed_at, temporal_confidence,
                 branch, commit_sha, commit_subject, is_dirty, ahead, behind,
                 changed_files_json)
             SELECT ?1, ?2, ?3, source, observed_at, temporal_confidence,
                    branch, commit_sha, commit_subject, is_dirty, ahead, behind,
                    changed_files_json
             FROM temp.left_capture WHERE id = ?4",
            params![
                det_id("gc", &[session_id, segment_id]),
                session_id,
                segment_id,
                kept_id
            ],
        )?;
    }
    tx.execute_batch("DROP TABLE temp.left_capture;")?;
    if !pairs.is_empty() {
        crate::search::project_session_git(tx, session_id)?;
    }
    Ok(())
}

/// If a physical source is rewritten into a different native session, detach
/// it from the old logical session and remove that session only when no other
/// source still supports it. Returns the folder a removed session was filed
/// in, for the session the source moves to. An old session that keeps another
/// source keeps its folder.
fn detach_reassigned_source(
    tx: &Connection,
    source_artifact_id: &str,
    target_session_id: &str,
) -> Result<Option<(String, i64)>> {
    let old_session_ids = {
        let mut statement = tx.prepare(
            "SELECT session_id FROM session_source
             WHERE source_artifact_id = ?1 AND session_id <> ?2",
        )?;
        let rows = statement
            .query_map(params![source_artifact_id, target_session_id], |row| {
                row.get(0)
            })?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        rows
    };

    let mut folder = None;
    let mut old_bodies = Vec::new();
    for old_session_id in old_session_ids {
        tx.execute(
            "DELETE FROM session_source WHERE session_id = ?1 AND source_artifact_id = ?2",
            params![old_session_id, source_artifact_id],
        )?;
        let remaining: i64 = tx.query_row(
            "SELECT count(*) FROM session_source WHERE session_id = ?1",
            [&old_session_id],
            |row| row.get(0),
        )?;
        if remaining == 0 {
            if folder.is_none() {
                folder = tx
                    .query_row(
                        "SELECT folder_id, added_at FROM session_folder WHERE session_id = ?1",
                        [&old_session_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
            }
            old_bodies.extend(crate::compact::session_body_hashes(tx, &old_session_id)?);
            tx.execute("DELETE FROM agent_session WHERE id = ?1", [&old_session_id])?;
        }
    }
    crate::compact::delete_orphan_bodies(tx, &old_bodies)?;
    Ok(folder)
}

fn source_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SourceRow> {
    Ok(SourceRow {
        id: r.get(0)?,
        size: r.get(1)?,
        full_hash: r.get(2)?,
        prefix_hash: r.get(3)?,
        generation: r.get(4)?,
        parser_version: r.get(5)?,
        ingest_state: r.get(6)?,
        resume_json: r.get(7)?,
        linked: r.get(8)?,
    })
}

fn find_source_by_path(conn: &Connection, agent_id: &str, path: &str) -> Result<Option<SourceRow>> {
    conn.query_row(
        "SELECT sa.id, sa.size, sa.full_hash, sa.prefix_hash, sa.generation,
                ist.parser_version, ist.state, ist.resume_json,
                EXISTS (SELECT 1 FROM session_source ss WHERE ss.source_artifact_id = sa.id)
         FROM source_artifact sa
         LEFT JOIN ingest_state ist ON ist.source_artifact_id = sa.id
         WHERE sa.agent_id = ?1 AND sa.current_path = ?2",
        params![agent_id, path],
        source_row,
    )
    .optional()
    .map_err(StorageError::from)
}

/// A moved source: same file identity and content, new path.
fn find_source_by_native_id(
    conn: &Connection,
    agent_id: &str,
    native_file_id: Option<&str>,
    full_hash: &str,
) -> Result<Option<SourceRow>> {
    let Some(fid) = native_file_id else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT sa.id, sa.size, sa.full_hash, sa.prefix_hash, sa.generation,
                ist.parser_version, ist.state, ist.resume_json,
                EXISTS (SELECT 1 FROM session_source ss WHERE ss.source_artifact_id = sa.id)
         FROM source_artifact sa
         LEFT JOIN ingest_state ist ON ist.source_artifact_id = sa.id
         WHERE sa.agent_id = ?1 AND sa.native_file_id = ?2 AND sa.full_hash = ?3
         ORDER BY sa.last_seen_at DESC LIMIT 1",
        params![agent_id, fid, full_hash],
        source_row,
    )
    .optional()
    .map_err(StorageError::from)
}

fn insert_source(
    tx: &Connection,
    id: &str,
    agent_id: &str,
    snapshot: &SourceSnapshot,
    generation: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO source_artifact
            (id, agent_id, current_path, native_file_id, size, mtime, full_hash,
             prefix_hash, generation, state, first_seen_at, last_seen_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'active',
                 unixepoch('now')*1000, unixepoch('now')*1000)",
        params![
            id,
            agent_id,
            snapshot.path,
            snapshot.native_file_id,
            snapshot.size,
            snapshot.mtime,
            snapshot.full_hash,
            snapshot.prefix_hash,
            generation
        ],
    )?;
    Ok(())
}

fn update_source(
    tx: &Connection,
    id: &str,
    snapshot: &SourceSnapshot,
    generation: i64,
) -> Result<()> {
    tx.execute(
        "UPDATE source_artifact SET
            current_path = ?2, native_file_id = ?3, size = ?4, mtime = ?5,
            full_hash = ?6, prefix_hash = ?7, generation = ?8, state = 'active',
            last_seen_at = unixepoch('now')*1000
         WHERE id = ?1",
        params![
            id,
            snapshot.path,
            snapshot.native_file_id,
            snapshot.size,
            snapshot.mtime,
            snapshot.full_hash,
            snapshot.prefix_hash,
            generation
        ],
    )?;
    Ok(())
}

fn add_path_alias(tx: &Connection, source_artifact_id: &str, path: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO source_artifact_path (source_artifact_id, path, first_seen_at, last_seen_at)
         VALUES (?1, ?2, unixepoch('now')*1000, unixepoch('now')*1000)
         ON CONFLICT(source_artifact_id, path) DO UPDATE SET last_seen_at = unixepoch('now')*1000",
        params![source_artifact_id, path],
    )?;
    Ok(())
}

fn read_prefix(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(max_bytes);
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Read the first `max_bytes` of `path`, truncated to a complete line boundary,
/// as UTF-8. A multi-hundred-MiB rollout still yields its earliest messages
/// rather than an empty session; the caller marks the parse partial (F6).
fn read_bounded_content(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut bytes = read_prefix(path, usize::try_from(max_bytes).unwrap_or(usize::MAX))?;
    // Cut at the last complete line so the JSONL prefix parses cleanly. `\n` is
    // a single byte that never appears inside a multi-byte UTF-8 sequence, so
    // this is always a valid char boundary too.
    //
    // With NO newline in the prefix the file is one line longer than the cap —
    // a single enormous message. There is no complete line to keep, so yield
    // nothing rather than cutting mid-character: slicing at `bytes.len()` could
    // split a code point and surface as "source is not UTF-8", which would be a
    // lie about a perfectly valid file. An empty prefix degrades the session to
    // `partial` with the oversized note, which is the honest outcome.
    let end = match bytes.iter().rposition(|&b| b == b'\n') {
        Some(i) => i + 1,
        None => 0,
    };
    bytes.truncate(end); // truncate in place; a copy here would double peak RSS
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "source is not UTF-8"))
}

/// Human-readable truncation note for an oversized source (F6): states the real
/// size and how much of it was indexed, so the user can tell data was left out
/// and roughly how much.
fn oversized_note(meta: &std::fs::Metadata, indexed_bytes: usize) -> String {
    let cap_mib = MAX_SOURCE_BYTES / (1024 * 1024);
    let size_mib = meta.len() as f64 / (1024.0 * 1024.0);
    let indexed_mib = indexed_bytes as f64 / (1024.0 * 1024.0);
    format!(
        "source file is {size_mib:.1} MiB, exceeding the {cap_mib} MiB cap; indexed only the first {indexed_mib:.1} MiB"
    )
}

fn oversized_source_snapshot(
    path: &Path,
    meta: &std::fs::Metadata,
    indexed_bytes: &[u8],
) -> SourceSnapshot {
    let (prefix, rest) = indexed_bytes.split_at(indexed_bytes.len().min(PREFIX_BYTES));
    let mut hash = crate::hash::Fnv1a64::new();
    hash.update(prefix);
    let prefix_hash = hash.finish_hex();
    // The first 4 KiB alone cannot prove the indexed records are unchanged.
    hash.update(rest);
    let full_hash = fnv1a_hex(
        format!(
            "{}:{}:{}",
            meta.len(),
            mtime_ms(meta).unwrap_or(0),
            hash.finish_hex()
        )
        .as_bytes(),
    );
    SourceSnapshot {
        path: path.to_string_lossy().into_owned(),
        native_file_id: file_id(meta),
        size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        mtime: mtime_ms(meta),
        full_hash,
        prefix_hash,
        last_offset: 0,
        last_line: 0,
        hash_through_previous_size: None,
    }
}

fn source_snapshot(
    path: &Path,
    meta: &std::fs::Metadata,
    bytes: &[u8],
    previous_size: Option<usize>,
) -> SourceSnapshot {
    let (full_hash, prefix_hash, last_offset, last_line, hash_through_previous_size) =
        fingerprint_and_checkpoint(bytes, previous_size);
    SourceSnapshot {
        path: path.to_string_lossy().into_owned(),
        native_file_id: file_id(meta),
        // The bytes read, not the earlier stat: an agent can append between
        // the two, and the size must describe what the hashes and the
        // checkpoint cover.
        size: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
        mtime: mtime_ms(meta),
        full_hash,
        prefix_hash,
        last_offset,
        last_line,
        hash_through_previous_size,
    }
}

/// Compute both source fingerprints and the complete-record checkpoint in one
/// traversal. Changed multi-megabyte sessions are commonly append-only; avoid
/// walking their full history separately for hashing and newline accounting.
/// The same pass yields the full hash of the first `mark` bytes, which proves
/// an append left the earlier bytes alone.
fn fingerprint_and_checkpoint(
    bytes: &[u8],
    mark: Option<usize>,
) -> (String, String, i64, i64, Option<String>) {
    let mut full = crate::hash::Fnv1a64::new();
    let mut prefix = crate::hash::Fnv1a64::new();
    let mut last_offset = 0usize;
    let mut complete_lines = 0usize;
    let mut at_mark = None;

    for (index, byte) in bytes.iter().copied().enumerate() {
        if Some(index) == mark {
            at_mark = Some(full);
        }
        full.update_byte(byte);
        if index < PREFIX_BYTES {
            prefix.update_byte(byte);
        }
        if byte == b'\n' {
            last_offset = index.saturating_add(1);
            complete_lines = complete_lines.saturating_add(1);
        }
    }
    if mark == Some(bytes.len()) {
        at_mark = Some(full);
    }

    (
        full.finish_hex(),
        prefix.finish_hex(),
        i64::try_from(last_offset).unwrap_or(i64::MAX),
        i64::try_from(complete_lines).unwrap_or(i64::MAX),
        at_mark.map(crate::hash::Fnv1a64::finish_hex),
    )
}

fn is_append(previous: &SourceRow, current: &[u8]) -> bool {
    let Ok(previous_size) = usize::try_from(previous.size) else {
        return false;
    };
    if current.len() <= previous_size {
        return false;
    }
    let prefix_len = previous_size.min(PREFIX_BYTES);
    previous.prefix_hash.as_deref() == Some(fnv1a_hex(&current[..prefix_len]).as_str())
}

fn mtime_ms(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("{}:{}", meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> Option<String> {
    None
}

/// FNV-1a 64-bit hex digest (content fingerprint; not a security hash).
fn fnv1a_hex(bytes: &[u8]) -> String {
    crate::hash::fnv1a64_hex(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_fingerprint_preserves_hashes_and_complete_line_checkpoint() {
        let bytes = b"first\nsecond\npartial";
        let (full, prefix, offset, lines, at_mark) = fingerprint_and_checkpoint(bytes, Some(6));
        assert_eq!(full, fnv1a_hex(bytes));
        assert_eq!(prefix, fnv1a_hex(&bytes[..bytes.len().min(PREFIX_BYTES)]));
        assert_eq!((offset, lines), (13, 2));
        assert_eq!(at_mark, Some(fnv1a_hex(b"first\n")));
        let whole = fingerprint_and_checkpoint(bytes, Some(bytes.len())).4;
        assert_eq!(whole, Some(fnv1a_hex(bytes)));
        assert_eq!(fingerprint_and_checkpoint(bytes, Some(99)).4, None);
    }
    // An agent appending between the stat and the read must not leave a size
    // that disagrees with the hashed bytes: the checkpoint would be dropped
    // and the next append would parse the whole file.
    #[test]
    fn snapshot_size_is_the_bytes_read_even_when_the_file_grew_after_stat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growing.jsonl");
        std::fs::write(&path, "{\"a\":1}\n").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        std::fs::write(&path, "{\"a\":1}\n{\"b\":2}\n").unwrap();
        let bytes = std::fs::read(&path).unwrap();

        let snapshot = source_snapshot(&path, &meta, &bytes, None);
        assert_eq!((snapshot.size, snapshot.last_offset), (16, 16));
        assert!(ends_on_line(&snapshot));
    }

    use crate::adapters::codex::CodexAdapter;
    use crate::model::{EventKind, ParsedMessage, Role, Tokens};
    use crate::storage::blob::BlobStore;

    #[test]
    fn det_id_is_deterministic_and_distinct() {
        assert_eq!(det_id("m", &["s", "0"]), det_id("m", &["s", "0"]));
        assert_ne!(det_id("m", &["s", "0"]), det_id("m", &["s", "1"]));
        // Boundary between parts matters ("a","b" != "ab","").
        assert_ne!(det_id("x", &["a", "b"]), det_id("x", &["ab", ""]));
    }

    fn codex_patch(session: &str, content: &str) -> String {
        format!(
            concat!(
                "{{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{{\"id\":\"{id}\",\"cli_version\":\"1\",\"cwd\":\"/p\"}}}}\n",
                "{{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{{\"type\":\"function_call\",\"name\":\"apply_patch\",\"arguments\":\"{{}}\",\"call_id\":\"c1\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:02.000Z\",\"payload\":{{\"type\":\"patch_apply_end\",\"call_id\":\"c1\",\"success\":true,\"changes\":{{\"config.ts\":{{\"type\":\"add\",\"content\":\"{content}\"}}}}}}}}\n"
            ),
            id = session,
            content = content
        )
    }

    fn secret() -> String {
        format!("ghp{}", "_0123456789abcdefghijklmnopqrstuvwxyz")
    }

    #[test]
    fn a_scan_failure_quarantines_blobs_from_search_and_export() {
        let conn = crate::storage::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();

        let content = format!("const KEY = {}", secret());
        let parsed = CodexAdapter::new().parse_str(&codex_patch("s-a", &content), "s-a");

        // SECRET_SCANNING.md §6: a scanner failure becomes `failed_quarantined`
        // and the content is unavailable to search/export.
        crate::secrets::set_fail_scans_for_test(true);
        persist_session(&conn, "codex", "Codex", &parsed, &blobs).unwrap();
        crate::secrets::set_fail_scans_for_test(false);

        let scan_state: String = conn
            .query_row("SELECT scan_state FROM blob", [], |r| r.get(0))
            .unwrap();
        assert_eq!(scan_state, "failed_quarantined");

        let indexed: i64 = conn
            .query_row("SELECT count(*) FROM search_document", [], |r| r.get(0))
            .unwrap();
        assert_eq!(indexed, 0, "quarantined content is unavailable to search");

        let findings: i64 = conn
            .query_row("SELECT count(*) FROM secret_finding", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            findings, 0,
            "no findings are recorded for un-scanned content"
        );

        let sessions: i64 = conn
            .query_row("SELECT count(*) FROM agent_session", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            sessions, 1,
            "a scanner failure must not fail the whole session"
        );
    }

    #[test]
    fn read_bounded_content_truncates_cleanly_at_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test_oversized.jsonl");

        let line1 = "{\"line\":1}\n";
        let line2 = "{\"line\":2}\n";
        let line3 = "{\"line\":3}\n";
        let full_text = format!("{}{}{}", line1, line2, line3);
        std::fs::write(&file_path, &full_text).unwrap();

        // Reading with cap larger than total yields all lines.
        let full_read = read_bounded_content(&file_path, 1024).unwrap();
        assert_eq!(full_read, full_text);

        // Reading with cap between line 1 and line 2 cuts at line 1.
        let bounded = read_bounded_content(&file_path, (line1.len() + 5) as u64).unwrap();
        assert_eq!(bounded, line1);

        // Reading with cap smaller than line 1 yields empty string cleanly without error.
        let sub_line = read_bounded_content(&file_path, (line1.len() - 1) as u64).unwrap();
        assert_eq!(sub_line, "");

        // Non-UTF-8 bytes return InvalidData error.
        let bad_path = dir.path().join("bad_utf8.bin");
        std::fs::write(&bad_path, b"\xff\xfe\xfd\n").unwrap();
        let err = read_bounded_content(&bad_path, 1024).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn session_token_totals_sums_messages_with_saturating_overflow() {
        let mut session = ParsedSession::new("test_session");
        assert_eq!(session_token_totals(&session), Tokens::default());

        let m1 = ParsedMessage {
            seq: 0,
            segment_ix: 0,
            native_uuid: None,
            parent_native_uuid: None,
            role: Role::User,
            event_kind: EventKind::Message,
            is_sidechain: false,
            ts: None,
            model: None,
            tokens: Tokens {
                input: Some(i64::MAX - 10),
                output: Some(100),
                cache: None,
            },
            stop_reason: None,
            source_offset: None,
            metadata_json: None,
            parts: vec![],
        };
        let mut m2 = m1.clone();
        m2.seq = 1;
        m2.tokens = Tokens {
            input: Some(50),
            output: Some(50),
            cache: Some(30),
        };

        session.messages.push(m1);
        session.messages.push(m2);

        let totals = session_token_totals(&session);
        assert_eq!(totals.input, Some(i64::MAX)); // saturating add
        assert_eq!(totals.output, Some(150));
        assert_eq!(totals.cache, Some(30));
    }

    #[test]
    fn scan_and_project_handles_multiline_text_with_secrets_and_trailing_newlines() {
        let conn = crate::storage::open_in_memory().unwrap();
        conn.execute(
            "INSERT INTO agent (id, display_name) VALUES ('test_agent', 'Test Agent')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_session (id, agent_id, dedupe_key, started_at) VALUES ('s_multi', 'test_agent', 'k_multi', 1000)",
            [],
        )
        .unwrap();

        let token = concat!("ghp", "_0123456789abcdefghijklmnopqrstuvwxyz");
        let multiline = format!("Line 1: Normal text\nLine 2: Token {token}\n\n\n");

        let outcome = scan_and_project(
            &conn,
            "s_multi",
            None,
            "message_part",
            "p_1",
            "text",
            &multiline,
            true,
            Some(1000),
            "test_agent",
        )
        .unwrap();

        assert_eq!(outcome, ScanOutcome::Findings);

        let redacted_doc: String = conn
            .query_row(
                "SELECT redacted_text FROM search_document WHERE source_id = 'p_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!redacted_doc.contains(token));
        assert!(redacted_doc.contains("Line 1: Normal text"));
        assert!(redacted_doc.contains("«redacted:github-token»"));
        assert!(redacted_doc.ends_with("\n\n\n"));
    }

    #[test]
    fn session_token_totals_prefers_explicit_session_totals_over_message_sum() {
        let mut session = ParsedSession::new("test_session_explicit");
        session.total_tokens = Tokens {
            input: Some(5000),
            output: Some(2000),
            cache: Some(1000),
        };

        let m1 = ParsedMessage {
            seq: 0,
            segment_ix: 0,
            native_uuid: None,
            parent_native_uuid: None,
            role: Role::User,
            event_kind: EventKind::Message,
            is_sidechain: false,
            ts: None,
            model: None,
            tokens: Tokens {
                input: Some(10),
                output: Some(20),
                cache: Some(5),
            },
            stop_reason: None,
            source_offset: None,
            metadata_json: None,
            parts: vec![],
        };
        session.messages.push(m1);

        let totals = session_token_totals(&session);
        assert_eq!(totals.input, Some(5000));
        assert_eq!(totals.output, Some(2000));
        assert_eq!(totals.cache, Some(1000));
    }

    #[test]
    fn session_token_totals_sums_messages_when_session_tokens_empty() {
        let mut session = ParsedSession::new("test_session_sum");
        session.total_tokens = Tokens::default();

        let m1 = ParsedMessage {
            seq: 0,
            segment_ix: 0,
            native_uuid: None,
            parent_native_uuid: None,
            role: Role::User,
            event_kind: EventKind::Message,
            is_sidechain: false,
            ts: None,
            model: None,
            tokens: Tokens {
                input: Some(10),
                output: Some(20),
                cache: Some(5),
            },
            stop_reason: None,
            source_offset: None,
            metadata_json: None,
            parts: vec![],
        };
        let m2 = ParsedMessage {
            seq: 1,
            segment_ix: 0,
            native_uuid: None,
            parent_native_uuid: None,
            role: Role::Assistant,
            event_kind: EventKind::Message,
            is_sidechain: false,
            ts: None,
            model: None,
            tokens: Tokens {
                input: Some(15),
                output: Some(25),
                cache: Some(10),
            },
            stop_reason: None,
            source_offset: None,
            metadata_json: None,
            parts: vec![],
        };
        session.messages.push(m1);
        session.messages.push(m2);

        let totals = session_token_totals(&session);
        assert_eq!(totals.input, Some(25));
        assert_eq!(totals.output, Some(45));
        assert_eq!(totals.cache, Some(15));
    }

    #[test]
    fn session_id_for_deterministic_natural_keys() {
        let mut s1 = ParsedSession::new("dedupe_key_1");
        s1.native_session_id = Some("native_id_1".to_string());

        let mut s2 = ParsedSession::new("dedupe_key_2");
        s2.native_session_id = Some("native_id_1".to_string());

        // When native_session_id is present, it takes precedence
        assert_eq!(
            session_id_for("claude-code", &s1),
            session_id_for("claude-code", &s2)
        );

        // When absent, dedupe_key is used
        let s3 = ParsedSession::new("dedupe_key_3");
        let s4 = ParsedSession::new("dedupe_key_4");
        assert_ne!(
            session_id_for("claude-code", &s3),
            session_id_for("claude-code", &s4)
        );
    }

    #[test]
    fn kept_rows_empty_has_no_temp() {
        let kept = KeptRows::empty();
        assert!(kept.folder.is_none());
        assert!(!kept.has_temp);
    }
}
