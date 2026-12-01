//! Manual retirement for existing notes.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use crate::exit::{self, CliError};
use lexopt::prelude::*;
use lore_memory::review;
use lore_memory::vault::{self, Added, Vault};

#[derive(Debug)]
struct Args {
    vault: Option<PathBuf>,
    note: String,
    reason: String,
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::Usage(message.into())
}

fn parse(rest: &[String]) -> Result<Option<Args>, CliError> {
    let mut parser = lexopt::Parser::from_args(rest);
    let mut help = false;
    let mut vault = None;
    let mut note = None;
    let mut reason = None;
    while let Some(arg) = parser.next().map_err(|e| usage(e.to_string()))? {
        match arg {
            Short('h') | Long("help") => help = true,
            Long("vault") => vault = Some(PathBuf::from(value(&mut parser)?)),
            Long("archive") => {
                let _ = value(&mut parser)?;
            }
            Long("reason") => reason = Some(value(&mut parser)?),
            Value(text) if note.is_none() => {
                note = Some(text.to_string_lossy().into_owned());
            }
            other => return Err(usage(other.unexpected().to_string())),
        }
    }
    if help {
        return Ok(None);
    }
    let note = note.ok_or_else(|| usage("`lorectl mem retire` needs a NOTE"))?;
    let reason = reason.ok_or_else(|| usage("`lorectl mem retire` needs --reason"))?;
    Ok(Some(Args {
        vault,
        note,
        reason,
    }))
}

fn value(parser: &mut lexopt::Parser) -> Result<String, CliError> {
    Ok(parser
        .value()
        .map_err(|e| usage(e.to_string()))?
        .to_string_lossy()
        .into_owned())
}

/// Run `lorectl mem retire`.
pub fn retire(
    rest: &[String],
    usage_text: &str,
    default_vault: Option<&std::path::Path>,
) -> Result<u8, CliError> {
    let Some(args) = parse(rest)? else {
        print!("{usage_text}");
        return Ok(exit::OK);
    };
    if !std::io::stdin().is_terminal() {
        return Err(CliError::NotATerminal("mem retire"));
    }
    let vault = Vault::open(&vault::resolve_dir(
        args.vault.as_deref().or(default_vault),
    )?)?;
    let (rel, outcome) = review::retire(&vault, &args.note, &args.reason)?;
    let verb = match outcome {
        Added::Committed => "retired",
        Added::Unchanged => "unchanged",
    };
    let _ = writeln!(std::io::stdout().lock(), "{verb} {rel}");
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retire_arguments_parse() {
        let args = parse(&["slug", "--reason", "gone"].map(String::from))
            .unwrap()
            .unwrap();
        assert_eq!(args.note, "slug");
        assert_eq!(args.reason, "gone");
    }

    #[test]
    fn incomplete_retire_arguments_are_usage_errors() {
        for rest in [&["slug"][..], &["--reason", "gone"][..]] {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let error = parse(&rest).unwrap_err();
            assert_eq!(exit::exit_code(&error), exit::USAGE, "{rest:?}");
        }
    }
}
