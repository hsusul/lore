//! M6 acceptance: FTS5 search over redacted projections — identifier/title/path
//! recall, provenance filters, highlighted snippets, and no secret ever
//! surfacing in a result snippet.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use lore_core::adapters::claude_code::ClaudeCodeAdapter;
use lore_core::adapters::codex::CodexAdapter;
use lore_core::ingest::persist_session;
use lore_core::search::{search, search_page, session_documents_page, SortOrder, HIGHLIGHT_START};
use lore_core::storage::blob::BlobStore;
use rusqlite::Connection;

fn store() -> (tempfile::TempDir, BlobStore) {
    let dir = tempfile::tempdir().unwrap();
    let s = BlobStore::open(dir.path()).unwrap();
    (dir, s)
}

fn user_message(session: &str, cwd: &str, text: &str) -> String {
    format!(
        "{{\"type\":\"user\",\"uuid\":\"u_{session}\",\"sessionId\":\"{session}\",\"cwd\":\"{cwd}\",\"message\":{{\"role\":\"user\",\"content\":\"{text}\"}}}}\n"
    )
}

fn persist_claude(conn: &Connection, blobs: &BlobStore, jsonl: &str, dedupe: &str) -> String {
    let parsed = ClaudeCodeAdapter::new().parse_str(jsonl, dedupe);
    persist_session(conn, "claude-code", "Claude Code", &parsed, blobs).unwrap()
}

#[test]
fn identifier_recall_with_highlighted_snippet() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    persist_claude(
        &conn,
        &blobs,
        &user_message("s1", "/p", "the retryBackoff helper handles jitter"),
        "s1",
    );

    let hits = search(&conn, "retryBackoff", 20).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source_kind, "message_part");
    assert!(hits[0].snippet.contains(HIGHLIGHT_START));
    assert!(hits[0].snippet.contains("retryBackoff"));

    // A term that is not present returns nothing.
    assert!(search(&conn, "nonexistentterm", 20).unwrap().is_empty());
    // An empty query returns nothing (never a bare FTS MATCH).
    assert!(search(&conn, "   ", 20).unwrap().is_empty());
}

#[test]
fn projection_carries_session_sort_and_filter_keys() {
    // Migration 0007 denormalizes started_at/agent_id onto search_document so the
    // ranked page can order and filter before joining agent_session. Those keys
    // must always mirror the owning session, or search would rank/filter wrong.
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    persist_claude(
        &conn,
        &blobs,
        &user_message("s1", "/p", "deploy the retryBackoff helper"),
        "s1",
    );

    // `IS NOT` is NULL-safe, so a null started_at on either side must also match.
    let mismatches: i64 = conn
        .query_row(
            "SELECT count(*) FROM search_document sd
             JOIN agent_session s ON s.id = sd.session_id
             WHERE sd.agent_id IS NOT s.agent_id OR sd.started_at IS NOT s.started_at",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mismatches, 0, "projection keys must mirror agent_session");

    let agent: String = conn
        .query_row("SELECT DISTINCT agent_id FROM search_document", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(agent, "claude-code");
}

#[test]
fn title_is_searchable() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let jsonl = format!(
        "{}{}",
        "{\"type\":\"custom-title\",\"sessionId\":\"t1\",\"customTitle\":\"Fix billing webhook signature\"}\n",
        user_message("t1", "/p", "hello there")
    );
    persist_claude(&conn, &blobs, &jsonl, "t1");

    let hits = search(&conn, "webhook", 20).unwrap();
    assert!(hits.iter().any(|h| h.field == "title"));
}

/// Regression: a synthetic fallback title (derived from the first user message
/// when no native title event exists) must not be indexed as its own document.
/// Indexing it duplicated every message-text hit into a second `title` hit
/// (`SEARCH.md` §6, "without duplicates"). A native title is still indexed
/// (`title_is_searchable`); only the redundant fallback is suppressed.
#[test]
fn synthetic_fallback_title_is_not_indexed() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // No custom-title/ai-title event: the title is derived from this message.
    persist_claude(
        &conn,
        &blobs,
        &user_message("f1", "/p", "the retryBackoff helper handles jitter"),
        "f1",
    );

    // Exactly one hit, from the message part — never a second `title` hit for
    // the same term, even though the display title echoes this text.
    let hits = search(&conn, "retryBackoff", 20).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source_kind, "message_part");
    assert!(hits.iter().all(|h| h.field != "title"));

    // And no `session`/`title` projection row was written at all.
    let title_docs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM search_document WHERE source_kind = 'session'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(title_docs, 0, "fallback title must not be projected");
}

#[test]
fn agent_filter_narrows_results() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    persist_claude(
        &conn,
        &blobs,
        &user_message("c1", "/p", "deploy the service"),
        "c1",
    );
    let codex = concat!(
        "{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"id\":\"x1\",\"cli_version\":\"1\",\"cwd\":\"/p\"}}\n",
        "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"deploy the service\"}}\n"
    );
    let parsed = CodexAdapter::new().parse_str(codex, "x1");
    persist_session(&conn, "codex", "Codex", &parsed, &blobs).unwrap();

    assert_eq!(search(&conn, "deploy", 20).unwrap().len(), 2);
    let codex_only = search(&conn, "deploy agent:codex", 20).unwrap();
    assert_eq!(codex_only.len(), 1);
    assert_eq!(codex_only[0].agent_id, "codex");
}

#[test]
fn path_filter_matches_touched_files() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // A session whose assistant edits auth/login.ts and whose text says "the fix".
    let jsonl = format!(
        "{}{}",
        user_message("p1", "/p", "here is the fix"),
        "{\"type\":\"assistant\",\"uuid\":\"a1\",\"sessionId\":\"p1\",\"cwd\":\"/p\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Edit\",\"input\":{\"file_path\":\"auth/login.ts\"}}]}}\n"
    );
    persist_claude(&conn, &blobs, &jsonl, "p1");

    assert_eq!(search(&conn, "fix path:auth/", 20).unwrap().len(), 1);
    assert_eq!(search(&conn, "fix path:/auth/", 20).unwrap().len(), 1);
    assert_eq!(
        search(&conn, "fix path:auth\\login.ts", 20).unwrap().len(),
        1
    );
    assert_eq!(
        search(&conn, "fix path:\\auth\\login.ts", 20)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(search(&conn, "fix path:./auth/", 20).unwrap().len(), 1);
    assert!(search(&conn, "fix path:billing/", 20).unwrap().is_empty());
}

#[test]
fn path_filter_normalizes_separators_and_handles_non_ascii() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let jsonl = format!(
        "{}{}",
        user_message("j1", "/p", "here is the fix"),
        "{\"type\":\"assistant\",\"uuid\":\"a1\",\"sessionId\":\"j1\",\"cwd\":\"/p\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Edit\",\"input\":{\"file_path\":\"開発/機能.ts\"}}]}}\n"
    );
    persist_claude(&conn, &blobs, &jsonl, "j1");

    assert_eq!(search(&conn, "fix path:開発/", 20).unwrap().len(), 1);
    assert_eq!(search(&conn, "fix path:/開発/", 20).unwrap().len(), 1);
    assert_eq!(search(&conn, "fix path:\\開発\\", 20).unwrap().len(), 1);
    assert_eq!(
        search(&conn, "fix path:開発\\機能.ts", 20).unwrap().len(),
        1
    );
    assert_eq!(
        search(&conn, "fix path:/開発/機能.ts", 20).unwrap().len(),
        1
    );
    assert_eq!(
        search(&conn, "fix path:./開発/機能.ts", 20).unwrap().len(),
        1
    );
    assert!(search(&conn, "fix path:他の開発/", 20).unwrap().is_empty());
}

