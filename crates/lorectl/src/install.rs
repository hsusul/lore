//! Install the same hooks and MCP definitions that `connect` inspects.
use std::fs::{self, File, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use lore_memory::vault::{resolve_dir, Vault};
use serde_json::{json, Value};
use tempfile::{Builder, NamedTempFile};

use crate::exit::{self, CliError};

#[path = "install/cursor.rs"]
mod cursor;
#[path = "install/gemini.rs"]
mod gemini;
#[path = "install/opencode.rs"]
mod opencode;

type Host = (&'static str, fn(&str) -> Result<bool, String>);

pub(crate) fn run() -> Result<u8, CliError> {
    let exe = std::env::current_exe().map_err(|e| CliError::Usage(e.to_string()))?;
    let exe = exe
        .to_str()
        .ok_or_else(|| CliError::Usage("Lore's executable path must be UTF-8".into()))?;
    let vault = resolve_dir(None).map_err(|e| CliError::Usage(e.to_string()))?;
    check_vault(&vault).map_err(CliError::Usage)?;
    let hosts: &[Host] = &[
        ("Claude Code", claude),
        ("Codex", codex),
        ("Cursor", cursor::install),
        ("Gemini CLI", gemini::install),
        ("OpenCode", opencode::install),
    ];
    let mut failures = Vec::new();
    let mut found = false;
    for (name, install) in hosts {
        match install(exe) {
            Ok(true) => {
                found = true;
                println!("{name} configuration checked.");
            }
            Ok(false) => {}
            Err(reason) => failures.push(format!("{name}: {reason}")),
        }
    }
    if found {
        let vault = if check_vault(&vault).map_err(CliError::Usage)? {
            Vault::open(&vault).map_err(|e| CliError::Usage(e.to_string()))?
        } else {
            let (created, _) = Vault::init(&vault).map_err(|e| CliError::Usage(e.to_string()))?;
            println!("Initialized vault at {}", vault.display());
            created
        };
        crate::learn::catch_up::initialize(&vault).map_err(CliError::Learner)?;
    }
    if !failures.is_empty() {
        return Err(CliError::Usage(failures.join("\n")));
    }
    if !found {
        println!("No supported agent was detected. Install an agent and run lore install again.");
    }
    Ok(exit::OK)
}

/// True for initialized vaults, false for a missing or empty destination.
fn check_vault(root: &Path) -> Result<bool, String> {
    if Vault::open(root).is_ok()
        && (root.join(".lore").is_dir()
            || fs::read_to_string(root.join(".gitignore"))
                .is_ok_and(|s| s.lines().any(|line| line.trim() == ".lore/")))
    {
        return Ok(true);
    }
    match fs::read_dir(root) {
        Ok(mut contents) => {
            if contents.next().is_some() {
                return Err(format!(
                    "{} is already in use. Choose an empty LORE_VAULT_DIR.",
                    root.display()
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", root.display())),
    }
    Ok(false)
}

fn profile(variable: &str, default: &str, command: &str) -> Result<Option<PathBuf>, String> {
    let dir = super::env_dir(variable)
        .or_else(|| super::env_dir("HOME").map(|p| p.join(default)))
        .filter(|p| p.is_absolute())
        .ok_or_else(|| format!("Set HOME or {variable} to an absolute path"))?;
    detected_profile(dir, command)
}

fn detected_profile(dir: PathBuf, command: &str) -> Result<Option<PathBuf>, String> {
    if dir.is_dir() {
        return Ok(Some(dir));
    }
    let on_path = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|p| {
            p.join(command)
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    });
    if !on_path {
        return Ok(None);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(Some(dir))
}

fn codex(exe: &str) -> Result<bool, String> {
    let Some(dir) = profile("CODEX_HOME", ".codex", "codex")? else {
        return Ok(false);
    };
    update_config(&dir.join("config.toml"), |source| {
        super::apply::merge(&dir, exe, source.unwrap_or("")).map(|v| v.map(|(text, _)| text))
    })?;
    println!("For new or changed Codex hooks, open /hooks in Codex to review and approve the Lore commands.");
    Ok(true)
}

fn claude(exe: &str) -> Result<bool, String> {
    let Some(dir) = profile("CLAUDE_CONFIG_DIR", ".claude", "claude")? else {
        return Ok(false);
    };
    let settings = dir.join("settings.json");
    let mcp = if super::env_dir("CLAUDE_CONFIG_DIR").is_some() {
        dir.join(".claude.json")
    } else {
        dir.with_file_name(".claude.json")
    };
    let plugins = super::claude_plugins(&dir);
    let mut plugin_hooks = Vec::new();
    let mut plugin_mcp = false;
    for plugin in plugins {
        if let Some((text, _)) = snapshot(&plugin.mcp)? {
            plugin_mcp |= super::plugin_mcp(&object(Some(&text))?).is_some();
        }
        if let Some((text, _)) = snapshot(&plugin.hooks)? {
            plugin_hooks.push(object(Some(&text))?);
        }
    }
    let hooks = |source: Option<&str>| {
        let mut root = object(source)?;
        if root["disableAllHooks"] == true
            || root["enabledPlugins"].as_object().is_some_and(|p| {
                p.iter()
                    .any(|(key, on)| key.starts_with("lore@") && on.as_bool() == Some(false))
            })
        {
            return Err("Lore or hooks were explicitly disabled in Claude Code settings".into());
        }
        let mut changed = false;
        for (i, (event, sub)) in super::HOOKS.into_iter().enumerate() {
            let (_, template) = super::CLAUDE_HOOKS[i]
                .split_once('\n')
                .ok_or("Invalid Claude hook definition")?;
            let command = super::hook_command(exe, sub, "claude");
            let snippet: Value =
                serde_json::from_str(&template.replace("{hook}", &super::json(&command)))
                    .map_err(|e| e.to_string())?;
            let desired = snippet["hooks"][event]
                .as_array()
                .ok_or("Invalid Claude hook groups")?;
            for group in desired {
                if event == "SessionStart" {
                    let legacy = json!({"hooks": [{"type": "command",
                        "command": format!("{} hook session-start", super::sh(exe))}]});
                    if let Some(groups) = root
                        .pointer_mut("/hooks/SessionStart")
                        .and_then(Value::as_array_mut)
                    {
                        for entry in groups.iter_mut().filter(|entry| **entry == legacy) {
                            *entry = group.clone();
                            changed = true;
                        }
                    }
                }
                let remember = group["matcher"].as_str().filter(|m| m.starts_with("mcp__"));
                let installed =
                    |config: &Value| claude_group_installed(config, event, sub, remember);
                if plugin_hooks.iter().any(installed) {
                    // A plugin upgrade can take over a fallback installed for its older version.
                    if let Some(groups) = remember
                        .and_then(|_| root.pointer_mut("/hooks/PreToolUse"))
                        .and_then(Value::as_array_mut)
                    {
                        let count = groups.len();
                        groups.retain(|g| g != group);
                        changed |= groups.len() != count;
                    }
                    continue;
                }
                if installed(&root) {
                    continue;
                }
                if remember.is_none()
                    && event == "PreToolUse"
                    && super::hook_entry(&root, event, super::OLD_TOOL_HOOK).is_some()
                {
                    return Err(
                        "Update the existing Lore pre-edit hook before installing pre-tool".into(),
                    );
                }
                table(&mut root, "hooks")?
                    .entry(event)
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or_else(|| format!("Invalid hooks.{event} list"))?
                    .push(group.clone());
                changed = true;
            }
        }
        render(&root, changed)
    };
    let server = |source: Option<&str>| {
        let mut root = object(source)?;
        if plugin_mcp || super::mcp_entry(root.get("mcpServers"), "mcpServers").is_some() {
            return Ok(None);
        }
        let servers = table(&mut root, "mcpServers")?;
        if servers.contains_key("lore") {
            return Err("mcpServers.lore already points to another server".into());
        }
        servers.insert(
            "lore".into(),
            json!({"type":"stdio","command":exe,"args":["mcp"]}),
        );
        render(&root, true)
    };
    // Check both documents before starting. Each write then re-reads under its directory lock.
    hooks(snapshot(&settings)?.as_ref().map(|(s, _)| s.as_str()))?;
    server(snapshot(&mcp)?.as_ref().map(|(s, _)| s.as_str()))?;
    update_config(&settings, hooks)?;
    update_config(&mcp, server)?;
    Ok(true)
}

// Keep a custom tool selection intact when adding the two remember registrations.
fn claude_group_installed(config: &Value, event: &str, sub: &str, remember: Option<&str>) -> bool {
    config["hooks"][event].as_array().is_some_and(|groups| {
        groups.iter().any(|group| {
            let matcher = group["matcher"].as_str().unwrap_or("");
            let covers = match remember {
                Some(tool) => {
                    matches!(matcher, "" | "*" | ".*")
                        || matcher.split(['|', ',']).any(|name| name.trim() == tool)
                }
                None => event != "PreToolUse" || !matcher.starts_with("mcp__"),
            };
            covers && super::group_runs_hook(group, sub)
        })
    })
}

fn table<'a>(
    root: &'a mut Value,
    name: &str,
) -> Result<&'a mut serde_json::Map<String, Value>, String> {
    root.as_object_mut()
        .ok_or("Expected configuration object")?
        .entry(name)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("Expected an object at {name}"))
}
fn object(text: Option<&str>) -> Result<Value, String> {
    let value: Value = serde_json::from_str(text.unwrap_or("{}")).map_err(|e| e.to_string())?;
    if !value.is_object() {
        return Err("Expected a JSON configuration object".into());
    }
    Ok(value)
}
fn render(root: &Value, changed: bool) -> Result<Option<String>, String> {
    if changed {
        Ok(Some(format!(
            "{}\n",
            serde_json::to_string_pretty(root).map_err(|e| e.to_string())?
        )))
    } else {
        Ok(None)
    }
}

fn snapshot(path: &Path) -> Result<Option<(String, Permissions)>, String> {
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !m.is_file() || m.nlink() != 1 {
        return Err(format!(
            "{} must be a regular, unlinked configuration file",
            path.display()
        ));
    }
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some((text, m.permissions())))
}

fn update_config(
    path: &Path,
    edit: impl FnOnce(Option<&str>) -> Result<Option<String>, String>,
) -> Result<(), String> {
    let dir = path.parent().ok_or("Missing configuration directory")?;
    let lock = File::open(dir).map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let original = snapshot(path)?;
    let Some(updated) = edit(original.as_ref().map(|(text, _)| text.as_str()))
        .map_err(|e| format!("{}: {e}", path.display()))?
    else {
        return Ok(());
    };
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut staged = NamedTempFile::new_in(dir).map_err(io)?;
    staged.write_all(updated.as_bytes()).map_err(io)?;
    if let Some((text, mode)) = &original {
        if mode.readonly() {
            return Err(format!("{} is read-only", path.display()));
        }
        staged.as_file().set_permissions(mode.clone()).map_err(io)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Invalid configuration filename")?;
        let mut backup = Builder::new()
            .prefix(&format!("{name}.lore-"))
            .suffix(".bak")
            .tempfile_in(dir)
            .map_err(io)?;
        backup
            .write_all(text.as_bytes())
            .and_then(|()| backup.as_file().sync_all())
            .map_err(io)?;
        let (_, saved) = backup.keep().map_err(|e| io(e.error))?;
        lock.sync_all().map_err(io)?;
        println!("Backup: {}", saved.display());
    }
    staged.as_file().sync_all().map_err(io)?;
    if snapshot(path)? != original {
        return Err(format!(
            "{} changed during installation; retry",
            path.display()
        ));
    }
    if original.is_some() {
        staged.persist(path)
    } else {
        staged.persist_noclobber(path)
    }
    .map_err(|e| io(e.error))?;
    lock.sync_all().map_err(io)?;
    println!("Updated {}", path.display());
    Ok(())
}
