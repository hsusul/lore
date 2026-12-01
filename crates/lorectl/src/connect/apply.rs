//! Install missing Codex entries with the same hook definitions as the report.

use std::fs::{self, File, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rustix::fs::{flock, FlockOperation};
use serde_json::Value;
use tempfile::{Builder, NamedTempFile};
use toml_edit::{DocumentMut, Item, Table, TableLike};

use super::{
    codex_mcp, codex_plugins, env_dir, hook_command, hook_entry, json, plugin_mcp, sh, CODEX_HOOKS,
    CODEX_MCP, HOOKS, OLD_TOOL_HOOK,
};

type Result<T> = std::result::Result<T, String>;

pub(super) fn run(exe: &str, invocation: &crate::cli::Invocation) -> Result<()> {
    for _ in 0..3 {
        if attempt(exe, invocation)? {
            return Ok(());
        }
    }
    Err("Codex config keeps changing. Retry connect --apply.".into())
}

// False means an external editor wrote during staging. Reread under the lock.
fn attempt(exe: &str, invocation: &crate::cli::Invocation) -> Result<bool> {
    let dir = env_dir("CODEX_HOME")
        .or_else(|| env_dir("HOME").map(|home| home.join(".codex")))
        .ok_or("Unable to resolve the Codex config directory")?;
    let config = dir.join("config.toml");
    let path = target(&config)?;
    let parent = path.parent().ok_or("Invalid Codex config path")?;
    let directory =
        File::open(parent).map_err(|_| "Codex config directory is missing or unreadable")?;
    if invocation.apply {
        // Lock a stable inode. Config replacement changes config.toml's inode.
        flock(&directory, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| "Codex configuration is busy; retry connect --apply")?;
    }
    let original = snapshot(&path)?;
    let source = original.as_ref().map_or("", |(source, _)| source);
    let Some((updated, additions)) = merge(&dir, exe, source)? else {
        println!("Codex already has the Lore entries at {}.", path.display());
        return Ok(true);
    };
    println!(
        "Codex config {}\nAdd {}",
        path.display(),
        additions.join(", ")
    );
    if invocation.dry_run {
        return Ok(true);
    }
    let archive = invocation.archive_dir().map_err(|e| e.to_string())?;
    let device = directory
        .metadata()
        .map_err(|_| "Cannot inspect Codex config volume")?
        .dev();
    let backup_dir = match fs::metadata(&archive) {
        Ok(meta) if meta.dev() != device => {
            if invocation.allow_target.as_deref() != Some(path.as_path()) {
                return Err(format!("Preview only: the config is on another volume. To edit this file, pass --allow-target {}", sh(&path.to_string_lossy())));
            }
            archive.as_path()
        }
        Err(_)
            if invocation.archive.is_some()
                || env_dir("LORE_ARCHIVE_DIR").is_some()
                || fs::symlink_metadata(&archive).is_ok_and(|m| m.is_symlink()) =>
        {
            return Err(
                "Preview only: the configured archive volume is unavailable for backup".into(),
            );
        }
        _ => parent,
    };
    let mut staged = NamedTempFile::new_in(parent).map_err(|_| "Cannot stage Codex config")?;
    staged
        .write_all(updated.as_bytes())
        .map_err(|_| "Cannot stage Codex config")?;
    if let Some((_, permissions)) = &original {
        staged
            .as_file()
            .set_permissions(permissions.clone())
            .map_err(|_| "Cannot preserve Codex config permissions")?;
    }
    staged
        .as_file()
        .sync_all()
        .map_err(|_| "Cannot flush staged Codex config")?;
    if target(&config)? != path || snapshot(&path)? != original {
        return Ok(false);
    }
    if let Some((before, _)) = &original {
        let mut backup = Builder::new()
            .prefix("config.toml.lore-")
            .suffix(".bak")
            .tempfile_in(backup_dir)
            .map_err(|_| "Cannot create Codex config backup")?;
        backup
            .write_all(before.as_bytes())
            .and_then(|()| backup.as_file().sync_all())
            .map_err(|_| "Cannot write Codex config backup")?;
        let (_, backup_path) = backup
            .keep()
            .map_err(|_| "Cannot retain Codex config backup")?;
        File::open(backup_dir)
            .and_then(|f| f.sync_all())
            .map_err(|_| "Cannot flush backup directory")?;
        println!("Backup: {}", backup_path.display());
        if target(&config)? != path || snapshot(&path)? != original {
            return Ok(false);
        }
        staged
            .persist(&path)
            .map_err(|_| "Cannot replace Codex config")?;
    } else {
        staged
            .persist_noclobber(&path)
            .map_err(|_| "Cannot install Codex config; check for a concurrent edit")?;
    }
    directory
        .sync_all()
        .map_err(|_| "Cannot flush Codex config directory")?;
    println!("Updated {}", path.display());
    Ok(true)
}

fn target(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(_) => fs::canonicalize(path).map_err(|_| "Cannot resolve Codex config target".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let parent = path
                .parent()
                .and_then(|dir| fs::canonicalize(dir).ok())
                .ok_or("Codex config directory is missing")?;
            Ok(parent.join("config.toml"))
        }
        Err(_) => Err("Cannot inspect Codex config path".into()),
    }
}

