"""Preview or replace direct Lore.app commands in one Claude Code or Codex file.

Python 3.11+. Run once per configuration file. Changes are limited to Lore MCP
servers and simple Lore command hooks. Existing hook approvals are preserved;
the host prompts for its own approval of any changed hook.
"""
import argparse
import copy
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import stat
import sys
import tempfile
import tomllib

EVENTS = {"SessionStart": "session-start", "UserPromptSubmit": "prompt",
          "PreToolUse": "pre-tool", "SessionEnd": "session-end"}
LEGACY = "/Applications/Lore.app/Contents/MacOS/lorectl"
JSON_STRING = r'"(?:\\.|[^"\\])*"'
JSON_COMMAND = re.compile(r'("command"\s*:\s*)(' + JSON_STRING + r')')
TOML_COMMAND = re.compile(r"(?m)^([ \t]*command[ \t]*=[ \t]*)(" +
                          JSON_STRING + "|'[^'\n]*')(?=[ \t]*(?:#.*)?$)")


def replace_launchers(root, binary, legacy):
    moves = {}
    def record(entry, value):
        moves[entry["command"]] = value
        entry["command"] = value

    def inspect(obj):
        if not isinstance(obj, dict):
            return
        for section in ("mcpServers", "mcp_servers"):
            for entry in obj.get(section, {}).values():
                if (isinstance(entry, dict) and entry.get("command") == legacy
                        and entry.get("args", [])[:1] == ["mcp"]):
                    record(entry, str(binary))
        for event, name in EVENTS.items():
            for group in obj.get("hooks", {}).get(event, []):
                for hook in group.get("hooks", []):
                    command = hook.get("command")
                    if not isinstance(command, str) or hook.get("type") != "command":
                        continue
                    if legacy not in command:
                        continue
                    words = shlex.split(command)
                    allowed = {name, "pre-edit"} if event == "PreToolUse" else {name}
                    if len(words) == 3 and words[:2] == [legacy, "hook"] and words[2] in allowed:
                        record(hook, shlex.join([str(binary), *words[1:]]))
                    else:
                        raise ValueError("custom bundle hook needs manual review")
        for settings in obj.get("projects", {}).values():
            if isinstance(settings, dict):
                inspect(settings)
    inspect(root)
    return moves


def preview(path, binary, legacy, toml):
    original = path.read_bytes()
    source = original.decode("utf-8")
    parse = tomllib.loads if toml else json.loads
    before = parse(source)
    expected = copy.deepcopy(before)
    moves = replace_launchers(expected, binary, legacy)
    def change(match):
        literal = match.group(2)
        old = tomllib.loads("v = " + literal)["v"] if toml else json.loads(literal)
        if old not in moves:
            return match.group(0)
        return match.group(1) + json.dumps(moves[old], ensure_ascii=False)
    rewritten = (TOML_COMMAND if toml else JSON_COMMAND).sub(change, source)
    if parse(rewritten) != expected:
        raise ValueError("ambiguous command spelling or unrelated matching command; review this file manually")
    return original, rewritten.encode("utf-8"), len(moves)


def migrate(config, binary, legacy, backup_dir=None):
    target = config.resolve(strict=True)
    if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
        raise ValueError("supply an absolute path to the installed executable")
    if any(part.endswith(".app") for part in binary.resolve().parts):
        raise ValueError("the replacement executable still resolves inside an app bundle")
    old, new, count = preview(target, binary, legacy, config.suffix == ".toml")
    if old == new or backup_dir is None:
        return count, None
    backup_dir = backup_dir.resolve(strict=True)
    directory = os.open(target.parent, os.O_RDONLY)
    try:
        fcntl.flock(directory, fcntl.LOCK_EX)
        def verify():
            if config.resolve(strict=True) != target or target.read_bytes() != old:
                raise ValueError("configuration changed; run the preview again")
        verify()
        with tempfile.NamedTemporaryFile(dir=backup_dir, prefix=target.name+".lore-", suffix=".bak", delete=False) as backup:
            backup.write(old)
            backup.flush()
            os.fsync(backup.fileno())
        backup_fd = os.open(backup_dir, os.O_RDONLY)
        try:
            os.fsync(backup_fd)
        finally:
            os.close(backup_fd)
        with tempfile.NamedTemporaryFile(dir=target.parent, prefix=".lore-migration-", delete=False) as stage:
            staged = Path(stage.name)
            try:
                stage.write(new)
                stage.flush()
                os.fchmod(stage.fileno(), stat.S_IMODE(target.stat().st_mode))
                os.fsync(stage.fileno())
                verify()
                os.replace(staged, target)
                os.fsync(directory)
            finally:
                staged.unlink(missing_ok=True)
        return count, backup.name
    finally:
        os.close(directory)


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("file", type=Path)
    args.add_argument("--binary", type=Path, required=True)
    args.add_argument("--legacy", default=LEGACY)
    args.add_argument("--apply", action="store_true")
    args.add_argument("--backup-dir", type=Path)
    a = args.parse_args()
    if a.apply and not a.backup_dir:
        args.error("--apply requires an existing --backup-dir")
    try:
        count, backup = migrate(a.file, a.binary, a.legacy, a.backup_dir if a.apply else None)
    except (ValueError, OSError, KeyError, TypeError, AttributeError) as error:
        sys.exit(str(error))
    print(f"{count} distinct bundle command(s) {'updated' if backup else 'in preview'}")
    if backup:
        print("Private backup:", backup)
