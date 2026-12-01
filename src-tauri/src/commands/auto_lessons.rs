//! Desktop wake-ups use the same archive-backed automatic scheduler as the
//! standalone hooks. The app timer throttles inexpensive checks and reports
//! outcomes to Settings. The CLI owns provider execution, cost and recovery.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lore_ipc::AutoLessonsDto;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use super::lessons::{self, Agent};
use crate::state::AppState;

/// The setting that holds [`AutoLessons`], as JSON.
pub(crate) const KEY: &str = "lessons.auto";
/// The event the UI hears when an automatic run starts or ends.
pub(crate) const EVENT: &str = "auto_lessons";
/// At most one automatic run finishes in this long.
pub(crate) const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// A check that found nothing new is not repeated for this long, so a stream
/// of watcher events does not mine the archive again and again. A run that
/// did not finish is tried again after this long, too.
pub(crate) const HOUR_MS: i64 = 60 * 60 * 1000;
/// After this many attempts in a row did not finish, no more are made until a
/// day after the first of them, so a lasting failure does not spend usage
/// every hour.
pub(crate) const MAX_FAILURES: u32 = 3;
/// An outcome is one line in Settings; a longer error is cut.
const OUTCOME_CHARS: usize = 200;
/// How long after launch the [`DueTimer`] first checks.
pub(crate) const FIRST_TICK: Duration = Duration::from_secs(60);
/// How often the [`DueTimer`] checks after that.
pub(crate) const TICK: Duration = Duration::from_secs(15 * 60);

/// The automatic run's setting and what it last did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AutoLessons {
    /// On unless the person turned it off.
    pub enabled: bool,
    /// When an automatic run last finished: its agent exited successfully and
    /// the ledger recorded what it read.
    pub last_finished_ms: Option<i64>,
    /// When an automatic run last started, or last failed to finish or start.
    pub last_attempt_ms: Option<i64>,
    /// Attempts in a row that did not finish. A run counts as one when it
    /// starts, and stops counting when it finishes, so a run cut off by the
    /// app quitting counts too.
    pub consecutive_failures: u32,
    /// When the first of those attempts started.
    pub failing_since_ms: Option<i64>,
    /// When Lore last looked for new corrections on its own.
    pub last_check_ms: Option<i64>,
    /// What that look led to, in a short sentence.
    pub last_outcome: Option<String>,
    /// Presentation timestamps from the shared scheduler. Only the CLI spends its budget.
    display_run_ms: Option<i64>,
    display_next_ms: Option<i64>,
    /// The agent the person last ran Find lessons with, as `find_lessons` takes it.
    pub agent: Option<String>,
    /// When an automatic run last started an agent, as stored before runs that
    /// did not finish were told apart. [`AutoLessons::load`] moves it into the
    /// fields above; it is never written.
    #[serde(rename = "last_run_ms", skip_serializing)]
    legacy_last_run_ms: Option<i64>,
}

impl Default for AutoLessons {
    fn default() -> Self {
        Self {
            enabled: true,
            last_finished_ms: None,
            last_attempt_ms: None,
            consecutive_failures: 0,
            failing_since_ms: None,
            last_check_ms: None,
            last_outcome: None,
            display_run_ms: None,
            display_next_ms: None,
            agent: None,
            legacy_last_run_ms: None,
        }
    }
}

/// Recognize completed runs stored by older desktop versions.
fn finished_outcome(outcome: &str) -> bool {
    outcome.contains(" new correction") && outcome.contains(" and filed ")
}

