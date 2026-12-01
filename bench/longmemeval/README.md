# LongMemEval-S

Supply the cleaned LongMemEval-S JSON explicitly. The pinned file has SHA-256 `d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442`. It contains 500 questions and 23,867 session occurrences. A full run can make tens of thousands of model calls. A smaller JSON array in the same schema runs as a subset with its own recorded digest and denominators. [Dataset](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/tree/98d7416c24c778c2fee6e6f3006e7a073259d48f)

Build Lore and supply a learner executable implementing the normal Claude or Codex CLI protocol. The example uses Claude for both learning and answering. It uses the API key from the calling environment and creates a fresh home, vault, and Git repository per question. The output directory must be new.

```sh
cargo build --locked --release -p lorectl
scripts/bench-longmemeval run longmemeval_s_cleaned.json results \
  --lore target/release/lorectl --provider claude --learner "$(command -v claude)" \
  --learner-model haiku --reader bench/longmemeval/claude-reader --reader-model haiku --budget 200
scripts/bench-longmemeval score longmemeval_s_cleaned.json results
```

Each session becomes a Claude-format JSONL transcript with an opaque per-occurrence identity. The adapter calls `lore learn` synchronously in the supplied session order. Thirteen questions in the pinned file reuse a source ID, and 211 have out-of-order timestamps. Dates are interpreted as UTC wall time. The adapter preserves the timestamps and order. Only the scorer maps the occurrences back to upstream source IDs.

The default `--recall-route lexical` gives the reader the question, question date and the first *k* note titles and excerpts from `lore mem recall --json` (default 3). A custom reader accepts this JSON on stdin and returns a plain-text answer on stdout. Record its model and settings when publishing results. The manifest includes executable hashes and model arguments. The run stops on a failed learner or reader and preserves completed predictions.

With `--recall-route prompt-hook`, each question starts a fresh `UserPromptSubmit` session. The reader receives `question`, `question_date` and the exact `additionalContext` string delivered by `lore hook prompt`, or an empty string when the hook is silent. The shipping hook selects up to three notes. The benchmark reads their IDs in delivery order from that session’s shown record. The manifest records the route and note cap. On this route `-k` limits the number of scored source sessions.

Session retrieval any@k and all@k use the 470 answerable questions. Each note contributes its logged receipt sources, most recent first, in recall rank order. Repeated source IDs consume one rank. QA includes all 500 questions, with the 30 abstentions counted separately. For QA, run the authors' judge against the prediction file and the same dataset, then supply its labeled output to the scorer. The report gives counts and denominators. Missing judgments leave QA incomplete. [Judge implementation](https://github.com/xiaowu0162/LongMemEval/blob/9e0b455f4ef0e2ab8f2e582289761153549043fc/src/evaluation/evaluate_qa.py)

```sh
python /path/to/LongMemEval/src/evaluation/evaluate_qa.py gpt-4o results/predictions.jsonl longmemeval_s_cleaned.json
scripts/bench-longmemeval score longmemeval_s_cleaned.json results \
  --judgments results/predictions.jsonl.eval-results-gpt-4o
```

Run the synthetic integration check with a built binary and an existing scratch directory. It exercises learning, recall, reader isolation, receipt ranking, and an incomplete judge file using scripted responses.

```sh
python3 -B bench/longmemeval/smoke.py target/release/lorectl /path/to/scratch
```
