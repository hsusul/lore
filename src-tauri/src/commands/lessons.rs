//! Desktop adapters for the shared Find lessons runner.
pub(crate) use lore_lessons::*;

use super::auto_lessons::{self, Runner};
use crate::state::AppState;
use lore_ipc::LessonAgentDto;
use tauri::State;

#[tauri::command]
pub async fn lesson_agents() -> Result<Vec<LessonAgentDto>, String> {
    tauri::async_runtime::spawn_blocking(lore_lessons::lesson_agents)
        .await
        .map_err(|e| e.to_string())?
}

/// Run the person's `agent` on the lore-lessons skill and return its report.
/// Proposals it files land in the vault's inbox for review.
#[tauri::command]
pub async fn find_lessons(state: State<'_, AppState>, agent: String) -> Result<String, String> {
    let agent = Agent::parse(&agent).ok_or("unknown agent")?;
    let guard = state.lessons.try_take(Runner::Manual).ok_or(BUSY)?;
    let prepared = Prepared::locate(agent, &state.archive_dir, None)?;
    // The automatic run uses the agent the person last chose here.
    if let Err(e) = auto_lessons::remember_agent(&state.db, agent) {
        eprintln!("warning: could not remember the Find lessons agent: {e}");
    }
    let archive = state.archive_dir.clone();
    let run_id = run_id(agent, lore_core::now_ms());
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        // No vault means no ledger: every correction is new, and none is
        // recorded, as the agent cannot file a proposal without one either.
        let vault = open_vault();
        let cross_process = vault
            .as_ref()
            .map(|v| {
                try_guard(v)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| BUSY.to_owned())
            })
            .transpose()?;
        let pending = pending(&archive, vault.as_ref(), lore_core::now_ms())?;
        prepared
            .with_guard(cross_process.as_ref())?
            .run_on(&pending, vault.as_ref(), &run_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use lore_memory::{
        considered::{self, CorrectionId},
        mine,
        vault::Vault,
    };
    const PINNED_FILE: &str = "pinned";
    /// 2026-08-01T10:00:00Z, when the test archive's first session starts.
    const AUG_1: i64 = 1_785_578_400_000;

    #[test]
    fn a_run_reads_new_corrections_and_the_windows_replies_once() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::commands::memory::tests::archive(
            dir.path(),
            &[&[
                ("user", "add axios"),
                ("assistant", "Running npm install axios."),
                ("user", "no, use pnpm not npm"),
                ("assistant", "Switched to pnpm."),
                ("user", "put the changelog entry on top"),
            ]],
        );
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        let turns = mine::read_turns(&conn).unwrap();
        let replies = mine::replies_in(&turns, &mine::Limits::default(), i64::MIN);
        assert_eq!(replies.len(), 1);
        let reply = CorrectionId::of(&replies[0]);

        // An hour later the run reads the correction and the reply.
        let pending = pending_in(&conn, Some(&vault), AUG_1 + 3_600_000).unwrap();
        assert_eq!(pending.len(), 2, "{pending:?}");
        assert!(pending.contains(&reply));
        // Three days later the reply has left the window.
        let later = pending_in(&conn, Some(&vault), AUG_1 + 3 * 86_400_000).unwrap();
        assert_eq!(later.len(), 1);
        assert!(!later.contains(&reply));

        // Once a run read both, nothing is new and no agent starts.
        considered::record(&vault, &pending, "run-1").unwrap();
        let none = pending_in(&conn, Some(&vault), AUG_1 + 3_600_000).unwrap();
        assert!(none.is_empty());
        let pinned = dir.path().join(PINNED_FILE);
        let result = run_pinned(&none, &pinned, Some(&vault), "run-2", || {
            panic!("the agent was started")
        });
        assert_eq!(result, Ok(NOTHING_NEW.to_owned()));
    }
}
