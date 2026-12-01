#!/usr/bin/env python3
"""Restore the pilot's observed empty note state and query both product recall routes."""
import argparse
import json
from pathlib import Path
import runpy

ROOT = Path(__file__).resolve().parents[2]
RUN = ROOT / "bench/longmemeval/results/2026-12-01-pilot/run.json"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pilot", type=Path, help="output of select-pilot.py")
    parser.add_argument("lore", type=Path, help="built Lore executable")
    parser.add_argument("scratch", type=Path, help="new directory for isolated vaults")
    args = parser.parse_args()
    binary = args.lore.resolve(strict=True)
    controls = runpy.run_path(str(ROOT / "scripts/bench-recall"))
    adapter = runpy.run_path(str(ROOT / "scripts/bench-longmemeval"))
    history = json.loads(RUN.read_text())
    digest = controls["digest"]
    if digest(args.pilot) != history["dataset_sha256"]:
        parser.error("pilot JSON differs from the published selection")
    questions = json.loads(args.pilot.read_text())
    sessions = [len(q["haystack_sessions"]) for q in questions]
    if (sessions != history["learner_calls"] or sessions != history["none_operations"]
            or [q["question_id"] for q in questions] != history["case_ids"]):
        parser.error("published learner decisions do not establish empty vaults")
    args.scratch.mkdir()
    report = {
        "source": "Restored empty pilot vaults from 94 archived no-op decisions",
        "learner_calls_this_run": 0,
        "reader_calls_this_run": 0,
        "qa_judgments_this_run": 0,
        "pilot_sha256": digest(args.pilot),
        "lore_sha256": digest(binary),
        "adapter_sha256": digest(ROOT / "scripts/bench-longmemeval"),
        "routes": {},
    }
    for route in ("lexical", "prompt-hook"):
        rows = []
        for q in questions:
            key = q["question_id"]
            arm = controls["Arm"](args.scratch.resolve() / route / key, binary, [])
            ids, context = adapter["recall"](arm.run, binary, route, q["question"],
                                             arm.repo, arm.vault, 3)
            if ids:
                raise ValueError(f"{key}: empty pilot vault returned unexpected notes")
            rows.append({"question_id": key, "note_ids": ids, "reader_context": context})
        answerable = sum(not row["question_id"].endswith("_abs") for row in rows)
        report["routes"][route] = {
            "questions": rows,
            "any_gold_at_3": [0, answerable],
            "all_gold_at_3": [0, answerable],
        }
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
