import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("migration", Path(__file__).with_name("migrate-bundle-launcher.py"))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class MigrationTest(unittest.TestCase):
    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        self.addCleanup(self.home.cleanup)
        self.root = Path(self.home.name)
        self.binary = self.root / "Standalone Tools" / "lorectl"
        self.binary.parent.mkdir()
        self.binary.write_text("#!/bin/sh\nexit 0\n")
        self.binary.chmod(0o755)

    def test_json_scope_hooks_symlink_backup_and_second_apply(self):
        target = self.root / "saved-settings"
        link = self.root / "hooks.json"
        link.symlink_to(target)
        config = {"projects": {"one": {"mcpServers": {"renamed": {"command": m.LEGACY, "args": ["mcp"]}}}},
                  "hooks": {"SessionEnd": [{"hooks":[{"type": "command", "command": m.LEGACY+" hook session-end"}]}]},
                  "memo": m.LEGACY}
        original = json.dumps(config, indent=2)
        target.write_text(original)
        self.assertEqual(m.migrate(link,self.binary,m.LEGACY), (2,None))
        self.assertEqual(target.read_text(), original)
        n, backup = m.migrate(link,self.binary,m.LEGACY,self.root)
        self.assertEqual(n,2)
        self.assertEqual(Path(backup).read_text(),original)
        self.assertEqual(Path(backup).stat().st_mode & 0o777,0o600)
        self.assertTrue(link.is_symlink())
        out = json.loads(link.read_text())
        self.assertEqual(out["memo"],m.LEGACY)
        self.assertEqual(out["projects"]["one"]["mcpServers"]["renamed"]["command"],str(self.binary))
        self.assertEqual(m.shlex.split(out["hooks"]["SessionEnd"][0]["hooks"][0]["command"])[0], str(self.binary))
        before = target.stat().st_mtime_ns
        self.assertEqual(m.migrate(link,self.binary,m.LEGACY,self.root),(0,None))
        self.assertEqual(target.stat().st_mtime_ns,before)

    def test_toml_preserves_comments_and_trust(self):
        cfg = self.root / "config.toml"
        cfg.write_text(f"# {m.LEGACY}\n[mcp_servers.lore]\ncommand = '{m.LEGACY}' # mine\nargs = ['mcp']\n[hooks.state.test]\ntrusted_hash='keep-me'\n")
        m.migrate(cfg,self.binary,m.LEGACY,self.root)
        self.assertIn("# mine", cfg.read_text())
        self.assertIn("trusted_hash='keep-me'",cfg.read_text())
        self.assertIn("# "+m.LEGACY,cfg.read_text())

    def test_refuses_ambiguous_and_malformed(self):
        cfg = self.root / "config.toml"
        content = f'[mcp_servers.lore]\ncommand="{m.LEGACY}"\nargs=["mcp"]\n[other]\ncommand="{m.LEGACY}"\n'
        for invalid in [content, "broken = ["]:
            cfg.write_text(invalid)
            with self.assertRaises(ValueError):
                m.migrate(cfg,self.binary,m.LEGACY,self.root)
            self.assertEqual(cfg.read_text(),invalid)
        self.assertFalse(list(self.root.glob("*.bak")))

    def test_retains_concurrent_user_edits(self):
        cfg = self.root / "config.toml"
        cfg.write_text(f'[mcp_servers.lore]\ncommand="{m.LEGACY}"\nargs=["mcp"]\n')
        original = m.preview
        def race(*args):
            result = original(*args)
            with cfg.open("a") as out:
                out.write("# new edit\n")
            return result
        with patch.object(m,"preview",race), self.assertRaises(ValueError):
            m.migrate(cfg,self.binary,m.LEGACY,self.root)
        self.assertTrue(cfg.read_text().endswith("# new edit\n"))
        self.assertFalse(list(self.root.glob("*.bak")))


if __name__ == "__main__":
    unittest.main()
