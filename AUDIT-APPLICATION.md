# RIGOR-AUDIT application — organelle/factory

**Repo:** `~/workspace/organelle/factory` (organelle factory: scheduler
(Rust), worker layer (Python), demo jobs)
**Date:** 2026-10-10 ~15:10 PDT
**Audit:** `~/workspace/dogfood/audit/RIGOR-AUDIT.md` (R-1..R-12)
**Corpus state:** initial commits 2026-10-09/10; `workers/worker.py` has
an uncommitted local modification from another lane (NOT mine, NOT
staged, NOT committed here).

## Per-finding disposition

### R-1 (instance-only fix-verification claims) — APPLIED (policy)
The repo's claim analog is `receipts/composition.json`
(`test_pass: true`, `plan_hash`, `unit_hashes`) and per-unit receipts
with valence Positive/Negative. These verify the exact generated code
that was tested — instances, not the class of "provider-generated
organelles are safe/correct". Policy (new): no composition receipt may
be read as a class claim; a future red-team re-attack with NEW
malicious-generation variants is the only path to a class verdict, and
any bypass must be recorded against the original receipt claim (one
book).

### R-2 (honest guardrail bounds) — APPLIED
The worker's scope-enforcement (`scoped_write`, `setup_test_crate`,
`worktree._scoped`) uses `os.path.realpath` + prefix containment and
rejects escapes. Applied: `scheduler/PIPELINE.md` now carries an
explicit honest-bounds section — what the containment catches vs what
it admits it can't:
- CATCHES: symlink/realpath escapes on the write path; unit_id → module
  name injection (validated identifier); writes landing outside the
  worktree.
- DOES NOT CATCH: malicious generated code executed via `test_cmd`
  (build scripts, `#[test]` bodies, proc macros run with the worker's
  privileges and full network/process access); a generated crate can
  write outside the worktree at TEST time. The worktree is a
  write-scope, not an execution sandbox.
- Bound frozen: no claim that generated units are sandboxed. Real
  answer (queued, structural): run `test_cmd` under a real sandbox
  (LiteBox-style) — recorded as future work, not claimed.

### R-3 (out-of-band head for hash-chained logs) — N/A
No durable hash-chained log exists. Unit receipts and
`composition.json` carry hashes (`plan_hash`, `receipt_hash`,
`input_hash`) but are NOT a chain (no prev-hash linkage), and nothing
in the repo claims tamper-evidence. No OOB head created; documented
here. If a chained build log is ever added, an OOB head copy becomes
mandatory before any tamper-evidence claim.

### R-4 (backlog triage) — APPLIED
Standing issues in this repo:
- `workers/worker.py` has an uncommitted modification (another lane's
  `setup_test_crate` addition, in-flight 2026-10-10). Not my backlog;
  not committed by me. Noted for visibility.
- `demo-job/`, `demo-job2/`, `scheduler/`, `ui/` are untracked
  (in-flight builds by other lanes). Not claimed as my work.
- This repo's own standing HIGH backlog: **none.** Wont-fix list: none
  required. Backlog rule: future standing HIGHs get FIX with a
  complexity budget or explicit WONT-FIX; the list must not grow
  unbounded.

### R-5 (signature/denylist games) — N/A
The only "sanitize/strip" hits are whitespace `.strip()` and
hyphen→underscore identifier normalization — mechanical, not security
signatures. No denylist/strip game exists; none may be added without a
fixed complexity budget and a structural answer per R-5.

### R-6 (detector without consumer) — N/A
The pass/fail detector (`test_cmd` exit) has a named consumer and gate:
composition exits 1 on any unit failure, and `receipts/composition.json`
records `test_pass`. Detector and enforcement are wired in the same
flow — verified in PIPELINE.md.

### R-7 (property vs change-detection tests) — APPLIED (policy)
`workers/test_workers.py` runs against a MockAdapter (no network) and
asserts properties: "escape → ValueError", "timeout → process group
killed", "empty code → no receipt", exit-code contracts. These are
property-style. Policy (new): the scope/timeout/failure-contract tests
are PROPERTY tests — their expectations may never be rewritten to match
a behavior change without adversarial sign-off. The demo-job
integration artifacts (`test_results.json`) are change-detection,
labeled as such. Documented here; test files unchanged.

### R-8 (unsigned "provenance") — APPLIED (honest-unsigned declaration)
`composition.json` carries hashes but no signatures; the PIPELINE.md
"Provenance" section names it honestly (input_hash → unit_hashes →
plan_hash = deterministic-rebuild detection, NOT identity binding or
tamper-evidence). Declared honestly-unsigned: verification power =
re-run determinism check (`plan_hash` recomputation); nothing more.
No unsigned artifact in the repo implies provenance it doesn't have.

### R-9 (frozen claim-log schema) — N/A
No claim/falsification log in this repo. If one is created: frozen enum
verdicts + SUPERSEDED-BY-BYPASS from day one.

### R-10 (live record-keeping) — N/A
No scoreboard analog; demo-job receipts are per-run artifacts, not a
live record.

### R-11 (explicit UNKNOWN list)
1. Provider generation behavior (DeepSeek/NVIDIA/Gemini): quality,
   safety, and instruction-following of generated units — UNKNOWN per
   run; receipts record only the outcome of one run.
2. Generated-code test-time behavior: build scripts/proc macros/test
   bodies run unsandboxed (see R-2) — what a hostile unit could do is
   UNKNOWN (never red-teamed).
3. `MockAdapter` fidelity: the Python test suite proves the worker
   machinery, NOT that real provider output is handled safely.
4. `input_hash` is caller-supplied: if the caller lies about the work
   order, the chain of custody is UNKNOWN.

### R-12 (no unsourced oral footnotes)
Swept PIPELINE.md and workers/worker.py for "probably/likely/
unverified/I heard" class claims: **none found.**

## Commits (this pass)
- (pending — selective staging of AUDIT-APPLICATION.md + PIPELINE.md
  bounds edit ONLY; workers/worker.py and untracked dirs are another
  lane's — never staged)

## Tests
- scheduler (Rust): `cargo test` → **44 passed (40+4), 0 failed**
  (measured 2026-10-10).
- workers (Python): `python3 -m pytest workers/test_workers.py` →
  **15/15 passed** (measured 2026-10-10; mock adapter, no network).