#[test]
fn path_filter_escapes_like_wildcards() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();

    // Session 1 touches auth/login_audit.ts
    let s1 = format!(
        "{}{}",
        user_message("p1", "/p", "inspect login"),
        "{\"type\":\"assistant\",\"uuid\":\"a1\",\"sessionId\":\"p1\",\"cwd\":\"/p\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Edit\",\"input\":{\"file_path\":\"auth/login_audit.ts\"}}]}}\n"
    );
    let sid1 = persist_claude(&conn, &blobs, &s1, "p1");

    // Session 2 touches auth/login-audit.ts
    let s2 = format!(
        "{}{}",
        user_message("p2", "/p", "inspect login"),
        "{\"type\":\"assistant\",\"uuid\":\"a2\",\"sessionId\":\"p2\",\"cwd\":\"/p\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"Edit\",\"input\":{\"file_path\":\"auth/login-audit.ts\"}}]}}\n"
    );
    let _sid2 = persist_claude(&conn, &blobs, &s2, "p2");

    // An unescaped `_` wildcard would match `login-audit.ts` too.
    let hits = search(&conn, "inspect path:auth/login_audit.ts", 20).unwrap();
    assert_eq!(
        hits.len(),
        1,
        "path filter must not treat `_` as a wildcard"
    );
    assert_eq!(hits[0].session_id, sid1);
}

#[test]
fn tool_filter_matches_invoked_tool_name() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // A session whose assistant invoked Edit, and whose text says "the fix".
    let jsonl = format!(
        "{}{}",
        user_message("t1", "/p", "here is the fix"),
        "{\"type\":\"assistant\",\"uuid\":\"a1\",\"sessionId\":\"t1\",\"cwd\":\"/p\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Edit\",\"input\":{\"file_path\":\"auth/login.ts\"}}]}}\n"
    );
    persist_claude(&conn, &blobs, &jsonl, "t1");

    assert_eq!(search(&conn, "fix tool:Edit", 20).unwrap().len(), 1);
    assert!(search(&conn, "fix tool:Bash", 20).unwrap().is_empty());
}

#[test]
fn has_error_filter_selects_sessions_with_a_failed_tool() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // e1: text mentions "migration" and has a failing tool call.
    let with_error = format!(
        "{}{}{}",
        user_message("e1", "/p", "the migration failed here"),
        "{\"type\":\"assistant\",\"uuid\":\"a1\",\"sessionId\":\"e1\",\"cwd\":\"/p\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Bash\",\"input\":{\"command\":\"npm test\"}}]}}\n",
        "{\"type\":\"user\",\"uuid\":\"u2\",\"sessionId\":\"e1\",\"cwd\":\"/p\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"is_error\":true,\"content\":\"1 failing\"}]}}\n"
    );
    persist_claude(&conn, &blobs, &with_error, "e1");
    // e2: mentions "migration" but no failure.
    persist_claude(
        &conn,
        &blobs,
        &user_message("e2", "/p", "the migration succeeded"),
        "e2",
    );

    assert_eq!(search(&conn, "migration", 20).unwrap().len(), 2);
    let failed = search(&conn, "migration has:error", 20).unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(
        failed[0].session_id,
        search(&conn, "failed has:error", 20).unwrap()[0].session_id
    );
}

#[test]
fn snippets_never_surface_a_secret() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let secret = format!("ghp{}", "_0123456789abcdefghijklmnopqrstuvwxyz");
    let body = "0123456789abcdefghijklmnopqrstuvwxyz";
    persist_claude(
        &conn,
        &blobs,
        &user_message("k1", "/p", &format!("deploy with token {secret} now")),
        "k1",
    );

    let hits = search(&conn, "deploy", 20).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("deploy"));
    assert!(!hits[0].snippet.contains(&secret));
    assert!(
        !hits[0].snippet.contains(body),
        "no raw secret in a snippet"
    );
}

#[test]
fn session_documents_read_back_redacted_text_in_order() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let secret = format!("ghp{}", "_0123456789abcdefghijklmnopqrstuvwxyz");
    let sid = persist_claude(
        &conn,
        &blobs,
        &user_message("r1", "/p", &format!("deploy with token {secret} now")),
        "r1",
    );

    let docs = session_documents_page(&conn, &sid, None, 50).unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].label, "user");
    assert_eq!(docs[0].part.as_deref(), Some("text"));
    assert!(docs[0].text.starts_with("deploy with token "));
    assert!(docs[0].text.ends_with(" now"));
    assert!(!docs[0]
        .text
        .contains("0123456789abcdefghijklmnopqrstuvwxyz"));

    assert!(session_documents_page(&conn, &sid, Some(docs[0].id), 50)
        .unwrap()
        .is_empty());
    assert!(session_documents_page(&conn, "no-such-session", None, 50)
        .unwrap()
        .is_empty());
}

#[test]
fn keyset_pagination_is_stable_and_complete() {
    // SEARCH.md §6: paging must reproduce the single-shot ranked order exactly,
    // never dropping or repeating a row. Every document shares the same text so
    // all bm25 ranks tie — the tie-break (started_at DESC, id ASC) alone drives
    // the order, maximally stressing the keyset cursor. Codex sessions carry a
    // timestamp (non-null started_at → the `Some` cursor branch); Claude ones
    // do not (null started_at → the `None`/NULLs-last branch).
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    for i in 0..10 {
        persist_claude(
            &conn,
            &blobs,
            &user_message(&format!("cl{i}"), "/p", "commonterm appears here"),
            &format!("cl{i}"),
        );
    }
    for i in 0..6 {
        let codex = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:0{i}.000Z\",\"payload\":{{\"id\":\"cx{i}\",\"cli_version\":\"1\",\"cwd\":\"/p\"}}}}\n\
             {{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:0{i}.000Z\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"commonterm appears here\"}}}}\n"
        );
        let parsed = CodexAdapter::new().parse_str(&codex, &format!("cx{i}"));
        persist_session(&conn, "codex", "Codex", &parsed, &blobs).unwrap();
    }

    // Ground truth: one big page.
    let full = search(&conn, "commonterm", 100).unwrap();
    assert_eq!(full.len(), 16, "all 16 sessions match");

    // Page through in small pages and reassemble.
    let mut paged: Vec<(String, String)> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = search_page(
            &conn,
            "commonterm",
            3,
            cursor.as_deref(),
            SortOrder::Relevance,
        )
        .unwrap();
        pages += 1;
        assert!(pages <= 20, "pagination must terminate");
        for h in &page.hits {
            paged.push((h.session_id.clone(), h.source_id.clone()));
        }
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }

    let truth: Vec<(String, String)> = full
        .iter()
        .map(|h| (h.session_id.clone(), h.source_id.clone()))
        .collect();
    assert_eq!(
        paged, truth,
        "paged order matches single-shot order exactly"
    );

    let unique: std::collections::HashSet<_> = paged.iter().cloned().collect();
    assert_eq!(unique.len(), paged.len(), "no row is repeated across pages");
}

