#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use lore_memory::note::{Scope, Status};
use lore_memory::vault::Vault;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const ATLAS: &str = "1111111111111111";
const BIRCH: &str = "2222222222222222";

fn seed(
    vault: &Vault,
    repo: &str,
    session: &str,
    title: &str,
    rule: &str,
    quote: &str,
) -> (String, Value) {
    let scope = format!("repo:{repo}");
    let source = format!("codex:{session}");
    let date = "2026-01-02T12:00:00Z";
    let text=format!("---\ntype: convention\ntitle: {title}\nscope: {scope}\nsources:\n  - {source}\n---\n{rule}\n\n## Learner receipts\n\n{date} · {source} · {scope}\n\n{quote}\n");
    let (note, _) = vault.add(&text).unwrap();
    let (path, _) = vault
        .notes()
        .unwrap()
        .into_iter()
        .find(|(_, n)| n.id == note.id)
        .unwrap();
    let raw = vault.read(&path).unwrap();
    let key = format!(
        "{:x}",
        Sha256::digest(
            json!([scope, "codex", session, date, quote, "add", null])
                .to_string()
                .as_bytes()
        )
    );
    let row = json!({"op":"add","id":note.id.as_str(),"scope":scope,"repo":repo,"key":key,"session":session,"agent":"codex","date":date,"receipt":quote,"after_hash":format!("{:x}",Sha256::digest(raw.as_bytes()))});
    (path, row)
}

fn catch_up(root: &Path, vault: &Vault, cap: usize) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .env_clear()
        .current_dir(root)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()),
        )
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("LORE_VAULT_DIR", vault.root())
        .env("LORE_CONSOLIDATE_DAILY_LIMIT", cap.to_string())
        .args(["learn", "--catch-up"])
        .output()
        .unwrap()
}

#[test]
fn catch_up_requires_budget_and_agreement_and_keeps_independent_receipts() {
    for (second_repo, same_source, hand_edit, agrees, expected) in [
        (ATLAS, false, false, true, Some("merge")),
        (BIRCH, false, false, true, Some("promote")),
        (BIRCH, true, false, true, None),
        (BIRCH, false, true, true, None),
        (ATLAS, false, false, false, None),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (vault, _) = Vault::init(&root.join("vault")).unwrap();
        let same_repo_merge = expected == Some("merge");
        let (first_title, first_rule, first_quote, second_title, second_rule, second_quote) =
            if same_repo_merge {
                (
                    "Run unit tests before commit",
                    "Run unit tests before committing.",
                    "Run unit tests before every commit.",
                    "Test before committing",
                    "Before a commit, run the unit tests.",
                    "Before committing, run all unit tests.",
                )
            } else {
                (
                    "Signed lint",
                    "Require a signed-off lint result.",
                    "Always require signed lint.",
                    "Signed lint results",
                    "Require a signed-off lint result.",
                    "Require signed lint before release.",
                )
            };
        let (_, a) = seed(
            &vault,
            ATLAS,
            "session-a",
            first_title,
            first_rule,
            first_quote,
        );
        let (path, b) = seed(
            &vault,
            second_repo,
            if same_source {
                "session-a"
            } else {
                "session-b"
            },
            second_title,
            second_rule,
            if same_source {
                first_quote
            } else {
                second_quote
            },
        );
        if hand_edit {
            let raw = vault.read(&path).unwrap();
            fs::write(
                vault.root().join(&path),
                format!("{raw}\nOwner annotation\n"),
            )
            .unwrap();
        }
        fs::write(vault.lore_dir().join("log.jsonl"), format!("{a}\n{b}\n")).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        let provider = root.join("bin/claude");
        fs::write(&provider,format!("#!/bin/sh\nset -eu\ncat >/dev/null\ngrep -q '\"calls\":1' \"$LORE_VAULT_DIR/.lore/consolidation.json\"\necho called >> \"$HOME/calls\"\necho '{{\"result\":\"[{agrees}]\"}}'\n")).unwrap();
        fs::set_permissions(provider, fs::Permissions::from_mode(0o755)).unwrap();
        let cap_zero = catch_up(root, &vault, 0);
        assert!(!root.join("calls").exists());
        assert_eq!(
            cap_zero.status.success(),
            same_source || hand_edit,
            "{}",
            String::from_utf8_lossy(&cap_zero.stderr)
        );
        let out = catch_up(root, &vault, 1);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let notes = vault.notes().unwrap();
        let active: Vec<_> = notes
            .iter()
            .filter(|(_, n)| n.status == Status::Active)
            .collect();
        let log = fs::read_to_string(vault.lore_dir().join("log.jsonl")).unwrap();
        if let Some(op) = expected {
            assert_eq!(active.len(), 1);
            assert_eq!(active[0].1.scope == Scope::Global, op == "promote");
            assert_eq!(active[0].1.sources.len(), 2);
            assert!(active[0].1.body.contains(first_quote));
            assert!(active[0].1.body.contains(second_quote));
            assert_eq!(log.lines().count(), 4);
        } else {
            assert_eq!(active.len(), 2);
            assert_eq!(log.lines().count(), 2);
            if hand_edit {
                assert!(vault.read(&path).unwrap().ends_with("Owner annotation\n"));
            }
        }
        if expected.is_some() || !agrees {
            fs::remove_file(vault.lore_dir().join("consolidation.json")).unwrap();
            assert!(catch_up(root, &vault, 1).status.success());
            assert_eq!(
                log,
                fs::read_to_string(vault.lore_dir().join("log.jsonl")).unwrap()
            );
            assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "called\n");
        }
    }
}

