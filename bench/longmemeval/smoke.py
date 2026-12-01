#!/usr/bin/env python3
"""Run the public adapter with fixture providers and a built lorectl."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def main(binary, tmpdir):
    script = Path(__file__).resolve().parents[2] / "scripts/bench-longmemeval"
    with tempfile.TemporaryDirectory(dir=tmpdir) as tmp:
        root = Path(tmp)
        learner = root / "learner"
        reader = Path(__file__).with_name("claude-reader").resolve()
        learner.write_text('''#!/usr/bin/env python3
import json, sys
prompt = sys.stdin.read()
if "INPUT" in prompt:
    data = json.loads(prompt.split("\\nINPUT\\n")[1])
    turn = data["owner_turns"][0]
    assert turn["assistant_after"] == "Understood." and "has_answer" not in turn
    op = {"op":"add", "title":"Rosemary", "body":"Rosemary is green.", "receipt":turn["text"]}
    result = json.dumps([op])
else:
    data = json.loads(prompt.split("\\n",1)[1])
    assert set(data) == {"question","question_date","notes"}
    assert "SECRET" not in prompt and "private-id" not in prompt
    result = "green" if any("green" in n["excerpt"] for n in data["notes"]) else "unknown"
print(json.dumps({"result":result, "is_error":False}))
''')
        learner.chmod(0o755)
        date = "2023/05/20 (Sat) 02:21"
        turns = [dict(role="user", content="Remember that rosemary is green.", has_answer=True),
                 dict(role="assistant", content="Understood.")]
        case = dict(question_id="q1", question="Rosemary", question_date=date, answer="SECRET",
                    haystack_session_ids=["private-id"], haystack_sessions=[turns],
                    haystack_dates=[date], answer_session_ids=["private-id"])
        empty = dict(case, question_id="q2_abs", haystack_session_ids=[], haystack_sessions=[],
                     haystack_dates=[], answer_session_ids=[])
        dataset = root / "cases.json"
        dataset.write_text(json.dumps([case, empty]))
        output = root / "results"
        subprocess.run([script, "run", dataset, output, "--lore", binary, "--learner", learner,
                        "--provider", "claude", "--learner-model", "script", "--reader", reader,
                        "--reader-model", "script", "--budget", "5"], check=True)
        predictions = [json.loads(line) for line in (output / "predictions.jsonl").read_text().splitlines()]
        assert [r["hypothesis"] for r in predictions] == ["green", "unknown"]
        assert [r["source_sessions"] for r in predictions] == [["private-id"], []]
        labels = root / "judged.jsonl"
        labels.write_text(json.dumps(dict(predictions[1], autoeval_label={"model":"fixture","label":True}))+"\n")
        report = json.loads(subprocess.check_output([script, "score", dataset, output, "--judgments", labels]))
        assert report["any_hits"] == report["all_hits"] == report["retrieval_denominator"] == 1
        assert report["qa_correct"] == report["abstention_correct"] == report["missing_judgments"] == 1
        assert report["qa_denominator"] == 2
        print(json.dumps(report))


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), sys.argv[2])