/// Build a Codex session whose `session_meta` timestamp fixes `started_at`.
fn codex_at(conn: &Connection, blobs: &BlobStore, id: &str, ts: &str, text: &str) {
    let jsonl = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"{ts}\",\"payload\":{{\"id\":\"{id}\",\"cli_version\":\"1\",\"cwd\":\"/p\"}}}}\n\
         {{\"type\":\"response_item\",\"timestamp\":\"{ts}\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"{text}\"}}}}\n"
    );
    let parsed = CodexAdapter::new().parse_str(&jsonl, id);
    persist_session(conn, "codex", "Codex", &parsed, blobs).unwrap();
}

#[test]
fn newest_and_oldest_sorts_order_by_start_time_nulls_last() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // Three timestamped Codex sessions (non-null started_at, ascending) and one
    // Claude session with no timestamp (null started_at).
    codex_at(
        &conn,
        &blobs,
        "cx0",
        "2026-08-11T10:00:00.000Z",
        "sortterm one",
    );
    codex_at(
        &conn,
        &blobs,
        "cx1",
        "2026-08-11T10:00:01.000Z",
        "sortterm two",
    );
    codex_at(
        &conn,
        &blobs,
        "cx2",
        "2026-08-11T10:00:02.000Z",
        "sortterm three",
    );
    persist_claude(
        &conn,
        &blobs,
        &user_message("clx", "/p", "sortterm four"),
        "clx",
    );

    let times = |sort| -> Vec<Option<i64>> {
        search_page(&conn, "sortterm", 50, None, sort)
            .unwrap()
            .hits
            .iter()
            .map(|h| h.started_at)
            .collect()
    };

    // Newest: non-null timestamps descending, then the null-start session.
    let newest = times(SortOrder::Newest);
    let non_null: Vec<i64> = newest.iter().flatten().copied().collect();
    let mut sorted_desc = non_null.clone();
    sorted_desc.sort_by(|a, b| b.cmp(a));
    assert_eq!(non_null, sorted_desc, "newest orders non-null desc");
    assert_eq!(newest.last(), Some(&None), "null-start session sorts last");

    // Oldest: non-null timestamps ascending, null-start still last.
    let oldest = times(SortOrder::Oldest);
    let non_null: Vec<i64> = oldest.iter().flatten().copied().collect();
    let mut sorted_asc = non_null.clone();
    sorted_asc.sort_unstable();
    assert_eq!(non_null, sorted_asc, "oldest orders non-null asc");
    assert_eq!(oldest.last(), Some(&None), "null-start session sorts last");

    // The non-null timestamps are reverses of each other; nulls stay last in
    // both, so the full vectors are not simple reverses.
    let newest_non_null: Vec<i64> = newest.iter().flatten().copied().collect();
    let oldest_non_null_rev: Vec<i64> = oldest.iter().flatten().rev().copied().collect();
    assert_eq!(
        newest_non_null, oldest_non_null_rev,
        "non-null order reverses between newest and oldest"
    );
}

#[test]
fn newest_sort_paginates_without_duplicates() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // Ten timestamped sessions plus two null-start ones; page the newest sort in
    // twos and require the reassembly to equal the single-shot newest order.
    for i in 0..10 {
        codex_at(
            &conn,
            &blobs,
            &format!("cx{i}"),
            &format!("2026-08-11T10:00:{i:02}.000Z"),
            "pageterm here",
        );
    }
    for i in 0..2 {
        persist_claude(
            &conn,
            &blobs,
            &user_message(&format!("cl{i}"), "/p", "pageterm here"),
            &format!("cl{i}"),
        );
    }

    let full: Vec<String> = search_page(&conn, "pageterm", 50, None, SortOrder::Newest)
        .unwrap()
        .hits
        .iter()
        .map(|h| h.session_id.clone())
        .collect();
    assert_eq!(full.len(), 12);

    let mut paged = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = search_page(&conn, "pageterm", 2, cursor.as_deref(), SortOrder::Newest).unwrap();
        for h in &page.hits {
            paged.push(h.session_id.clone());
        }
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(
        paged, full,
        "newest paging matches single-shot newest order"
    );
    let unique: std::collections::HashSet<_> = paged.iter().cloned().collect();
    assert_eq!(
        unique.len(),
        paged.len(),
        "no row repeats across newest pages"
    );
}

#[test]
fn oldest_sort_paginates_without_duplicates() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // Ten timestamped sessions plus two null-start ones; page the oldest sort in
    // twos and require the reassembly to equal the single-shot oldest order.
    for i in 0..10 {
        codex_at(
            &conn,
            &blobs,
            &format!("cx{i}"),
            &format!("2026-08-11T10:00:{i:02}.000Z"),
            "oldestterm here",
        );
    }
    for i in 0..2 {
        persist_claude(
            &conn,
            &blobs,
            &user_message(&format!("cl{i}"), "/p", "oldestterm here"),
            &format!("cl{i}"),
        );
    }

    let full: Vec<String> = search_page(&conn, "oldestterm", 50, None, SortOrder::Oldest)
        .unwrap()
        .hits
        .iter()
        .map(|h| h.session_id.clone())
        .collect();
    assert_eq!(full.len(), 12);

    let mut paged = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page =
            search_page(&conn, "oldestterm", 2, cursor.as_deref(), SortOrder::Oldest).unwrap();
        for h in &page.hits {
            paged.push(h.session_id.clone());
        }
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(
        paged, full,
        "oldest paging matches single-shot oldest order"
    );
    let unique: std::collections::HashSet<_> = paged.iter().cloned().collect();
    assert_eq!(
        unique.len(),
        paged.len(),
        "no row repeats across oldest pages"
    );
}

#[test]
fn search_page_with_only_zero_width_characters_returns_empty_page() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    persist_claude(
        &conn,
        &blobs,
        &user_message("c1", "/p", "some text content"),
        "c1",
    );

    let res = search_page(
        &conn,
        "\u{feff}\u{200b}\u{200c}\u{200d}\u{2060}",
        10,
        None,
        SortOrder::Relevance,
    )
    .unwrap();
    assert!(res.hits.is_empty());
    assert!(res.next_cursor.is_none());
}

#[test]
fn search_page_sanitizes_structured_filters_with_zero_width_chars() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let id = persist_claude(
        &conn,
        &blobs,
        &user_message("c1", "/p", "feature verification logic"),
        "c1",
    );

    // Agent filter containing zero-width characters should be sanitized and match
    let res = search(&conn, "agent:\u{200b}claude-code\u{200c} verification", 10).unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].session_id, id);

    // Purely zero-width agent filter is ignored and falls back to term match
    let res_fallback = search(&conn, "agent:\u{200b}\u{200c} verification", 10).unwrap();
    assert_eq!(res_fallback.len(), 1);
    assert_eq!(res_fallback[0].session_id, id);

    // Search terms containing control characters are sanitized and matched
    let res_ctrl = search(&conn, "ver\u{0007}ifi\u{001f}cation", 10).unwrap();
    assert_eq!(res_ctrl.len(), 1);
    assert_eq!(res_ctrl[0].session_id, id);
}

