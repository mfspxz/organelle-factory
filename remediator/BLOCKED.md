# RESOLVED — u3 (proc snapshot / liveness / cpu delta)

Status: **RESOLVED 2026-11-20T11:49Z, round 5 (deepseek): 8/8 tests,
0 repairs, 34.8s.** The real factory unit is in `src/u3.rs`
(sha b3e5798994727651c91f1a80d76dce6d9cef1aa88dab2bd41a9dbdf26e80098d,
matching the R5 receipt artifact, the worktree, and the assembly
copy). The history below is kept for the record.

## What happened (rounds 1–4, before the fix)

| Round | Provider | Result |
|---|---|---|
| R1 | deepseek | 7/8 tests — cpu_ticks 111 vs expected 300 |
| R2 | nvidia | 2/8 tests |
| R3 | deepseek | E0765 unterminated string (fixture literal) |
| R4 | deepseek | E0765 again (same pathology) |

## Diagnosis (verified from receipts + worktree source)

Two stacked defects:

1. **Spec gap in workorder goal 3's fixture example.** The stat-line
   example `"123 (my proc (x)) S 1 2 3 4 5 6 7 8 9 10 11 100 200 …"`
   has ELEVEN filler numbers, so per the pinned token rule
   (utime=tokens[11], stime=tokens[12]) cpu_ticks=111 — but the test
   expects 300. R1 failed exactly this way (left 111, right 300).
2. **Generation pathology (R3, R4).** DeepSeek emits the stat-line
   fixture as one string literal with hundreds of trailing `0`
   fields and never closes the quote -> E0765. The worker's repair
   round did not fix it either time. The goal's `"…"` ellipsis
   invites the model to expand the line.

## What was done

- The JOB COPY of the workorder
  (`~/workspace/organelle/factory/jobs/factory-remediator/workorder.txt`)
  was amended before the parent's 05:11 CST no-edit instruction:
  the stray `11 ` was deleted from the example (sha
  `a578c450…` -> `a12650cd…`). Documented in
  `WORKORDER-AMENDMENT.md` in the job dir. The canonical signed
  copy (`~/workspace/factory-remediator/workorder.txt`) is
  UNTOUCHED (sha `a578c450fead6ae75f1a77ab0ae064a0762a003e17b01a94688a5b97b3cb12c6`).
  The fix propagated (R4 fixture has 10 fillers) but R4 still
  failed on defect 2.
- The factory loop for u3 was STOPPED after R4: the parent forbids
  further resets, and two identical E0765 failures mean blind retry
  is futile.

## Proposed fix (for the parent to apply to the signed workorder + re-sign)

Pin the fixture VERBATIM with no `"…"` ellipsis — a complete,
closed string literal the model copies rather than expands, with
the token counts matching the pinned rule (utime=tokens[11],
stime=tokens[12], cpu_ticks=300).

## Placeholder in this crate

`src/u3.rs` is a LABELED PLACEHOLDER, not a factory unit: pinned
API signatures verbatim from workorder goal 3; `/proc` functions
return `ProcError::Io("u3 placeholder — factory unit pending
(0/4), see BLOCKED.md")`; `cpu_delta` is implemented per the
pinned pure rule. Test `placeholder_u3_not_factory_built`
DELIBERATELY FAILS so `cargo test` stays red until the real u3
lands. Do not claim green overall while it fails.

## Impact

Without real u3, `liveness` always errors, so `check`/`repair` on
any non-trivial job reports UNKNOWN liveness and refuses to plan
(fail-closed, SPEC §5.8). The CLI, the WO-CR-02 guard, and D6
verification are compile-verified but cannot scan a live job
end-to-end until u3 lands.
