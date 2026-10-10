#!/usr/bin/env python3
"""factory Tier B adapter — thin JSON-lines bridge into the organelle host.

The host's unix-socket surface spawns this script and speaks JSON-lines:
  in:  {"organelle": "fw|fj", "op": "<op>", "input": {...}}
  out: {"ok": true, "output": {...}} | {"ok": false, "error": "..."}

Computation stays in Python (workers/worker.py + workers/worktree.py for fw,
ui/jobs.py for fj); authority, receipts, kill, and envelopes are enforced by
the organelle-host. Tier A units (fx, fa) are native Rust and are NOT served
by this adapter.

Provider-gated ops (fw.run_assignment) call the real provider adapters — no
mock, no faked result. When the provider is unreachable the adapter returns
an honest error.
"""
from __future__ import annotations

import json
import os
import sys
import traceback
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO / "workers"))
sys.path.insert(0, str(REPO / "ui"))

_DISPATCH: dict[tuple[str, str], object] = {}


def handler(organelle: str, op: str):
    def deco(fn):
        _DISPATCH[(organelle, op)] = fn
        return fn

    return deco


def _fail(msg: str) -> dict:
    return {"ok": False, "error": msg}


# ─── factory-worker (fw) — workers/worker.py + workers/worktree.py ─────────

import worker as _worker  # noqa: E402
import worktree as _worktree  # noqa: E402


@handler("fw", "run_assignment")
def _fw_run(inp: dict) -> dict:
    assignment = inp.get("assignment")
    if not isinstance(assignment, dict):
        return _fail("input.assignment must be an object")
    try:
        return {"receipt": _worker.run_assignment(assignment)}
    except Exception as exc:
        # Honest failure: provider down, bad assignment, timeout — never faked.
        return _fail(f"run_assignment failed: {exc}")


@handler("fw", "build_prompt")
def _fw_prompt(inp: dict) -> dict:
    assignment = inp.get("assignment")
    if not isinstance(assignment, dict):
        return _fail("input.assignment must be an object")
    return {"prompt": _worker.build_prompt(assignment)}


@handler("fw", "worktree_create")
def _fw_wt_create(inp: dict) -> dict:
    unit_id = inp.get("unit_id")
    if not unit_id:
        return _fail("missing required input: unit_id")
    try:
        return {"path": _worktree.create(unit_id)}
    except Exception as exc:
        return _fail(f"worktree_create failed: {exc}")


@handler("fw", "worktree_collect")
def _fw_wt_collect(inp: dict) -> dict:
    path = inp.get("path")
    if not path:
        return _fail("missing required input: path")
    try:
        return {"artifacts": _worktree.collect(path)}
    except Exception as exc:
        return _fail(f"worktree_collect failed: {exc}")


@handler("fw", "worktree_destroy")
def _fw_wt_destroy(inp: dict) -> dict:
    path = inp.get("path")
    if not path:
        return _fail("missing required input: path")
    try:
        return _worktree.destroy(path, keep_on_failure=bool(inp.get("keep_on_failure", False)))
    except Exception as exc:
        return _fail(f"worktree_destroy failed: {exc}")


# ─── factory-jobs (fj) — ui/jobs.py ────────────────────────────────────────

import jobs as _jobs  # noqa: E402


@handler("fj", "input_hash_of")
def _fj_hash(inp: dict) -> dict:
    text = inp.get("text")
    if not isinstance(text, str):
        return _fail("input.text must be a string")
    return {"input_hash": _jobs.input_hash_of(text)}


@handler("fj", "create_job")
def _fj_create(inp: dict) -> dict:
    text = inp.get("work_order_text")
    if not isinstance(text, str):
        return _fail("input.work_order_text must be a string")
    job_id, input_hash = _jobs.create_job(text)
    return {"job_id": job_id, "input_hash": input_hash}


@handler("fj", "append_progress")
def _fj_progress(inp: dict) -> dict:
    if not inp.get("job_id") or "line" not in inp:
        return _fail("missing required input: job_id/line")
    _jobs.append_progress(inp["job_id"], inp["line"])
    return {"appended": True}


@handler("fj", "mark_done")
def _fj_done(inp: dict) -> dict:
    if not inp.get("job_id") or "exit_code" not in inp:
        return _fail("missing required input: job_id/exit_code")
    _jobs.mark_done(inp["job_id"], int(inp["exit_code"]))
    return {"marked": True}


@handler("fj", "get_status")
def _fj_status(inp: dict) -> dict:
    if not inp.get("job_id"):
        return _fail("missing required input: job_id")
    return {"status": _jobs.get_status(inp["job_id"])}


@handler("fj", "collect_bundle")
def _fj_bundle(inp: dict) -> dict:
    if not inp.get("job_id"):
        return _fail("missing required input: job_id")
    return {"bundle": _jobs.collect_bundle(inp["job_id"])}


@handler("fj", "list_jobs")
def _fj_list(inp: dict) -> dict:
    return {"job_ids": _jobs.list_job_ids()}


# ─── main loop ─────────────────────────────────────────────────────────────

def serve_one(line: str) -> dict:
    try:
        req = json.loads(line)
    except json.JSONDecodeError as exc:
        return _fail(f"bad JSON: {exc}")
    key = (req.get("organelle"), req.get("op"))
    fn = _DISPATCH.get(key)
    if fn is None:
        return _fail(f"unknown organelle/op: {key[0]}/{key[1]} (Tier A units fx/fa are native, not served here)")
    try:
        out = fn(req.get("input", {}) or {})
    except Exception:
        return _fail(f"adapter exception: {traceback.format_exc(limit=3)}")
    if isinstance(out, dict) and out.get("ok") is False and "error" in out:
        return out  # honest backend error, pass through
    return {"ok": True, "output": out}


def main() -> None:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        sys.stdout.write(json.dumps(serve_one(line)) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