// ── Git-dimension filters (I1, migration 0011) ───────────────────────────────

/// A Codex session recording `branch`/`commit` in `session_meta.git`, so the
/// evidence lands as `agent_recorded` without needing a real repository.
fn codex_recorded(session: &str, cwd: &str, branch: &str, commit: &str, text: &str) -> String {
    format!(
        concat!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{{\"id\":\"{id}\",\"cli_version\":\"1\",\"cwd\":\"{cwd}\",\"model_provider\":\"openai\",\"git\":{{\"branch\":\"{branch}\",\"commit_hash\":\"{commit}\"}}}}}}\n",
            "{{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"{text}\"}}}}\n"
        ),
        id = session, cwd = cwd, branch = branch, commit = commit, text = text
    )
}

fn persist_codex(conn: &Connection, blobs: &BlobStore, jsonl: &str, dedupe: &str) -> String {
    let parsed = CodexAdapter::new().parse_str(jsonl, dedupe);
    persist_session(conn, "codex", "Codex", &parsed, blobs).unwrap()
}

#[test]
fn branch_filter_matches_the_recorded_branch() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    persist_codex(
        &conn,
        &blobs,
        &codex_recorded("g1", "/p", "billing", sha, "webhook signature mismatch"),
        "g1",
    );
    persist_codex(
        &conn,
        &blobs,
        &codex_recorded("g2", "/p", "main", sha, "webhook signature mismatch"),
        "g2",
    );

    assert_eq!(search(&conn, "webhook", 20).unwrap().len(), 2);
    let billing = search(&conn, "webhook branch:billing", 20).unwrap();
    assert_eq!(billing.len(), 1, "only the billing session matches");
    assert_eq!(search(&conn, "webhook branch:nope", 20).unwrap().len(), 0);
}