fn snapshot(path: &Path) -> Result<Option<(String, Permissions)>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot inspect Codex config.toml".into()),
    };
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.permissions().readonly() {
        return Err("Codex config.toml must be a writable regular file without links".into());
    }
    let text = fs::read_to_string(path).map_err(|_| "Cannot read Codex config.toml")?;
    Ok(Some((text, metadata.permissions())))
}

fn config_object(path: &Path) -> Result<Option<Value>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("Cannot read {}", path.display())),
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
        .map(Some)
        .ok_or_else(|| format!("Invalid JSON configuration at {}", path.display()))
}

pub(super) fn merge(dir: &Path, exe: &str, source: &str) -> Result<Option<(String, Vec<String>)>> {
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| "Invalid Codex config.toml")?;
    let config: Value = toml::from_str(source).map_err(|_| "Invalid Codex config.toml")?;
    let external = config_object(&dir.join("hooks.json"))?.unwrap_or(Value::Null);
    for root in [&config, &external] {
        if root.get("hooks").is_some_and(|hooks| !hooks.is_object()) {
            return Err("Conflicting Codex hooks configuration".into());
        }
    }
    let plugins = codex_plugins(dir);
    let mut provided_mcp = false;
    let mut plugin_hooks = Vec::new();
    for plugin in &plugins {
        config_object(&plugin.manifest)?;
        provided_mcp |= config_object(&plugin.mcp)?
            .as_ref()
            .and_then(plugin_mcp)
            .is_some();
        if let Some(hooks) = config_object(&plugin.hooks)? {
            plugin_hooks.push(hooks);
        }
    }
    if config["features"]["hooks"].as_bool() == Some(false)
        || config["plugins"].as_object().is_some_and(|plugins| {
            plugins
                .iter()
                .any(|(key, p)| key.starts_with("lore@") && p["enabled"].as_bool() == Some(false))
        })
    {
        return Err("Lore or hooks were explicitly disabled in Codex".into());
    }
    let mut additions = Vec::new();
    if !provided_mcp && codex_mcp(&config).is_none() {
        let servers = section(&mut doc, "mcp_servers")?;
        if servers.contains_key("lore") {
            return Err("mcp_servers.lore already points to another server".into());
        }
        let snippet = stanza(CODEX_MCP, exe, "")?;
        servers.insert("lore", snippet["mcp_servers"]["lore"].clone());
        additions.push("mcp_servers.lore".into());
    }
    for (i, (event, sub)) in HOOKS.into_iter().enumerate() {
        for (file, root) in [
            (dir.join("config.toml"), &config),
            (dir.join("hooks.json"), &external),
        ] {
            for (g, group) in root["hooks"][event]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                for (h, hook) in group["hooks"].as_array().into_iter().flatten().enumerate() {
                    let key = format!("{}:{}:{g}:{h}", file.display(), super::CODEX_EVENT_KEYS[i]);
                    if hook["command"]
                        .as_str()
                        .is_some_and(|line| super::runs_lorectl(line, &["hook", sub]))
                        && [
                            group.get("enabled"),
                            hook.get("enabled"),
                            config["hooks"]["state"][key].get("enabled"),
                        ]
                        .into_iter()
                        .flatten()
                        .any(|v| v.as_bool() == Some(false))
                    {
                        return Err(format!("The Lore {event} hook is disabled in Codex"));
                    }
                }
            }
        }
        let mut sources = [&config, &external].into_iter().chain(&plugin_hooks);
        if sources
            .clone()
            .any(|root| hook_entry(root, event, sub).is_some())
        {
            if sub == "session-start" && upgrade_session_start(&mut doc, &config, exe).is_some() {
                additions.push("hooks.SessionStart host identity".into());
            }
            continue;
        }
        if sub == "pre-tool" && sources.any(|root| hook_entry(root, event, OLD_TOOL_HOOK).is_some())
        {
            return Err("An older Lore pre-edit hook needs manual replacement".into());
        }
        for root in [&config, &external] {
            if let Some(groups) = root.get("hooks").and_then(|hooks| hooks.get(event)) {
                let valid = groups
                    .as_array()
                    .is_some_and(|groups| groups.iter().all(|group| group["hooks"].is_array()));
                if !valid {
                    return Err(format!("Conflicting hooks.{event} configuration"));
                }
            }
        }
        let hooks = section(&mut doc, "hooks")?;
        let snippet = stanza(CODEX_HOOKS[i], exe, sub)?;
        let addition = &snippet["hooks"][event];
        if let Some(entry) = hooks.get_mut(event) {
            let group = addition
                .as_array_of_tables()
                .and_then(|groups| groups.get(0))
                .ok_or("Invalid Lore hook definition")?
                .clone();
            if let Some(groups) = entry.as_array_of_tables_mut() {
                groups.push(group);
            } else if let Some(groups) = entry.as_array_mut() {
                groups.push(group.into_inline_table());
            } else {
                return Err(format!("Conflicting hooks.{event} configuration"));
            }
        } else {
            hooks.insert(event, addition.clone());
        }
        additions.push(format!("hooks.{event}"));
    }
    if additions.is_empty() {
        return Ok(None);
    }
    let updated = doc.to_string();
    toml::from_str::<Value>(&updated).map_err(|_| "Cannot safely merge with this Codex config")?;
    Ok(Some((updated, additions)))
}

