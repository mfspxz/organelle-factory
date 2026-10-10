# Organelle Factory Scheduler — Pipeline

Crate `organelle-factory` (`factory/scheduler/`). 95% deterministic
infrastructure, 5% generative work. No judge LLM, no elaborate planner.
Same input → same units, same queue order, same wiring. Always.

## Flowchart

```mermaid
flowchart TD
    WO["work order.txt<br/>numbered goals + RULES: / TYPES: / WIRING:"]
    P["parse<br/>deterministic, no LLM"]
    WO --> P

    P --> PT["partition<br/>one WorkUnit per goal<br/>id=u{n}, struct name, TypeRefs, ceilings"]
    PT --> Q["queue: state.json<br/>FIFO, atomic rewrite per transition<br/>pending → running → done/failed"]

    Q --> D{"dispatch<br/>up to --parallel N per round<br/>round-robin: deepseek → nvidia → gemini"}

    D --> I["isolate<br/>worktree per unit<br/>worktree.py → git worktree → mkdir<br/>never destructive, never outside workdir"]
    I --> A["assignment.json<br/>bounded envelope: goal, struct,<br/>trait skeleton, TypeRefs, rules,<br/>constraints, provider, timeout,<br/>test_cmd, input_hash"]
    A --> G["generate<br/>python3 worker.py --assignment … --out …<br/>subprocess, hard timeout"]
    G --> T["test<br/>worker runs test_cmd in worktree"]
    T --> C["collect<br/>receipt.json validated<br/>artifacts confined to workdir"]
    C --> Q

    Q -->|"all done"| AS["compose: assembly/<br/>copy u{n}.rs → src/<br/>generate lib.rs: pub mods +<br/>build() -> Composed<br/>sequential 0→1→2… or WIRING:<br/>type-compatible edges only"]
    AS --> CT["cargo test in assembly/<br/>hard timeout"]
    CT -->|"pass"| R["receipts/<br/>composition.json {units, test_pass,<br/>plan_hash, input_hash, unit_hashes}<br/>test_results.json {passed, failed}"]
    CT -->|"fail"| F["exit 1"]
    R --> OK(["exit 0"])
    Q -->|"any failed"| F
```

## Stage contracts

| Stage | Input | Output | Determinism proof |
|---|---|---|---|
| parse | work order bytes | `{title, rules, goals, types, wiring}` | byte-identical re-parse |
| partition | WorkOrder | `Vec<WorkUnit>` (`u{n}`) | JSON of units compared across runs |
| queue | units | `state.json` | FIFO `pending_ids`, atomic temp+rename |
| dispatch | pending unit | worktree + `assignment.json` + receipt | provider = `PROVIDERS[i % 3]` in FIFO order |
| generate | assignment | `<id>.rs` + receipt `{unit_id, provider, valence, artifacts[{path, sha256}], test_pass}` | worker-owned |
| compose | all receipts | `assembly/` + `build() -> Composed` | `plan_hash` = sha256 over artifact hashes in goal order |
| finish | assembly | `receipts/composition.json`, `test_results.json`, exit 0 | re-run → identical `plan_hash` |

## Provenance

- `--input-hash <hex>`: sha256 of the raw work-order bytes, supplied by the
  caller. Written into every `assignment.json` as `input_hash`; the worker
  layer copies it into each unit receipt.
- Composition receipt carries `input_hash` plus `unit_hashes`:
  `[{unit_id, receipt_hash}]` where `receipt_hash` = sha256 of that unit's
  receipt file bytes.
- API-server receipt layout under `--workdir <jobdir>`:
  - unit receipts → `<jobdir>/receipts/units/<unit_id>.receipt.json`
  - composition receipt → `<jobdir>/receipts/composition.json`
  - test summary → `<jobdir>/test_results.json` as `{passed, failed}`
  - raw work order → `<jobdir>/workorder.txt` (idempotent)
- Progress lines to stdout are flushed per line for SSE tailing.

## Resource & safety rules

- Workers get hard ceilings (`max_files`, `max_lines`) inside the assignment.
- Every subprocess (worker, `cargo test`, worktree helpers) runs under a hard
  timeout and is killed on expiry.
- All paths are validated to stay under `--workdir`; artifacts outside it are
  rejected.
- Never destructive git ops: no reset/stash/clean; worktrees are only created,
  never removed by the scheduler.
- Library code: `thiserror`/`anyhow`-style typed errors, no `unwrap`.

## Honest security bounds (R-2, 2026-10-10)

The worktree scope-enforcement (`realpath` + prefix containment in
`worker.py`/`worktree.py`) is a **write-scope, not an execution
sandbox.**

- CATCHES: symlink/realpath escapes on the write path; `unit_id` →
  module-name injection (identifier validated); any write landing
  outside the worktree.
- DOES NOT CATCH: malicious generated code executed via `test_cmd`.
  Build scripts, proc macros, and `#[test]` bodies run with the
  worker's full privileges — a hostile unit can write outside the
  worktree and access network/processes at TEST time.
- Bound frozen: nothing here claims generated units are sandboxed.
  Structural answer (queued, not claimed): run `test_cmd` under a real
  sandbox (LiteBox-style). Full disposition in
  `~/workspace/organelle/factory/AUDIT-APPLICATION.md`.