#[test]
fn commit_filter_accepts_a_short_prefix_and_does_not_wildcard() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    persist_codex(
        &conn,
        &blobs,
        &codex_recorded("g1", "/p", "main", sha, "signature mismatch"),
        "g1",
    );

    assert_eq!(
        search(&conn, "signature commit:01234567", 20)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search(&conn, &format!("signature commit:{sha}"), 20)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search(&conn, "signature commit:99999999", 20)
            .unwrap()
            .len(),
        0
    );
    // A LIKE wildcard in the value is escaped, not honoured.
    assert_eq!(search(&conn, "signature commit:%", 20).unwrap().len(), 0);
    assert_eq!(
        search(&conn, "signature commit:_1234567", 20)
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn git_source_constrains_the_branch_it_is_paired_with() {
    // THE point of the search_git design: the agent recorded `billing`, and a
    // filter naming a *different* provenance class must not match it. A
    // flattened branch column could not express this.
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    persist_codex(
        &conn,
        &blobs,
        &codex_recorded("g1", "/p", "billing", sha, "webhook mismatch"),
        "g1",
    );

    assert_eq!(
        search(
            &conn,
            "webhook branch:billing git-source:agent_recorded",
            20
        )
        .unwrap()
        .len(),
        1,
        "the agent did record this branch"
    );
    assert_eq!(
        search(&conn, "webhook branch:billing git-source:lore_captured", 20)
            .unwrap()
            .len(),
        0,
        "Lore never observed this branch itself — the classes must not mix"
    );
    assert_eq!(
        search(&conn, "webhook git-source:agent_recorded", 20)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn an_unknown_git_source_is_ignored_rather_than_matching_nothing() {
    // A typo must not look like "no session has this evidence".
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    persist_codex(
        &conn,
        &blobs,
        &codex_recorded("g1", "/p", "billing", sha, "webhook mismatch"),
        "g1",
    );
    assert_eq!(
        search(&conn, "webhook git-source:agent_recorderd", 20)
            .unwrap()
            .len(),
        1,
        "an unrecognized class is dropped, leaving the rest of the query intact"
    );
}

#[test]
fn git_filters_do_not_duplicate_a_session_with_many_observations() {
    // A semi-join must not fan out: one session with several observations is
    // still one hit per matching document.
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let sid = persist_codex(
        &conn,
        &blobs,
        &codex_recorded("g1", "/p", "billing", sha, "webhook mismatch"),
        "g1",
    );
    // Plant extra observations for the same session, as re-verification would.
    for (i, class) in ["lore_captured", "lore_reverified"].iter().enumerate() {
        conn.execute(
            "INSERT INTO git_observation
                (id, session_id, segment_id, source, observed_at, temporal_confidence, branch)
             SELECT 'extra' || ?2, ?1, s.id, ?3, 1, 'retrospective', 'billing'
             FROM session_segment s WHERE s.session_id = ?1 LIMIT 1",
            rusqlite::params![&sid, i as i64, class],
        )
        .unwrap();
    }
    lore_core::search::reproject_for_test(&conn, &sid).unwrap();

    let hits = search(&conn, "webhook branch:billing", 20).unwrap();
    assert_eq!(hits.len(), 1, "three observations, still one hit");
}

#[test]
fn repo_filter_matches_a_segment_with_no_observation_of_its_own() {
    // `segment_link` rows carry repository resolution even when no git
    // observation was recorded, so repo: still finds the session.
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let sid = persist_claude(
        &conn,
        &blobs,
        &user_message("s1", "/p", "retryBackoff helper"),
        "s1",
    );
    conn.execute(
        "INSERT INTO repository (id, identity_key, display_name, identity_confidence,
                                 created_at, updated_at)
         VALUES ('repo_x', 'gcd:test', 'x', 'high', 0, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_segment SET repository_id = 'repo_x' WHERE session_id = ?1",
        [&sid],
    )
    .unwrap();
    lore_core::search::reproject_for_test(&conn, &sid).unwrap();

    assert_eq!(
        search(&conn, "retryBackoff repo:repo_x", 20).unwrap().len(),
        1
    );
    assert_eq!(
        search(&conn, "retryBackoff repo:repo_y", 20).unwrap().len(),
        0
    );
    // …but a branch filter must not be satisfied by a link row's NULL branch.
    assert_eq!(
        search(&conn, "retryBackoff repo:repo_x branch:main", 20)
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn before_and_after_date_filters_scope_search_results() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();

    let jsonl_early = "{\"type\":\"user\",\"uuid\":\"u_early\",\"sessionId\":\"s_early\",\"cwd\":\"/p\",\"message\":{\"role\":\"user\",\"content\":\"database connection pooling\"}}\n";
    let jsonl_late = "{\"type\":\"user\",\"uuid\":\"u_late\",\"sessionId\":\"s_late\",\"cwd\":\"/p\",\"message\":{\"role\":\"user\",\"content\":\"database connection retry\"}}\n";

    let sid_early = persist_claude(&conn, &blobs, jsonl_early, "s_early");
    let sid_late = persist_claude(&conn, &blobs, jsonl_late, "s_late");

    // s_early at 2026-08-01T10:00:00Z (epoch ms: 1785578400000)
    // s_late at 2026-08-20T10:00:00Z (epoch ms: 1787220000000)
    let early_ms = 1_785_578_400_000_i64;
    let late_ms = 1_787_220_000_000_i64;

    conn.execute(
        "UPDATE agent_session SET started_at = ?1 WHERE id = ?2",
        rusqlite::params![early_ms, sid_early],
    )
    .unwrap();
    conn.execute(
        "UPDATE search_document SET started_at = ?1 WHERE session_id = ?2",
        rusqlite::params![early_ms, sid_early],
    )
    .unwrap();

    conn.execute(
        "UPDATE agent_session SET started_at = ?1 WHERE id = ?2",
        rusqlite::params![late_ms, sid_late],
    )
    .unwrap();
    conn.execute(
        "UPDATE search_document SET started_at = ?1 WHERE session_id = ?2",
        rusqlite::params![late_ms, sid_late],
    )
    .unwrap();

    // Query with before filter
    let hits_before = search(&conn, "database before:2026-08-15", 20).unwrap();
    assert_eq!(hits_before.len(), 1);
    assert_eq!(hits_before[0].session_id, sid_early);

    // Query with after filter
    let hits_after = search(&conn, "database after:2026-08-15", 20).unwrap();
    assert_eq!(hits_after.len(), 1);
    assert_eq!(hits_after[0].session_id, sid_late);

    // Query with range (both after and before)
    let hits_range = search(&conn, "database after:2026-08-01 before:2026-08-10", 20).unwrap();
    assert_eq!(hits_range.len(), 1);
    assert_eq!(hits_range[0].session_id, sid_early);
}

#[test]
fn model_filter_matches_session_and_segment_models() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();

    let sid1 = persist_claude(
        &conn,
        &blobs,
        &user_message("m1", "/p", "optimize vector operations"),
        "m1",
    );
    let sid2 = persist_claude(
        &conn,
        &blobs,
        &user_message("m2", "/p", "optimize matrix multiplication"),
        "m2",
    );

    conn.execute(
        "UPDATE agent_session SET primary_model = 'claude-3-5-sonnet-20241022' WHERE id = ?1",
        [&sid1],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_segment SET model = 'gpt-4o', provider = 'openai' WHERE session_id = ?1",
        [&sid2],
    )
    .unwrap();

    let hits_claude = search(&conn, "optimize model:claude-3-5", 20).unwrap();
    assert_eq!(hits_claude.len(), 1);
    assert_eq!(hits_claude[0].session_id, sid1);

    let hits_openai = search(&conn, "optimize model:openai", 20).unwrap();
    assert_eq!(hits_openai.len(), 1);
    assert_eq!(hits_openai[0].session_id, sid2);
}

#[test]
fn title_matches_are_ranked_higher_than_body_matches() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();

    // Session 1 has keyword in body text only
    let s1 = user_message("s1", "/p", "refactor auth token caching layer");
    let sid1 = persist_claude(&conn, &blobs, &s1, "s1");

    // Session 2 has keyword in its native title
    let s2 = format!(
        "{}{}",
        "{\"type\":\"custom-title\",\"sessionId\":\"s2\",\"customTitle\":\"Auth token refactoring\"}\n",
        user_message("s2", "/p", "general conversation without the keyword")
    );
    let sid2 = persist_claude(&conn, &blobs, &s2, "s2");

    let hits = search(&conn, "token", 20).unwrap();
    assert_eq!(hits.len(), 2);
    // Title hit should rank first
    assert_eq!(hits[0].session_id, sid2);
    assert_eq!(hits[0].field, "title");
    assert_eq!(hits[1].session_id, sid1);
    assert_eq!(hits[1].field, "text");
}

#[test]
fn has_patch_filter_scopes_search_results() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();

    // Session 1 has patch
    let patch_session = concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_patch\",\"cwd\":\"/p\",\"model_provider\":\"openai\"}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"refactor auth\"}}\n",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"patch_apply_end\",\"call_id\":\"c1\",\"changes\":{\"auth.rs\":{\"type\":\"modify\",\"unified_diff\":\"+added auth logic\"}}}}\n"
    );
    let parsed1 = CodexAdapter::new().parse_str(patch_session, "s_patch");
    let sid1 = persist_session(&conn, "codex", "Codex", &parsed1, &blobs).unwrap();

    // Session 2 has no patch
    let no_patch_session = concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_nopatch\",\"cwd\":\"/p\",\"model_provider\":\"openai\"}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"refactor logging\"}}\n"
    );
    let parsed2 = CodexAdapter::new().parse_str(no_patch_session, "s_nopatch");
    let _sid2 = persist_session(&conn, "codex", "Codex", &parsed2, &blobs).unwrap();

    let hits_all = search(&conn, "refactor", 20).unwrap();
    assert_eq!(hits_all.len(), 2);

    let hits_patch = search(&conn, "refactor has:patch", 20).unwrap();
    assert_eq!(hits_patch.len(), 1);
    assert_eq!(hits_patch[0].session_id, sid1);
}

// ── Filter-only queries and `repo:` by name ──────────────────────────────────

/// A Claude session whose only tool call failed.
fn claude_with_error(session: &str, text: &str) -> String {
    let call = format!("{{\"type\":\"assistant\",\"uuid\":\"a_{session}\",\"sessionId\":\"{session}\",\"cwd\":\"/p\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"t_{session}\",\"name\":\"Bash\",\"input\":{{\"command\":\"npm test\"}}}}]}}}}\n");
    let result = format!("{{\"type\":\"user\",\"uuid\":\"r_{session}\",\"sessionId\":\"{session}\",\"cwd\":\"/p\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t_{session}\",\"is_error\":true,\"content\":\"1 failing\"}}]}}}}\n");
    format!("{}{call}{result}", user_message(session, "/p", text))
}

/// Insert a repository row and point every segment of `sessions` at it.
fn link_repo(
    conn: &Connection,
    repo_id: &str,
    display_name: &str,
    primary_path: Option<&str>,
    sessions: &[&str],
) {
    conn.execute(
        "INSERT INTO repository (id, identity_key, display_name, primary_path,
                                 identity_confidence, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 'high', 0, 0)",
        rusqlite::params![
            repo_id,
            format!("gcd:{repo_id}"),
            display_name,
            primary_path
        ],
    )
    .unwrap();
    for sid in sessions {
        conn.execute(
            "UPDATE session_segment SET repository_id = ?1 WHERE session_id = ?2",
            rusqlite::params![repo_id, sid],
        )
        .unwrap();
        lore_core::search::reproject_for_test(conn, sid).unwrap();
    }
}

