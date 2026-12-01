#!/usr/bin/env python3
"""Return a fixture response and retain the actual prompt for independent evaluation."""
import json
import os
from pathlib import Path
import sys

root = Path(os.environ["LORE_TEST_MODEL_DIR"])
with (root / "prompts.jsonl").open("a") as stream:
    print(json.dumps(sys.stdin.read()), file=stream)
answer = (root / "answer.json").read_text()
if sys.argv[1] == "exec":
    Path(sys.argv[sys.argv.index("-o") + 1]).write_text(answer)
else:
    print(json.dumps({"result": answer, "is_error": False}))
