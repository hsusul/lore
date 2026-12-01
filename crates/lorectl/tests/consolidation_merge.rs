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
        let rule = "Require a signed-off lint result.";
        let (_, a) = seed(
            &vault,
            ATLAS,
            "session-a",
            "Signed lint",
            rule,
            "Always require signed lint.",
        );
        let (path, b) = seed(
            &vault,
            second_repo,
            if same_source {
                "session-a"
            } else {
                "session-b"
            },
            "Signed lint results",
            rule,
            if same_source {
                "Always require signed lint."
            } else {
                "Require signed lint before release."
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
            assert!(active[0].1.body.contains("Always require signed lint."));
            assert!(active[0]
                .1
                .body
                .contains("Require signed lint before release."));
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
