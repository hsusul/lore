//! Find lessons: run the person's own Claude Code or Codex, headless, on the
//! lore-lessons skill, with Lore's MCP server, so their agent reads each mined
//! correction with the turns around it and files the readable ones as
//! proposals. Lore opens no connection itself; the agent does, signed in as
//! the person signed it in.
//!
//! A run reads only corrections no earlier finished run read: Lore mines the
//! archive first, pins the agent's MCP server to the new corrections with
//! `LORE_CANDIDATES_FILE`, and records them in the vault's considered ledger
//! once the agent finishes. With nothing new, no agent is started. A run that
//! fails or times out records nothing, so the next one reads them again.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lore_core::paths::ARCHIVE_DB_FILENAME;
use lore_ipc::LessonAgentDto;
use lore_memory::considered::{self, CorrectionId};
use lore_memory::mine;
use lore_memory::vault::{self, Vault};

/// The skill each plugin ships, so the app needs no plugin installed.
const CLAUDE_SKILL: &str =
    include_str!("../../../plugins/claude-code/skills/lore-lessons/SKILL.md");
const CODEX_SKILL: &str = include_str!("../../../plugins/codex/skills/lore-lessons/SKILL.md");

/// What the headless run adds to the skill: it starts in no repository.
const HEADLESS: &str = "\n\n## Running headless\n\n\
Lore started you outside a repository, so `cwd_repo` is null. \
Do not ask questions; nobody is there to answer. End with the report.";

/// The Lore tools, as Claude Code names a server called `lore`.
const TOOLS: [&str; 3] = [
    "mcp__lore__recall_memory",
    "mcp__lore__mine_candidates",
    "mcp__lore__propose_memory",
];

/// Codex's tools that reach past Lore, turned off: its shell reads any file
/// even in the read-only sandbox, and the others view images, start
/// subagents, and search the web. Runs pass `--ignore-user-config`, so the
/// person's own MCP servers do not load, and `--strict-config`, so a Codex
/// that does not know one of these keys stops instead of leaving it on.
const CODEX_OFF: [&str; 4] = [
    "features.shell_tool=false",
    "features.view_image=false",
    "features.multi_agent=false",
    "web_search=\"disabled\"",
];

/// A run reads every candidate and may take a while; past this it is stopped.
const LIMIT: Duration = Duration::from_secs(20 * 60);
/// A blocked keychain or login helper must not hold the archive's runner lock.
const LOGIN_PROBE_LIMIT: Duration = Duration::from_secs(5);
/// A login response is a short status message. A longer reply is invalid.
const LOGIN_REPLY_BYTES: usize = 32 * 1024;
/// How long a run's processes have to exit on SIGTERM before SIGKILL.
const GRACE: Duration = Duration::from_secs(3);

/// The scratch file that lists the corrections a run reads, one id a line.
const PINNED_FILE: &str = "find-lessons.candidates.txt";
/// The variable that pins Lore's MCP server to that file.
const PINNED_ENV: &str = "LORE_CANDIDATES_FILE";

/// What a run returns when no correction is new, without starting an agent.
pub const NOTHING_NEW: &str = "No new corrections since the last Find lessons run.";

/// The agents that can write lessons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
}

