# factory-remediator

The factory's own doctor: detects drift, classifies failures, plans
repairs, and (when armed) executes bounded repairs against organelle
factory jobs. Dry-run is the default. Built by the factory itself
(8/8 units factory-built; u3 landed round 5 — see BLOCKED.md).

Spec: `~/workspace/factory-remediator/SPEC.md`
Work order: `~/workspace/factory-remediator/workorder.txt`
Component research: `~/workspace/factory-remediator/COMPONENT-RESEARCH.md`

## Layout

- `src/u1.rs`–`src/u8.rs` — the factory-built units (all 8 real;
  u3 landed round 5, 2026-11-20).
- `src/lib.rs` — `build() -> Composed` assembly (step5 shape).
- `src/main.rs` — the thin CLI (lane-written): scan, plan, execute,
  D6 receipt verification, WO-CR-02 guarded kill path.
- `tests/cli.rs` — integration tests (arming matrix, check exits,
  verify behaviour).
- `guard.sh` — one daemon cycle (heartbeat + sweep), invoked by
  eventd/hook. No internal timer, ever.
- `config.example.json` — copy to a real config; `key_path` is a
  PLACEHOLDER and must be replaced with the real key path by the
  operator. Never commit a real key path into this file.

## Commands

```
factory-remediator --config <config.json> <command> [args]
  check --job <name>     scan one job (detect + plan + report, NEVER executes)
  sweep                  scan all jobs (detect + plan + report)
  repair --job <name>    scan + execute the plan when armed (dry-run otherwise)
  verify --job <n> --unit <u>  D6 receipt verification (Tier 1 + Tier 2)
  daemon                 heartbeat touch + one sweep cycle (no internal timer)
```

Every command prints ONE JSON result line on stdout and exits:
0 = clean, 2 = attention needed, 1 = usage/operator error,
3 = environment error.

## Arming

Armed mode requires BOTH `--armed` AND the ARMED file
(`~/workspace/factory-remediator/ARMED`, overridable with
`--armed-file` for tests). Either missing -> dry-run. The build
lane does NOT create the ARMED file and does NOT run armed.

`check` / `sweep` / `daemon` never execute repairs even when
armed. Only `repair` executes, and only when armed.

## Bounds (SPEC §5)

- Max 3 repairs per job per 24h; max 1 scheduler kill per job per
  24h; max 500MB freed per job per sweep; max 1 redispatch per unit
  per day. Counters live in `state/counters.json` (crash-safe:
  temp + fsync + rename + read-back).
- Never reconcile under a live scheduler (SPEC §5.2): the scheduler
  is re-checked dead at execution time.
- Never a 4th concurrent scheduler (3-job cap).
- No repair is retried in the same sweep after a failure.
- Kill path: see below.

## WO-CR-02 guard (component research F-1/F-2)

The scheduler runs in its LAUNCHER's process group (plain Popen,
no start_new_session; the scheduler never setsid's). A
`kill(-pgid)` on a scheduler's pgid would kill the launcher's whole
group. So the kill path NEVER kills a group unless `pgid == pid`
(the target is its own group leader). Otherwise: single-pid kill +
alert. Workers are enumerated FIRST (exe-link == factory-worker AND
`--workdir` attribution or ppid chain) and each worker's group gets
the same guard. Bounded 60s wait for workers to exit; persisting
workers -> alert, NO relaunch.

The guard reads `/proc/<pid>/stat` field 5 (pgrp) and field 4
(ppid) directly in main.rs — u3's `ProcInfo` has no pgrp/ppid
fields, so the guard cannot be implemented via u3's API.

**Kill-trigger limitation:** the kill path is implemented and
unit-tested, but no pipeline in this build can produce a
diagnosed-stuck verdict yet — D3 stuck detection needs the
prior-proc-snapshot ledger (F-3 / WO-CR-04, rework-lane scope).
There is deliberately no manual/forced kill flag.

## Receipt verification (D6, SPEC §4.2)

`verify` runs Tier 1 (deterministic direct `cargo test` re-run in
the unit worktree, 600s, per-job `CARGO_TARGET_DIR`) as the
primary gate, then Tier 2 (adv-verifier on the adapted
done.json-shaped envelope). Shape-only rejects
(COMMIT_UNATTESTED / TEST_UNATTESTED) are NON-substantive — Tier
1's verdict stands. Substantive rejects (SIGNATURE_INVALID,
TEST_EXIT_MISMATCH, EVIDENCE_MISSING, ...) mean re-dispatch.
Tier 1 is skipped honestly when available RAM < 1GB.

## Known limitations (recorded, not hidden)

- u3 RESOLVED 2026-11-20T11:49Z (round 5, 8/8): liveness works;
  `check`/`repair` scan live jobs. History in BLOCKED.md.
- Planner input lacks `scheduler_count` and `last_repair_ts`
  (F-3); per-job scheduler attribution is pending WO-CR-05, so
  estate-wide liveness is an approximation.
- `SwitchTargetDir` only affects the assembly test run: the worker
  computes `CARGO_TARGET_DIR` internally from the worktree name and
  overwrites the launch env for unit test runs (verified
  2026-11-20, worker/mod.rs:1114).
- Relaunch is BLOCKING (u8's only spawn path waits for exit).
  Detached relaunch is WO-CR-03 (rework scope).
- u5's output struct is `RepairPlanOutput`, not `RepairPlan` (the
  workorder named both the organelle struct and the output struct
  `RepairPlan`; the generator renamed the output).
- Key missing + dry-run = DRY-RUN-UNSEALED (plans + ledger only,
  no sealed receipts, per GAP-FR-004). Key missing + armed =
  exit 1, fail-closed.

## Building / testing

```
export PATH="$HOME/.cargo/bin:$PATH"
CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=~/workspace/organelle/factory/shared-target/remediator-build cargo test
```

Check `free` first; never OOM the box. Expected: all green.