fn link_worktree(
    conn: &Connection,
    wt_id: &str,
    repo_id: &str,
    path: &str,
    branch_hint: Option<&str>,
    sessions: &[&str],
) {
    conn.execute(
        "INSERT INTO worktree (id, repository_id, path, git_common_dir_hash, branch_hint, is_primary, is_missing)
         VALUES (?1, ?2, ?3, 'gcd_1', ?4, 0, 0)",
        rusqlite::params![wt_id, repo_id, path, branch_hint],
    )
    .unwrap();
    for sid in sessions {
        conn.execute(
            "UPDATE session_segment SET repository_id = ?1, worktree_id = ?2 WHERE session_id = ?3",
            rusqlite::params![repo_id, wt_id, sid],
        )
        .unwrap();
        lore_core::search::reproject_for_test(conn, sid).unwrap();
    }
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

fn session_ids(hits: &[lore_ipc::SearchHit]) -> Vec<String> {
    sorted(hits.iter().map(|h| h.session_id.clone()).collect())
}

#[test]
fn has_error_alone_returns_exactly_the_sessions_with_an_error() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let e1 = persist_claude(
        &conn,
        &blobs,
        &claude_with_error("e1", "run the suite"),
        "e1",
    );
    let e2 = persist_claude(
        &conn,
        &blobs,
        &claude_with_error("e2", "build the app"),
        "e2",
    );
    persist_claude(
        &conn,
        &blobs,
        &user_message("ok1", "/p", "no failure here"),
        "ok1",
    );
    codex_at(
        &conn,
        &blobs,
        "ok2",
        "2026-08-11T10:00:00.000Z",
        "also fine",
    );

    let hits = search(&conn, "has:error", 20).unwrap();
    assert_eq!(session_ids(&hits), sorted(vec![e1, e2]));

    // One hit per session, shaped like a hit: no highlight markers, rank 0, and
    // a snippet taken from the session's opening text.
    assert_eq!(hits.len(), 2);
    for hit in &hits {
        assert_eq!(hit.source_kind, "message_part");
        assert_eq!(hit.rank, 0.0);
        assert!(!hit.snippet.contains(HIGHLIGHT_START));
        assert!(!hit.snippet.contains('\u{e001}'));
    }
    let snippets = sorted(hits.iter().map(|h| h.snippet.clone()).collect());
    assert_eq!(snippets, vec!["build the app", "run the suite"]);
}

#[test]
fn agent_codex_alone_returns_only_codex_sessions() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    persist_claude(&conn, &blobs, &user_message("c1", "/p", "claude one"), "c1");
    persist_claude(&conn, &blobs, &user_message("c2", "/p", "claude two"), "c2");
    codex_at(&conn, &blobs, "x1", "2026-08-11T10:00:01.000Z", "codex one");
    codex_at(&conn, &blobs, "x2", "2026-08-11T10:00:02.000Z", "codex two");

    let hits = search(&conn, "agent:codex", 20).unwrap();
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|h| h.agent_id == "codex"));
    // Newest first, and the snippet is the session's opening text.
    assert_eq!(hits[0].snippet, "codex two");
    assert_eq!(hits[1].snippet, "codex one");
    assert_eq!(hits[0].started_at, Some(1_786_442_402_000));

    assert_eq!(search(&conn, "agent:claude-code", 20).unwrap().len(), 2);
    assert!(search(&conn, "agent:nobody", 20).unwrap().is_empty());
}

#[test]
fn a_native_title_is_the_snippet_when_the_session_has_one() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let jsonl = format!(
        "{}{}",
        "{\"type\":\"custom-title\",\"sessionId\":\"t1\",\"customTitle\":\"Fix billing webhook signature\"}\n",
        user_message("t1", "/p", "hello there")
    );
    let sid = persist_claude(&conn, &blobs, &jsonl, "t1");

    let hits = search(&conn, "agent:claude-code", 20).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, sid);
    assert_eq!(hits[0].source_kind, "session");
    assert_eq!(hits[0].source_id, sid);
    assert_eq!(hits[0].field, "title");
    assert_eq!(hits[0].snippet, "Fix billing webhook signature");
}

#[test]
fn a_filter_only_snippet_never_surfaces_a_secret() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let secret = format!("ghp{}", "_0123456789abcdefghijklmnopqrstuvwxyz");
    persist_claude(
        &conn,
        &blobs,
        &user_message("k1", "/p", &format!("deploy with token {secret} now")),
        "k1",
    );

    let hits = search(&conn, "agent:claude-code", 20).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.starts_with("deploy with token "));
    assert!(hits[0].snippet.ends_with(" now"));
    assert!(!hits[0].snippet.contains(&secret));
    assert!(!hits[0]
        .snippet
        .contains("0123456789abcdefghijklmnopqrstuvwxyz"));
}

#[test]
fn a_long_multiline_opening_message_is_collapsed_and_shortened() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let long = format!("first line\\n\\n   second   line {}", "word ".repeat(80));
    persist_claude(&conn, &blobs, &user_message("l1", "/p", &long), "l1");

    let hits = search(&conn, "agent:claude-code", 20).unwrap();
    assert_eq!(hits.len(), 1);
    let snippet = &hits[0].snippet;
    assert!(snippet.starts_with("first line second line word word"));
    assert!(snippet.ends_with('…'));
    assert!(!snippet.contains('\n'));
    assert_eq!(snippet.chars().count(), 161);
}

#[test]
fn an_empty_or_filterless_query_returns_nothing() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    persist_claude(&conn, &blobs, &user_message("c1", "/p", "something"), "c1");
    codex_at(&conn, &blobs, "x1", "2026-08-11T10:00:00.000Z", "something");

    for raw in [
        "",
        "   \t\n ",
        "\u{feff}\u{200b}\u{200c}",
        // Filters that parse to nothing are not filters.
        "agent:",
        "repo: branch:",
        "before:not-a-date after:also-not",
        "git-source:bogus",
        "agent:\u{200b}\u{200c}",
    ] {
        for sort in [SortOrder::Relevance, SortOrder::Newest, SortOrder::Oldest] {
            let page = search_page(&conn, raw, 20, None, sort).unwrap();
            assert!(page.hits.is_empty(), "{raw:?} must return nothing");
            assert!(page.next_cursor.is_none());
        }
    }
}

