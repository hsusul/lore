"""Exercise experimental recall and the shipping prompt hook under the same network trace.

Build with --features recall-experiment; pass the path to lorectl. TemporaryDirectory
uses TMPDIR. The caller can run this script under OS network denial and syscall tracing.
"""
from contextlib import ExitStack
import fcntl
import json
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import sys
import tempfile

BINARY = str(Path(sys.argv[1]).resolve())
A = "01JD0000000000000000000001"
B = "01JD0000000000000000000002"
DECORATIVE_IMAGE = "01JD0000000000000000000003"


def check(root):
    # A genuine git worktree lets the normal hook run repository discovery.
    subprocess.run(["git", "init", "-q", str(root / "repo")], check=True)
    vault = root / "vault"
    env = dict(os.environ, LORE_VAULT_DIR=str(vault), LORE_ARCHIVE_DIR=str(root / "absent"),
               LORE_RECALL_MODEL="fixture")
    subprocess.run([BINARY, "mem", "init"], env=env, check=True, stdout=subprocess.DEVNULL)
    def note(folder, note_id, title, scope, body="Use this for the fixture."):
        dest = vault / folder / (note_id + ".md")
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(f"---\nid: {note_id}\ntype: convention\ntitle: {title}\nscope: {scope}\nstatus: active\ncreated: 2026-01-01\n---\n{body}\n")
        return dest
    path = note("global", A, "Jitter the retry deadline", "global")
    note("repos/else-aaaaaaaaaaaaaaaa", B, "Jitter the retry deadline outside scope", "repo:aaaaaaaaaaaaaaaa")
    subprocess.run([BINARY,"mem","reindex"],env=env,check=True,stdout=subprocess.DEVNULL)
    with sqlite3.connect(vault / ".lore/index.db") as index:
        fingerprint, = index.execute("SELECT value FROM meta WHERE key='fingerprint'").fetchone()
        paths = list(index.execute("SELECT path FROM notes"))
    asset = vault / ".lore/recall-experiment.db"
    with sqlite3.connect(asset) as db:
        db.executescript("CREATE TABLE metadata(fingerprint,model,version);"
                         "CREATE TABLE words(word PRIMARY KEY,vector);"
                         "CREATE TABLE note_vectors(path PRIMARY KEY,vector);")
        vec = struct.pack("<25f", 1, *([0]*24))
        db.execute("INSERT INTO metadata VALUES (?,?,1)",(fingerprint,"fixture"))
        db.execute("INSERT INTO words VALUES ('pause',?)",(vec,))
        db.executemany("INSERT INTO note_vectors VALUES (?,?)",[(p,vec) for p, in paths])
    def prompt(query, mode="hybrid", session=""):
        data = dict(prompt=query, cwd=str(root/"repo"), session_id=session)
        hook_env = env.copy()
        if mode is None:
            hook_env.pop("LORE_RECALL_EXPERIMENT", None)
            hook_env.pop("LORE_RECALL_MODEL", None)
        else:
            hook_env["LORE_RECALL_EXPERIMENT"] = mode
        out = subprocess.run([BINARY,"hook","prompt"], env=hook_env,
                             input=json.dumps(data),capture_output=True,text=True,check=True,timeout=5)
        return out.stdout.strip()
    assert not prompt("pause","bm25")
    assert A in prompt("pause",session="one") and not prompt("pause",session="one")
    assert B not in prompt("pause")
    lex = prompt("jitter retry","bm25")
    assert A in lex
    env["LORE_RECALL_MODEL"] = "wrong"
    assert not prompt("pause") and prompt("jitter retry") == lex
    env["LORE_RECALL_MODEL"] = "fixture"
    with path.open("a") as updated:
        updated.write("Change the indexed lesson.\n")
    # The embedding asset now has an older fingerprint than the lexical index.
    subprocess.run([BINARY, "mem", "reindex"], env=env, check=True, stdout=subprocess.DEVNULL)
    assert not prompt("pause") and prompt("jitter retry") == lex
    original = asset.read_bytes()
    asset.unlink()
    assert prompt("jitter retry") == lex
    asset.write_bytes(original[:32])
    assert prompt("jitter retry") == lex

    # Frozen t09 has no keyword overlap with n03. Only the bundled encoder can add it.
    note("global", DECORATIVE_IMAGE, "Decorative image accessibility", "global",
         "Use an empty alt attribute for purely decorative pictures.")
    subprocess.run([BINARY, "mem", "reindex"], env=env, check=True, stdout=subprocess.DEVNULL)
    semantic = "Put the little ornamental flourish beside the logo."
    assert not prompt(semantic, mode="bm25")
    for session in ("shipping-cold", "shipping-warm"):
        assert DECORATIVE_IMAGE in prompt(semantic, mode=None, session=session), session
    assert A in prompt("jitter retry", mode=None, session="shipping-lexical")
    assert not prompt("go ahead", mode=None, session="shipping-chatter")


if __name__ == "__main__":
    with ExitStack() as leases, tempfile.TemporaryDirectory() as tmp:
        try:
            check(Path(tmp))
        finally:
            # All callers have exited. Drain the detached refresh before removing its vault.
            cache = Path(tmp) / "vault" / ".lore"
            lock = cache / "prompt-refresh.lock"
            if lock.exists():
                lease = leases.enter_context(lock.open("r+"))
                fcntl.flock(lease, fcntl.LOCK_EX)