impl AutoLessons {
    /// The stored setting; the defaults when it is unset or unreadable.
    fn load(conn: &Connection) -> Self {
        lore_core::settings::get(conn, KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
            .migrated()
    }

    /// Move an old `last_run_ms` into the new fields: a run whose stored
    /// outcome says it filed lessons finished; any other was an attempt that
    /// did not.
    fn migrated(mut self) -> Self {
        let Some(t) = self.legacy_last_run_ms.take() else {
            return self;
        };
        if self.last_finished_ms.is_some() || self.last_attempt_ms.is_some() {
            return self;
        }
        if self.last_outcome.as_deref().is_some_and(finished_outcome) {
            self.last_finished_ms = Some(t);
        } else {
            self.last_attempt_ms = Some(t);
            self.consecutive_failures = 1;
            self.failing_since_ms = Some(t);
        }
        self
    }

    fn save(&self, conn: &Connection) -> Result<(), String> {
        let json = serde_json::to_string(self).map_err(|e| e.to_string())?;
        lore_core::settings::set(conn, KEY, &json).map_err(|e| e.to_string())
    }

    fn dto(&self, running: bool, now_ms: i64) -> AutoLessonsDto {
        let next_ms = match due(self, now_ms, running) {
            Due::NotYet { next_ms } => Some(next_ms),
            _ => None,
        };
        AutoLessonsDto {
            enabled: self.enabled,
            running,
            last_run_ms: self
                .last_finished_ms
                .max(self.last_attempt_ms)
                .max(self.display_run_ms),
            last_check_ms: self.last_check_ms,
            last_outcome: self.last_outcome.clone(),
            next_ms: next_ms.max(self.display_next_ms.filter(|t| *t > now_ms)),
        }
    }
}

/// Change the stored setting with `change`, under one hold of `db`.
fn update(
    db: &Mutex<Connection>,
    change: impl FnOnce(&mut AutoLessons),
) -> Result<AutoLessons, String> {
    let conn = db.lock().map_err(|_| "state lock poisoned")?;
    let mut settings = AutoLessons::load(&conn);
    change(&mut settings);
    settings.save(&conn)?;
    Ok(settings)
}

/// Remember `agent` as the one the person last ran Find lessons with.
pub(crate) fn remember_agent(db: &Mutex<Connection>, agent: Agent) -> Result<(), String> {
    update(db, |s| s.agent = Some(agent.id().to_owned())).map(|_| ())
}

/// Whether an automatic run may look for new corrections now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Due {
    /// The person turned it off.
    Disabled,
    /// A run, manual or automatic, is going.
    Busy,
    /// Too soon after the last finished run, the last failed one, or the last
    /// empty check.
    NotYet { next_ms: i64 },
    /// Look for new corrections, and run when there are any.
    CheckForNew,
}

/// Decide, without mining, whether to look for new corrections at `now_ms`:
/// at most one finished run a day, a retry an hour after a run that did not
/// finish, none after [`MAX_FAILURES`] in a row until a day after the first,
/// and at most one look an hour.
pub(crate) fn due(settings: &AutoLessons, now_ms: i64, running: bool) -> Due {
    if !settings.enabled {
        return Due::Disabled;
    }
    if running {
        return Due::Busy;
    }
    let plus = |t: Option<i64>, ms: i64| t.map(|t| t.saturating_add(ms));
    let after_finish = plus(settings.last_finished_ms, DAY_MS);
    let failing = settings.consecutive_failures > 0;
    let after_retry = plus(settings.last_attempt_ms.filter(|_| failing), HOUR_MS);
    let after_streak = plus(
        settings
            .failing_since_ms
            .or(settings.last_attempt_ms)
            .filter(|_| settings.consecutive_failures >= MAX_FAILURES),
        DAY_MS,
    );
    let after_check = plus(settings.last_check_ms, HOUR_MS);
    match after_finish
        .max(after_retry)
        .max(after_streak)
        .max(after_check)
    {
        Some(next_ms) if now_ms < next_ms => Due::NotYet { next_ms },
        _ => Due::CheckForNew,
    }
}

/// Who holds the [`LessonsLock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Runner {
    Manual = 1,
    Auto = 2,
}

/// Held by whichever Find lessons run is going, so a manual and an automatic
/// run never overlap.
#[derive(Debug, Clone, Default)]
pub struct LessonsLock(Arc<AtomicU8>);

/// Lets go of the [`LessonsLock`] when dropped.
#[derive(Debug)]
pub struct LessonsGuard(Arc<AtomicU8>);

impl Drop for LessonsGuard {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

impl LessonsLock {
    /// Take the lock for `runner`, or `None` while a run holds it.
    pub(crate) fn try_take(&self, runner: Runner) -> Option<LessonsGuard> {
        self.0
            .compare_exchange(0, runner as u8, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| LessonsGuard(Arc::clone(&self.0)))
    }

