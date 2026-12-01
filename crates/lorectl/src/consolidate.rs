//! Daily maintenance runs in the detached session-start catch-up worker.
mod merge;
mod retire;
mod rewrite;

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

use lore_memory::vault::Vault;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

const DAY: i64 = 86_400;
const STATE: &str = "consolidation.json";

// A pass reserves one call immediately before each provider dispatch. A pass
// that fails after changing a note must recognize that change on retry.
type Reserve<'a> = dyn FnMut() -> Result<(), String> + 'a;
type Pass = fn(&Vault, &mut Reserve<'_>) -> Result<(), String>;

pub(crate) fn run_due(vault: &Vault) -> Result<(), String> {
    if crate::pause::Pauses::load(vault)?.paused() {
        return Ok(());
    }
    let local = retire::run_due(vault);
    local.and(run_passes(vault, &[merge::run, rewrite::run]))
}

fn run_passes(vault: &Vault, passes: &[Pass]) -> Result<(), String> {
    if passes.is_empty() || crate::pause::Pauses::load(vault)?.paused() {
        return Ok(());
    }
    let cap = match std::env::var("LORE_CONSOLIDATE_DAILY_LIMIT") {
        Ok(s) => s.parse().map_err(|_| "invalid consolidation daily limit")?,
        Err(std::env::VarError::NotPresent) => 3,
        Err(e) => return Err(e.to_string()),
    };
    scheduled(
        &vault.lore_dir(),
        || OffsetDateTime::now_utc().unix_timestamp(),
        cap,
        |reserve| {
            for pass in passes {
                pass(vault, reserve)?;
            }
            Ok(())
        },
    )
}

#[derive(Default, Serialize, Deserialize)]
struct Schedule {
    completed_at: Option<i64>,
    budget_day: i64,
    calls: usize,
}

impl Schedule {
    fn load(dir: &Path) -> io::Result<Self> {
        match fs::read(dir.join(STATE)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    fn save(&self, dir: &Path) -> io::Result<()> {
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file(), self)?;
        file.as_file().sync_all()?;
        file.persist(dir.join(STATE))?;
        File::open(dir)?.sync_all()
    }

    fn reserve(&mut self, dir: &Path, day: i64, cap: usize) -> Result<(), String> {
        if day > self.budget_day {
            self.budget_day = day;
            self.calls = 0;
        }
        if self.calls >= cap {
            return Err("consolidation daily provider limit reached".into());
        }
        self.calls += 1;
        self.save(dir).map_err(|e| e.to_string())
    }
}

fn scheduled(
    dir: &Path,
    now: impl Fn() -> i64,
    cap: usize,
    pass: impl FnOnce(&mut Reserve<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("consolidation.lock"))
        .map_err(|e| e.to_string())?;
    scheduled_with_file(dir, lock, now, cap, pass)
}

fn scheduled_with_file(
    dir: &Path,
    lock: File,
    now: impl Fn() -> i64,
    cap: usize,
    pass: impl FnOnce(&mut Reserve<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let _lock = match crate::file_lock::FileLock::try_acquire(lock) {
        Ok(lock) => lock,
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(e)) => return Err(e.to_string()),
    };
    let mut schedule = Schedule::load(dir).map_err(|e| e.to_string())?;
    if schedule
        .completed_at
        .is_some_and(|at| now().saturating_sub(at) < DAY)
    {
        return Ok(());
    }

    pass(&mut || schedule.reserve(dir, now().div_euclid(DAY), cap))?;
    schedule.completed_at = Some(now());
    schedule.save(dir).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_handle_allows_retry_after_failed_pass() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let owner = File::create(dir.join("consolidation.lock")).unwrap();
        let _inherited = owner.try_clone().unwrap();
        let first = scheduled_with_file(
            dir,
            owner,
            || DAY,
            1,
            |reserve| {
                reserve()?;
                Err("provider failed".into())
            },
        );
        assert_eq!(first.unwrap_err(), "provider failed");
        let retry = scheduled(dir, || DAY, 1, |reserve| reserve());
        assert_eq!(
            retry.unwrap_err(),
            "consolidation daily provider limit reached"
        );
    }

    #[test]
    fn competing_wake_skips_and_success_is_due_again_after_24_hours() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        scheduled(
            dir,
            || DAY - 10,
            0,
            |_| scheduled(dir, || DAY - 10, 0, |_| panic!("duplicate pass")),
        )
        .unwrap();
        scheduled(dir, || DAY, 0, |_| panic!("midnight is too soon")).unwrap();
        let mut ran = false;
        scheduled(
            dir,
            || 2 * DAY - 10,
            0,
            |_| {
                ran = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(ran);
    }

    #[test]
    fn failed_pass_retries_with_persisted_reservations_and_separate_daily_cap() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("seen.json"), "learner state").unwrap();
        for _ in 0..2 {
            let error = scheduled(
                dir,
                || DAY - 1,
                2,
                |reserve| {
                    reserve()?;
                    Err("provider failed".into())
                },
            )
            .unwrap_err();
            assert_eq!(error, "provider failed");
        }
        let error = scheduled(dir, || DAY - 1, 2, |reserve| reserve()).unwrap_err();
        assert!(error.contains("daily provider limit"));
        assert_eq!(Schedule::load(dir).unwrap().completed_at, None);
        scheduled(dir, || DAY, 2, |reserve| reserve()).unwrap();
        let state = Schedule::load(dir).unwrap();
        assert_eq!((state.calls, state.completed_at), (1, Some(DAY)));
        assert_eq!(fs::read(dir.join("seen.json")).unwrap(), b"learner state");
    }

    #[test]
    fn no_registered_pass_or_paused_vault_records_no_completion() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let vault = Vault::open(temp.path()).unwrap();
        fs::create_dir(vault.lore_dir()).unwrap();
        run_passes(&vault, &[]).unwrap();
        fs::write(
            vault.lore_dir().join("learning-pauses.json"),
            r#"[{"start":0,"end":null}]"#,
        )
        .unwrap();
        run_passes(&vault, &[|_, _| panic!("paused")]).unwrap();
        assert!(!vault.lore_dir().join(STATE).exists());
    }
}
