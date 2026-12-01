//! Synchronous archive scanning, browsing, search, export, and forget on a
//! synthetic Claude and Codex profile.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::cell::RefCell;

use lore_core::adapters::AdapterRegistry;
use lore_core::pipeline::{NullSink, ProgressEvent, ProgressSink};
use lore_core::storage::blob::BlobStore;
use lore_core::synthetic::{generate, ProfileSpec};
use lore_core::worker::{open_worker, WorkerConfig};
use rusqlite::Connection;

#[derive(Default)]
struct RecordingSink(RefCell<Vec<ProgressEvent>>);

impl ProgressSink for RecordingSink {
    fn emit(&self, event: ProgressEvent) {
        self.0.borrow_mut().push(event);
    }
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn archive_scan_browse_search_export_forget() {
    let home = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let blob_dir = tempfile::tempdir().unwrap();
    let db_path = data.path().join("lore.db");

    let spec = ProfileSpec {
        claude_sessions: 12,
        codex_sessions: 12,
        max_extra_turns: 3,
        seed: 99,
    };
    let profile = generate(home.path(), &spec).unwrap();
    let total = (profile.claude_files + profile.codex_files) as i64;
    let config = profile.discovery_config();

    // Query through a separate connection to the same archive.
    let ui = lore_core::storage::open(&db_path).unwrap();
    let ui_blobs = BlobStore::open(blob_dir.path()).unwrap();

    let worker = open_worker(
        &db_path,
        AdapterRegistry::v0(),
        BlobStore::open(blob_dir.path()).unwrap(),
        config.clone(),
        WorkerConfig::default(),
    )
    .unwrap();
    let sink = RecordingSink::default();
    worker.scan(&sink).unwrap();
    assert_eq!(count(&ui, "SELECT count(*) FROM agent_session"), total);
    assert!(sink
        .0
        .borrow()
        .iter()
        .any(|event| matches!(event, ProgressEvent::Ingested { .. })));

    let new_file = profile
        .codex_root
        .join("2026/08/03/rollout-e2e0000000000.jsonl");
    std::fs::create_dir_all(new_file.parent().unwrap()).unwrap();
    std::fs::write(&new_file, new_codex_session()).unwrap();
    assert_eq!(worker.scan(&NullSink).unwrap().ingested, 1);
    let sessions_now = total + 1;
    assert_eq!(
        count(&ui, "SELECT count(*) FROM agent_session"),
        sessions_now
    );

    // list_detected_agents
    let agents =
        lore_core::source_roots::detected_agents(&ui, &AdapterRegistry::v0(), &config).unwrap();
    assert_eq!(agents.len(), 2, "both native adapters are present");
    assert!(agents.iter().all(|a| a.installed && a.session_count > 0));

    // list_repositories (git enrich over synthetic cwds must not error).
    let _repos = lore_core::query::list_repositories(&ui).unwrap();

    // list_sessions
    let sessions = lore_core::query::list_sessions(&ui, 10_000).unwrap();
    assert_eq!(sessions.len() as i64, sessions_now);
    let started: Vec<Option<i64>> = sessions.iter().map(|s| s.started_at).collect();
    assert!(
        started.windows(2).all(|w| w[0] >= w[1]),
        "list_sessions must be newest-first"
    );

    // get_session detail (segments, ordered messages/parts, file events).
    let target = sessions
        .iter()
        .find(|s| s.message_count > 0)
        .expect("a session with messages");
    let detail = lore_core::query::get_session(&ui, &target.id)
        .unwrap()
        .expect("session detail resolves");
    assert_eq!(detail.summary.id, target.id);
    assert!(!detail.messages.is_empty());
    assert!(detail.messages.iter().all(|m| !m.parts.is_empty()));

    // get_git_snapshot + session_secret_count (must not error).
    let _git = lore_core::query::get_git_snapshot(&ui, &target.id).unwrap();
    assert_eq!(lore_core::query::secret_count(&ui, &target.id).unwrap(), 0);

    // search over the redacted projections built during ingest.
    let hits = lore_core::search::search(&ui, "backoff", 50).unwrap();
    assert!(!hits.is_empty(), "expected search hits for a known term");
    assert!(hits.iter().all(|h| !h.snippet.is_empty()));

    // export_session_markdown (masked by default).
    let md = lore_core::export::export_session_markdown(&ui, &target.id, false)
        .unwrap()
        .expect("markdown export");
    assert!(
        md.contains("# ") || md.contains('#'),
        "export has a heading"
    );

    // Forgetting one session leaves its peers available.
    let report = lore_core::forget::forget_session(&ui, &ui_blobs, &target.id).unwrap();
    let _ = report.blobs_removed;
    assert!(
        lore_core::query::get_session(&ui, &target.id)
            .unwrap()
            .is_none(),
        "the forgotten session is gone"
    );
    assert_eq!(
        count(&ui, "SELECT count(*) FROM agent_session"),
        sessions_now - 1,
        "exactly one session was forgotten; peers remain"
    );

    // core_version is reported (trivial command).
    assert!(!lore_core::version().is_empty());
}

/// A minimal Codex rollout with a distinct session ID.
fn new_codex_session() -> String {
    [
        r#"{"type":"session_meta","timestamp":"2026-08-15T09:00:00.000Z","payload":{"id":"019eE2E0-0000-7000-8000-00000000e2e0","cwd":"/proj","cli_version":"0.133.0","source":"cli","model_provider":"openai","git":{"branch":"main","commit_hash":"e2e123","repository_url":"github.com/x/proj"}}}"#,
        r#"{"type":"turn_context","timestamp":"2026-08-15T09:00:00.500Z","payload":{"cwd":"/proj","model":"gpt-x","effort":"medium","turn_id":"t1"}}"#,
        r#"{"type":"response_item","timestamp":"2026-08-15T09:00:01.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"new archive session"}]}}"#,
        r#"{"type":"response_item","timestamp":"2026-08-15T09:00:02.000Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ingested during the next scan"}]}}"#,
        r#"{"type":"event_msg","timestamp":"2026-08-15T09:00:03.000Z","payload":{"type":"task_complete","last_agent_message":"done","duration_ms":3000,"turn_id":"t1"}}"#,
    ]
    .join("\n")
        + "\n"
}
