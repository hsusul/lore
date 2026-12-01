//! Argument parsing: argv in, a fully-decided [`Invocation`] out.
//!
//! Parsing is separated from doing so the command surface can be tested without
//! spawning a process. The parser already knows every command name Lore will
//! grow into, even though this build implements none of them, for two reasons:
//! `--help` can then be honest about the destination, and a later slice can
//! replace one command's behaviour without touching argument parsing — which is
//! where flag-compatibility regressions come from.

use std::ffi::OsString;
use std::path::PathBuf;

use lexopt::prelude::*;
use lore_core::paths;

use crate::exit::CliError;

/// A command name `lorectl` recognizes.
///
/// Recognizing a name is not implementing it; see [`Command::run`]'s absence.
/// Every variant here is a promise about the *surface*, not the behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Maintain an existing archive.
    Archive,
    /// First run: the vault, a scan of recent sessions, and their lessons.
    Init,
    /// Ingest new agent sessions into the archive.
    Scan,
    /// Ingest one ended session, or catch up after the archive was away.
    Ingest,
    /// Learn from a completed native transcript in the current repository.
    Learn,
    MigrateV1,
    Pause,
    Resume,
    Undo,
    /// Summarize archived agent work against the current repository.
    Status,
    /// Show one archived session in detail.
    Inspect,
    /// Full-text search across archived sessions.
    Search,
    /// Agent hook entry points.
    Hook,
    /// Read changes recorded by the learner.
    Log,
    /// Longer-form summary of archived work.
    Report,
    /// MCP server over stdio, so agents can work with memory notes.
    Mcp,
    /// Inventory and doctor for the skill folders agents load.
    Skills,
    /// Memory notes in a git vault.
    Mem,
    /// Whether Claude Code and Codex are connected to Lore, and how to.
    Connect,
    Install,
    Doctor,
    /// Synchronize committed notes with an explicitly configured Git remote.
    Sync,
}

/// Every command, in the order `--help` lists them.
pub const COMMANDS: &[Command] = &[
    Command::Archive,
    Command::Init,
    Command::Scan,
    Command::Ingest,
    Command::Learn,
    Command::MigrateV1,
    Command::Pause,
    Command::Resume,
    Command::Undo,
    Command::Status,
    Command::Inspect,
    Command::Search,
    Command::Hook,
    Command::Mcp,
    Command::Skills,
    Command::Mem,
    Command::Connect,
    Command::Install,
    Command::Doctor,
    Command::Sync,
    Command::Report,
    Command::Log,
];

const VAULT_COMMANDS: &[Command] = &[
    Command::Init,
    Command::Mem,
    Command::Learn,
    Command::Report,
    Command::Log,
    Command::Pause,
    Command::Resume,
    Command::Undo,
    Command::Sync,
    Command::MigrateV1,
];

