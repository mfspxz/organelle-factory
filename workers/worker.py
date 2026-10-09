#!/usr/bin/env python3
"""Factory worker: execute one bounded work unit in an isolated worktree.

Usage:
    python3 worker.py --assignment assignment.json --out receipt.json

Assignment JSON:
    {
      "unit_id": "count-words",
      "goal": "Count word frequencies ...",
      "struct_name": "CountWords",
      "trait_skeleton": "pub struct CountWords; ...",
      "type_refs": {"inputs": ["%global:Text"], "outputs": ["%global:WordCounts"]},
      "worktree": "/home/hatch/workspace/organelle/factory/worktrees/count-words",
      "provider": "nvidia",
      "timeout_secs": 300,
      "test_cmd": "cargo test --release",
      "max_tokens": 2048            # optional
    }

The worker builds a bounded prompt, calls the provider adapter (hard
timeout, raises on failure), writes the generated code to
<worktree>/src/<unit_id>.rs (scope-enforced: any path escaping the
worktree is rejected), runs test_cmd with a hard timeout, collects
artifacts, and writes a receipt.

Exit codes: 0 = valence Positive, 1 = valence Negative, 2 = worker error
(unusable assignment; no receipt written).
"""
from __future__ import annotations

import argparse
import json
import os
import re
import signal
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import worktree as worktree_mod  # noqa: E402
from adapters import AdapterError, RateLimited, get as get_adapter  # noqa: E402

REQUIRED_FIELDS = {
    "unit_id": str,
    "goal": str,
    "struct_name": str,
    "trait_skeleton": str,
    "type_refs": dict,
    "worktree": str,
    "provider": str,
    "timeout_secs": int,
    "test_cmd": str,
}

_UNIT_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$")
_STRUCT_RE = re.compile(r"^[A-Za-z][A-Za-z0-9_]*$")


def load_assignment(path: str) -> dict:
    try:
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, json.JSONDecodeError) as e:
        raise ValueError(f"cannot load assignment {path}: {e}") from e
    if not isinstance(data, dict):
        raise ValueError("assignment must be a JSON object")
    for field, kind in REQUIRED_FIELDS.items():
        if field not in data:
            raise ValueError(f"assignment missing required field: {field}")
        if not isinstance(data[field], kind):
            raise ValueError(
                f"assignment field {field!r} must be {kind.__name__}, "
                f"got {type(data[field]).__name__}"
            )
    if not _UNIT_ID_RE.match(data["unit_id"]):
        raise ValueError(f"invalid unit_id {data['unit_id']!r}")
    if not _STRUCT_RE.match(data["struct_name"]):
        raise ValueError(f"invalid struct_name {data['struct_name']!r}")
    type_refs = data["type_refs"]
    for key in ("inputs", "outputs"):
        if key not in type_refs or not isinstance(type_refs[key], list):
            raise ValueError(f"assignment type_refs must contain list {key!r}")
    if data["timeout_secs"] < 1:
        raise ValueError("timeout_secs must be >= 1")
    return data


def build_prompt(assignment: dict) -> str:
    """Bounded prompt: goal + skeleton + hard constraints. Nothing else."""
    type_refs = assignment["type_refs"]
    inputs = ", ".join(type_refs["inputs"]) or "(none)"
    outputs = ", ".join(type_refs["outputs"]) or "(none)"
    return (
        "You are implementing ONE organelle in the organelle-core framework.\n"
        "Implement the Organelle trait EXACTLY as specified below. Output ONLY "
        "the complete Rust source code for the file, no prose, no markdown fences.\n"
        f"\nGOAL: {assignment['goal']}\n"
        f"\nThe struct MUST be named exactly: {assignment['struct_name']}\n"
        f"\nDeclared input TypeRefs (membrane must accept exactly these, in order): {inputs}\n"
        f"Declared output TypeRefs (must produce exactly these, in order): {outputs}\n"
        "\nTrait skeleton (fill in; keep every signature identical):\n"
        f"{assignment['trait_skeleton']}\n"
        "\nHARD RULES:\n"
        "- Implement `organelle_core::Organelle` for the struct with the exact TypeRefs above.\n"
        "- No network access. No filesystem access except where the goal requires it.\n"
        "- Dependencies available: organelle-core, serde, serde_json, thiserror. Nothing else.\n"
        "- Deterministic: no timestamps, no randomness, no environment reads in outputs.\n"
        "- Include a #[cfg(test)] module with unit tests proving the behavior.\n"
        "- The code must compile under `cargo test` with no warnings treated as errors."
    )


