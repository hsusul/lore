//! Compare active rules with recent native transcript observations, across repositories.

use std::io::Write;
use std::path::PathBuf;

use crate::learn::enforcement::{history, replay, Observation};
use lexopt::prelude::*;
use lore_memory::enforce::{Rule, Rules};
use lore_memory::vault::{self, Vault};
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

use crate::cli::Invocation;
use crate::exit::{self, CliError};

/// How far back the replay looks.
pub const DAYS: i64 = 30;
/// Examples printed per rule.
const EXAMPLES: usize = 3;
/// Characters of each example shown.
const EXAMPLE_CHARS: usize = 100;

#[derive(Default)]
struct Matches {
    count: usize,
    examples: Vec<(OffsetDateTime, String)>,
}
/// Run `lorectl mem enforce-check`.
pub fn run(invocation: &Invocation, usage_text: &str) -> Result<u8, CliError> {
    let usage = |m: String| CliError::Usage(m);
    let mut parser = lexopt::Parser::from_args(&invocation.rest);
    let (mut vault_dir, mut cwd) = (invocation.vault.clone(), None);
    while let Some(arg) = parser.next().map_err(|e| usage(e.to_string()))? {
        match arg {
            Short('h') | Long("help") => {
                println!("{usage_text}\nFor enforce-check, --archive DIR is accepted for compatibility and ignored.");
                return Ok(exit::OK);
            }
            Long("vault") => {
                let value = parser.value().map_err(|e| usage(e.to_string()))?;
                vault_dir = Some(PathBuf::from(value));
            }
            // Older callers pass the global archive option after the subcommand.
            Long("archive") => {
                parser.value().map_err(|e| usage(e.to_string()))?;
            }
            Long("cwd") => {
                let value = parser.value().map_err(|e| usage(e.to_string()))?;
                cwd = Some(PathBuf::from(value));
            }
            other => return Err(usage(other.unexpected().to_string())),
        }
    }
    let vault = Vault::open(&vault::resolve_dir(vault_dir.as_deref())?)?;
    let rules = Rules::load(&vault)?;
    for (rel, error) in &rules.broken {
        eprintln!("lorectl: {rel} blocks nothing: {error}");
    }
    for dropped in &rules.dropped {
        eprintln!(
            "lorectl: invalid rule in {} {} ({}): {}; the rule blocks nothing",
            dropped.id.as_str(),
            dropped.title,
            dropped.rel,
            dropped.error
        );
    }
    let chosen: Vec<&Rule> = match &cwd {
        Some(cwd) => rules.in_scope(cwd),
        None => rules.rules.iter().collect(),
    };
    let mut out = std::io::stdout().lock();
    if chosen.is_empty() {
        let _ = writeln!(out, "no active note has an enforce rule");
    } else {
        let mut matches: Vec<_> = chosen.iter().map(|_| Matches::default()).collect();
        let mut total = 0usize;
        let mut patch_gap = false;
        let complete = history(None, |reader, now| {
            let cutoff = now - Duration::days(DAYS);
            replay(reader, now, &mut |event| {
                match event {
                    Observation::Call { at, call, .. } if at >= cutoff => {
                        total += 1;
                        for (rule, hits) in chosen.iter().zip(&mut matches) {
                            if let Some(found) = rule.enforcement.check(&call) {
                                hits.count += 1;
                                if hits.examples.len() < EXAMPLES {
                                    let shown = found
                                        .chars()
                                        .take(EXAMPLE_CHARS)
                                        .map(|c| if c.is_control() { ' ' } else { c })
                                        .collect();
                                    hits.examples.push((at, shown));
                                }
                            }
                        }
                    }
                    Observation::Patch(ts) => {
                        let at = OffsetDateTime::parse(ts?, &Rfc3339).ok()?;
                        if at > now {
                            return None;
                        }
                        patch_gap |= at >= cutoff;
                    }
                    _ => {}
                }
                Some(())
            })?;
            Some(true)
        });
        let _ = writeln!(out, "Partial history across repositories. A call may produce several observations. Whole-file writes may include unchanged lines.");
        if !complete {
            let _ = writeln!(out, "Some native history was unavailable or unreadable.");
        }
        if patch_gap {
            let _ = writeln!(
                out,
                "Patch events alone cannot establish write or path effects."
            );
        }
        for (rule, hits) in chosen.iter().zip(matches) {
            let _ = out.write_all(report(rule, total, hits).as_bytes());
        }
    }
    Ok(if rules.broken.is_empty() && rules.dropped.is_empty() {
        exit::OK
    } else {
        exit::NOTE_REFUSED
    })
}

/// One rule's block: the note, the rule, and what the replay found.
fn report(rule: &Rule, total: usize, hits: Matches) -> String {
    let mut text = format!(
        "{}  {}  ({}, {})\n  enforce {}\n",
        rule.id.as_str(),
        rule.title,
        rule.scope,
        rule.rel,
        rule.enforcement.describe()
    );
    text.push_str(&format!(
        "  matched {} of {total} interpretable tool observations in the last {DAYS} days\n",
        hits.count
    ));
    for (at, found) in hits.examples {
        let day = at.to_offset(time::UtcOffset::UTC).date();
        text.push_str(&format!("    {day}  {found}\n"));
    }
    text + "\n"
}