impl Agent {
    const ALL: [Agent; 2] = [Agent::Claude, Agent::Codex];

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    /// As `LORE_AGENT` and the archive name it.
    pub fn id(self) -> &'static str {
        match self {
            Agent::Claude => "claude-code",
            Agent::Codex => "codex",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
        }
    }

    fn binary(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
        }
    }

    /// What signs the agent in, for the person to run in a terminal.
    fn sign_in(self) -> &'static str {
        match self {
            Agent::Claude => "claude auth login",
            Agent::Codex => "codex login",
        }
    }

    /// The command that reports whether the agent is signed in.
    fn status_args(self) -> &'static [&'static str] {
        match self {
            Agent::Claude => &["auth", "status"],
            Agent::Codex => &["login", "status"],
        }
    }

    /// Whether the status command's output says the agent is signed in.
    fn signed_in(self, success: bool, stdout: &str) -> bool {
        match self {
            Agent::Claude => serde_json::from_str::<serde_json::Value>(stdout.trim())
                .is_ok_and(|v| v["loggedIn"].as_bool() == Some(true)),
            Agent::Codex => success,
        }
    }

    /// What the run is asked to do. It goes on stdin: the skill opens with
    /// `---`, which `claude` would read as an option if it were an argument.
    fn prompt(self) -> String {
        let skill = match self {
            Agent::Claude => CLAUDE_SKILL,
            Agent::Codex => CODEX_SKILL,
        };
        format!("{skill}{HEADLESS}")
    }

    /// The arguments for a run that only writes text: no tools and no MCP
    /// servers. Codex writes its last message to `last`.
    pub fn text_only_arguments(self, last: &Path) -> Vec<String> {
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        match self {
            Agent::Claude => owned(&[
                "-p",
                "--strict-mcp-config",
                "--tools",
                "",
                "--output-format",
                "json",
            ]),
            Agent::Codex => {
                let mut args = owned(&[
                    "exec",
                    "--skip-git-repo-check",
                    "--ephemeral",
                    "-s",
                    "read-only",
                    "--ignore-user-config",
                    "--strict-config",
                ]);
                for config in CODEX_OFF {
                    args.extend(["-c".to_owned(), config.to_owned()]);
                }
                args.push("-o".to_owned());
                args.push(last.display().to_string());
                args.push("-".to_owned());
                args
            }
        }
    }

    /// The arguments for one headless run with only Lore's MCP server, given
    /// a scratch folder for the files it needs.
    fn arguments(self, lorectl: &Path, archive: &Path, scratch: &Path) -> Vec<String> {
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        match self {
            Agent::Claude => {
                let mut args = owned(&["-p", "--mcp-config"]);
                args.push(scratch.join("find-lessons.mcp.json").display().to_string());
                args.extend(owned(&[
                    "--strict-mcp-config",
                    "--tools",
                    "",
                    "--allowedTools",
                ]));
                args.extend(owned(&TOOLS));
                args.extend(owned(&["--output-format", "json"]));
                args
            }
            Agent::Codex => {
                // TOML values: a JSON string is a valid TOML basic string.
                let quoted =
                    |p: &Path| serde_json::Value::from(p.display().to_string()).to_string();
                let mut args = owned(&[
                    "exec",
                    "--skip-git-repo-check",
                    "--ephemeral",
                    "-s",
                    "read-only",
                    "--ignore-user-config",
                    "--strict-config",
                ]);
                for config in CODEX_OFF.map(str::to_owned).into_iter().chain([
                    "approval_policy=\"never\"".to_owned(),
                    "mcp_servers.lore.default_tools_approval_mode=\"approve\"".to_owned(),
                    format!("mcp_servers.lore.command={}", quoted(lorectl)),
                    format!(
                        "mcp_servers.lore.args=[\"mcp\",\"--archive\",{}]",
                        quoted(archive)
                    ),
                    format!(
                        "mcp_servers.lore.env={{LORE_AGENT=\"codex\",{PINNED_ENV}={}}}",
                        quoted(&scratch.join(PINNED_FILE))
                    ),
                ]) {
                    args.push("-c".to_owned());
                    args.push(config);
                }
                args.push("-o".to_owned());
                args.push(scratch.join("find-lessons.last.txt").display().to_string());
                args.push("-".to_owned());
                args
            }
        }
    }
}

