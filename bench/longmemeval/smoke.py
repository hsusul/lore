#!/usr/bin/env python3
"""Run the public adapter with fixture providers and a built lorectl."""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile


def duplicate_titles(script, binary, root):
    bench = runpy.run_path(str(script.with_name("bench-recall")))
    notes = [dict(id=name, title="Pollen forecast", body=body) for name, body in
             [("a", "Observe the local count."), ("b", "Record the hourly reading.")]]
    arm = bench["Arm"](root, binary, notes)
    recall = runpy.run_path(str(script))["recall"]
    ids, context = recall(arm.run, binary, "prompt-hook", "Check the pollen forecast",
                          arm.repo, arm.vault, 1)
    assert {arm.names[uid] for uid in ids} == {"a", "b"}
    lines = context["additionalContext"].splitlines()
    assert len(lines) == 3
    for line, uid in zip(lines[1:], ids):
        assert line.endswith(f"Pollen forecast ({uid})")


def receipt_formats(script, root):
    recall = runpy.run_path(str(script))["recall"]
    shown = root / ".lore" / "shown"
    shown.mkdir(parents=True)
    for i, (row, ids) in enumerate([("A\n", ["A"]), ("v2\t42\tHIDDEN A\tA\n", ["A"]),
                                    ("v2\t42\tHIDDEN\t\n", [])]):
        def run(*_args):
            (shown / str(i)).write_text(row)
            return json.dumps({"hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit", "additionalContext": "Visible A"}}) if ids else ""

        actual, reader = recall(run, "fixture", "prompt-hook", "query", root, root, 3)
        assert actual == ids
        assert reader == {"additionalContext": "Visible A" if ids else ""}


def main(binary, tmpdir):
    script = Path(__file__).resolve().parents[2] / "scripts/bench-longmemeval"
    with tempfile.TemporaryDirectory(dir=tmpdir) as tmp:
        root = Path(tmp).resolve()
        receipt_formats(script, root / "receipts")
        learner = root / "learner"
        reader = Path(__file__).with_name("claude-reader").resolve()
        learner.write_text('''#!/usr/bin/env python3
import json, sys
prompt = sys.stdin.read()
assert "SECRET" not in prompt and "private-id" not in prompt
if "INPUT" in prompt:
    data = json.loads(prompt.split("\\nINPUT\\n")[1])
    turn = data["owner_turns"][0]
    assert turn["assistant_after"] == "Understood." and "has_answer" not in turn
    op = {"op":"add", "title":"Rosemary care", "body":"Rosemary is green.", "receipt":turn["text"]}
    result = json.dumps([op])
else:
    data = json.loads(prompt.split("\\n",1)[1])
    if "additionalContext" in data:
        assert set(data) == {"question","question_date","additionalContext"}
        assert "green" not in data["additionalContext"]
        result = "title" if "Rosemary care" in data["additionalContext"] else "unknown"
    else:
        assert set(data) == {"question","question_date","notes"}
        result = "green" if any("green" in n["excerpt"] for n in data["notes"]) else "unknown"
print(json.dumps({"result":result, "is_error":False}))
''')
        learner.chmod(0o755)
        date = "2023/05/20 (Sat) 02:21"
        turns = [dict(role="user", content="Remember that rosemary is green.", has_answer=True),
                 dict(role="assistant", content="Understood.")]
        case = dict(question_id="q1", question="Rosemary care", question_date=date, answer="SECRET",
                    haystack_session_ids=["private-id"], haystack_sessions=[turns],
                    haystack_dates=[date], answer_session_ids=["private-id"])
        empty = dict(case, question_id="q2_abs", haystack_session_ids=[], haystack_sessions=[],
                     haystack_dates=[], answer_session_ids=[])
        dataset = root / "cases.json"
        dataset.write_text(json.dumps([case, empty]))
        routes = [("lexical", [], "green"), ("prompt-hook", ["--recall-route", "prompt-hook"], "title")]
        for route, route_args, answer in routes:
            output = root / route
            subprocess.run([script, "run", dataset, output, "--lore", binary, "--learner", learner,
                            "--provider", "claude", "--learner-model", "script", "--reader", reader,
                            "--reader-model", "script", "--budget", "5", *route_args], check=True)
            manifest = json.loads((output / "run.json").read_text())
            assert manifest["recall_route"] == route and manifest["note_cap"] == 3
            predictions = [json.loads(line) for line in (output / "predictions.jsonl").read_text().splitlines()]
            assert [r["hypothesis"] for r in predictions] == [answer, "unknown"]
            assert [r["source_sessions"] for r in predictions] == [["private-id"], []]
            labels = root / "judged.jsonl"
            labels.write_text(json.dumps(dict(predictions[1], autoeval_label={"model":"fixture","label":True}))+"\n")
            report = json.loads(subprocess.check_output([script, "score", dataset, output, "--judgments", labels]))
            assert report["any_hits"] == report["all_hits"] == report["retrieval_denominator"] == 1
            assert report["qa_correct"] == report["abstention_correct"] == report["missing_judgments"] == 1
            assert report["qa_denominator"] == 2
            print(json.dumps(report))
        duplicate_titles(script, binary, root / "duplicate-titles")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), sys.argv[2])
