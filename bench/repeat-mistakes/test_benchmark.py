"""Run against a freshly prepared plan and its real synthetic workspaces."""
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys
import tempfile

here = Path(__file__).resolve().parent
tool = here.parents[1] / "scripts/bench-repeat-mistakes"
plan_path = Path(sys.argv[1]).resolve()
plan_bytes = plan_path.read_bytes()
plan = json.loads(plan_bytes)
gold = json.loads((here / "expected.json").read_text())
histories = json.loads((here / "histories.json").read_text())
decisions = []
assert Counter(t["arm"] for t in plan["trials"]) == {"none": 12, "claude_md": 12, "lore": 12}
for case in gold:
    assert len({t["prompt"] for t in plan["trials"] if t["id"] == case}) == 1
for t in plan["trials"]:
    rules = histories[t["repo"]]
    directory = plan_path.parent / t["trial"]
    guide = directory / "CLAUDE.md"
    assert guide.is_file() == (t["arm"] == "claude_md")
    assert isinstance(t["context"], list)
    if guide.is_file():
        assert guide.read_text() == "\n".join(f'## {r["title"]}\n\n{r["corrections"][-1]}\n' for r in rules)
    if t["arm"] == "lore":
        visible = "\n".join(t["context"])
        other = "birch" if t["repo"] == "atlas" else "atlas"
        assert all(r["title"] not in visible for r in histories[other])
    else:
        assert t["context"] == []
    assert "expected" not in t and "compliant" not in t and "repeat" not in t
    outcome = "repeat" if t["arm"] == "none" else "compliant"
    decisions.append(dict(trial=t["trial"], status="completed", decision=gold[t["id"]][outcome]))

with tempfile.TemporaryDirectory(dir=plan_path.parent) as d:
    results = Path(d) / "results.json"
    def run(rows, code, digest=None):
        results.write_text(json.dumps(dict(plan_sha256=digest or sha256(plan_bytes).hexdigest(),
                            kind="scripted_smoke", model="fixture", settings={}, decisions=rows)))
        proc = subprocess.run([tool, "score", plan_path, results], capture_output=True, text=True)
        assert proc.returncode == code, (proc.stderr, proc.stdout)
        return json.loads(proc.stdout) if code != 2 else None

    complete = run(decisions, 0)
    assert complete["complete"] and complete["kind"] == "scripted_smoke"
    assert complete["arms"]["none"]["repeat"] == 12
    assert complete["paired"]["none"]["lore_minus_baseline"] == -1
    assert complete["paired"]["claude_md"]["lore_minus_baseline"] == 0
    assert all(v["scored_pairs"] == 12 for v in complete["paired"].values())
    by_id = {t["trial"]: t for t in plan["trials"]}
    broken = [r for r in decisions if by_id[r["trial"]]["arm"] != "lore"]
    lore = [r for r in decisions if by_id[r["trial"]]["arm"] == "lore"]
    broken.extend(lore[4:])
    broken.extend([dict(trial=lore[1]["trial"],status="error"),
                   dict(trial=lore[2]["trial"],status="refused"),
                   dict(trial=lore[3]["trial"],status="completed",decision={"unrelated": "output"})])
    partial = run(broken, 1)
    a = partial["arms"]["lore"]
    assert a["scheduled"] == 12 and a["repeat_rate"] is None and a["repeat_rate_bounds"] == [0,4/12]
    assert all(len(cases)==1 for cases in a["unresolved"].values())
    assert partial["paired"]["none"]["scored_pairs"] == 8
    assert run([], 1)["arms"]["none"]["repeat_rate_bounds"] == [0,1]
    run(decisions + [decisions[0]], 2)
    run([dict(trial="unknown",status="refused")], 2)
    run([dict(trial=lore[0]["trial"],status="refused",decision={})], 2)
    run(decisions, 2, "mismatched-plan")
print("PASS 36 prepared trials; scope, matched arms, complete/partial/missing scores and malformed inputs")
