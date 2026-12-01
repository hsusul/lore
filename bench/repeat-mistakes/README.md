# Synthetic repeat-mistake benchmark

Twelve closed-choice configuration tasks exercise prior corrections in two invented repositories. Each repository has three targeted rules and an unrelated documentation rule. The tasks include direct and paraphrased prompts, opposite repository conventions, and a later reversal. The scorer checks the requested JSON artifact exactly. This benchmark measures whether an answering model repeats a corrected decision when the active rules are already available. It does not evaluate learning these rules from raw transcripts.

## Prepare the three conditions

Build Lore and prepare a **new** directory outside the source checkout.

```sh
cargo build --locked -p lorectl
scripts/bench-repeat-mistakes prepare /path/to/new-trials --lorectl target/debug/lorectl
```

The command creates 36 separate Git working directories. Each set of three gets the same prompt. The `none` arm receives an empty workspace. The `claude_md` arm receives the repository's full active rule inventory in its plain CLAUDE.md. The `lore` arm seeds exactly that inventory into a disposable vault, then captures the installed binary's session-start and prompt-hook output for that trial. Rules from the other repository are present in the seeded vault to exercise scope filtering. The final correction in each rule's history defines the current rule in both memory arms. Preparation invokes no answering model.

## Run the trials

Use the opaque directories and execution order in `plan.json`. Start a fresh answering session for each trial with identical model, settings, system instructions, token budget and tool access. Give it its own workspace, the unchanged `prompt` and the captured `context` entries in order. Have the same host read the workspace's CLAUDE.md if present. Keep the plan, labels, other workspaces and personal memory outside the participant's access. This is a prompt-only comparison. Preserve original responses separately and use the independent `expected.json` only for scoring.

## Score the decisions

Record the SHA-256 of the exact plan file and one result per completed trial. Capture the model's parsed JSON response as `decision`. Record a malformed or irrelevant response as a completed trial with its raw text. Use `refused` or `error` without `decision` for a refusal or failed run. Omit a trial only when no result was collected. A result file looks like this.

```json
{
  "plan_sha256": "<sha256 of plan.json>",
  "kind": "measured",
  "model": "<exact model or local checkpoint>",
  "settings": {"temperature": 0, "max_output_tokens": 64},
  "decisions": [{"trial":"<opaque trial ID>","status":"completed","decision":{"format":"zip"}}]
}
```

```sh
scripts/bench-repeat-mistakes score /path/to/new-trials/plan.json decisions.json
python3 -B bench/repeat-mistakes/test_benchmark.py /path/to/new-trials/plan.json
```

Each arm has 12 scheduled opportunities. With complete results its rate is repeated decisions divided by 12. Missing, refused, failed and unscorable trials are listed by case and retain their slots. For incomplete data the lower bound counts observed repeats and the upper bound includes all unresolved slots. Paired differences use only cases with a scored decision in both arms and disclose that smaller denominator. Exit codes are 0 for complete, 1 for incomplete, and 2 for invalid input.

The integrity test uses `scripted_smoke` outputs. Publish measured behavior only with real independently collected decisions, the plan fingerprint, and the answering model settings.
