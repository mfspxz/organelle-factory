# Factory worker: Python → Rust port (TASK 4 Phase E)

The headless factory worker is 100% Rust. The Python files
(`workers/worker.py`, `workers/worktree.py`, `workers/adapters/`) stay in
place as reference/archive — unmodified by this port — but nothing
invokes them anymore.

## Layout

| Python | Rust |
|---|---|
| `workers/worker.py` (501) | `scheduler/src/worker/mod.rs` |
| `workers/worktree.py` (139) | `scheduler/src/worker/worktree.rs` |
| `workers/adapters/_http.py` (94) | `scheduler/src/worker/adapters/http.rs` |
| `workers/adapters/_limits.py` (65) | `scheduler/src/worker/adapters/limits.rs` |
| `workers/adapters/deepseek.py` (41) | `scheduler/src/worker/adapters/deepseek.rs` |
| `workers/adapters/gemini.py` (105) | `scheduler/src/worker/adapters/gemini.rs` |
| `workers/adapters/nvidia.py` (42) | `scheduler/src/worker/adapters/nvidia.rs` |
| `workers/adapters/__init__.py` (18) | `scheduler/src/worker/adapters/mod.rs` |
| `workers/test_workers.py` (271) | `scheduler/tests/worker_tests.rs` (34 tests) |

Binary: `scheduler/src/bin/factory-worker.rs`, built next to
`organelle-factory` in the same target dir/profile. The scheduler
(`dispatch.rs`) resolves it exe-relative — no Python fallback anywhere.

## Contract (byte-compatible with the Python)

- CLI: `factory-worker --assignment assignment.json --out receipt.json`
- Exit codes: 0 = Positive, 1 = Negative, 2 = worker error (no receipt)
- Receipt JSON: pretty-printed, keys sorted, trailing newline
  (same bytes as `json.dump(..., indent=2, sort_keys=True)` except
  non-ASCII is raw UTF-8 where Python escapes it; parsed JSON identical)
- `build_prompt`, `build_repair_prompt`, `contract_definitions`:
  byte-identical, proven by golden tests against fixtures captured once
  from the Python (`scheduler/tests/fixtures/`, capture script was
  throwaway `/tmp/capture-fixtures.py`)
- `ensure_derives` / `ensure_serde_import` / `scoped_write` /
  `setup_test_crate`: byte-identical on 12 + 1 + 1 golden cases
- Rate limiting: same sliding-window semantics, same `quotas.json`
  (deepseek 30, gemini 10, nvidia 39 RPM)
- Timeout: same process-group kill, exit code 124
- Credentials: same mechanism — authd unix-socket `hsurr:*` surrogates
  (reimplemented in Rust, no Python helper), gemini primary key still
  the keyman file `~/workspace/keys/ROUTER_KEY`. Never logged.

## Deliberate divergences

1. `destroy` runs plain `git worktree remove`, never `--force` (the
   Python used `--force`; standing no-destructive-git-ops order).
2. `build_prompt` failing (contracts file unreadable) yields a Negative
   receipt instead of an uncaught traceback with no receipt.
3. JSON bool for `timeout_secs` is rejected (Python's
   `isinstance(True, int)` accepts it).
4. `elapsed_secs` rounds half-away-from-zero; Python `round` is
   half-even. Last digit of a timing can differ.
5. Test output decodes lossy UTF-8; Python `text=True` raises on
   undecodable bytes.
6. `max_tokens` must be an integer (or numeric string); Python would
   crash with a traceback on other types.
7. ureq's global timeout is a true deadline; Python's `urlopen`
   timeout is per-socket-operation. The Rust bound is stricter.

## TLS note (found during the proof run)

The sandbox egress proxy MITMs TLS with a local CA in the system bundle
(`SSL_CERT_FILE=/run/hatch/egress-tls/ca-bundle.pem`). WebPKI roots
alone reject it (`UnknownIssuer`), so the worker uses ureq's
`platform-verifier` feature (`RootCerts::PlatformVerifier`), which reads
the system store exactly like Python's urllib/OpenSSL. Verification
stays fully enabled — this is not a bypass.

## Equivalence proof

- Direct binary run, DeepSeek, demo u1 assignment:
  exit 0, Positive, 7 generated tests pass, 43.4 s
  (receipt `/tmp/rust-proof-direct-receipt.json`,
  worktree `worktrees/rust-proof-u1`)
- Full scheduler job `jobs/rust-worker-proof-2/` (3 units, parallel 3,
  `FACTORY_PROVIDERS=deepseek,nvidia`): u1 deepseek Positive (5 tests),
  u3 deepseek Positive (6 tests), u2 nvidia failed — see provider notes.
- Full scheduler job `jobs/rust-worker-proof-3/` (3 units, parallel 3,
  `FACTORY_PROVIDERS=deepseek`): all Positive + assembly green.
- Receipt shape: field sets identical to current Python receipts
  (verified against `jobs/etl-wire-phase-15` receipts; `input_hash`
  appears exactly when the assignment carries it). First artifact
  (`.gitignore`) hashes byte-identical, proving `collect` equivalence.

## Provider notes (2026-11-19, both verified live, both provider-side)

- **gemini lane DEAD**: the ai-router's backend model
  `openai/gpt-oss-20b` reached end-of-life 2026-11-18T08:00:00Z; every
  router call returns HTTP 410. The Python adapter fails identically.
  Use `FACTORY_PROVIDERS=deepseek,nvidia` until the router is re-laned.
- **nvidia lane DEGRADED for long generations (2026-11-19)**: long
  non-streaming calls die at ~4 min with the connection closed
  mid-response — Rust: `peer closed connection without sending TLS
  close_notify`; Python: `http.client.RemoteDisconnected` (and the
  Python worker CRASHES with no receipt — the exception escapes its
  `except URLError`; the Rust worker writes a proper Negative receipt).
  Short calls work (9.7 s round trip proven). The ETL jobs got 111
  nvidia Positives, so this is a right-now degradation, not a port
  defect. Suspected cause: queueing + a ~4 min idle/server-side kill
  on non-streaming requests. Recommended fix (out of scope for this
  port): stream (`stream: true`, SSE) so bytes flow during generation.

## Tests

`cargo test` in `scheduler/`: 88 tests, 0 failures
(40 lib incl. dispatch with shell-script fake workers, 10 organelle,
4 pipeline, 34 worker incl. 6 golden tests).