#[test]
fn conflicting_undo_and_changes_during_judgment_preserve_sources() {
    for scenario in [
        "suppressed",
        "invalid-key",
        "invalid-update",
        "orphan-receipt",
        "duplicate-id",
        "log-changed",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (vault, _) = Vault::init(&root.join("vault")).unwrap();
        let (path, mut a) = seed(
            &vault,
            ATLAS,
            "first",
            "Signed lint",
            "Require signed lint.",
            "Always require signed lint.",
        );
        let (_, b) = seed(
            &vault,
            BIRCH,
            "second",
            "Signed lint",
            "Require signed lint.",
            "Ensure the lint check is signed.",
        );
        let mut history = String::new();
        if scenario == "suppressed" {
            history.push_str(&format!("{a}\n{}\n",json!({"op":"undo","id":a["id"],"undo_of":a["key"],"outcome":"conflict","repo":ATLAS,"agent":"codex","session":"first","receipt":a["receipt"],"source_date":a["date"]})));
            a["op"] = json!("update");
            a["key"] = json!(format!(
                "{:x}",
                Sha256::digest(
                    json!([
                        a["scope"],
                        "codex",
                        "first",
                        a["date"],
                        a["receipt"],
                        "update",
                        a["id"]
                    ])
                    .to_string()
                    .as_bytes()
                )
            ));
        } else if scenario == "invalid-update" || scenario == "orphan-receipt" {
            history.push_str(&format!("{a}\n"));
            let text = format!(
                "{}\n{} · codex:first · repo:{ATLAS}\n\nUnverified new instruction.\n",
                vault.read(&path).unwrap().trim_end(),
                a["date"].as_str().unwrap()
            );
            fs::write(vault.root().join(&path), &text).unwrap();
            a["op"] = json!("update");
            a["key"] = if scenario == "invalid-update" {
                json!("unbound")
            } else {
                json!(format!(
                    "{:x}",
                    Sha256::digest(
                        json!([
                            a["scope"],
                            "codex",
                            "first",
                            a["date"],
                            a["receipt"],
                            "update",
                            a["id"]
                        ])
                        .to_string()
                        .as_bytes()
                    )
                ))
            };
            a["after_hash"] = json!(format!("{:x}", Sha256::digest(text.as_bytes())));
        } else if scenario == "invalid-key" {
            a["key"] = json!("unbound");
        }
        history.push_str(&format!("{a}\n{b}\n"));
        fs::write(vault.lore_dir().join("log.jsonl"), history).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        let provider = root.join("bin/claude");
        let change = match scenario {
            "duplicate-id" => {
                format!("cp \"$LORE_VAULT_DIR/{path}\" \"$LORE_VAULT_DIR/duplicate.md\"")
            }
            "log-changed" => "echo '{}' >> \"$LORE_VAULT_DIR/.lore/log.jsonl\"".into(),
            _ => "exit 3".into(),
        };
        fs::write(&provider,format!("#!/bin/sh\nset -eu\ncat >/dev/null\ntouch \"$HOME/called\"\n{change}\necho '{{\"result\":\"[true]\"}}'\n")).unwrap();
        fs::set_permissions(provider, fs::Permissions::from_mode(0o755)).unwrap();
        let result = catch_up(root, &vault, 1);
        assert_eq!(
            result.status.success(),
            scenario != "log-changed",
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            root.join("called").exists(),
            matches!(scenario, "duplicate-id" | "log-changed")
        );
        assert!(vault
            .notes()
            .unwrap()
            .iter()
            .all(|(_, n)| n.status == Status::Active && n.scope != Scope::Global));
    }
}