/// Folders an app opened from Finder does not have on its PATH.
fn search_dirs(home: &Path, path: Option<&str>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    for dir in [
        home.join(".local/bin"),
        home.join(".claude/local"),
        home.join(".cargo/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ] {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The first executable called `name` in `dirs`.
fn find(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// The `lorectl` bundled next to the app's own binary (`Contents/MacOS`),
/// else one installed in `dirs`.
fn lorectl_in(own: Option<&Path>, dirs: &[PathBuf]) -> Option<PathBuf> {
    own.and_then(|d| find("lorectl", &[d.to_owned()]))
        .or_else(|| find("lorectl", dirs))
}

/// Resolve the same CLI for the desktop timer and a manual provider's MCP server.
pub fn installed_cli() -> Result<PathBuf, String> {
    let Found { dirs, .. } = found()?;
    let own = std::env::current_exe().ok();
    lorectl_in(own.as_deref().and_then(Path::parent), &dirs)
        .ok_or_else(|| "lorectl is missing. Install the standalone CLI.".to_owned())
}

/// A desktop automatic wake enters the exact CLI scheduler used by hook catch-up.
pub fn automatic_command(cli: &Path, archive: &Path, vault: &Vault) -> Command {
    let mut command = Command::new(cli);
    command
        .arg("--archive")
        .arg(archive)
        .arg("--vault")
        .arg(vault.root())
        .args(["lessons", "run", "--json"])
        .stdin(Stdio::null());
    command
}

/// The MCP config that gives a Claude Code run Lore's tools over `archive`,
/// pinned to the corrections listed in `pinned`.
fn mcp_config(lorectl: &Path, archive: &Path, pinned: &Path) -> serde_json::Value {
    serde_json::json!({ "mcpServers": { "lore": {
        "command": lorectl,
        "args": ["mcp", "--archive", archive],
        "env": { "LORE_AGENT": "claude-code", PINNED_ENV: pinned },
    }}})
}

/// The file remains locked until every duplicate descriptor has closed,
/// including the one retained by a running provider's supervisor.
pub fn try_guard(archive: &Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(archive.join("lesson-run.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// The person's vault, if they have one.
pub fn open_vault() -> Option<Vault> {
    vault::resolve_dir(None)
        .ok()
        .and_then(|dir| Vault::open(&dir).ok())
}

/// The corrections a run at `now_ms` would read: those in the default
/// `mine_candidates` listing, and the person's ordinary replies of the last
/// [`mine::REPLY_WINDOW_MS`], that no finished run has read, per `vault`'s
/// ledger. Ready batches for this same vault keep their claimed corrections.
pub fn pending(
    archive: &Path,
    vault: Option<&Vault>,
    now_ms: i64,
) -> Result<BTreeSet<CorrectionId>, String> {
    let conn = lore_core::storage::open_read_only(&archive.join(ARCHIVE_DB_FILENAME))
        .map_err(|e| e.to_string())?;
    Ok(available_sources(archive, &conn, vault, now_ms)
        .map_err(|e| e.to_string())?
        .into_keys()
        .collect())
}

/// Unconsidered corrections over an open archive. [`pending`] also checks
/// the run journal when selecting work for a provider.
pub fn pending_in(
    conn: &rusqlite::Connection,
    vault: Option<&Vault>,
    now_ms: i64,
) -> Result<BTreeSet<CorrectionId>, String> {
    Ok(pending_sources(conn, vault, now_ms)?.into_keys().collect())
}

pub fn pending_sources(
    conn: &rusqlite::Connection,
    vault: Option<&Vault>,
    now_ms: i64,
) -> Result<BTreeMap<CorrectionId, String>, String> {
    let turns = mine::read_turns(conn).map_err(|e| e.to_string())?;
    let seen = vault
        .map(considered::considered)
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let since = now_ms.saturating_sub(mine::REPLY_WINDOW_MS);
    Ok(considered::unconsidered_sources(&turns, &seen, since))
}

/// Sources a new provider may claim under the archive's lesson-run lock.
/// A ready batch still owns its pins even when its published proposals need
/// repair. Other vaults sharing the archive have independent ledgers.
pub fn available_sources(
    archive: &Path,
    conn: &rusqlite::Connection,
    vault: Option<&Vault>,
    now_ms: i64,
) -> Result<BTreeMap<CorrectionId, String>, Box<dyn std::error::Error>> {
    let mut sources = pending_sources(conn, vault, now_ms)?;
    let Some(vault) = vault else {
        return Ok(sources);
    };
    let journal = archive.join("lesson-runs.db");
    if sources.is_empty() || !journal.try_exists()? {
        return Ok(sources);
    }
    let db = rusqlite::Connection::open_with_flags(
        &journal,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let original = vault.root().canonicalize()?;
    let original = original.to_str().ok_or("vault path must be valid UTF-8")?;
    let mut stmt = db.prepare("SELECT id,candidates FROM run WHERE status='ready' AND vault=?1")?;
    let runs = stmt.query_map([original], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?))
    })?;
    for run in runs {
        let (id, count) = run?;
        for pin in batch_pins(archive, &id, count)? {
            sources.remove(&pin);
        }
    }
    Ok(sources)
}

/// Read the exact set of corrections a durable batch claimed.
pub fn batch_pins(
    archive: &Path,
    id: &str,
    count: usize,
) -> Result<BTreeSet<CorrectionId>, Box<dyn std::error::Error>> {
    lore_memory::note::NoteId::parse(id)?;
    let pins = considered::read_ids(&archive.join("lesson-runs").join(id).join(PINNED_FILE))?;
    if pins.len() != count || pins.is_empty() {
        return Err("the run's pinned corrections are incomplete".into());
    }
    Ok(pins)
}

/// Run `start` on the `pending` corrections: list them in `pinned` for the
/// agent's MCP server, and once `start` succeeds record them in `vault`'s
/// ledger as read by `run_id`. With none pending, `start` is never called.
pub fn run_pinned(
    pending: &BTreeSet<CorrectionId>,
    pinned: &Path,
    vault: Option<&Vault>,
    run_id: &str,
    start: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    if pending.is_empty() {
        return Ok(NOTHING_NEW.to_owned());
    }
    let listed: String = pending.iter().map(|id| format!("{id}\n")).collect();
    std::fs::write(pinned, listed).map_err(|e| e.to_string())?;
    let report = start()?;
    if let Some(vault) = vault {
        considered::record(vault, pending, run_id).map_err(|e| e.to_string())?;
    }
    let n = pending.len();
    let plural = if n == 1 { "" } else { "s" };
    Ok(format!("Read {n} new correction{plural}.\n\n{report}"))
}

/// Why a run left no report, from the end of what it printed.
fn no_report(label: &str, said: &str) -> String {
    let said = said.trim();
    let tail: String = said
        .chars()
        .skip(said.chars().count().saturating_sub(300))
        .collect();
    if tail.is_empty() {
        format!("{label} did not finish its report")
    } else {
        format!("{label} did not finish its report: {tail}")
    }
}

/// Why Codex left no report. A Codex too old to know a flag or key in
/// [`CODEX_OFF`] stops before starting (on purpose, rather than leave that
/// tool on), so say to update it instead of quoting a config error.
fn codex_no_report(label: &str, said: &str) -> String {
    let too_old = said.contains("unknown configuration field")
        || said.contains("unexpected argument '--ignore-user-config'")
        || said.contains("unexpected argument '--strict-config'");
    if too_old {
        format!(
            "This {label} is too old to run with only Lore's tools. \
             Update it (0.162 or newer works), then try again."
        )
    } else {
        no_report(label, said)
    }
}

/// The agent's closing report from `claude -p --output-format json`, or why
/// there is none, from what it printed to stderr.
fn report(stdout: &str, stderr: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).map_err(|_| no_report("Claude Code", stderr))?;
    let text = value["result"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if value["is_error"].as_bool().unwrap_or(false) {
        return Err(if text.is_empty() {
            "Claude Code stopped with an error".to_owned()
        } else {
            text
        });
    }
    Ok(text)
}

/// Read `pipe` to its end on its own thread.
fn drain(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    })
}

/// Where the agents and lorectl are looked for, and the PATH a run gets.
struct Found {
    home: PathBuf,
    dirs: Vec<PathBuf>,
}

fn found() -> Result<Found, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set")?;
    let path = std::env::var("PATH").ok();
    Ok(Found {
        dirs: search_dirs(&home, path.as_deref()),
        home,
    })
}

/// Where `agent` is installed in `dirs`, and whether its own status command
/// says it is signed in.
fn status(agent: Agent, dirs: &[PathBuf], path: &std::ffi::OsStr) -> (Option<PathBuf>, bool) {
    let binary = find(agent.binary(), dirs);
    let signed_in = binary
        .as_ref()
        .is_some_and(|bin| login_probe(agent, bin, path));
    (binary, signed_in)
}

fn login_probe(agent: Agent, binary: &Path, path: &std::ffi::OsStr) -> bool {
    let mut command = Command::new(binary);
    command
        .args(agent.status_args())
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let reply = drain(
        child
            .stdout
            .take()
            .map(|pipe| pipe.take(LOGIN_REPLY_BYTES as u64 + 1)),
    );
    let deadline = Instant::now() + LOGIN_PROBE_LIMIT;
    let finished = loop {
        match child.try_wait() {
            Ok(Some(status)) if !status.success() || reply.is_finished() => break Some(status),
            Err(_) => break None,
            _ if Instant::now() >= deadline => break None,
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    stop_group(&mut child);
    finished.is_some_and(|status| {
        status.success()
            && reply
                .join()
                .is_ok_and(|text| text.len() <= LOGIN_REPLY_BYTES && agent.signed_in(true, &text))
    })
}

/// Whether `agent` is installed and signed in, so it can write lessons now.
/// Blocks while the agent's status command runs.
pub fn ready(agent: Agent) -> bool {
    found().is_ok_and(|found| {
        std::env::join_paths(&found.dirs).is_ok_and(|path| status(agent, &found.dirs, &path).1)
    })
}

/// The agent an automatic run uses: the one the person last ran Find lessons
/// with, else Claude Code, else Codex; each only when `ready`.
pub fn pick(last: Option<Agent>, ready: impl Fn(Agent) -> bool) -> Option<Agent> {
    last.into_iter()
        .chain(Agent::ALL.into_iter().filter(|agent| Some(*agent) != last))
        .find(|&agent| ready(agent))
}

/// Which agents can write lessons: installed, and signed in. Checked locally
/// by each agent's own status command.
pub fn lesson_agents() -> Result<Vec<LessonAgentDto>, String> {
    let found = found()?;
    let path = std::env::join_paths(&found.dirs).map_err(|e| e.to_string())?;
    Ok(Agent::ALL
        .into_iter()
        .map(|agent| {
            let (binary, signed_in) = status(agent, &found.dirs, &path);
            LessonAgentDto {
                id: agent.id().to_owned(),
                label: agent.label().to_owned(),
                installed: binary.is_some(),
                signed_in,
                sign_in: agent.sign_in().to_owned(),
            }
        })
        .collect())
}

/// Everything one run of an agent on the lore-lessons skill needs, worked out
/// before it starts.
pub struct Prepared {
    agent: Agent,
    binary: PathBuf,
    home: PathBuf,
    path: std::ffi::OsString,
    args: Vec<String>,
    prompt: String,
    last: PathBuf,
    pinned: PathBuf,
    guard: Option<std::fs::File>,
}

impl Prepared {
    /// A run of `binary` as `agent`, with Lore's tools from `lorectl` over
    /// `archive` and its files in `scratch`. `model` is passed to Claude Code
    /// as `--model`; `None` keeps the person's default.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent: Agent,
        binary: PathBuf,
        home: PathBuf,
        path: std::ffi::OsString,
        lorectl: &Path,
        archive: &Path,
        scratch: &Path,
        model: Option<&str>,
    ) -> Result<Self, String> {
        let pinned = scratch.join(PINNED_FILE);
        let mut args = agent.arguments(lorectl, archive, scratch);
        if agent == Agent::Claude {
            std::fs::write(
                scratch.join("find-lessons.mcp.json"),
                mcp_config(lorectl, archive, &pinned).to_string(),
            )
            .map_err(|e| e.to_string())?;
            if let Some(model) = model {
                args.extend(["--model".to_owned(), model.to_owned()]);
            }
        }
        Ok(Self {
            agent,
            binary,
            home,
            path,
            args,
            prompt: agent.prompt(),
            last: scratch.join("find-lessons.last.txt"),
            pinned,
            guard: None,
        })
    }

    /// Keep the desktop's cross-process claim alive through the provider,
    /// even when the application that launched it exits abruptly.
    pub fn with_guard(mut self, guard: Option<&std::fs::File>) -> Result<Self, String> {
        self.guard = guard
            .map(std::fs::File::try_clone)
            .transpose()
            .map_err(|e| e.to_string())?;
        Ok(self)
    }

    /// Configure a private run with an explicit vault and this executable as
    /// the MCP server. The provider cannot substitute its own Lore config.
    pub fn for_batch(
        agent: Agent,
        lorectl: &Path,
        archive: &Path,
        scratch: &Path,
        vault: &Vault,
        id: &str,
    ) -> Result<Self, String> {
        let (binary, home, path) = locate(agent)?;
        let mut prepared = Self::new(
            agent,
            binary,
            home,
            path,
            lorectl,
            archive,
            scratch,
            Some("sonnet"),
        )?;
        let env = serde_json::json!({
            "LORE_AGENT": agent.id(), PINNED_ENV: prepared.pinned,
            "LORE_VAULT_DIR": vault.root(), "LORE_LESSON_RUN": id,
        });
        match agent {
            Agent::Claude => {
                let mut config = mcp_config(lorectl, archive, &prepared.pinned);
                config["mcpServers"]["lore"]["env"] = env;
                std::fs::write(scratch.join("find-lessons.mcp.json"), config.to_string())
                    .map_err(|e| e.to_string())?;
            }
            Agent::Codex => {
                let config = prepared
                    .args
                    .iter_mut()
                    .find(|arg| arg.starts_with("mcp_servers.lore.env="))
                    .ok_or("missing Lore MCP configuration")?;
                *config = format!("mcp_servers.lore.env={{LORE_AGENT=\"codex\",{PINNED_ENV}={},LORE_VAULT_DIR={},LORE_LESSON_RUN={}}}",
                    env[PINNED_ENV], env["LORE_VAULT_DIR"], env["LORE_LESSON_RUN"]);
            }
        }
        Ok(prepared)
    }

    /// The supervising shell inherits the open file description of the lock
    /// on standard input. It retains the descriptor even if this process dies
    /// while the provider is still running.
    pub fn run_batch(&self, guard: &std::fs::File) -> Result<(), String> {
        execute(
            self.agent,
            &self.binary,
            &self.args,
            &self.prompt,
            &self.home,
            &self.path,
            &self.last,
            LIMIT,
            Some(guard),
        )
        .map(|_| ())
    }

    /// A run of the installed `agent` over the archive in `archive_dir`, which
    /// also holds its scratch files.
    pub fn locate(agent: Agent, archive_dir: &Path, model: Option<&str>) -> Result<Self, String> {
        let (binary, home, path) = locate(agent)?;
        let lorectl = installed_cli()?;
        Self::new(
            agent,
            binary,
            home,
            path,
            &lorectl,
            archive_dir,
            archive_dir,
            model,
        )
    }

    /// Run the agent pinned to `pending`, recording them in `vault`'s ledger
    /// once it finishes; see [`run_pinned`]. Blocks.
    pub fn run_on(
        &self,
        pending: &BTreeSet<CorrectionId>,
        vault: Option<&Vault>,
        run_id: &str,
    ) -> Result<String, String> {
        run_pinned(pending, &self.pinned, vault, run_id, || {
            execute(
                self.agent,
                &self.binary,
                &self.args,
                &self.prompt,
                &self.home,
                &self.path,
                &self.last,
                LIMIT,
                self.guard.as_ref(),
            )
        })
    }
}

/// The ledger's name for a run of `agent` started at `now_ms`.
pub fn run_id(agent: Agent, now_ms: i64) -> String {
    format!("find-lessons-{}-{now_ms}", agent.id())
}

/// What the button says when a run, manual or automatic, is already going.
pub const BUSY: &str = "Lore is already finding lessons. Try again when it finishes.";

/// Run `binary` headless with `args`, `prompt` on stdin, and return the
/// agent's closing message: Claude Code's JSON `result`, or the file Codex
/// writes it to (`last`). Blocks; stopped after [`LIMIT`].
pub fn run(
    agent: Agent,
    binary: &Path,
    args: &[String],
    prompt: &str,
    home: &Path,
    path: &std::ffi::OsStr,
    last: &Path,
) -> Result<String, String> {
    run_for(agent, binary, args, prompt, home, path, last, LIMIT)
}

/// [`run`], stopped after `limit`.
#[allow(clippy::too_many_arguments)]
fn run_for(
    agent: Agent,
    binary: &Path,
    args: &[String],
    prompt: &str,
    home: &Path,
    path: &std::ffi::OsStr,
    last: &Path,
    limit: Duration,
) -> Result<String, String> {
    execute(agent, binary, args, prompt, home, path, last, limit, None)
}

#[allow(clippy::too_many_arguments)]
fn execute(
    agent: Agent,
    binary: &Path,
    args: &[String],
    prompt: &str,
    home: &Path,
    path: &std::ffi::OsStr,
    last: &Path,
    limit: Duration,
    guard: Option<&std::fs::File>,
) -> Result<String, String> {
    let label = agent.label();
    let _ = std::fs::remove_file(last);
    let mut cmd = if let Some(guard) = guard {
        let input = last.with_file_name("prompt.txt");
        std::fs::write(&input, prompt).map_err(|e| e.to_string())?;
        let mut shell = Command::new("/bin/sh");
        // Positional arguments never become shell source. The watchdog still
        // bounds an orphaned provider when the Rust supervisor is killed.
        shell
            .arg("-c")
            .arg(
                r#"
            duration=$1
            shift
            (
                sleep "$duration" &
                delay=$!
                trap 'kill "$delay" 2>/dev/null; exit' TERM
                wait "$delay" || exit
                trap '' TERM
                kill -TERM "-$$"
                sleep 3
                kill -KILL "-$$"
            ) </dev/null >/dev/null 2>&1 &
            watchdog=$!
            "$@" < "$0"
            status=$?
            kill "$watchdog" 2>/dev/null
            exit "$status"
        "#,
            )
            .arg(input)
            .arg(limit.as_secs().max(1).to_string())
            .arg(binary);
        shell.stdin(Stdio::from(guard.try_clone().map_err(|e| e.to_string())?));
        shell
    } else {
        let mut direct = Command::new(binary);
        direct.stdin(Stdio::piped());
        direct
    };
    cmd.args(args)
        .current_dir(home)
        .env("PATH", path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group, which the MCP server it starts inherits, so
    // stopping the group stops that server too instead of leaving it to launchd.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start {label}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(prompt.as_bytes()) {
            stop_group(&mut child);
            return Err(e.to_string());
        }
    }
    // Read both pipes while it runs, so a long report cannot fill one and stall it.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop_group(&mut child);
                return Err(e.to_string());
            }
        }
        if started.elapsed() > limit {
            stop_group(&mut child);
            let minutes = limit.as_secs() / 60;
            return Err(format!(
                "{label} took more than {minutes} minutes and was stopped."
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    // Nothing the agent started outlives it, and nothing left holds its pipes.
    stop_group(&mut child);
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("{label} exited unsuccessfully ({status})"));
    }
    if guard.is_some() && agent == Agent::Claude {
        let result: serde_json::Value =
            serde_json::from_str(&stdout).map_err(|_| "invalid agent output")?;
        if let Some(cost) = result["total_cost_usd"]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.)
        {
            std::fs::write(last.with_file_name("cost-usd"), cost.to_string())
                .map_err(|e| e.to_string())?;
        }
    }
    match agent {
        Agent::Claude => report(&stdout, &stderr).and_then(|text| {
            if text.is_empty() {
                Err("Claude Code returned an empty report".into())
            } else {
                Ok(text)
            }
        }),
        Agent::Codex => std::fs::read_to_string(last)
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .ok_or_else(|| codex_no_report(label, &format!("{stdout}\n{stderr}"))),
    }
}

