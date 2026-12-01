"""Compare final hook output on a frozen JSONL holdout with fresh CLI processes.

Usage: python3 scripts/score-recall.py BINARY CASES SCRATCH
Build BINARY with --release --features recall-experiment. Each row has id,
group (one independent conversation), cwd, prompt, vault (as-of snapshot),
relevant and forbidden (note ID lists). Optional session_id replays its exact
already-shown history from the snapshot. Prepare each snapshot with the local
asset builder. Keep labels and output outside the source checkout.
"""
import argparse
from collections import defaultdict
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
import shutil
import subprocess
import tempfile
import time

METHODS = ("bm25", "synonyms", "hybrid")
ID = re.compile(r"^- \[[^\n]+?\] .+ \(([0-9A-HJKMNP-TV-Z]{26})\)$")
MODEL = "glove-twitter-25:63877d71151688baf6f31d5437374f637f737a5e100e12150a5bd61a9f273c3f:50000:ascii-mean-v1"


def emitted(output):
    if not output.strip():
        return []
    reply = json.loads(output)["hookSpecificOutput"]
    content = reply["additionalContext"]
    if reply["hookEventName"] != "UserPromptSubmit" or len(content.encode()) > 800:
        raise ValueError("invalid prompt hook envelope or byte budget")
    header, *lines = content.splitlines()
    matches = [ID.fullmatch(line) for line in lines]
    if header != "Lore notes for this request:" or not all(matches) or not 1 <= len(lines) <= 3:
        raise ValueError("invalid recall lines or result budget")
    return [match.group(1) for match in matches]


def trial(binary, case, method, vault):
    env = dict(os.environ, LORE_VAULT_DIR=str(vault), LORE_RECALL_EXPERIMENT=method,
               LORE_RECALL_MODEL=MODEL, LORE_ARCHIVE_DIR=str(vault.parent / "absent-archive"))
    data = json.dumps({key: case[key] for key in ("prompt", "cwd", "session_id") if key in case})
    start = time.monotonic_ns()
    try:
        run = subprocess.run([binary, "hook", "prompt"], input=data, capture_output=True,
                             text=True, env=env, cwd=case["cwd"], timeout=5, check=True)
    except subprocess.TimeoutExpired:
        return {"ids": [], "ms": 5000, "timeout": True}
    elapsed = (time.monotonic_ns() - start) / 1e6
    return {"ids": emitted(run.stdout), "ms": elapsed, "timeout": False}


def quantile(values, q):
    return sorted(values)[math.ceil(q * len(values))-1]


def stats(rows):
    pos = [r for r in rows if r["relevant"]]
    neg = [r for r in rows if not r["relevant"]]
    hit = lambda r: bool(set(r["ids"]) & set(r["relevant"]))
    total = sum(len(r["ids"]) for r in rows)
    return dict(positives=len(pos), negatives=len(neg), emitted=total,
                recall=sum(map(hit, pos)) / len(pos) if pos else None,
                false_trigger=sum(bool(r["ids"]) for r in neg) / len(neg) if neg else None,
                precision=sum(len(set(r["ids"]) & set(r["relevant"])) for r in rows) / total if total else None,
                forbidden=sum(len(set(r["ids"]) & set(r["forbidden"])) for r in rows),
                p95_ms=quantile([r["ms"] for r in rows], .95),
                p99_ms=quantile([r["ms"] for r in rows], .99),
                timeouts=sum(r["timeout"] for r in rows))


def compare(baseline, candidate):
    groups = defaultdict(list)
    gained, lost = [], []
    for base, alt in zip(baseline, candidate):
        if not base["relevant"]:
            continue
        relevant = set(base["relevant"])
        diff = int(bool(relevant.intersection(alt["ids"]))) - int(bool(relevant.intersection(base["ids"])))
        groups[base["group"]].append(diff)
        if diff:
            (gained if diff > 0 else lost).append(base["id"])
    sample = [(sum(group), len(group)) for group in groups.values()]
    rng = random.Random(47)
    deltas = []
    if len(sample) >= 2:
        for _ in range(5000):
            pairs = rng.choices(sample, k=len(sample))
            deltas.append(sum(p[0] for p in pairs) / sum(p[1] for p in pairs))
    return dict(gained=gained, lost=lost, positive_groups=len(sample),
                recall_delta_ci95=[quantile(deltas, .025), quantile(deltas, .975)] if deltas else None)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for arg in ("binary", "cases", "scratch"):
        p.add_argument(arg, type=Path)
    args = p.parse_args()
    binary = args.binary.resolve(strict=True)
    raw = args.cases.read_bytes()
    cases = [json.loads(line) for line in raw.splitlines() if line.strip()]
    if not cases or len({c["id"] for c in cases}) != len(cases):
        raise ValueError("need non-empty, uniquely identified cases")
    results = {m: [] for m in METHODS}
    # The source snapshots may contain prior hook state. Keep each candidate's
    # note files and shown history identical at the start of each case.
    with tempfile.TemporaryDirectory(dir=args.scratch.resolve(strict=True)) as tmp:
        copies = {}
        for i, case in enumerate(cases):
            original = Path(case["vault"]).resolve(strict=True)
            if not (original / ".lore" / "recall-experiment.db").is_file():
                raise ValueError("missing prepared snapshot")
            if original not in copies:
                dest = Path(tmp) / str(len(copies))
                shutil.copytree(original, dest, ignore=shutil.ignore_patterns(".git", "shown"))
                (dest / ".git").mkdir()
                copies[original] = dest
            vault = copies[original]
            for method in METHODS[i%3:] + METHODS[:i%3]:
                shown = vault / ".lore" / "shown"
                if shown.exists():
                    shutil.rmtree(shown)
                if "session_id" in case and (original / ".lore" / "shown").is_dir():
                    shutil.copytree(original / ".lore" / "shown", shown)
                result = trial(binary, case, method, vault)
                results[method].append(dict(result, **{k: case[k] for k in ("id", "group", "relevant", "forbidden")}))
    report = {"cases_sha256": hashlib.sha256(raw).hexdigest(),
              "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
              "methods": {m: stats(rows) for m, rows in results.items()},
              "paired": {a+"-"+b: compare(results[b], results[a]) for a,b in
                         (("synonyms","bm25"), ("hybrid","bm25"), ("hybrid","synonyms"))}}
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