fn native_receipt(row: &mut Value) {
    fn digest(data: &str) -> String {
        format!("{:x}", Sha256::digest(data.as_bytes()))
    }
    let quote = row["receipt"].as_str().unwrap();
    let turn = format!("turn-{}", row["session"].as_str().unwrap());
    let block_hash = digest(quote);
    let receipt = digest(
        &json!([
            "lore-receipt-v1",
            row["repo"],
            row["agent"],
            row["session"],
            turn,
            ["timestamp", row["date"], 0],
            0,
            block_hash,
            0,
            quote.len()
        ])
        .to_string(),
    );
    row["receipt_source"] = json!({"turn_id":turn,"record_id":null,"timestamp":row["date"],"occurrence":0,"line":1,"block":0,"block_sha256":block_hash,"start_byte":0,"end_byte":quote.len()});
    row["receipt_version"] = json!(1);
    row["receipt_key"] = json!(receipt);
    row["key"] = json!(digest(
        &json!(["lore-operation-v2", receipt, "add", null]).to_string()
    ));
}

#[test]
fn matching_quotes_need_independent_native_receipts_and_complete_agent_bindings() {
    for scenario in ["native", "legacy", "unverified-agent"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (vault, _) = Vault::init(&root.join("vault")).unwrap();
        let rule = "Always require signed lint.";
        let (path, mut a) = seed(&vault, ATLAS, "one", "Signed lint", rule, rule);
        let (_, mut b) = seed(&vault, BIRCH, "two", "Signed lint", rule, rule);
        if scenario != "legacy" {
            native_receipt(&mut a);
            native_receipt(&mut b);
        }
        if scenario == "unverified-agent" {
            let (_, mut note) = vault
                .notes()
                .unwrap()
                .into_iter()
                .find(|(p, _)| p == &path)
                .unwrap();
            note.sources
                .push(lore_memory::note::SourceRef::parse("claude-code:one").unwrap());
            vault.write(&path, &note).unwrap();
            a["after_hash"] = json!(format!(
                "{:x}",
                Sha256::digest(vault.read(&path).unwrap().as_bytes())
            ));
        }
        fs::write(vault.lore_dir().join("log.jsonl"), format!("{a}\n{b}\n")).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        let provider = root.join("bin/claude");
        fs::write(
            &provider,
            "#!/bin/sh\ncat >/dev/null\ntouch \"$HOME/called\"\necho '{\"result\":\"[true]\"}'\n",
        )
        .unwrap();
        fs::set_permissions(provider, fs::Permissions::from_mode(0o755)).unwrap();
        let out = catch_up(root, &vault, 1);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let promoted = scenario == "native";
        assert_eq!(root.join("called").exists(), promoted);
        assert_eq!(
            vault
                .notes()
                .unwrap()
                .iter()
                .any(|(_, n)| n.scope == Scope::Global),
            promoted
        );
    }
}
