# E-PT1 fixtures (lifecycle plan Phase 40 PR 2, the registry-gated paste's cells)

Copied byte-for-byte from `qontinui-dev-notes` at `origin/main` 44afdee82cbc6eebecfcb581874bdd6dfdf5fa0a,
`investigation-results/2026-10-28-agentic-process-session-lifecycle/experiments/E-PT1/`:

- `selftest-fixtures/{armed,balanced,oddop,plain,queued}.jsonl` — the instrument's own selftest transcripts.
- `trials.jsonl` — DISTILLED from `trials-direct.jsonl` + `trials-hosted.jsonl` (40 + 40 = the 80 counted
  trials of E-PT1.md section 4; CC 2.1.332, build 7764c4cd079b). Per trial only the five conjunct booleans, the
  decision (`admit`, first failing `conjunct`, `failing`, `dropped`) of the unmutated run and, for refusal
  cells, of the mutant run. No transcript text, no ids: content-free.
  Generator: the 12-line script in the PR body (reads the two source files, keeps those fields).

The instrument these cells belong to is `ept1.py` (sha256 72e01827...), ported by `src/paste/`.