/// Stop every process in `child`'s group, which [`run_for`] made `child` lead:
/// SIGTERM, up to [`GRACE`] for the group to empty, then SIGKILL; and reap
/// `child`. The signals go from this process, not through a `kill` program.
fn stop_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        use rustix::process::{kill_process_group, test_kill_process_group, Pid, Signal};
        let group = Pid::from_child(child);
        // Fails only when the group is already empty: nothing to stop.
        if kill_process_group(group, Signal::TERM).is_ok() {
            let started = Instant::now();
            let mut empty = false;
            while started.elapsed() < GRACE {
                // Reap the leader, so a group of only its zombie reads as empty.
                let _ = child.try_wait();
                if test_kill_process_group(group).is_err() {
                    empty = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !empty {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
    }
    // No signal once reaped: std remembers the exit status.
    let _ = child.kill();
    let _ = child.wait();
}

/// What a run needs to start `agent`: the binary, home, and PATH.
pub fn locate(agent: Agent) -> Result<(PathBuf, PathBuf, std::ffi::OsString), String> {
    let Found { home, dirs } = found()?;
    let label = agent.label();
    let binary = find(agent.binary(), &dirs)
        .ok_or_else(|| format!("{label} is not installed. Install it, sign in, then try again."))?;
    let path = std::env::join_paths(&dirs).map_err(|e| e.to_string())?;
    Ok((binary, home, path))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_codex_too_old_for_the_lockdown_is_told_to_update() {
        for said in [
            "Error loading config.toml: unknown configuration field `features.view_image` in -c/--config override",
            "error: unexpected argument '--ignore-user-config' found",
        ] {
            let why = codex_no_report("Codex", said);
            assert!(why.starts_with("This Codex is too old"), "{why}");
        }
        assert_eq!(
            codex_no_report("Codex", "rate limited"),
            "Codex did not finish its report: rate limited"
        );
    }

    #[test]
    fn looks_where_finder_apps_cannot_see() {
        let home = Path::new("/Users/me");
        let dirs = search_dirs(home, Some("/usr/bin:/opt/homebrew/bin"));
        assert_eq!(
            dirs,
            [
                "/usr/bin",
                "/opt/homebrew/bin",
                "/Users/me/.local/bin",
                "/Users/me/.claude/local",
                "/Users/me/.cargo/bin",
                "/usr/local/bin",
            ]
            .map(PathBuf::from)
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("claude"), "").unwrap();
        assert_eq!(
            find(
                "claude",
                &[PathBuf::from("/nowhere"), dir.path().to_owned()]
            ),
            Some(dir.path().join("claude"))
        );
        assert_eq!(find("lorectl", &[dir.path().to_owned()]), None);
    }

    #[test]
    fn prefers_the_lorectl_bundled_with_the_app() {
        let bundle = tempfile::tempdir().unwrap();
        let installed = tempfile::tempdir().unwrap();
        std::fs::write(installed.path().join("lorectl"), "").unwrap();
        let dirs = [installed.path().to_owned()];
        assert_eq!(
            lorectl_in(Some(bundle.path()), &dirs),
            Some(installed.path().join("lorectl"))
        );
        std::fs::write(bundle.path().join("lorectl"), "").unwrap();
        assert_eq!(
            lorectl_in(Some(bundle.path()), &dirs),
            Some(bundle.path().join("lorectl"))
        );
        assert_eq!(lorectl_in(None, &[]), None);
    }

    #[test]
    fn runs_the_skill_with_only_lores_tools() {
        for agent in Agent::ALL {
            let prompt = agent.prompt();
            assert!(
                prompt.starts_with("---\nname: lore-lessons"),
                "{}",
                &prompt[..40]
            );
            assert!(prompt.ends_with("End with the report."));
        }
        let (lorectl, archive, scratch) =
            (Path::new("/b/lorectl"), Path::new("/a"), Path::new("/s"));
        assert_eq!(
            Agent::Claude.arguments(lorectl, archive, scratch),
            [
                "-p",
                "--mcp-config",
                "/s/find-lessons.mcp.json",
                "--strict-mcp-config",
                "--tools",
                "",
                "--allowedTools",
                "mcp__lore__recall_memory",
                "mcp__lore__mine_candidates",
                "mcp__lore__propose_memory",
                "--output-format",
                "json",
            ]
        );
        assert_eq!(
            Agent::Codex.arguments(lorectl, archive, scratch),
            [
                "exec",
                "--skip-git-repo-check",
                "--ephemeral",
                "-s",
                "read-only",
                "--ignore-user-config",
                "--strict-config",
                "-c",
                "features.shell_tool=false",
                "-c",
                "features.view_image=false",
                "-c",
                "features.multi_agent=false",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                "approval_policy=\"never\"",
                "-c",
                "mcp_servers.lore.default_tools_approval_mode=\"approve\"",
                "-c",
                "mcp_servers.lore.command=\"/b/lorectl\"",
                "-c",
                "mcp_servers.lore.args=[\"mcp\",\"--archive\",\"/a\"]",
                "-c",
                "mcp_servers.lore.env={LORE_AGENT=\"codex\",LORE_CANDIDATES_FILE=\"/s/find-lessons.candidates.txt\"}",
                "-o",
                "/s/find-lessons.last.txt",
                "-",
            ]
        );
        assert_eq!(
            mcp_config(
                Path::new("/bin/lorectl"),
                Path::new("/a"),
                Path::new("/s/p.txt")
            ),
            serde_json::json!({ "mcpServers": { "lore": {
                "command": "/bin/lorectl", "args": ["mcp", "--archive", "/a"],
                "env": { "LORE_AGENT": "claude-code", "LORE_CANDIDATES_FILE": "/s/p.txt" },
            }}})
        );
    }

    /// A fake `claude` that prints `stdout` and exits with `code`.
    fn fake_claude(dir: &Path, stdout: &str, code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("claude");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\ncat >/dev/null\nprintf '%s' '{stdout}'\nexit {code}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn ids(texts: &[&str]) -> BTreeSet<CorrectionId> {
        texts
            .iter()
            .map(|t| CorrectionId::parse(t).unwrap())
            .collect()
    }

    #[test]
    fn with_nothing_new_no_agent_starts() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        let pinned = dir.path().join(PINNED_FILE);
        let result = run_pinned(&BTreeSet::new(), &pinned, Some(&vault), "r", || {
            panic!("the agent was started")
        });
        assert_eq!(result, Ok(NOTHING_NEW.to_owned()));
        assert!(!pinned.exists());
        assert!(considered::considered(&vault).unwrap().is_empty());
    }

    #[test]
    fn a_finished_run_records_the_corrections_it_was_pinned_to() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        let pinned = dir.path().join(PINNED_FILE);
        let pending = ids(&["cr-0123456789abcdef", "cr-aaaaaaaaaaaaaaaa"]);
        let bin = fake_claude(
            dir.path(),
            r#"{"result":"Filed: 1 rule","is_error":false}"#,
            0,
        );
        let last = dir.path().join("last.txt");
        let result = run_pinned(&pending, &pinned, Some(&vault), "run-7", || {
            // The agent's MCP server reads exactly these while it runs.
            assert_eq!(considered::read_ids(&pinned).unwrap(), pending);
            run(
                Agent::Claude,
                &bin,
                &[],
                "skill",
                dir.path(),
                std::ffi::OsStr::new("/usr/bin:/bin"),
                &last,
            )
        });
        assert_eq!(
            result,
            Ok("Read 2 new corrections.\n\nFiled: 1 rule".to_owned())
        );
        assert_eq!(considered::considered(&vault).unwrap(), pending);
        let ledger =
            std::fs::read_to_string(dir.path().join("vault/.lore/considered.jsonl")).unwrap();
        assert!(
            ledger.lines().all(|l| l.contains(r#""run":"run-7""#)),
            "{ledger}"
        );
    }

    #[test]
    fn a_failed_run_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        let pinned = dir.path().join(PINNED_FILE);
        let pending = ids(&["cr-0123456789abcdef"]);
        let last = dir.path().join("last.txt");
        for (stdout, code) in [
            (r#"{"result":"Not logged in","is_error":true}"#, 1),
            ("", 1),
        ] {
            let bin = fake_claude(dir.path(), stdout, code);
            let result = run_pinned(&pending, &pinned, Some(&vault), "r", || {
                run(
                    Agent::Claude,
                    &bin,
                    &[],
                    "skill",
                    dir.path(),
                    std::ffi::OsStr::new("/usr/bin:/bin"),
                    &last,
                )
            });
            assert!(result.is_err(), "{result:?}");
        }
        assert!(considered::considered(&vault).unwrap().is_empty());
    }

    /// A fake `claude` that starts a long-lived child holding its stdout,
    /// writes its own pid and the child's to `dir`, prints `stdout`, then
    /// either exits or sleeps for ten minutes.
    fn fake_claude_with_child(dir: &Path, stdout: &str, hang: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("claude");
        let d = dir.display();
        let tail = if hang { "sleep 600\n" } else { "exit 0\n" };
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\ncat >/dev/null\nsleep 600 &\necho $! >'{d}/child.pid'\n\
                 echo $$ >'{d}/self.pid'\nprintf '%s' '{stdout}'\n{tail}"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    /// Whether the process `dir/<file>` names is still alive, after giving
    /// launchd or init a moment to reap it.
    fn alive(dir: &Path, file: &str) -> bool {
        let pid: i32 = std::fs::read_to_string(dir.join(file))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if rustix::process::test_kill_process(pid).is_err() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    #[test]
    fn a_stopped_run_leaves_no_process_and_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        let pinned = dir.path().join(PINNED_FILE);
        let pending = ids(&["cr-0123456789abcdef"]);
        let bin = fake_claude_with_child(dir.path(), "", true);
        let last = dir.path().join("last.txt");
        let result = run_pinned(&pending, &pinned, Some(&vault), "r", || {
            run_for(
                Agent::Claude,
                &bin,
                &[],
                "skill",
                dir.path(),
                std::ffi::OsStr::new("/usr/bin:/bin"),
                &last,
                Duration::from_secs(1),
            )
        });
        assert!(
            result.as_ref().is_err_and(|e| e.contains("was stopped")),
            "{result:?}"
        );
        assert!(!alive(dir.path(), "self.pid"), "the agent survived");
        assert!(!alive(dir.path(), "child.pid"), "its child survived");
        assert!(considered::considered(&vault).unwrap().is_empty());
    }

    #[test]
    fn a_finished_run_leaves_no_process_behind() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_claude_with_child(
            dir.path(),
            r#"{"result":"Filed: 1 rule","is_error":false}"#,
            false,
        );
        let result = run_for(
            Agent::Claude,
            &bin,
            &[],
            "skill",
            dir.path(),
            std::ffi::OsStr::new("/usr/bin:/bin"),
            &dir.path().join("last.txt"),
            Duration::from_secs(60),
        );
        assert_eq!(result, Ok("Filed: 1 rule".to_owned()));
        assert!(!alive(dir.path(), "self.pid"), "the agent survived");
        assert!(!alive(dir.path(), "child.pid"), "its child survived");
    }

    #[test]
    fn a_text_only_run_gets_no_tools() {
        assert_eq!(
            Agent::Claude.text_only_arguments(Path::new("/s/last.txt")),
            [
                "-p",
                "--strict-mcp-config",
                "--tools",
                "",
                "--output-format",
                "json"
            ]
        );
        assert_eq!(
            Agent::Codex.text_only_arguments(Path::new("/s/last.txt")),
            [
                "exec",
                "--skip-git-repo-check",
                "--ephemeral",
                "-s",
                "read-only",
                "--ignore-user-config",
                "--strict-config",
                "-c",
                "features.shell_tool=false",
                "-c",
                "features.view_image=false",
                "-c",
                "features.multi_agent=false",
                "-c",
                "web_search=\"disabled\"",
                "-o",
                "/s/last.txt",
                "-"
            ]
        );
    }

    #[test]
    fn tells_whether_each_agent_is_signed_in() {
        assert!(Agent::Claude.signed_in(true, r#"{"loggedIn": true, "authMethod": "claude.ai"}"#));
        assert!(!Agent::Claude.signed_in(true, r#"{"loggedIn": false}"#));
        assert!(!Agent::Claude.signed_in(true, "not json"));
        assert!(Agent::Codex.signed_in(true, "Logged in using ChatGPT"));
        assert!(!Agent::Codex.signed_in(false, "Not logged in"));
        assert_eq!(Agent::parse("codex"), Some(Agent::Codex));
        assert_eq!(Agent::parse("cursor"), None);
    }

    #[test]
    fn reads_the_agents_report_or_its_error() {
        assert_eq!(
            report(r#"{"result":" Filed: 3 rules ","is_error":false}"#, ""),
            Ok("Filed: 3 rules".to_owned())
        );
        assert_eq!(
            report(r#"{"result":"Not logged in","is_error":true}"#, ""),
            Err("Not logged in".to_owned())
        );
        assert_eq!(
            report("", ""),
            Err("Claude Code did not finish its report".to_owned())
        );
        assert_eq!(
            report("", "error: unknown option '---'\n"),
            Err("Claude Code did not finish its report: error: unknown option '---'".to_owned())
        );
    }
}