/// Upgrade the old direct installer's exact command shape. The paired MCP
/// stanza identifies its executable, even after a versioned install moves it.
fn upgrade_session_start(doc: &mut DocumentMut, config: &Value, exe: &str) -> Option<()> {
    let mcp = &config["mcp_servers"]["lore"];
    let previous = mcp["command"].as_str()?;
    let path = Path::new(previous);
    if mcp.as_object()?.len() != 2
        || mcp["args"] != serde_json::json!(["mcp"])
        || !path.is_absolute()
        || !matches!(path.file_name()?.to_str()?, "lorectl" | "lore")
    {
        return None;
    }
    let legacy = serde_json::json!({"hooks": [{
        "type": "command",
        "command": format!("{} hook session-start", sh(previous)),
    }]});
    let mut matches = config["hooks"]["SessionStart"]
        .as_array()?
        .iter()
        .enumerate()
        .filter(|(_, group)| **group == legacy);
    let (index, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let command = doc
        .get_mut("hooks")?
        .get_mut("SessionStart")?
        .get_mut(index)?
        .get_mut("hooks")?
        .get_mut(0)?
        .get_mut("command")?
        .as_value_mut()?;
    let mut stamped = toml_edit::Value::from(hook_command(exe, "session-start", "codex"));
    stamped.decor_mut().clone_from(command.decor());
    *command = stamped;
    Some(())
}

fn section<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut dyn TableLike> {
    let table = doc.as_table_mut();
    if !table.contains_key(key) {
        let mut section = Table::new();
        section.set_implicit(true);
        table.insert(key, Item::Table(section));
    }
    table
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| format!("Conflicting Codex {key} configuration"))
}

fn stanza(template: &str, exe: &str, sub: &str) -> Result<DocumentMut> {
    let (_, body) = template
        .split_once('\n')
        .ok_or("Invalid Lore configuration definition")?;
    let hook = hook_command(exe, sub, "codex");
    (if sub.is_empty() {
        body.replace("{exe}", &json(exe))
    } else {
        body.replace("{hook}", &json(&hook))
    })
    .parse()
    .map_err(|_| "Cannot construct Lore configuration".into())
}
