# factory — organelle mapping decisions

Wave 4b-1, corrected doctrine: decompose the DETERMINISTIC ORGANELLE FACTORY's
ACTUAL capability units, map-or-design per unit, justified. No blind templating.
(Prior worker wrote a `factory-plan` spec only; this wave built the real units.)

The factory is Zack's 95/5 build system (2026-10-09 work order): dev prompt with
numbered goals → deterministic split → isolated LLM workers → assemble into
progressively larger organelles. Components: `scheduler/` (Rust pipeline),
`workers/` (Python worker layer), `ui/` (Python access layer).

## Capability units found

| Unit | Source | Ops | Tier | Decision |
|---|---|---|---|---|
| factory-dispatch | `scheduler/src/` — `dispatch.rs` (dispatch_round), `parser.rs`, `partition.rs`, `state.rs` | plan, dispatch_round, queue_status | A | **Bespoke** (`fx`). Deterministic FIFO dispatch with provider round-robin, isolated worktrees, hard timeouts, and a crash-safe persisted queue. No ref organelle dispatches work to LLM workers. |
| factory-assemble | `scheduler/src/assemble.rs` | preview, assemble | A | **Bespoke** (`fa`). Collects unit sources → generates `build() -> Composed` wiring → `cargo test` → `plan_hash` receipt. Assembly-of-organelles is the factory's own thesis; no ref organelle does it. |
| factory-worker | `workers/worker.py` + `worktree.py` + `adapters/` | run_assignment, build_prompt, worktree_create, worktree_collect, worktree_destroy | B | **Bespoke** (`fw`). Bounded assignment → provider adapter → scope-enforced write → test_cmd → receipt. The lifecycle + receipt is the computation, not the raw inference call. |
| factory-jobs | `ui/jobs.py` | input_hash_of, create_job, append_progress, mark_done, get_status, collect_bundle, list_jobs | B | **Bespoke** (`fj`). Genesis-hash job store with atomic writes and hash-chained bundles. Domain job lifecycle, not generic kv. |

Tier A units are native `organelle_host::Organelle` impls in
`scheduler/src/organelle.rs` (thin wrappers; computation untouched in the
pipeline modules). Tier B units are served by `organelles/adapter.py`
(JSON-lines stdin/stdout bridge, diogenes pattern); authority, receipts, kill,
and envelopes are enforced by the host.

## Deliberate exclusions

- `src/lib.rs` (repo-root crate): **vestige**. An earlier, smaller
  implementation of parse/classify superseded by `scheduler/src/*` (the live
  pipeline: `ui/*.py` shells to `scheduler/target/release/organelle-factory`,
  and nothing depends on the root crate). Not an independently callable unit
  in the live path. Left in place (archive-don't-delete), documented here.
- `ui/server.py` + `ui/mcp_server.py`: **facades**. Thin REST/SSE/MCP
  composition surfaces delegating to `jobs.py` + the scheduler binary —
  no new capability contract (same reasoning as the lanectl CLI exclusion).
- `demo-job/`, `demo-job2/`: fixtures. `jobs/` (empty), `worktrees/`:
  runtime scratch. Scratch/fixture dirs are excluded, not Tier C.
- `workers/adapters/quotas.json`: config, not computation.

## Reference-organelle check (all 12 considered)

- `ref-model-call` (`mc`): considered for the worker's LLM edge. **Rejected.**
  The worker's computation is the bounded lifecycle (assignment envelope →
  factory quota/timeout policy → scope-enforced write → test_cmd → receipt);
  the raw inference call is one sub-step. (Contrast mneme, which adopted `mc`
  because its router's whole job *was* inference failover.)
- `ref-kv-store`: `jobs.py` is a domain job-lifecycle store (genesis hash →
  progress → bundle), not generic key-value.
- `ref-ledger-append`: job bundles are domain artifacts with hash-chained
  provenance, not JSONL ledger lines.
- `ref-hash-seal`: `input_hash_of` is one op of `fj`, not a unit.
- `ref-file-cas`, `ref-text-transform`, `ref-http-fetch`, `ref-scrape-extract`,
  `ref-json-validate`, `ref-time-oracle`, `ref-geo-point`, `ref-notify`:
  no overlap with any unit.
- Verdict: 4 bespoke organelles (2 native, 2 surface-adapted), 0 adoptions.

## Execution facts

- Authority: `dispatch_round` requires `factory.dispatch`; `assemble` requires
  `factory.assemble`; `fw` mutating ops require `factory.worker`; `fj` mutating
  ops require `factory.jobs`. Write/ExternalEffect without a capability is
  INVALID — the host refused registration otherwise (proven by tests).
- Valence: all four Candidate (subprocess spawning / LLM-generated code /
  stateful stores). No valence inflation: `plan`, `build_prompt`,
  `input_hash_of` are pure but live on Candidate organelles.
- Secrets: none in manifests. Provider keys live in the worker layer's process
  env (adapters read env at call time); manifests say `env-only`, never values.
- Kill: suspend-first. Dispatch queue is checkpointable via `<workdir>/state.json`
  (atomic temp+rename on every transition — crash-safe by design); worker
  subprocesses die on hard timeouts; kill always emits the host's final receipt.
- Codons `fx fa fw fj`: unique workspace-wide — grep over all
  `*/organelles/*.manifest.json` (167 files) + the 12 ref codons
  (`fc gp hf hs jv kv la mc nt se to tt`), checked 2026-10-10. No collisions.

## Tests

- `cargo test --offline` in `scheduler/`: **54/54 green**
  (40 pre-existing unit + 4 pipeline + 10 new organelle tests:
  `rust_manifests_match_static_json`, register→plan→verify_chain,
  fail-closed dispatch without capability, honest dispatch with grant
  (Failed outcome — no worker layer in sandbox, never faked),
  queue_status reads persisted state, assemble preview + honest error path,
  suspend/kill receipts, unknown-op denial).
- `pytest workers/test_workers.py`: **15/15 green** (unchanged).
- Adapter smoke (live, 2026-10-10): `fj/input_hash_of`, `fj/create_job`,
  `fw/build_prompt` 3/3 green; unknown organelle/op honestly rejected.
  `fw/run_assignment` routes correctly; the live LLM path is covered by the
  existing mock-adapter suite (provider calls need keys + network).
- All 4 manifests validate against `organelles/manifest-json-schema.json`.

## Commit note

Migration-scoped commit: `organelles/`, `scheduler/src/organelle.rs`,
`scheduler/tests/organelle_tests.rs`, and the wiring edits to
`scheduler/src/lib.rs` + `scheduler/Cargo.toml`/`Cargo.lock` only.
`scheduler/{main,parser,partition,state,dispatch,assemble}.rs`, `ui/`,
`demo-job/`, and the pre-existing `workers/worker.py` modification remain
uncommitted builder work — untouched by this commit.
