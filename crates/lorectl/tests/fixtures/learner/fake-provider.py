#!/usr/bin/env python3
"""Synthetic agent CLI used only by the learner's process integration test."""
import json
import os
from pathlib import Path
import sys
import subprocess
import time

root = Path(os.environ["LORE_TEST_MODEL_DIR"])
prompt = sys.stdin.read()
if "INPUT" not in prompt:
    sys.exit("missing learner input")
if undo := os.environ.get("LORE_TEST_UNDO"):
    subprocess.run([os.environ["LORE_TEST_EXE"], "undo", undo], check=True, stdout=subprocess.DEVNULL)
deadline = time.monotonic() + 5
while (root / "hold").exists():
    if time.monotonic() > deadline:
        sys.exit("the session-end hook waited for provider completion")
    time.sleep(0.02)
with (root / "calls").open("a") as log:
    print("call", file=log)
answer = (root / "answer").read_text()
if sys.argv[1] == "exec":
    Path(sys.argv[sys.argv.index("-o") + 1]).write_text(answer)
else:
    assert "-p" in sys.argv and "--tools" in sys.argv
    print(json.dumps({"result": answer, "is_error": False}))