    pub(crate) fn held(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    pub(crate) fn auto_running(&self) -> bool {
        self.0.load(Ordering::Acquire) == Runner::Auto as u8
    }
}

/// On an ingest event at `now_ms`: decide whether a look is [`due`], and when
/// it is, take the lock, stamp `last_check_ms`, and hand the lock to `spawn`,
/// which starts the scheduler on a thread of its own. Mines nothing itself.
pub(crate) fn poke(
    db: &Mutex<Connection>,
    lock: &LessonsLock,
    now_ms: i64,
    spawn: impl FnOnce(LessonsGuard),
) -> Due {
    // Never wait on a UI query from the ingest thread; the next event looks again.
    let Ok(conn) = db.try_lock() else {
        return Due::Busy;
    };
    let mut settings = AutoLessons::load(&conn);
    let due = due(&settings, now_ms, lock.held());
    if due != Due::CheckForNew {
        return due;
    }
    let Some(guard) = lock.try_take(Runner::Auto) else {
        return Due::Busy;
    };
    settings.last_check_ms = Some(now_ms);
    // Unsaved, the stamp would not hold back the next event: do not look.
    if settings.save(&conn).is_err() {
        return Due::Busy;
    }
    drop(conn);
    spawn(guard);
    due
}

/// Handle to the thread that runs [`check`] on a timer, so a run that becomes
/// due when nothing is being ingested still starts. Dropping it stops the
/// thread and joins it, like the ingest worker's handle.
pub struct DueTimer {
    tx: Option<Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl DueTimer {
    /// Call `tick` after `first`, then every `every`, until shut down. The
    /// wait is a plain thread timeout: it holds no power assertion and sets
    /// no wake timer, so it neither keeps the Mac awake nor wakes it; a tick
    /// missed while asleep comes at most `every` after waking.
    pub(crate) fn spawn(
        first: Duration,
        every: Duration,
        mut tick: impl FnMut() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<()>();
        let join = std::thread::Builder::new()
            .name("auto-lessons-timer".to_owned())
            .spawn(move || {
                // A stop signal, or a dropped handle, ends the wait at once.
                let mut wait = first;
                while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(wait) {
                    tick();
                    wait = every;
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            join: Some(join),
        })
    }

    /// Stop the timer and join its thread. A run it already started keeps
    /// going on its own thread, as one an ingest event started does.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for DueTimer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The [`DueTimer`] of the running app: [`check`] after [`FIRST_TICK`], then
/// every [`TICK`].
pub(crate) fn start_timer(app: &AppHandle) -> Option<DueTimer> {
    let app = app.clone();
    match DueTimer::spawn(FIRST_TICK, TICK, move || check(&app)) {
        Ok(timer) => Some(timer),
        Err(e) => {
            eprintln!("warning: automatic Find lessons timer could not start: {e}");
            None
        }
    }
}

/// Called by the ingest worker after each ingested source and each finished
/// scan, and by the [`DueTimer`]. Cheap: reads one setting, and starts a
/// thread only when a look is due.
pub(crate) fn check(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let app = app.clone();
    poke(
        &state.db,
        &state.lessons,
        lore_core::now_ms(),
        move |guard| {
            let started = std::thread::Builder::new()
                .name("auto-lessons".to_owned())
                .spawn(move || {
                    let _guard = guard;
                    if let Err(e) = look(&app) {
                        eprintln!("warning: automatic Find lessons stopped: {e}");
                    }
                });
            if let Err(e) = started {
                eprintln!("warning: automatic Find lessons could not start: {e}");
            }
        },
    );
}

/// One automatic look in the running app.
fn look(app: &AppHandle) -> Result<AutoLessons, String> {
    let state = app.state::<AppState>();
    let vault = lessons::open_vault().ok_or("no memory vault configured")?;
    let cli = lessons::installed_cli()?;
    let settings = {
        let conn = state.db.lock().map_err(|_| "state lock poisoned")?;
        AutoLessons::load(&conn)
    };
    let _ = app.emit(EVENT, settings.dto(true, lore_core::now_ms()));
    let result = lessons::automatic_command(&cli, &state.archive_dir, &vault).output();
    let now = lore_core::now_ms();
    let mut ran = false;
    let mut next = None;
    let outcome = match result {
        Ok(output) if output.status.success() => {
            let response: serde_json::Value =
                serde_json::from_slice(&output.stdout).unwrap_or_default();
            next = response["next_ms"].as_i64();
            match response["status"].as_str() {
                Some("finished") => {
                    ran = true;
                    next = Some(now.saturating_add(DAY_MS));
                    format!(
                        "Finished a lesson run on {} new corrections.",
                        response["candidates"]
                    )
                }
                Some("no_new_corrections") => "No new corrections.".to_owned(),
                Some("not_due") => "The next lesson run is not due yet.".to_owned(),
                Some("busy") => "A lesson run is already in progress.".to_owned(),
                Some("disabled") => "Automatic lessons are disabled.".to_owned(),
                _ => "Unexpected response from lorectl lessons run.".to_owned(),
            }
        }
        Ok(output) => String::from_utf8_lossy(&output.stderr)
            .trim()
            .chars()
            .take(OUTCOME_CHARS)
            .collect(),
        Err(error) => format!("Could not run lorectl: {error}"),
    };
    let settings = update(&state.db, |s| {
        s.last_outcome = Some(outcome);
        s.display_next_ms = next;
        if ran {
            s.display_run_ms = Some(now);
        }
    })?;
    let _ = app.emit(EVENT, settings.dto(false, lore_core::now_ms()));
    Ok(settings)
}

/// The automatic run's setting and what it last did.
#[tauri::command]
pub fn get_auto_lessons(state: State<'_, AppState>) -> Result<AutoLessonsDto, String> {
    let conn = state.db.lock().map_err(|_| "state lock poisoned")?;
    Ok(AutoLessons::load(&conn).dto(state.lessons.auto_running(), lore_core::now_ms()))
}

/// Turn the automatic run on or off.
#[tauri::command]
pub fn set_auto_lessons(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<AutoLessonsDto, String> {
    let settings = update(&state.db, |s| s.enabled = enabled)?;
    Ok(settings.dto(state.lessons.auto_running(), lore_core::now_ms()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::sync::atomic::AtomicUsize;

    use super::*;

    const NOW: i64 = 1_800_000_000_000;
    const MINUTE: i64 = 60 * 1000;

    fn at(last_finished_ms: Option<i64>, last_check_ms: Option<i64>) -> AutoLessons {
        AutoLessons {
            last_finished_ms,
            last_check_ms,
            ..AutoLessons::default()
        }
    }

    /// `failures` attempts in a row did not finish, the first at `since` and
    /// the last at `last`; each looked when it started.
    fn failing(failures: u32, since: i64, last: i64) -> AutoLessons {
        AutoLessons {
            last_attempt_ms: Some(last),
            consecutive_failures: failures,
            failing_since_ms: Some(since),
            last_check_ms: Some(last),
            ..AutoLessons::default()
        }
    }

    #[test]
    fn a_failed_run_is_retried_after_an_hour() {
        let failed = NOW - 10 * MINUTE;
        let s = failing(1, failed, failed);
        assert_eq!(
            due(&s, NOW, false),
            Due::NotYet {
                next_ms: failed + HOUR_MS
            }
        );
        assert_eq!(
            due(&s, failed + HOUR_MS - 1, false),
            Due::NotYet {
                next_ms: failed + HOUR_MS
            }
        );
        assert_eq!(due(&s, failed + HOUR_MS, false), Due::CheckForNew);
        // A run that timed out 20 minutes after it started waits an hour from
        // the failure, not from the start.
        let started = NOW - 30 * MINUTE;
        let s = AutoLessons {
            last_check_ms: Some(started),
            ..failing(1, started, started + 20 * MINUTE)
        };
        assert_eq!(
            due(&s, started + HOUR_MS, false),
            Due::NotYet {
                next_ms: started + 80 * MINUTE
            }
        );
        assert_eq!(due(&s, started + 80 * MINUTE, false), Due::CheckForNew);
        // A second failure in a row is retried the same way.
        let s = failing(2, NOW - 2 * HOUR_MS, NOW - HOUR_MS);
        assert_eq!(due(&s, NOW, false), Due::CheckForNew);
        // Busy and off still win.
        assert_eq!(due(&s, NOW, true), Due::Busy);
        let off = AutoLessons {
            enabled: false,
            ..s
        };
        assert_eq!(due(&off, NOW, false), Due::Disabled);
    }

    #[test]
    fn after_three_failures_in_a_row_no_retry_until_a_day_after_the_first() {
        let first = NOW;
        let s = failing(MAX_FAILURES, first, first + 2 * HOUR_MS);
        for later in [
            first + 3 * HOUR_MS,
            first + 12 * HOUR_MS,
            first + DAY_MS - 1,
        ] {
            assert_eq!(
                due(&s, later, false),
                Due::NotYet {
                    next_ms: first + DAY_MS
                }
            );
        }
        assert_eq!(due(&s, first + DAY_MS, false), Due::CheckForNew);
        // More than the cap counts the same.
        let s = failing(MAX_FAILURES + 2, first, first + 4 * HOUR_MS);
        assert_eq!(
            due(&s, first + 5 * HOUR_MS, false),
            Due::NotYet {
                next_ms: first + DAY_MS
            }
        );
        // A last failure close to the day's end still waits its hour.
        let s = failing(MAX_FAILURES, first, first + DAY_MS - MINUTE);
        assert_eq!(
            due(&s, first + DAY_MS, false),
            Due::NotYet {
                next_ms: first + DAY_MS - MINUTE + HOUR_MS
            }
        );
    }

    #[test]
    fn an_old_last_run_counts_as_finished_only_when_its_outcome_says_so() {
        let db = lore_core::storage::open_in_memory().unwrap();
        let stored = |outcome: &str| {
            let json =
                serde_json::json!({"enabled": true, "last_run_ms": NOW, "last_outcome": outcome});
            lore_core::settings::set(&db, KEY, &json.to_string()).unwrap();
            AutoLessons::load(&db)
        };
        let ok = stored("Claude Code read 75 new corrections and filed 2 lessons.");
        assert_eq!(ok.last_finished_ms, Some(NOW));
        assert_eq!(ok.last_attempt_ms, None);
        assert_eq!(ok.consecutive_failures, 0);
        assert_eq!(
            due(&ok, NOW + HOUR_MS, false),
            Due::NotYet {
                next_ms: NOW + DAY_MS
            }
        );
        let one = stored("Codex read 1 new correction and filed 1 lesson.");
        assert_eq!(one.last_finished_ms, Some(NOW));
        for failed in [
            "Claude Code failed: timed out after 20 minutes",
            "Not run: sign in to Claude Code or Codex.",
            "No new corrections.",
        ] {
            let s = stored(failed);
            assert_eq!(s.last_finished_ms, None, "{failed}");
            assert_eq!(s.last_attempt_ms, Some(NOW));
            assert_eq!(s.consecutive_failures, 1);
            assert_eq!(s.failing_since_ms, Some(NOW));
            assert_eq!(
                due(&s, NOW + HOUR_MS - 1, false),
                Due::NotYet {
                    next_ms: NOW + HOUR_MS
                }
            );
            assert_eq!(due(&s, NOW + HOUR_MS, false), Due::CheckForNew);
        }
        // Saved again, the old field is gone and the new ones stay.
        let s = stored("Claude Code failed: timed out");
        s.save(&db).unwrap();
        let raw = lore_core::settings::get(&db, KEY).unwrap().unwrap();
        assert!(!raw.contains("last_run_ms"), "{raw}");
        assert_eq!(AutoLessons::load(&db), s);
        // New fields already set are not overwritten by a stale old one.
        let json = serde_json::json!({"last_run_ms": 5, "last_finished_ms": NOW});
        lore_core::settings::set(&db, KEY, &json.to_string()).unwrap();
        assert_eq!(AutoLessons::load(&db), at(Some(NOW), None));
    }

    #[test]
    fn due_runs_at_most_once_a_day_and_looks_at_most_once_an_hour() {
        let off = AutoLessons {
            enabled: false,
            ..AutoLessons::default()
        };
        assert_eq!(due(&off, NOW, false), Due::Disabled);
        assert_eq!(due(&off, NOW, true), Due::Disabled);
        // On by default, and never run: look now.
        assert!(AutoLessons::default().enabled);
        assert_eq!(due(&at(None, None), NOW, false), Due::CheckForNew);
        assert_eq!(due(&at(None, None), NOW, true), Due::Busy);
        // Ran 23 hours ago: not until a day after that run.
        let ran = NOW - 23 * HOUR_MS;
        assert_eq!(
            due(&at(Some(ran), Some(ran)), NOW, false),
            Due::NotYet {
                next_ms: ran + DAY_MS
            }
        );
        // Ran 25 hours ago: look again.
        let ran = NOW - 25 * HOUR_MS;
        assert_eq!(due(&at(Some(ran), Some(ran)), NOW, false), Due::CheckForNew);
        // Ran exactly a day ago: due.
        let ran = NOW - DAY_MS;
        assert_eq!(due(&at(Some(ran), None), NOW, false), Due::CheckForNew);
        // Looked 30 minutes ago and found nothing new: not within the hour.
        let looked = NOW - 30 * MINUTE;
        assert_eq!(
            due(&at(None, Some(looked)), NOW, false),
            Due::NotYet {
                next_ms: looked + HOUR_MS
            }
        );
        assert_eq!(
            due(&at(Some(NOW - 25 * HOUR_MS), Some(looked)), NOW, false),
            Due::NotYet {
                next_ms: looked + HOUR_MS
            }
        );
        // Looked 61 minutes ago: look again.
        assert_eq!(
            due(&at(None, Some(NOW - 61 * MINUTE)), NOW, false),
            Due::CheckForNew
        );
        // A clock that went back still waits for the later bound.
        assert_eq!(
            due(&at(Some(NOW + MINUTE), None), NOW, false),
            Due::NotYet {
                next_ms: NOW + MINUTE + DAY_MS
            }
        );
    }

    #[test]
    fn an_unset_or_old_setting_reads_as_on() {
        let db = lore_core::storage::open_in_memory().unwrap();
        assert_eq!(AutoLessons::load(&db), AutoLessons::default());
        lore_core::settings::set(&db, KEY, r#"{"last_finished_ms":5}"#).unwrap();
        assert_eq!(AutoLessons::load(&db), at(Some(5), None));
        lore_core::settings::set(&db, KEY, "\"garbage\"").unwrap();
        assert_eq!(AutoLessons::load(&db), AutoLessons::default());
    }

    #[test]
    fn picks_the_agent_last_used_else_claude_code_else_codex() {
        let all = |_| true;
        assert_eq!(lessons::pick(Some(Agent::Codex), all), Some(Agent::Codex));
        assert_eq!(lessons::pick(None, all), Some(Agent::Claude));
        let only_codex = |a| a == Agent::Codex;
        assert_eq!(
            lessons::pick(Some(Agent::Claude), only_codex),
            Some(Agent::Codex)
        );
        assert_eq!(lessons::pick(None, |_| false), None);
    }

    /// A fake `claude` that appends its arguments and a `--` line to `argv`
    /// and reports success.
    #[test]
    fn the_timer_stops_promptly_and_waits_for_its_first_tick() {
        let ticked = Arc::new(AtomicUsize::new(0));
        let t = Arc::clone(&ticked);
        let timer = DueTimer::spawn(TICK, TICK, move || {
            t.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        let started = std::time::Instant::now();
        timer.shutdown();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(ticked.load(Ordering::SeqCst), 0);
        // Dropping it stops it too.
        drop(DueTimer::spawn(TICK, TICK, || {}).unwrap());
    }

    #[test]
    fn desktop_wakes_preserve_preferences_and_exclude_a_manual_worker() {
        let db = Mutex::new(lore_core::storage::open_in_memory().unwrap());
        let lock = LessonsLock::default();
        remember_agent(&db, Agent::Codex).unwrap();
        let manual = lock.try_take(Runner::Manual).unwrap();
        assert_eq!(
            poke(&db, &lock, NOW, |_| panic!("manual already running")),
            Due::Busy
        );
        drop(manual);
        assert_eq!(
            poke(&db, &lock, NOW, |_| {
                assert!(lock.auto_running());
                assert!(lock.try_take(Runner::Manual).is_none());
            }),
            Due::CheckForNew
        );
        assert_eq!(
            AutoLessons::load(&db.lock().unwrap()).agent.as_deref(),
            Some(Agent::Codex.id())
        );
        update(&db, |s| s.enabled = false).unwrap();
        assert_eq!(
            poke(&db, &lock, NOW + DAY_MS, |_| panic!("disabled")),
            Due::Disabled
        );
    }
}
