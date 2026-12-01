//! Manual retirement and contest controls for existing notes.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use crate::exit::{self, CliError};
use lexopt::prelude::*;
use lore_memory::inbox;
use lore_memory::note::Scope;
use lore_memory::review::{self, ReviewError};
use lore_memory::vault::{self, Added, Vault};

pub const SUBCOMMANDS: [&str; 4] = ["retire", "contest", "resolve-contest", "contest-sync"];

#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    help: bool,
    vault: Option<PathBuf>,
    archive: Option<PathBuf>,
    operand: Option<String>,
    scope: Option<String>,
    reason: Option<String>,
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::Usage(message.into())
}

fn field(name: &str, problem: impl ToString) -> CliError {
    CliError::Review(ReviewError::Inbox(inbox::InboxError::Field {
        field: name.into(),
        problem: problem.to_string(),
    }))
}

fn parse(sub: &str, rest: &[String]) -> Result<Args, CliError> {
    let mut parser = lexopt::Parser::from_args(rest);
    let mut args = Args::default();
    let takes = |flags: &[&str], flag: &str| flags.contains(&flag);
    let allowed: &[&str] = match sub {
        "contest" | "resolve-contest" => &["reason", "scope"],
        "retire" => &["reason"],
        _ => &[],
    };
    while let Some(arg) = parser.next().map_err(|e| usage(e.to_string()))? {
        match arg {
            Short('h') | Long("help") => args.help = true,
            Long("vault") => args.vault = Some(PathBuf::from(value(&mut parser)?)),
            Long("archive") => args.archive = Some(PathBuf::from(value(&mut parser)?)),
            Long("scope") if takes(allowed, "scope") => args.scope = Some(value(&mut parser)?),
            Long("reason") if takes(allowed, "reason") => args.reason = Some(value(&mut parser)?),
            Value(text)
                if args.operand.is_none()
                    && matches!(sub, "retire" | "contest" | "resolve-contest") =>
            {
                args.operand = Some(text.to_string_lossy().into_owned());
            }
            other => return Err(usage(other.unexpected().to_string())),
        }
    }
    if args.help {
        return Ok(args);
    }
    let what = match sub {
        "retire" | "contest" | "resolve-contest" => Some("NOTE"),
        _ => None,
    };
    if let (Some(what), None) = (what, &args.operand) {
        return Err(usage(format!("`lorectl mem {sub}` needs a {what}")));
    }
    if matches!(sub, "contest" | "resolve-contest") && args.scope.is_none() {
        return Err(usage("give --scope global or repo:<key>"));
    }
    if matches!(sub, "retire" | "contest" | "resolve-contest") && args.reason.is_none() {
        return Err(usage(format!("`lorectl mem {sub}` needs --reason")));
    }
    Ok(args)
}

fn value(parser: &mut lexopt::Parser) -> Result<String, CliError> {
    Ok(parser
        .value()
        .map_err(|e| usage(e.to_string()))?
        .to_string_lossy()
        .into_owned())
}

/// Run one of [`SUBCOMMANDS`].
pub fn run(
    sub: &str,
    rest: &[String],
    usage_text: &str,
    default_archive: Option<&std::path::Path>,
    default_vault: Option<&std::path::Path>,
) -> Result<u8, CliError> {
    let mut args = parse(sub, rest)?;
    if args.help {
        print!("{usage_text}");
        return Ok(exit::OK);
    }
    // Manual note changes require the owner's terminal.
    let person_only = match sub {
        "retire" => Some("mem retire"),
        "contest" => Some("mem contest"),
        "resolve-contest" => Some("mem resolve-contest"),
        _ => None,
    };
    if let Some(command) = person_only {
        if !std::io::stdin().is_terminal() {
            return Err(CliError::NotATerminal(command));
        }
    }
    if args.vault.is_none() {
        args.vault = default_vault.map(PathBuf::from);
    }
    if args.archive.is_none() {
        args.archive = default_archive.map(PathBuf::from);
    }
    let vault = Vault::open(&vault::resolve_dir(args.vault.as_deref())?)?;
    let mut out = std::io::stdout().lock();
    match sub {
        "contest-sync" => {
            let archive = lore_core::paths::archive_dir(args.archive.as_deref())?;
            let db = lore_core::storage::open_read_only(
                &archive.join(lore_core::paths::ARCHIVE_DB_FILENAME),
            )?;
            let changes = lore_memory::contest::apply_verified(&vault, &db)?;
            let _ = writeln!(out, "{changes} newly contested");
        }
        "contest" | "resolve-contest" => {
            let scope =
                Scope::parse(args.scope.as_deref().unwrap_or("")).map_err(|e| field("scope", e))?;
            let (rel, outcome) = review::set_contest(
                &vault,
                &args.operand.unwrap_or_default(),
                &scope,
                &args.reason.unwrap_or_default(),
                sub == "contest",
            )?;
            let _ = writeln!(
                out,
                "{} {rel} {scope}",
                if outcome == Added::Unchanged {
                    "unchanged"
                } else {
                    sub
                }
            );
        }
        _ => {
            let key = args.operand.unwrap_or_default();
            let (rel, outcome) = review::retire(&vault, &key, &args.reason.unwrap_or_default())?;
            let verb = match outcome {
                Added::Committed => "retired",
                Added::Unchanged => "unchanged",
            };
            let _ = writeln!(out, "{verb} {rel}");
        }
    }
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(sub: &str, rest: &[&str]) -> Result<Args, CliError> {
        let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
        parse(sub, &rest)
    }

    #[test]
    fn review_subcommands_parse() {
        let retire = args("retire", &["slug", "--reason", "gone"]).unwrap();
        assert_eq!(retire.reason.as_deref(), Some("gone"));
    }

    #[test]
    fn bad_review_arguments_are_usage_errors() {
        for (sub, rest) in [
            ("retire", &["slug"][..]),
            ("contest", &["slug", "--reason", "x"][..]),
            ("contest-sync", &["slug"][..]),
        ] {
            let error = args(sub, rest).unwrap_err();
            assert_eq!(exit::exit_code(&error), exit::USAGE, "{sub} {rest:?}");
        }
    }
}