#[test]
fn filter_only_paging_neither_drops_nor_repeats_a_session() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    // Codex sessions carry a start time; two share one, so the id tie-break
    // alone orders them. Claude sessions have none, so they form the trailing
    // NULL block.
    for (i, ts) in [
        "2026-08-11T10:00:01.000Z",
        "2026-08-11T10:00:02.000Z",
        "2026-08-11T10:00:02.000Z",
        "2026-08-11T10:00:03.000Z",
        "2026-08-11T10:00:04.000Z",
        "2026-08-11T10:00:05.000Z",
    ]
    .iter()
    .enumerate()
    {
        codex_at(
            &conn,
            &blobs,
            &format!("cx{i}"),
            ts,
            &format!("codex body {i}"),
        );
    }
    for i in 0..5 {
        persist_claude(
            &conn,
            &blobs,
            &user_message(&format!("cl{i}"), "/p", &format!("claude body {i}")),
            &format!("cl{i}"),
        );
    }
    let all: Vec<String> = conn
        .prepare("SELECT id FROM agent_session")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(all.len(), 11);
    link_repo(
        &conn,
        "repo_page",
        "pager",
        None,
        &all.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    for sort in [SortOrder::Relevance, SortOrder::Newest, SortOrder::Oldest] {
        let truth = search_page(&conn, "repo:pager", 100, None, sort).unwrap();
        assert_eq!(truth.hits.len(), 11, "{sort}: every session once");
        assert!(truth.next_cursor.is_none(), "{sort}: short page is the end");

        let mut paged: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = search_page(&conn, "repo:pager", 3, cursor.as_deref(), sort).unwrap();
            pages += 1;
            assert!(pages <= 12, "{sort}: pagination must terminate");
            paged.extend(page.hits.iter().map(|h| h.session_id.clone()));
            match page.next_cursor {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        let truth_ids: Vec<String> = truth.hits.iter().map(|h| h.session_id.clone()).collect();
        assert_eq!(paged, truth_ids, "{sort}: paged order equals single-shot");
        assert_eq!(
            sorted(paged),
            sorted(all.clone()),
            "{sort}: complete, no repeats"
        );

        // Timestamps lead, in the requested direction; the NULL block trails.
        let stamps: Vec<Option<i64>> = truth.hits.iter().map(|h| h.started_at).collect();
        assert!(stamps[..6].iter().all(Option::is_some));
        assert!(stamps[6..].iter().all(Option::is_none));
        let dated: Vec<i64> = stamps[..6].iter().map(|s| s.unwrap()).collect();
        let mut expected = dated.clone();
        if sort == SortOrder::Oldest {
            expected.sort();
        } else {
            expected.sort_by(|a, b| b.cmp(a));
        }
        assert_eq!(dated, expected, "{sort}: Relevance falls back to newest");
    }
}

#[test]
fn a_full_final_search_page_has_no_cursor() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    for i in 0..4 {
        codex_at(
            &conn,
            &blobs,
            &format!("cx{i}"),
            "2026-08-11T10:00:00.000Z",
            "shared words",
        );
    }
    for query in ["agent:codex", "shared"] {
        for sort in [SortOrder::Relevance, SortOrder::Newest, SortOrder::Oldest] {
            let all = search_page(&conn, query, 4, None, sort).unwrap();
            assert_eq!(all.hits.len(), 4);
            assert!(all.next_cursor.is_none(), "{query}: exactly one full page");
            let first = search_page(&conn, query, 2, None, sort).unwrap();
            assert_eq!(first.hits, all.hits[..2]);
            let cursor = first.next_cursor.as_deref().unwrap();
            let last = search_page(&conn, query, 2, Some(cursor), sort).unwrap();
            assert_eq!(last.hits, all.hits[2..]);
            assert!(
                last.next_cursor.is_none(),
                "{query}: exactly two full pages"
            );
        }
    }
}

#[test]
fn a_cursor_from_the_other_kind_of_query_degrades_to_the_first_page() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    for i in 0..4 {
        codex_at(
            &conn,
            &blobs,
            &format!("x{i}"),
            &format!("2026-08-11T10:00:0{i}.000Z"),
            "shared words",
        );
    }
    let first_filter = search_page(&conn, "agent:codex", 2, None, SortOrder::Newest).unwrap();
    let first_term = search_page(&conn, "shared", 2, None, SortOrder::Newest).unwrap();
    let filter_cursor = first_filter.next_cursor.clone().unwrap();
    let term_cursor = first_term.next_cursor.clone().unwrap();

    let fed = search_page(
        &conn,
        "agent:codex",
        2,
        Some(&term_cursor),
        SortOrder::Newest,
    )
    .unwrap();
    assert_eq!(fed, first_filter);
    let fed = search_page(&conn, "shared", 2, Some(&filter_cursor), SortOrder::Newest).unwrap();
    assert_eq!(fed, first_term);

    // A malformed cursor is the first page, never an error.
    for bad in ["", "s:", "s:n:", "s:x:abc", "s:5", "garbage", "s::1"] {
        let page = search_page(&conn, "agent:codex", 2, Some(bad), SortOrder::Newest).unwrap();
        assert_eq!(page, first_filter, "{bad:?}");
    }
}

/// Three repositories over five sessions, for the `repo:` tests.
///   repo_alpha  display "Lore"       root /work/Lore-Core   -> a1, a2
///   repo_beta   display "other-name" root /home/me/Beta     -> b1
///   repo_gamma  display "lore"       root /srv/lore         -> g1   (shares a name)
fn repo_fixture() -> (Connection, tempfile::TempDir, [String; 4]) {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (bd, blobs) = store();
    let a1 = persist_claude(&conn, &blobs, &user_message("a1", "/p", "alpha one"), "a1");
    let a2 = persist_claude(&conn, &blobs, &user_message("a2", "/p", "alpha two"), "a2");
    let b1 = persist_claude(&conn, &blobs, &user_message("b1", "/p", "beta one"), "b1");
    let g1 = persist_claude(&conn, &blobs, &user_message("g1", "/p", "gamma one"), "g1");
    persist_claude(&conn, &blobs, &user_message("n1", "/p", "unlinked"), "n1");
    link_repo(
        &conn,
        "repo_alpha",
        "Lore",
        Some("/work/Lore-Core"),
        &[&a1, &a2],
    );
    link_repo(
        &conn,
        "repo_beta",
        "other-name",
        Some("/home/me/Beta"),
        &[&b1],
    );
    link_repo(&conn, "repo_gamma", "lore", Some("/srv/lore"), &[&g1]);
    (conn, bd, [a1, a2, b1, g1])
}

#[test]
fn repo_by_id_and_by_name_return_the_same_sessions() {
    let (conn, _bd, [_a1, _a2, b1, _g1]) = repo_fixture();

    // Id, display name, and the last component of the root all name repo_beta.
    for q in [
        "repo:repo_beta",
        "repo:other-name",
        "repo:Beta",
        "repo:Beta.git",
        "repo:beta.git",
        "repo:other-name.git",
        "repo:Beta/",
        "repo:/home/me/Beta",
        "repo:me/Beta",
    ] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(session_ids(&hits), vec![b1.clone()], "{q}");
    }
    // Terms combine with a name exactly as they do with an id.
    for q in [
        "beta repo:repo_beta",
        "beta repo:other-name",
        "beta repo:beta",
    ] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(session_ids(&hits), vec![b1.clone()], "{q}");
    }
    assert!(search(&conn, "alpha repo:repo_beta", 20)
        .unwrap()
        .is_empty());
    assert!(search(&conn, "alpha repo:other-name", 20)
        .unwrap()
        .is_empty());
}

#[test]
fn repo_with_an_unknown_name_returns_nothing() {
    let (conn, _bd, _ids) = repo_fixture();
    for q in [
        "repo:nonexistent",
        "repo:lor",
        "repo:Lore-Cor",
        "repo:repo_",
        "alpha repo:nonexistent",
    ] {
        assert!(search(&conn, q, 20).unwrap().is_empty(), "{q}");
    }
    // An archive with no repository rows at all: still nothing, and no error.
    let empty = lore_core::storage::open_in_memory().unwrap();
    assert!(search(&empty, "repo:anything", 20).unwrap().is_empty());
}

