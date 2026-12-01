#!/usr/bin/env python3
"""Select the two preregistered questions from the pinned LongMemEval-S release."""
import argparse
import hashlib
import json
from pathlib import Path


def history_size(question):
    return sum(len(turn["content"]) for session in question["haystack_sessions"] for turn in session)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dataset", type=Path)
    parser.add_argument("output", type=Path, help="a new file for the selected questions")
    args = parser.parse_args()
    data = args.dataset.read_bytes()
    if hashlib.sha256(data).hexdigest() != "d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442":
        parser.error("expected the pinned longmemeval_s_cleaned.json release")
    questions = json.loads(data)
    selected = []
    for abstention in (False, True):
        group = (q for q in questions if q["question_id"].endswith("_abs") == abstention)
        selected.append(min(group, key=lambda q: (history_size(q), q["question_id"])))
    with args.output.open("x", encoding="utf-8") as out:
        json.dump(selected, out)
