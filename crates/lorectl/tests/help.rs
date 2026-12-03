//! `lorectl --help` end to end: the banner says what Lore is today.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::process::Command;

#[test]
fn help_banner_describes_memory_and_skills() {
    let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .arg("--help")
        .env_remove("LORE_ARCHIVE_DIR")
        .output()
        .expect("spawn lorectl");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let banner: Vec<&str> = stdout.lines().take(5).collect();
    assert_eq!(
        banner,
        [
            format!("lorectl {}", lore_core::version()).as_str(),
            "",
            "Lore learns from your Claude Code and Codex sessions and keeps notes in a local vault.",
            "It gives coding agents long-term memory and checks the skills they load.",
            "",
        ]
    );
    assert!(!stdout.contains("ledger of coding-agent work"));
}

fn help_text(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .args(args)
        .env_remove("LORE_ARCHIVE_DIR")
        .output()
        .expect("spawn lorectl");
    assert_eq!(output.status.code(), Some(0), "{args:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn the_archive_status_command_and_help_topic_are_retired() {
    let help = help_text(&["--help"]);
    assert!(!help
        .lines()
        .any(|line| line.split_whitespace().next() == Some("status")));

    for args in [&["status"][..], &["help", "status"], &["status", "--help"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args(args)
            .output()
            .expect("spawn lorectl");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("unknown command `status`"), "{stderr}");
    }
}

#[test]
fn archive_maintenance_is_absent_from_help_and_dispatch() {
    let help = help_text(&["--help"]);
    assert!(!help
        .lines()
        .any(|line| line.split_whitespace().next() == Some("archive")));
    assert!(help.contains("--archive <DIR>"));

    let fixture = tempfile::tempdir().unwrap();
    let archive = fixture.path().join("archive");
    for args in [
        &["archive", "backup"][..],
        &["archive", "--help"],
        &["help", "archive"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args(args)
            .env("LORE_ARCHIVE_DIR", &archive)
            .output()
            .expect("spawn lorectl");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("unknown command `archive`"));
        assert!(!archive.exists());
    }
}

#[test]
fn standalone_ingest_is_absent_from_help_and_dispatch() {
    let help = help_text(&["--help"]);
    assert!(!help
        .lines()
        .any(|line| line.split_whitespace().next() == Some("ingest")));
    assert!(help.contains("--file <PATH>     With `doctor`"));
    assert!(help.contains("--catch-up        With `learn`"));

    let fixture = tempfile::tempdir().unwrap();
    let archive = fixture.path().join("archive");
    for args in [
        &["ingest", "--file", "transcript.jsonl"][..],
        &["ingest", "--catch-up"],
        &["ingest", "--help"],
        &["help", "ingest"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args(args)
            .env("LORE_ARCHIVE_DIR", &archive)
            .output()
            .expect("spawn lorectl");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("unknown command `ingest`"));
        assert!(!archive.exists());
    }
}

#[test]
fn archive_query_commands_and_patch_option_are_retired() {
    let help = help_text(&["--help"]);
    let (commands, _) = help.split_once("Memory (").expect("memory help section");
    assert!(!commands
        .lines()
        .any(|line| matches!(line.split_whitespace().next(), Some("search" | "inspect"))));
    assert!(!help.contains("--patch"));
    assert!(help.contains("search <QUERY>    Rank notes by BM25"));

    for (args, expected) in [
        (&["search", "query"][..], "unknown command `search`"),
        (&["help", "search"], "unknown command `search`"),
        (&["search", "--help"], "unknown command `search`"),
        (&["inspect", "session"], "unknown command `inspect`"),
        (&["help", "inspect"], "unknown command `inspect`"),
        (&["inspect", "--help"], "unknown command `inspect`"),
        (&["--patch", "log"], "invalid option '--patch'"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args(args)
            .output()
            .expect("spawn lorectl");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn scan_and_v1_migration_are_absent_from_help_and_dispatch() {
    let help = help_text(&["--help"]);
    assert!(!help
        .lines()
        .any(|line| matches!(line.split_whitespace().next(), Some("scan" | "migrate-v1"))));
    assert!(!help.contains("--no-compact"));

    let fixture = tempfile::tempdir().unwrap();
    let archive = fixture.path().join("archive");
    for name in ["scan", "migrate-v1"] {
        for args in [&[name][..], &["help", name], &[name, "--help"]] {
            let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
                .args(args)
                .env("LORE_ARCHIVE_DIR", &archive)
                .output()
                .expect("spawn lorectl");
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains(&format!("unknown command `{name}`")));
        }
    }
    assert!(!archive.exists());
}

/// The usage line of the full `--help`, which no topic page may repeat.
const FULL_HELP_USAGE: &str = "    lorectl [OPTIONS] <COMMAND>";

fn assert_topic_page(topic: &str, first_line: &str, names: &[&str]) {
    let page = help_text(&["help", topic]);
    assert_eq!(page, help_text(&[topic, "--help"]), "`{topic} --help`");
    assert_eq!(page, help_text(&[topic, "-h"]), "`{topic} -h`");
    assert_eq!(page.lines().next(), Some(first_line), "`help {topic}`");
    assert!(
        !page.contains(FULL_HELP_USAGE),
        "`help {topic}` printed the full help:\n{page}"
    );
    for name in names {
        assert!(
            page.contains(name),
            "`help {topic}` omits `{name}`:\n{page}"
        );
    }
}

#[test]
fn help_init_describes_vault_setup() {
    assert_topic_page(
        "init",
        "Usage: lorectl init [--vault DIR]",
        &["Markdown vault", "lorectl install", "lorectl log"],
    );
    let global_help = help_text(&["--help"]);
    assert!(!global_help.contains("--scan-seconds"));
    assert!(!global_help.contains("lessons to show"));
}

#[test]
fn help_log_describes_filing_order_and_storage() {
    assert_topic_page(
        "log",
        "Learn log (lorectl log [--vault <DIR>] [--json]):",
        &["filing order", ".lore/log.jsonl", "LORE_VAULT_DIR"],
    );
}

#[test]
fn help_skills_prints_the_skills_page() {
    assert_topic_page(
        "skills",
        "Skills (lorectl skills <SUBCOMMAND> [--json]):",
        &[
            "    ls ",
            "    doctor ",
            "--json",
            "duplicate",
            "drift",
            "unknown-source",
            "broken-ref",
            "name-mismatch",
            "bad-frontmatter",
            "codex-budget",
            "HOME",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
        ],
    );
}

#[test]
fn help_mcp_prints_the_mcp_page() {
    assert_topic_page(
        "mcp",
        "MCP server (lorectl mcp):",
        &[
            "    recall ",
            "    read_note ",
            "    remember ",
            "    forget ",
            "LORE_VAULT_DIR",
        ],
    );
    let help = help_text(&["help", "mcp"]);
    assert!(!help.contains("search_sessions"));
    assert!(!help.contains("read_session"));
    assert!(!help.contains("LORE_ARCHIVE_DIR"));
    assert!(!help.contains("mine_candidates"));
    assert!(!help.contains("propose_memory"));
}

#[test]
fn help_hook_prints_the_hook_page() {
    assert_topic_page(
        "hook",
        "Hooks (lorectl hook <EVENT>):",
        &[
            "    session-start ",
            "    prompt ",
            "    pre-edit ",
            "    pre-tool ",
            "    session-end ",
        ],
    );
}

#[test]
fn help_hook_describes_the_memory_block_the_session_and_the_hook_json() {
    assert_eq!(
        help_text(&["help", "hook"]),
        "\
Hooks (lorectl hook <EVENT>):
    session-start     Up to 10 accepted memory notes with freshness labels
                      and how many more recall lists. In a repository,
                      its notes and global notes share the 10, with at
                      least 4 for global notes when there are that many.
                      Of two notes with near-identical titles, only one
                      is shown. Also reports recent learning and starts
                      native transcript catch-up in the background.
    prompt            When a person sends `prompt`, up to 3 accepted notes
                      that share at least two of its content words (or its
                      only one), each with its freshness label, as
                      UserPromptSubmit `additionalContext` JSON. Skips notes
                      the session was already shown. Prints nothing for a
                      prompt like `yes` or when no note matches.
    pre-edit          Before a tool edits `tool_input.file_path`, or the
                      files a Codex `apply_patch` names, up to 5 accepted
                      notes anchored to them, each with its freshness
                      label, as PreToolUse `additionalContext` JSON. It
                      never allows or blocks the edit. Prints nothing when
                      no note is anchored there.
    pre-tool          Before a shell command or file write, checks the
                      `enforce` rules of the active notes in scope. The
                      first rule the call matches prints a PreToolUse
                      `deny` naming the note. Otherwise prints what
                      pre-edit would. An unreadable vault or a rule that
                      does not parse blocks nothing.
    session-end       Starts a detached learner for the hook JSON's absolute
                      `transcript_path`. It reads the transcript in place
                      and can add, update, or retire repository notes.
                      Session start also wakes the learner to catch up on
                      missed native sessions.
    Notes are for `cwd` in the hook JSON on stdin, else the current
    directory. LORE_VAULT_DIR names the vault; otherwise ~/Lore.
    Agents run these hooks. Scans and learning run in the background.
    Recall records which notes each `session_id` was shown under
    .lore/shown/ and can rebuild the vault index. Every failure, and any other
    EVENT, exits 0 in silence, so a session never stalls on Lore.
"
    );
}

#[test]
fn help_mem_is_still_the_memory_section_of_the_full_help() {
    let page = help_text(&["help", "mem"]);
    assert_eq!(page, help_text(&["mem", "--help"]));
    assert_eq!(
        page.lines().next(),
        Some("Memory (lorectl mem <SUBCOMMAND> [--vault <DIR>]):")
    );
    assert!(!page.contains(FULL_HELP_USAGE));
    // The same text the full help embeds, byte for byte.
    assert!(help_text(&["--help"]).contains(&page));
}

#[test]
fn retired_memory_policy_commands_are_absent_from_help_and_dispatch() {
    let page = help_text(&["mem", "--help"]);
    let commands: Vec<_> = page
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    for retained in ["enforce-check", "recall"] {
        assert!(commands.contains(&retained));
    }
    let fixture = tempfile::tempdir().unwrap();
    let vault = fixture.path().join("vault");
    let archive = fixture.path().join("archive");
    for retired in [
        "auto",
        "eval",
        "log",
        "undo",
        "policy-store",
        "allow-refiling",
        "retire",
    ] {
        assert!(!commands.contains(&retired));
        for args in [&["mem", retired][..], &["mem", retired, "--help"]] {
            let output = Command::new(env!("CARGO_BIN_EXE_lorectl"))
                .args(args)
                .env("LORE_VAULT_DIR", &vault)
                .env("LORE_ARCHIVE_DIR", &archive)
                .output()
                .expect("spawn lorectl");
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains(&format!("unknown mem subcommand `{retired}`")));
        }
    }
    assert!(!vault.exists());
    assert!(!archive.exists());
}

#[test]
fn the_cli_reports_its_workspace_version() {
    let version = env!("CARGO_PKG_VERSION");
    assert!(!version.is_empty() && version != "0.0.0", "{version}");
    assert_eq!(help_text(&["--version"]), format!("lorectl {version}\n"));
}

fn assert_readme_commands_listed(section: &str, binaries: &[&str]) {
    let commands: Vec<_> = section
        .lines()
        .flat_map(|line| std::iter::once(line).chain(line.split('`').skip(1).step_by(2)))
        .map(str::trim)
        .filter_map(|example| {
            let (binary, command) = example.split_once(char::is_whitespace)?;
            if !matches!(binary, "lore" | "lorectl") {
                return None;
            }
            assert!(
                binaries.contains(&binary),
                "first-run instructions do not install `{binary}` for `{example}`"
            );
            Some(command)
        })
        .collect();
    assert!(!commands.is_empty(), "no Lore commands in:\n{section}");

    let help = help_text(&["--help"]);
    let command_list = help
        .split_once("\nCommands:\n")
        .expect("top-level help has a Commands section")
        .1
        .split("\n\n")
        .next()
        .unwrap();
    let lists_command = |page: &str, name: &str| {
        page.lines()
            .any(|line| line.split_whitespace().next() == Some(name))
    };
    for command in commands {
        let mut words = command.split_whitespace().take_while(|word| *word != "#");
        let name = words
            .next()
            .expect("documented Lore invocation has arguments");
        let topic_help = if name.starts_with('-') {
            None
        } else {
            assert!(
                lists_command(command_list, name),
                "unknown command: `{command}`"
            );
            let page = help_text(&["help", name]);
            if name == "mem" {
                let subcommand = words
                    .next()
                    .expect("documented mem invocation has a subcommand");
                assert!(
                    lists_command(&page, subcommand),
                    "unknown mem subcommand: `{command}`"
                );
            }
            Some(page)
        };
        let page = topic_help.as_deref().unwrap_or(&help);
        for flag in command
            .split_whitespace()
            .take_while(|word| *word != "#")
            .filter(|word| word.starts_with('-') && *word != "-")
        {
            let flag = flag.split('=').next().unwrap();
            assert!(
                page.split(|c: char| c != '-' && !c.is_ascii_alphanumeric())
                    .any(|word| word == flag),
                "`{command}`: no `{flag}` in help"
            );
        }
    }
}

fn assert_readme_step_order(mut section: &str, steps: &[&str]) {
    for step in steps {
        let remaining = section.split_once(step);
        assert!(
            remaining.is_some(),
            "missing or out-of-order first-run step: `{step}`"
        );
        section = remaining.unwrap().1;
    }
}

#[test]
fn the_readme_first_run_uses_only_commands_the_cli_lists() {
    let readme =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md")).unwrap();
    let (_, start) = readme
        .split_once("\n## Get started\n")
        .expect("README has a Get started section");
    let start = start.split("\n## ").next().unwrap();
    let (_, install) = start
        .split_once("\n### Install the released CLI\n")
        .expect("Get started documents installing the released CLI");
    let (released, source) = install
        .split_once("\n### Use the current session learner\n")
        .expect("Get started documents building the current session learner");
    let source = source.split("\n### ").next().unwrap();

    assert_readme_commands_listed(released, &["lorectl"]);
    assert_readme_commands_listed(source, &["lore", "lorectl"]);
    assert_readme_step_order(
        released,
        &[
            "releases/download/",
            "install -m 755",
            "PATH",
            "`lorectl --help`",
        ],
    );
    assert_readme_step_order(
        source,
        &[
            "cargo build --release --locked -p lorectl",
            "sh scripts/install-cli.sh",
            "export PATH=",
            "`lorectl init`",
            "`lore install`",
            "`/hooks`",
            "`lore doctor`",
        ],
    );
}
