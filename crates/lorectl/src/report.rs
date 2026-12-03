//! Summarize verified learner operations without opening the transcript archive.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use lexopt::prelude::*;
use lore_memory::note::NoteDate;
use lore_memory::repo::RepoContext;
use lore_memory::vault::{resolve_dir, LORE_DIR};
use serde::Serialize;
use serde_json::{json, Value};

use crate::cli::Invocation;
use crate::exit::{self, CliError};

pub const USAGE: &str = "\
Report (lorectl report [--since WINDOW] [--cwd DIR | --all-repos] [--vault DIR] [--json]):
    Count additions, updates, retirements, and confirmed undo reversions by month.
    Conflicts and older undo entries with unknown outcomes are shown separately.
    --since accepts a UTC date or a duration such as 7d (default), 12h or 90m.
    The learner stores the calendar date from each native timestamp. The report
    uses these recorded dates and includes the whole starting day.
    --cwd restricts events to the Git repository at DIR. The default is all repos.
    Repeated receipts count identical wording for the same note in another session
    on a later day. The journal does not measure mistake opportunities or outcomes.
";

#[derive(Debug, Default)]
struct Args {
    since: Option<String>,
    cwd: Option<PathBuf>,
    all_repos: bool,
    vault: Option<PathBuf>,
    json: bool,
    help: bool,
}

fn usage(error: impl ToString) -> CliError {
    CliError::Usage(error.to_string())
}

fn parse(invocation: &Invocation) -> Result<Args, CliError> {
    let mut args = Args {
        since: invocation.since.clone(),
        vault: invocation.vault.clone(),
        json: invocation.json,
        ..Args::default()
    };
    let mut parser = lexopt::Parser::from_args(&invocation.rest);
    while let Some(arg) = parser.next().map_err(usage)? {
        match arg {
            Short('h') | Long("help") => args.help = true,
            Long("since") => {
                args.since = Some(parser.value().map_err(usage)?.to_string_lossy().into())
            }
            Long("cwd") => args.cwd = Some(parser.value().map_err(usage)?.into()),
            Long("all-repos") => args.all_repos = true,
            Long("vault") => args.vault = Some(parser.value().map_err(usage)?.into()),
            Long("archive") => return Err(usage("report uses the vault; specify --vault DIR")),
            Long("json") => args.json = true,
            other => return Err(usage(other.unexpected())),
        }
    }
    if args.cwd.is_some() && args.all_repos {
        return Err(usage("--cwd and --all-repos cannot be used together"));
    }
    Ok(args)
}

#[derive(Default, Serialize)]
struct Counts {
    added: usize,
    updated: usize,
    retired: usize,
    undone: usize,
    undo_conflicts: usize,
    undo_outcome_unknown: usize,
    repeated_receipts: usize,
}

impl Counts {
    fn record(&mut self, op: &str, outcome: Option<&str>, repeated: bool) {
        match op {
            "add" => self.added += 1,
            "update" => self.updated += 1,
            "retire" => self.retired += 1,
            "undo" => match outcome {
                Some("reverted") => self.undone += 1,
                Some("conflict") => self.undo_conflicts += 1,
                _ => self.undo_outcome_unknown += 1,
            },
            _ => unreachable!("read_events validates operation names"),
        }
        self.repeated_receipts += usize::from(repeated);
    }
}

struct Receipt {
    first_day: NoteDate,
    sessions: HashSet<(String, String)>,
}

#[derive(Default)]
struct Summary {
    totals: Counts,
    months: BTreeMap<String, Counts>,
    undated: usize,
    keys: HashSet<(String, String, String)>,
    receipts: HashMap<(String, String), HashMap<String, Receipt>>,
}

impl Summary {
    fn observe(
        &mut self,
        op: &str,
        id: &str,
        event: &Value,
        repo: Option<&str>,
        start: NoteDate,
        end: NoteDate,
    ) {
        let event_repo = event["repo"].as_str();
        if repo.is_some() && repo != event_repo {
            return;
        }
        if let Some(key) = event["key"].as_str() {
            if !self.keys.insert((
                event_repo.unwrap_or_default().to_owned(),
                op.to_owned(),
                key.to_owned(),
            )) {
                return;
            }
        }
        let day = event["date"].as_str().and_then(|s| NoteDate::parse(s).ok());
        let note = event_repo.map(|r| (r.to_owned(), id.to_owned()));
        if day.is_some_and(|d| d > end) {
            return;
        }
        let outcome = event["outcome"].as_str();
        // A conflict preserves the note. A legacy undo leaves its continuity unknown.
        if matches!(op, "add" | "retire") || (op == "undo" && outcome != Some("conflict")) {
            if let Some(note) = &note {
                self.receipts.remove(note);
            }
        }
        let Some(day) = day else {
            self.undated += 1;
            return;
        };
        let repeated = self.repeated(op, note, day, event);
        if day >= start {
            self.totals.record(op, outcome, repeated);
            self.months
                .entry(day.to_string()[..7].to_owned())
                .or_default()
                .record(op, outcome, repeated);
        }
    }