def scoped_write(worktree_root: str, unit_id: str, code: str) -> str:
    """Write generated code into the worktree. Rejects any path escape."""
    root = worktree_mod._scoped(worktree_root)  # proves containment
    if not os.path.isdir(root):
        raise ValueError(f"worktree does not exist: {worktree_root!r}")
    src_dir = os.path.join(root, "src")
    os.makedirs(src_dir, exist_ok=True)
    target = os.path.realpath(os.path.join(src_dir, unit_id + ".rs"))
    if target != os.path.join(root, "src", unit_id + ".rs") or not target.startswith(
        root + os.sep
    ):
        raise ValueError(f"write target escapes worktree: {target!r}")
    with open(target, "w", encoding="utf-8") as f:
        f.write(code)
    return target


def run_tests(test_cmd: str, worktree_root: str, timeout_secs: int) -> tuple[int, str, bool]:
    """Run test_cmd in the worktree with a hard timeout.

    Returns (exit_code, combined_output, timed_out). Kills the whole
    process group on timeout so nothing lingers.
    """
    root = worktree_mod._scoped(worktree_root)
    proc = subprocess.Popen(
        test_cmd,
        shell=True,
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        start_new_session=True,
        executable="/bin/bash",
    )
    timed_out = False
    try:
        out, _ = proc.communicate(timeout=timeout_secs)
        code = proc.returncode
    except subprocess.TimeoutExpired:
        timed_out = True
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except (OSError, ProcessLookupError):
            pass
        out, _ = proc.communicate()
        code = 124
    return code, out or "", timed_out


def tail_lines(text: str, n: int = 20) -> list[str]:
    lines = text.splitlines()
    return lines[-n:] if len(lines) > n else lines


def run_assignment(assignment: dict) -> dict:
    t0 = time.monotonic()
    unit_id = assignment["unit_id"]
    provider = assignment["provider"]
    timeout_secs = assignment["timeout_secs"]
    max_tokens = int(assignment.get("max_tokens", 2048))
    receipt: dict = {
        "unit_id": unit_id,
        "provider": provider,
        "valence": "Negative",
        "artifacts": [],
        "test_pass": False,
        "test_tail": [],
        "elapsed_secs": 0.0,
    }

    # 1. Generate.
    try:
        adapter = get_adapter(provider)
    except KeyError as e:
        receipt["test_tail"] = [f"unknown provider: {e}"]
        receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
        return receipt
    try:
        code = adapter.generate(build_prompt(assignment), max_tokens, timeout_secs)
    except (AdapterError, RateLimited) as e:
        receipt["test_tail"] = [f"generate failed: {type(e).__name__}: {e}"[:2000]]
        receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
        return receipt
    if not code or not code.strip():
        receipt["test_tail"] = ["generate returned empty code"]
        receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
        return receipt

    # 2. Write (scope-enforced).
    try:
        written = scoped_write(assignment["worktree"], unit_id, code)
    except (ValueError, OSError, worktree_mod.WorktreeError) as e:
        receipt["test_tail"] = [f"scope-enforced write rejected: {e}"[:2000]]
        receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
        return receipt
    receipt["generated_file"] = os.path.relpath(written, assignment["worktree"])

    # 3. Test with hard timeout.
    exit_code, output, timed_out = run_tests(
        assignment["test_cmd"], assignment["worktree"], timeout_secs
    )
    receipt["exit_code"] = exit_code
    receipt["timed_out"] = timed_out
    receipt["test_tail"] = tail_lines(output, 20)
    receipt["test_pass"] = (exit_code == 0 and not timed_out)

    # 4. Collect artifacts.
    try:
        receipt["artifacts"] = worktree_mod.collect(assignment["worktree"])
    except worktree_mod.WorktreeError as e:
        receipt["test_tail"] = receipt["test_tail"] + [f"collect failed: {e}"[:500]]
        receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
        return receipt

    if receipt["test_pass"]:
        receipt["valence"] = "Positive"
    receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
    return receipt


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Factory worker: run one bounded unit.")
    ap.add_argument("--assignment", required=True, help="assignment JSON path")
    ap.add_argument("--out", required=True, help="receipt JSON output path")
    args = ap.parse_args(argv)

    try:
        assignment = load_assignment(args.assignment)
    except ValueError as e:
        print(f"worker: bad assignment: {e}", file=sys.stderr)
        return 2

    receipt = run_assignment(assignment)
    try:
        with open(args.out, "w", encoding="utf-8") as f:
            json.dump(receipt, f, indent=2, sort_keys=True)
            f.write("\n")
    except OSError as e:
        print(f"worker: cannot write receipt: {e}", file=sys.stderr)
        return 2
    return 0 if receipt["valence"] == "Positive" else 1


if __name__ == "__main__":
    raise SystemExit(main())