impl Command {
    /// The name as typed on the command line.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Command::Archive => "archive",
            Command::Init => "init",
            Command::Scan => "scan",
            Command::Ingest => "ingest",
            Command::Learn => "learn",
            Command::MigrateV1 => "migrate-v1",
            Command::Pause => "pause",
            Command::Resume => "resume",
            Command::Undo => "undo",
            Command::Status => "status",
            Command::Inspect => "inspect",
            Command::Search => "search",
            Command::Hook => "hook",
            Command::Report => "report",
            Command::Log => "log",
            Command::Mcp => "mcp",
            Command::Skills => "skills",
            Command::Mem => "mem",
            Command::Sync => "sync",
            Command::Connect => "connect",
            Command::Install => "install",
            Command::Doctor => "doctor",
        }
    }

    /// One-line description for `--help`.
    #[must_use]
    pub fn summary(self) -> &'static str {
        match self {
            Command::Archive => "Manage archive backups, source roots, and session removal",
            Command::Init => "First run: make the vault, scan recent sessions, show lessons",
            Command::Scan => "Ingest new agent sessions into the archive",
            Command::Ingest => "Ingest one transcript (--file) or catch up (--catch-up)",
            Command::Learn => "Learn repository notes from one completed agent transcript",
            Command::MigrateV1 => {
                "Migrate a v1 vault and its pending proposals, or restore the original vault"
            }
            Command::Pause => "Pause learning for this vault while continuing recall",
            Command::Resume => "Resume learning and skip turns recorded during the pause",
            Command::Undo => "Reverse a learned change and suppress its source receipt",
            Command::Status => "Summarize archived work against the current repository",
            Command::Inspect => "Show one archived session in detail",
            Command::Search => "Full-text search across archived sessions",
            Command::Hook => "Agent hook entry point; run by an agent, not a person",
            Command::Log => "Show learned note changes, their IDs, and why they changed",
            Command::Report => {
                "Summarize learned notes, undo events, and repeated receipts over a window"
            }
            Command::Mcp => "MCP server on stdin/stdout; run by an agent, not a person",
            Command::Skills => "`ls` every agent skill folder, or `doctor` to report problems",
            Command::Mem => "Memory notes in a git vault; see Memory below",
            Command::Install => "Connect installed agents to Lore hooks and MCP",
            Command::Doctor => "Check agent integration settings and an optional native transcript",
            Command::Sync => "Sync vault notes with a Git remote (configure with --remote URL)",
            Command::Connect => "Show whether Claude Code and Codex use Lore, and how to connect",
        }
    }

    /// Whether this build actually does the thing. `--help` reads this, so the
    /// listing cannot drift from what dispatch does.
    #[must_use]
    pub fn is_implemented(self) -> bool {
        match self {
            Command::Archive
            | Command::Init
            | Command::Scan
            | Command::Ingest
            | Command::Learn
            | Command::MigrateV1
            | Command::Pause
            | Command::Resume
            | Command::Undo
            | Command::Search
            | Command::Inspect
            | Command::Status
            | Command::Hook
            | Command::Mcp
            | Command::Skills
            | Command::Mem
            | Command::Install
            | Command::Doctor
            | Command::Sync
            | Command::Connect
            | Command::Report
            | Command::Log => true,
        }
    }

    /// The single operand this command requires, if any — the thing it acts on.
    ///
    /// Declared here rather than checked inside each command so a missing or
    /// stray operand is one usage error from the parser, reported before any
    /// archive is opened.
    #[must_use]
    pub fn operand(self) -> Option<&'static str> {
        match self {
            Command::Search => Some("QUERY"),
            Command::Learn => Some("TRANSCRIPT"),
            Command::Inspect => Some("SESSION_ID"),
            Command::Hook => Some("EVENT"),
            Command::Skills => Some("SUBCOMMAND"),
            Command::Mem | Command::Archive => Some("SUBCOMMAND"),
            Command::Init
            | Command::Scan
            | Command::Ingest
            | Command::Pause
            | Command::Resume
            | Command::Undo
            | Command::MigrateV1
            | Command::Status
            | Command::Report
            | Command::Log
            | Command::Mcp
            | Command::Install
            | Command::Doctor
            | Command::Sync
            | Command::Connect => None,
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        COMMANDS.iter().copied().find(|c| c.name() == name)
    }
}

/// What the process should do, once argv has been understood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `--help` or `help [COMMAND]` was asked for: usage on stdout, exit 0.
    /// Carries the command it was asked about, if any.
    Help(Option<Command>),
    /// `--version` was asked for.
    Version,
    /// A recognized command name was given.
    Run(Command),
    /// Nothing to do. Usage goes to *stderr* and the exit code is non-zero,
    /// because a bare `lorectl` in a script is a mistake, not a request for
    /// documentation.
    NoCommand,
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// `--archive`, exactly as given. Stored raw: turning a directory into a
    /// database path is `lore_core::paths`' job, and duplicating that join here
    /// is precisely how two surfaces end up opening different files.
    pub archive: Option<PathBuf>,
    /// `--vault <DIR>`, as given. Only `init` and `mem` take it.
    pub vault: Option<PathBuf>,
    /// `--json`. Machine-readable output where the command supports it.
    pub json: bool,
    /// `--patch`. Only meaningful for `inspect`.
    pub patch: bool,
    /// `--since <DURATION>`, as given. Only `scan` takes it.
    pub since: Option<String>,
    /// `--no-compact`. Only `scan` takes it: skip compacting after the scan.
    pub no_compact: bool,
    /// `--file <PATH>`. Native transcript to queue with `ingest` or check with `doctor`.
    pub file: Option<PathBuf>,
    /// `--catch-up`. Discover missed sessions for `learn` or drain the archive queue for `ingest`.
    pub catch_up: bool,
    /// Apply missing Codex config entries, only for `connect`.
    pub apply: bool,
    pub dry_run: bool,
    pub allow_target: Option<PathBuf>,
    /// The command's operand, when it takes one (a search query, a session id).
    pub operand: Option<String>,
    /// Everything after `mem <SUBCOMMAND>` or `init`, parsed by that command.
    pub rest: Vec<String>,
    /// What to do.
    pub action: Action,
}