    fn repeated(
        &mut self,
        op: &str,
        note: Option<(String, String)>,
        day: NoteDate,
        event: &Value,
    ) -> bool {
        match (
            note,
            event["agent"].as_str(),
            event["session"].as_str(),
            event["receipt"].as_str(),
        ) {
            (Some(note), Some(agent), Some(session), Some(quote))
                if matches!(op, "add" | "update") && !quote.is_empty() =>
            {
                let quotes = self.receipts.entry(note).or_default();
                let receipt = quotes.entry(quote.to_owned()).or_insert_with(|| Receipt {
                    first_day: day,
                    sessions: HashSet::new(),
                });
                receipt.first_day = receipt.first_day.min(day);
                let new_session = receipt
                    .sessions
                    .insert((agent.to_owned(), session.to_owned()));
                op == "update" && new_session && receipt.first_day < day
            }
            _ => false,
        }
    }
}

fn window(given: &str) -> Result<std::time::SystemTime, CliError> {
    let bad = || CliError::Usage(format!("--since `{given}` must be like 30d, 12h, or 90m"));
    let unit = match given.chars().last() {
        Some('d') => 86_400,
        Some('h') => 3_600,
        Some('m') => 60,
        _ => return Err(bad()),
    };
    let count: u64 = given[..given.len() - 1].parse().map_err(|_| bad())?;
    if count == 0 {
        return Err(bad());
    }
    let back = std::time::Duration::from_secs(count.checked_mul(unit).ok_or_else(bad)?);
    std::time::SystemTime::now()
        .checked_sub(back)
        .ok_or_else(bad)
}

pub fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let args = parse(invocation)?;
    if args.help {
        print!("{USAGE}");
        return Ok(exit::OK);
    }
    if invocation.archive.is_some() {
        return Err(usage("report uses the vault; specify --vault DIR"));
    }
    let window = args.since.as_deref().unwrap_or("7d");
    let start = if let Ok(day) = NoteDate::parse(window) {
        day
    } else {
        let at = self::window(window)?;
        let start_ms = at
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .ok_or_else(|| usage("report window exceeds the supported date range"))?;
        NoteDate::parse(
            &crate::receipt::date(start_ms).ok_or_else(|| usage("invalid report date"))?,
        )
        .map_err(usage)?
    };
    let end = NoteDate::today();
    let repo = args
        .cwd
        .as_deref()
        .map(|cwd| match RepoContext::discover(cwd) {
            RepoContext::Repo { key, .. } => Ok(key.as_str().to_owned()),
            RepoContext::NoRemote { .. } => {
                Err(usage("report --cwd requires a repository with an origin"))
            }
            RepoContext::NoRepo => Err(CliError::NotARepository),
        })
        .transpose()?;
    let path = resolve_dir(args.vault.as_deref())?
        .join(LORE_DIR)
        .join("log.jsonl");
    let mut summary = Summary::default();
    crate::log::read_events(&path, |op, id, event| {
        if op != "migration" {
            summary.observe(op, id, event, repo.as_deref(), start, end);
        }
    })?;
    if args.json {
        println!(
            "{}",
            json!({
                "source": ".lore/log.jsonl", "start_day": start.to_string(), "end_day": end.to_string(),
                "repository": repo, "totals": summary.totals, "by_month": summary.months,
                "undated_events": summary.undated, "repeat_mistake_rate": Value::Null,
                "repeat_mistake_opportunities": Value::Null,
                "repeated_receipt_basis": "One observation per subsequent session with the same verified words on a later recorded date for the same repository and note. Retirement, a confirmed reversal, or an undo with an unknown outcome starts a new comparison period. A conflict preserves the existing period.",
                "repeat_rate_basis": "The journal does not record scheduled opportunities or judged outcomes.",
            })
        );
    } else {
        println!(
            "Lore report, {start} through {end} by recorded date ({})",
            repo.as_deref().unwrap_or("all repositories")
        );
        println!("Period   Added  Updated  Retired  Undone  Undo conflicts  Unknown undo outcomes  Repeated receipts");
        for (period, counts) in summary
            .months
            .iter()
            .map(|(p, c)| (p.as_str(), c))
            .chain(std::iter::once(("Total", &summary.totals)))
        {
            println!(
                "{period:<7}  {:>5}  {:>7}  {:>7}  {:>6}  {:>14}  {:>21}  {:>17}",
                counts.added,
                counts.updated,
                counts.retired,
                counts.undone,
                counts.undo_conflicts,
                counts.undo_outcome_unknown,
                counts.repeated_receipts
            );
        }
        if summary.undated != 0 {
            println!(
                "{} undated events excluded from the window.",
                summary.undated
            );
        }
        println!("A repeated receipt uses the same wording for the same note in a different session on a later day.");
        println!("Repeat-mistake rate unavailable. The journal records neither scheduled opportunities nor judged outcomes.");
    }
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_requires_positive_count() {
        assert!(window("0d").is_err());
        assert!(window("0h").is_err());
        assert!(window("0m").is_err());
        assert!(window("30d").is_ok());
    }
}