#[test]
fn repo_name_matching_is_case_insensitive() {
    let (conn, _bd, [_a1, _a2, b1, _g1]) = repo_fixture();
    for q in [
        "repo:BETA",
        "repo:beta",
        "repo:Beta",
        "repo:OTHER-NAME",
        "repo:Other-Name",
    ] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(session_ids(&hits), vec![b1.clone()], "{q}");
    }
    // The root's last component is matched whole: `LORE-CORE` is repo_alpha's
    // root name, so it finds only repo_alpha's two sessions.
    let core = search(&conn, "repo:LORE-CORE", 20).unwrap();
    assert_eq!(core.len(), 2);
    assert!(core.iter().all(|h| h.snippet.starts_with("alpha")));
}

#[test]
fn a_name_shared_by_two_repositories_returns_both() {
    let (conn, _bd, [a1, a2, b1, g1]) = repo_fixture();
    // "Lore" (repo_alpha) and "lore" (repo_gamma) are one name, case-folded.
    for q in ["repo:lore", "repo:LORE", "repo:Lore"] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(
            session_ids(&hits),
            sorted(vec![a1.clone(), a2.clone(), g1.clone()]),
            "{q}"
        );
    }
    // Two repositories whose roots end in the same component (one with a
    // trailing slash) resolve together too; the id form still picks just one.
    conn.execute(
        "UPDATE repository SET primary_path = '/mnt/Beta/' WHERE id = 'repo_alpha'",
        [],
    )
    .unwrap();
    let hits = search(&conn, "repo:beta", 20).unwrap();
    assert_eq!(
        session_ids(&hits),
        sorted(vec![a1, a2, b1.clone()]),
        "alpha's two sessions plus beta's"
    );
    assert_eq!(
        session_ids(&search(&conn, "repo:repo_beta", 20).unwrap()),
        vec![b1]
    );
}

#[test]
fn repo_name_combines_with_other_filters() {
    let (conn, _bd, _ids) = repo_fixture();
    assert!(search(&conn, "repo:lore has:error", 20).unwrap().is_empty());
    assert_eq!(
        search(&conn, "repo:lore agent:claude-code", 20)
            .unwrap()
            .len(),
        3
    );
    assert!(search(&conn, "repo:lore agent:codex", 20)
        .unwrap()
        .is_empty());
}

#[test]
fn repo_filter_handles_non_ascii_and_git_suffix() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let j1 = persist_claude(
        &conn,
        &blobs,
        &user_message("j1", "/p", "日本語コミット"),
        "j1",
    );
    link_repo(&conn, "repo_jp", "日本", Some("/srv/git/日本"), &[&j1]);

    for q in [
        "repo:日本",
        "repo:日本.git",
        "repo:日本.GIT",
        "repo:日本/",
        "repo:/srv/git/日本",
    ] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(hits.len(), 1, "{q}");
        assert_eq!(hits[0].session_id, j1);
    }
}

#[test]
fn worktree_by_id_and_by_name_and_path_return_the_same_sessions() {
    let (conn, _bd, [a1, _a2, _b1, _g1]) = repo_fixture();
    link_worktree(
        &conn,
        "wt_alpha_feat",
        "repo_alpha",
        "/work/Lore-Core-wt/feat",
        Some("feat"),
        &[&a1],
    );

    for q in [
        "worktree:wt_alpha_feat",
        "worktree:feat",
        "worktree:feat/",
        "worktree:/work/Lore-Core-wt/feat",
        "worktree:Lore-Core-wt/feat",
        "worktree:\\work\\Lore-Core-wt\\feat",
    ] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(session_ids(&hits), vec![a1.clone()], "{q}");
    }
    assert!(search(&conn, "beta worktree:feat", 20).unwrap().is_empty());
}

#[test]
fn worktree_filter_handles_non_ascii_and_git_suffix() {
    let conn = lore_core::storage::open_in_memory().unwrap();
    let (_bd, blobs) = store();
    let j1 = persist_claude(
        &conn,
        &blobs,
        &user_message("j1", "/p", "日本語コミット"),
        "j1",
    );
    link_repo(&conn, "repo_jp", "日本", Some("/srv/git/日本"), &[&j1]);
    link_worktree(
        &conn,
        "wt_jp",
        "repo_jp",
        "/srv/git/日本/作業木",
        Some("作業木"),
        &[&j1],
    );

    for q in [
        "worktree:wt_jp",
        "worktree:作業木",
        "worktree:作業木.git",
        "worktree:作業木/",
        "worktree:/srv/git/日本/作業木",
    ] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(hits.len(), 1, "{q}");
        assert_eq!(hits[0].session_id, j1);
    }
}

#[test]
fn worktree_filter_matches_hierarchical_branch_name() {
    let (conn, _bd, [a1, _a2, _b1, _g1]) = repo_fixture();
    link_worktree(
        &conn,
        "wt_hierarchical",
        "repo_alpha",
        "/work/trees/wt1",
        Some("feature/auth"),
        &[&a1],
    );

    for q in [
        "worktree:wt_hierarchical",
        "worktree:auth",
        "worktree:feature/auth",
        "worktree:feature/auth/",
    ] {
        let hits = search(&conn, q, 20).unwrap();
        assert_eq!(session_ids(&hits), vec![a1.clone()], "{q}");
    }
}

#[test]
fn hostile_filter_values_cannot_break_the_query() {
    let (conn, _bd, _ids) = repo_fixture();
    let sessions_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM agent_session", [], |r| r.get(0))
        .unwrap();

    // None contains whitespace, so each stays a single filter value. Each is
    // run alone (filter-only path) and beside a term (FTS path).
    let match_nothing = [
        "repo:*",
        "repo:%",
        "repo:_",
        "repo:'",
        "repo:\"",
        "repo:\"'",
        "repo:'OR'1'='1",
        "repo:');DROP/**/TABLE/**/agent_session;--",
        "repo:\\",
        "repo:[]",
        "repo:\"]",
        "agent:\"",
        "agent:*",
        "agent:%",
        "agent:'OR'1'='1",
        "tool:*",
        "tool:\"",
        "branch:*",
        "branch:%",
        "branch:\"",
        "commit:%",
        "commit:*",
        "worktree:*",
        "model:%",
        "model:_",
        "model:*",
    ];
    for q in match_nothing {
        for full in [q.to_string(), format!("alpha {q}")] {
            for sort in [SortOrder::Relevance, SortOrder::Newest, SortOrder::Oldest] {
                let page = search_page(&conn, &full, 20, None, sort)
                    .unwrap_or_else(|e| panic!("{full:?} errored: {e}"));
                assert!(page.hits.is_empty(), "{full:?} must match nothing");
            }
        }
    }
    // Values that sanitize to nothing, and quote-only paths, must not error.
    for q in ["repo:\u{0}", "path:\"", "path:'"] {
        search_page(&conn, q, 20, None, SortOrder::Newest)
            .unwrap_or_else(|e| panic!("{q:?} errored: {e}"));
    }

    let sessions_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM agent_session", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sessions_before, sessions_after);
    // The archive still answers an ordinary query afterwards.
    assert_eq!(search(&conn, "repo:repo_beta", 20).unwrap().len(), 1);
}