impl Invocation {
    /// The archive directory this invocation targets.
    ///
    /// Resolution only — it neither creates nor opens anything. A relative
    /// `--archive` fails here rather than being resolved against the working
    /// directory, where the answer would depend on where the binary was run.
    pub fn archive_dir(&self) -> Result<PathBuf, CliError> {
        Ok(paths::archive_dir(self.archive.as_deref())?)
    }
}

/// Parse an argument list that does **not** include the binary name.
///
/// Global flags are accepted on either side of the command (`lorectl --json
/// scan` and `lorectl scan --json` both work), because both orders are what
/// people actually type and a parser that rejects one is a papercut forever.
pub fn parse<I>(args: I) -> Result<Invocation, CliError>
where
    I: IntoIterator,
    I::Item: Into<OsString>,
{
    let mut parser = lexopt::Parser::from_args(args);
    let mut archive = None;
    let mut vault = None;
    let mut json = false;
    let mut patch = false;
    let mut since = None;
    let mut no_compact = false;
    let mut file = None;
    let mut catch_up = false;
    let mut apply = false;
    let mut dry_run = false;
    let mut allow_target = None;
    let mut help = false;
    let mut version = false;
    let mut command: Option<Command> = None;
    let mut operand: Option<String> = None;
    let mut rest = Vec::new();
    // `lorectl help [COMMAND]`, the spelling git and cargo also accept.
    let mut help_word = false;
    let mut topic: Option<Command> = None;

    while let Some(arg) = parser.next().map_err(usage)? {
        match arg {
            Short('h') | Long("help") => help = true,
            Value(value) if command.is_none() && !help_word && value == "help" => {
                help = true;
                help_word = true;
            }
            Value(value) if help_word && topic.is_none() => {
                let name = value.to_string_lossy();
                topic = Some(
                    Command::from_name(&name)
                        .ok_or_else(|| CliError::Usage(format!("unknown command `{name}`")))?,
                );
            }
            Short('V') | Long("version") => version = true,
            Long("rollback") if command == Some(Command::MigrateV1) && rest.is_empty() => {
                rest.push("--rollback".to_string());
            }
            Long("remote") if command == Some(Command::Sync) && rest.is_empty() => {
                rest.push(
                    parser
                        .value()
                        .map_err(usage)?
                        .into_string()
                        .map_err(|_| CliError::Usage("remote must be UTF-8".into()))?,
                );
            }
            Long("json") => json = true,
            Long("patch") => patch = true,
            Long("no-compact") => no_compact = true,
            Long("catch-up") => catch_up = true,
            Long("apply") => apply = true,
            Long("dry-run") => dry_run = true,
            Long("allow-target") => {
                allow_target = Some(PathBuf::from(parser.value().map_err(usage)?))
            }
            Long("file") => file = Some(PathBuf::from(parser.value().map_err(usage)?)),
            Long("since") => {
                since = Some(
                    parser
                        .value()
                        .map_err(usage)?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            Long("archive") => archive = Some(PathBuf::from(parser.value().map_err(usage)?)),
            Long("vault") => vault = Some(PathBuf::from(parser.value().map_err(usage)?)),
            Value(value) if command.is_none() => {
                let name = value.to_string_lossy();
                command = Some(
                    Command::from_name(&name)
                        .ok_or_else(|| CliError::Usage(format!("unknown command `{name}`")))?,
                );
                if matches!(command, Some(Command::Init | Command::Report)) {
                    rest = parser
                        .raw_args()
                        .map_err(usage)?
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect();
                }
            }
            // One operand, after the command. A second is refused rather than
            // ignored: silently dropping an argument someone typed is how a
            // search for two words quietly searches for one.
            Value(value) if operand.is_none() && command.is_some() => {
                operand = Some(value.to_string_lossy().into_owned());
                if command == Some(Command::Mem) {
                    rest = parser
                        .raw_args()
                        .map_err(usage)?
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect();
                }
            }
            Value(value) if command == Some(Command::Archive) => {
                rest.push(
                    value
                        .into_string()
                        .map_err(|_| CliError::Usage("archive operands must be UTF-8".into()))?,
                );
            }
            other => return Err(usage(other.unexpected())),
        }
    }

    // `--help` outranks `--version`, and both outrank a command: someone who
    // asks what a command does must not have it run at them.
    let action = if help {
        Action::Help(topic.or(command))
    } else if version {
        Action::Version
    } else {
        match command {
            Some(command) => {
                // Checked here, before anything opens an archive, so "you forgot
                // the query" is not reported as an archive problem.
                let required = if command == Command::Learn && catch_up {
                    None
                } else {
                    command.operand()
                };
                match (required, operand.is_some()) {
                    (Some(name), false) => {
                        return Err(CliError::Usage(format!(
                            "`lorectl {}` needs a {name}",
                            command.name()
                        )));
                    }
                    (None, true) if command != Command::Undo => {
                        return Err(CliError::Usage(format!(
                            "`lorectl {}` takes no argument",
                            command.name()
                        )));
                    }
                    _ => {}
                }
                if since.is_some()
                    && !matches!(command, Command::Scan | Command::Init | Command::Report)
                {
                    return Err(CliError::Usage(
                        "--since works only with `lorectl scan`, `lorectl init`, and \
                         `lorectl report`"
                            .into(),
                    ));
                }
                if no_compact && command != Command::Scan {
                    return Err(CliError::Usage(
                        "--no-compact works only with `lorectl scan`".into(),
                    ));
                }
                if vault.is_some() && !VAULT_COMMANDS.contains(&command) {
                    let names: Vec<_> = VAULT_COMMANDS
                        .iter()
                        .map(|c| format!("`lorectl {}`", c.name()))
                        .collect();
                    return Err(CliError::Usage(format!(
                        "--vault works only with {}",
                        names.join(", ")
                    )));
                }
                if file.is_some() && !matches!(command, Command::Ingest | Command::Doctor)
                    || catch_up && !matches!(command, Command::Ingest | Command::Learn)
                {
                    return Err(CliError::Usage(
                        "--file requires ingest or doctor; --catch-up requires ingest or learn"
                            .into(),
                    ));
                }
                if dry_run && (command != Command::Connect || apply)
                    || allow_target.is_some() && !apply
                {
                    return Err(CliError::Usage(
                        "choose either connect --dry-run or connect --apply [--allow-target PATH]"
                            .into(),
                    ));
                }
                if command == Command::Install
                    && (vault.is_some()
                        || archive.is_some()
                        || json
                        || since.is_some()
                        || no_compact)
                {
                    return Err(CliError::Usage("lore install takes no options; set LORE_VAULT_DIR for a custom vault in both Lore and the agent environment".into()));
                }
                if apply && command != Command::Connect {
                    return Err(CliError::Usage(
                        "--apply works only with `lorectl connect`".into(),
                    ));
                }
                if patch && command != Command::Inspect {
                    return Err(CliError::Usage(
                        "--patch works only with `lorectl inspect`".into(),
                    ));
                }
                if command == Command::MigrateV1
                    && (vault.is_none() || archive.is_some() != rest.is_empty() || json)
                {
                    return Err(CliError::Usage(crate::migration::USAGE.into()));
                }
                Action::Run(command)
            }
            None => Action::NoCommand,
        }
    };

    Ok(Invocation {
        archive,
        vault,
        json,
        patch,
        since,
        no_compact,
        file,
        catch_up,
        apply,
        dry_run,
        allow_target,
        operand,
        rest,
        action,
    })
}

fn usage(error: lexopt::Error) -> CliError {
    CliError::Usage(error.to_string())
}

/// Convenience for the binary: parse the real process arguments.
pub fn parse_env() -> Result<Invocation, CliError> {
    parse(std::env::args_os().skip(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit::{self, USAGE};
    use lore_core::paths::{PathError, ARCHIVE_DB_FILENAME};
    use std::path::Path;

    fn parsed(args: &[&str]) -> Invocation {
        parse(args.iter().copied()).expect("parses")
    }

    #[test]
    fn a_bare_invocation_has_nothing_to_do() {
        assert_eq!(parsed(&[]).action, Action::NoCommand);
    }

    #[test]
    fn help_and_version_are_recognized_in_both_spellings() {
        for args in [vec!["--help"], vec!["-h"], vec!["help"]] {
            assert_eq!(parse(args).expect("parses").action, Action::Help(None));
        }
        for args in [vec!["--version"], vec!["-V"]] {
            assert_eq!(parse(args).expect("parses").action, Action::Version);
        }
    }

    #[test]
    fn help_wins_over_version_and_over_a_command() {
        // Asking what something does must never run it.
        assert_eq!(parsed(&["--help", "--version"]).action, Action::Help(None));
        assert_eq!(
            parsed(&["scan", "--help"]).action,
            Action::Help(Some(Command::Scan))
        );
        assert_eq!(
            parsed(&["help", "mem"]).action,
            Action::Help(Some(Command::Mem))
        );
        assert_eq!(
            parsed(&["mem", "--help"]).action,
            Action::Help(Some(Command::Mem))
        );
        assert_eq!(
            exit::exit_code(&parse(["help", "frob"]).unwrap_err()),
            USAGE
        );
        assert_eq!(parsed(&["--version", "scan"]).action, Action::Version);
    }

    #[test]
    fn the_implemented_commands_are_exactly_what_dispatch_handles() {
        // Keeps the help listing and the dispatch table honest about each other.
        let implemented: Vec<&str> = COMMANDS
            .iter()
            .filter(|c| c.is_implemented())
            .map(|c| c.name())
            .collect();
        assert_eq!(
            implemented,
            [
                "archive",
                "init",
                "scan",
                "ingest",
                "learn",
                "migrate-v1",
                "pause",
                "resume",
                "undo",
                "status",
                "inspect",
                "search",
                "hook",
                "mcp",
                "skills",
                "mem",
                "connect",
                "install",
                "doctor",
                "sync",
                "report",
                "log"
            ]
        );
    }

    #[test]
    fn every_reserved_command_name_parses() {
        for command in COMMANDS {
            let args: Vec<&str> = match command.operand() {
                Some(_) => vec![command.name(), "operand"],
                None if *command == Command::MigrateV1 => {
                    vec![command.name(), "--rollback", "--vault", "/vault"]
                }
                None => vec![command.name()],
            };
            assert_eq!(
                parsed(&args).action,
                Action::Run(*command),
                "the parser must already know `{}`",
                command.name()
            );
        }
    }

    #[test]
    fn a_command_that_needs_an_operand_refuses_to_run_without_one() {
        // Caught in the parser, so "you forgot the query" is never reported as
        // an archive problem later.
        for command in COMMANDS.iter().filter(|c| c.operand().is_some()) {
            let error = parse([command.name()]).unwrap_err();
            assert_eq!(exit::exit_code(&error), USAGE);
            assert!(error.to_string().contains(command.name()), "{error}");
        }
    }

    #[test]
    fn a_command_that_takes_no_operand_refuses_a_stray_one() {
        // Ignoring it would let `lorectl scan something` look like it worked.
        // `init` and `report` parse their own flags, and refuse a stray
        // operand there (tests/init.rs, tests/report.rs).
        let own_flags =
            |c: &&Command| matches!(**c, Command::Init | Command::Report | Command::Undo);
        for command in COMMANDS
            .iter()
            .filter(|c| c.operand().is_none() && !own_flags(c))
        {
            let error = parse([command.name(), "stray"]).unwrap_err();
            assert_eq!(exit::exit_code(&error), USAGE);
        }
    }

    #[test]
    fn an_operand_is_captured_verbatim() {
        let invocation = parsed(&["search", "needle in haystack"]);
        assert_eq!(invocation.operand.as_deref(), Some("needle in haystack"));
    }

    #[test]
    fn mem_hands_everything_after_its_subcommand_to_itself() {
        let invocation = parsed(&["mem", "search", "two words", "--limit", "3"]);
        assert_eq!(invocation.action, Action::Run(Command::Mem));
        assert_eq!(invocation.operand.as_deref(), Some("search"));
        assert_eq!(invocation.rest, ["two words", "--limit", "3"]);
    }

    #[test]
    fn a_second_operand_is_refused_rather_than_dropped() {
        // Silently ignoring it is how a two-word search quietly searches for one.
        let error = parse(["search", "one", "two"]).unwrap_err();
        assert_eq!(exit::exit_code(&error), USAGE);
    }

    #[test]
    fn patch_is_parsed_and_defaults_off() {
        assert!(!parsed(&["inspect", "sid"]).patch);
        assert!(parsed(&["inspect", "--patch", "sid"]).patch);
        assert!(parsed(&["--patch", "inspect", "sid"]).patch);
        assert!(parsed(&["inspect", "sid", "--patch"]).patch);
    }

    #[test]
    fn patch_flag_refused_on_unsupported_commands() {
        let own_rest_after =
            |c: &Command| matches!(*c, Command::Init | Command::Report | Command::Mem);
        for command in COMMANDS.iter().filter(|c| **c != Command::Inspect) {
            // Flag before command always reaches cli parser
            let args_before: Vec<&str> = match command.operand() {
                Some(_) => vec!["--patch", command.name(), "operand"],
                None => vec!["--patch", command.name()],
            };
            let err = parse(args_before).unwrap_err();
            assert_eq!(exit::exit_code(&err), USAGE);
            assert_eq!(err.to_string(), "--patch works only with `lorectl inspect`");

            // Flag after command reaches cli parser for commands that do not delegate rest
            if !own_rest_after(command) {
                let args_after: Vec<&str> = match command.operand() {
                    Some(_) => vec![command.name(), "operand", "--patch"],
                    None => vec![command.name(), "--patch"],
                };
                let err = parse(args_after).unwrap_err();
                assert_eq!(exit::exit_code(&err), USAGE);
                assert_eq!(err.to_string(), "--patch works only with `lorectl inspect`");
            }
        }
    }

    #[test]
    fn global_flags_work_on_either_side_of_the_command() {
        let before = parsed(&["--json", "--archive", "/tmp/a", "scan"]);
        let after = parsed(&["scan", "--json", "--archive", "/tmp/a"]);
        assert_eq!(before, after);
        assert!(before.json);
        assert_eq!(before.action, Action::Run(Command::Scan));
    }

    #[test]
    fn vault_flag_works_before_and_after_command() {
        let before_init = parsed(&["--vault", "/tmp/日本語_vault", "init"]);
        assert_eq!(
            before_init.vault.as_deref(),
            Some(Path::new("/tmp/日本語_vault"))
        );
        assert_eq!(before_init.action, Action::Run(Command::Init));

        let before_mem = parsed(&["--vault", "/tmp/日本語_vault", "mem", "search", "query"]);
        assert_eq!(
            before_mem.vault.as_deref(),
            Some(Path::new("/tmp/日本語_vault"))
        );
        assert_eq!(before_mem.operand.as_deref(), Some("search"));
        assert_eq!(before_mem.rest, ["query"]);
        assert_eq!(before_mem.action, Action::Run(Command::Mem));

        let between_mem = parsed(&["mem", "--vault", "/tmp/日本語_vault", "search", "query"]);
        assert_eq!(
            between_mem.vault.as_deref(),
            Some(Path::new("/tmp/日本語_vault"))
        );
        assert_eq!(between_mem.operand.as_deref(), Some("search"));
        assert_eq!(between_mem.rest, ["query"]);
        assert_eq!(between_mem.action, Action::Run(Command::Mem));

        let err = parse(["--vault", "/tmp/v", "status"]).unwrap_err();
        assert_eq!(exit::exit_code(&err), USAGE);
        assert_eq!(
            err.to_string(),
            "--vault works only with `lorectl init`, `lorectl mem`, `lorectl learn`, `lorectl report`, `lorectl log`, `lorectl pause`, `lorectl resume`, `lorectl undo`, `lorectl sync`, `lorectl migrate-v1`"
        );
    }

    #[test]
    fn an_absolute_archive_is_stored_exactly_as_given() {
        // Not joined with the database filename here: `paths` owns that, so the
        // CLI and the desktop shell cannot drift onto different files.
        let invocation = parsed(&["--archive", "/tmp/lore-archive", "status"]);
        assert_eq!(
            invocation.archive.as_deref(),
            Some(Path::new("/tmp/lore-archive"))
        );
        assert_eq!(
            invocation.archive_dir().expect("absolute resolves"),
            PathBuf::from("/tmp/lore-archive")
        );
        // The database filename is derived by `paths`, from the directory the
        // CLI passed through untouched — never joined on by the CLI itself.
        assert_eq!(
            paths::archive_db_path(invocation.archive.as_deref()).expect("absolute resolves"),
            PathBuf::from("/tmp/lore-archive").join(ARCHIVE_DB_FILENAME)
        );
    }

    #[test]
    fn a_relative_archive_is_a_usage_error_not_a_working_directory_guess() {
        let invocation = parsed(&["--archive", "relative/archive", "status"]);
        // It parses — the flag was well-formed — and fails on resolution.
        let error = invocation.archive_dir().unwrap_err();
        assert!(matches!(error, CliError::Path(PathError::RelativeOverride)));
        assert_eq!(exit::exit_code(&error), USAGE);
    }

    #[test]
    fn an_archive_flag_without_a_value_is_a_usage_error() {
        let error = parse(["--archive"]).unwrap_err();
        assert_eq!(exit::exit_code(&error), USAGE);
    }

    #[test]
    fn an_unknown_flag_is_a_usage_error() {
        let error = parse(["--wat"]).unwrap_err();
        assert_eq!(exit::exit_code(&error), USAGE);
        let error = parse(["-x"]).unwrap_err();
        assert_eq!(exit::exit_code(&error), USAGE);
    }

    #[test]
    fn an_unknown_command_is_a_usage_error_that_names_it() {
        let error = parse(["frobnicate"]).unwrap_err();
        assert_eq!(exit::exit_code(&error), USAGE);
        assert!(error.to_string().contains("frobnicate"), "{error}");
    }

    #[test]
    fn a_third_positional_argument_is_a_usage_error() {
        // `inspect` takes exactly one operand; anything further is a typo, and
        // ignoring it would be worse than refusing it.
        let error = parse(["inspect", "some-session-id", "extra"]).unwrap_err();
        assert_eq!(exit::exit_code(&error), USAGE);
    }

    #[test]
    fn json_does_not_change_which_command_was_asked_for() {
        // The flag exists so the commands that will honour it need no parser
        // change; today it must not alter dispatch.
        let with = parsed(&["--json", "scan"]);
        assert!(with.json);
        assert_eq!(with.action, Action::Run(Command::Scan));
    }

    #[test]
    fn command_names_are_unique_and_round_trip() {
        let mut names: Vec<&str> = COMMANDS.iter().map(|c| c.name()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "two commands share a name");
        for command in COMMANDS {
            assert_eq!(Command::from_name(command.name()), Some(*command));
        }
    }
}
