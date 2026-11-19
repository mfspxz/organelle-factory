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
      "max_tokens": 32768            # optional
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


CONTRACT_TYPE_NAMES = (
    "SourceDoc", "ParsedDoc", "Chunk", "Extraction",
    "Entity", "Triple", "Embedding", "Batch",
)
CONTRACTS_SRC = "/home/hatch/workspace/ingest-etl/organelle-contracts/src/lib.rs"


def contract_definitions(type_refs: dict) -> str:
    """Authoritative contract struct definitions for units whose TypeRefs
    name a contract type. Workers MUST NOT guess field names/types: the
    2026-11-18 wiring wave-1 failures (phase-1 u4, phase-3 u2/u4/u6) were
    all guessed shapes (String vs Stage enum, Option vs String, &str vs
    i64). Only included when a contract type is actually referenced, so
    non-wiring jobs pay nothing."""
    names = {t.split(":")[-1] for t in type_refs["inputs"] + type_refs["outputs"]}
    if not names & set(CONTRACT_TYPE_NAMES):
        return ""
    with open(CONTRACTS_SRC) as f:
        src = f.read()
    return (
        "\nCONTRACT TYPE DEFINITIONS (authoritative — use these EXACT field "
        "names and types; do not guess, invent, or re-declare them):\n"
        "```rust\n" + src + "```\n"
    )


def build_prompt(assignment: dict) -> str:
    """Bounded prompt: goal + skeleton + hard constraints. Nothing else."""
    type_refs = assignment["type_refs"]
    inputs = ", ".join(type_refs["inputs"]) or "(none)"
    outputs = ", ".join(type_refs["outputs"]) or "(none)"
    contracts = contract_definitions(type_refs)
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
        f"{contracts}"
        "\nHARD RULES:\n"
        "- Implement `organelle_core::Organelle` for the struct with the exact TypeRefs above.\n"
        "- No network access. No filesystem access except where the goal requires it.\n"
        "- Dependencies available: organelle-core, organelle-contracts (shared pipeline types: SourceDoc, ParsedDoc, Chunk, Extraction, Entity, Triple, Embedding, Batch + State/Stage/EvidenceAnchor + stable_id), serde, serde_json, thiserror, sha2, hex, rusqlite (bundled SQLite, backup API enabled). Nothing else.\n"
        "- When a declared input/output TypeRef names a contract type (e.g. %global:Chunk), deserialize the TypedValue data into that contract struct with serde_json::from_value and serialize outputs with serde_json::to_value — never re-declare the contract struct yourself, and never pass contract data as untyped JSON strings.\n"
        "- Deterministic: no timestamps, no randomness, no environment reads in outputs.\n"
        "- Include a #[cfg(test)] module with unit tests proving the behavior.\n"
        "- The code must compile under `cargo test` with no warnings treated as errors.\n"
        "- EVERY struct and enum you define MUST carry #[derive(Debug, Clone, Serialize, Deserialize)]. No exceptions.\n"
        "- Write exactly ONE #[derive(...)] line per struct or enum — never two derive lines on the same item (duplicate derives are a compile error). If a struct holds a field that cannot be serialized (Arc<Mutex<_>>, channels, file handles, trait objects), keep the derive and mark that field #[serde(skip)] — never drop the derive to dodge the error.\n"
        "- The organelle struct named in the assignment MUST be a unit struct (no fields) that implements Organelle directly. Data it needs lives in separate plain structs with different names. Never name a data struct after the organelle, and never create a second `<Name>Organelle` struct — the assembler constructs the named struct with `Box::new(<Name>)`, which only works for a unit struct.\n"
        "\nREAL organelle_core API (use EXACTLY this; do not invent methods):\n"
        "- `pub struct TypedValue { pub type_ref: TypeRef, pub data: serde_json::Value, pub hash: String }`\n"
        "- `TypedValue::new(type_ref: TypeRef, data: serde_json::Value) -> TypedValue` (computes hash)\n"
        "- Read payload via `input.data`, NOT via invented accessors.\n"
        "- `pub struct TypeRef { pub layer: Layer, pub name: String }`; `TypeRef::new(layer, name)`.\n"
        "- `pub enum Layer { Global, Domain }`; `pub enum MutationClass { ReadOnly, Pure, Write }`.\n"
        "- `pub enum OrganelleError { MembraneRejected(String), ExecutionFailed(String), OutputInvalid(String), TypeMismatch { expected: String, got: String } }` — use EXACTLY these variants.\n"
    )



def ensure_serde_import(code: str) -> str:
    """Ensure `use serde::{Serialize, Deserialize};` is present.

    The derive guard adds derives; without the import they don't resolve.
    Insert after the last leading `use` line, else at the top.
    """
    if "use serde::" in code:
        return code
    lines = code.split("\n")
    insert_at = 0
    for i, line in enumerate(lines):
        s = line.strip()
        if s.startswith("use ") and not s.startswith("use serde"):
            insert_at = i + 1
        elif s and not s.startswith("//") and not s.startswith("use "):
            break
    lines.insert(insert_at, "use serde::{Deserialize, Serialize};")
    return "\n".join(lines)


def ensure_derives(code: str) -> str:
    """Ensure every pub struct/enum carries the serde derives.

    Providers intermittently miss derives despite prompt instructions.
    Mechanical fix: scan for type definitions lacking the derive and
    insert it. Idempotent.
    """
    lines = code.split("\n")
    out = []
    derive = "#[derive(Debug, Clone, Serialize, Deserialize)]"
    for line in lines:
        stripped = line.strip()
        if stripped.startswith("pub struct ") or stripped.startswith("pub enum "):
            j = len(out) - 1
            has_derive = False
            # Walk back over blank lines, attribute lines, and doc/comment
            # lines: a derive may sit above #[serde(...)] or doc comments
            # (2026-11-18: blank-only scan duplicated a derive and broke u1
            # with E0119). Any derive carrying Serialize in that run counts.
            while j >= 0:
                s = out[j].strip()
                if not s or s.startswith("#[") or s.startswith("///") or s.startswith("//"):
                    if "derive" in s and "Serialize" in s:
                        has_derive = True
                        break
                    j -= 1
                else:
                    break
            if not has_derive:
                indent = line[:len(line) - len(line.lstrip())]
                out.append(indent + derive)
        out.append(line)
    return "\n".join(out)


def scoped_write(worktree_root: str, unit_id: str, code: str) -> str:
    """Write generated code into the worktree. Rejects any path escape."""
    root = worktree_mod._scoped(worktree_root)  # proves containment
    if not os.path.isdir(root):
        raise ValueError(f"worktree does not exist: {worktree_root!r}")
    # Providers sometimes wrap code in markdown fences despite the prompt
    # saying not to. Strip them defensively — a fence is never valid Rust.
    stripped = code.strip()
    if stripped.startswith("```"):
        lines = stripped.split("\n")
        lines = lines[1:]  # drop opening fence
        if lines and lines[-1].strip().startswith("```"):
            lines = lines[:-1]  # drop closing fence
        code = "\n".join(lines)
    src_dir = os.path.join(root, "src")
    os.makedirs(src_dir, exist_ok=True)
    target = os.path.realpath(os.path.join(src_dir, unit_id + ".rs"))
    if target != os.path.join(root, "src", unit_id + ".rs") or not target.startswith(
        root + os.sep
    ):
        raise ValueError(f"write target escapes worktree: {target!r}")
    code = ensure_serde_import(ensure_derives(code))
    with open(target, "w", encoding="utf-8") as f:
        f.write(code)
    return target


def setup_test_crate(worktree_root: str, unit_id: str) -> None:
    """Make the worktree a coherent test crate for the generated unit.

    The worktree is a disposable per-unit checkout; its inherited Cargo.toml
    (if any) has repo-relative dep paths that break under worktrees. We
    write a minimal crate: absolute organelle-core path, lib.rs declaring
    the generated module. All writes scope-checked to the worktree.
    """
    root = worktree_mod._scoped(worktree_root)  # proves containment
    # Sanitize unit_id to a valid Rust module name (hyphens -> underscores).
    mod_name = unit_id.replace("-", "_")
    if not mod_name.replace("_", "").isalnum() or not mod_name[0].isalpha():
        raise ValueError(f"unsafe unit_id for module: {unit_id!r}")
    core_path = "/home/hatch/workspace/organelle/core"
    cargo = (
        "[package]\n"
        f'name = "{unit_id}-unit"\n'
        'version = "0.1.0"\n'
        'edition = "2021"\n'
        "\n"
        "[dependencies]\n"
        f'organelle-core = {{ path = "{core_path}" }}\n'
        'organelle-contracts = { path = "/home/hatch/workspace/ingest-etl/organelle-contracts" }\n'
        'serde = { version = "1.0", features = ["derive"] }\n'
        'serde_json = "1.0"\n'
        'thiserror = "2.0"\n'
        'sha2 = "0.10"\n'
        'hex = "0.4"\n'
        'rusqlite = { version = "0.38", features = ["bundled", "backup"] }\n'
        "\n"
        "[lib]\n"
        'path = "src/lib.rs"\n'
    )
    lib_rs = f'#[path = "{unit_id}.rs"]\npub mod {mod_name};\n'
    for rel, content in (("Cargo.toml", cargo), ("src/lib.rs", lib_rs)):
        target = os.path.realpath(os.path.join(root, rel))
        want = os.path.join(root, rel)
        if target != want or not target.startswith(root + os.sep):
            raise ValueError(f"crate setup escapes worktree: {rel!r}")
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with open(target, "w", encoding="utf-8") as f:
            f.write(content)


def run_tests(test_cmd: str, worktree_root: str, timeout_secs: int) -> tuple[int, str, bool]:
    """Run test_cmd in the worktree with a hard timeout.

    Returns (exit_code, combined_output, timed_out). Kills the whole
    process group on timeout so nothing lingers.
    """
    root = worktree_mod._scoped(worktree_root)
    # Shared target dir, PER JOB (2026-11-18 wave-1 fix, corrected same day):
    # every worktree in one job compiles the same dep set, so one target dir
    # per job builds the dep tree (serde_derive, rusqlite amalgamation, ...)
    # once and reuses it for all units in that job. Cargo serializes on the
    # target-dir lock, which also caps concurrent rustc load on this small VM
    # — wave 1 ran 37 parallel full-tree builds, load 81, every unit timed
    # out. The target dir MUST be per-job, not global: all jobs name their
    # unit crates u{N}-unit, and cargo fingerprints by name+version+deps
    # (not source content), so a GLOBAL shared dir made job B run job A's
    # stale test binary — phase-4 u3's receipt contained phase-3 u3's tests
    # (RISK-16). The job name is the worktree dir minus the trailing -u{N}.
    env = dict(os.environ)
    job = re.sub(r"-u\d+$", "", os.path.basename(os.path.normpath(root)))
    env["CARGO_TARGET_DIR"] = os.path.expanduser(
        f"~/workspace/organelle/factory/shared-target/{job}"
    )
    proc = subprocess.Popen(
        test_cmd,
        shell=True,
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        start_new_session=True,
        executable="/bin/bash",
        env=env,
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


def build_repair_prompt(assignment: dict, code: str, test_tail: list) -> str:
    """Prompt for the single bounded repair round: same constraints as the
    original prompt, plus the failed code and its test output. The model
    fixes ONLY the errors; everything else stays identical."""
    base = build_prompt(assignment)
    # 60 lines, not 20: with 20 the repair model only saw the error summary
    # (phase-11 u5: the E0119/E0277 headers scrolled above the window, so the
    # repair had nothing actionable to fix).
    tail = "\n".join(test_tail[-60:])
    return (
        base
        + "\n\nREPAIR ROUND (one attempt — fix the errors, do not rewrite):\n"
        + "The code below FAILED its tests. Fix ONLY the errors shown in the "
        + "test output. Return the COMPLETE corrected file as bare Rust code "
        + "(no markdown fences). Keep every passing part identical; do not "
        + "rename types, change the public API, or drop tests.\n\n"
        + "--- FAILED CODE ---\n" + code + "\n\n"
        + "--- TEST OUTPUT (last lines) ---\n" + tail + "\n"
    )


def run_assignment(assignment: dict) -> dict:
    t0 = time.monotonic()
    unit_id = assignment["unit_id"]
    provider = assignment["provider"]
    timeout_secs = assignment["timeout_secs"]
    # Self-bounding budget (2026-11-18 wave-1 fix): the scheduler kills the
    # whole worker at timeout_secs, so every step takes only the time left
    # in the budget — the worker always exits on its own, with a receipt,
    # instead of being killed mid-test with nothing written.
    deadline = t0 + timeout_secs

    def remaining() -> int:
        return max(1, int(deadline - time.monotonic()))
    max_tokens = int(assignment.get("max_tokens", 32768))
    receipt: dict = {
        "unit_id": unit_id,
        "provider": provider,
        "valence": "Negative",
        "artifacts": [],
        "test_pass": False,
        "test_tail": [],
        "elapsed_secs": 0.0,
        "repair_attempts": 0,
    }
    # Provenance: carry the genesis input hash from the assignment into the receipt.
    if assignment.get("input_hash"):
        receipt["input_hash"] = assignment["input_hash"]

    # 1. Generate.
    try:
        adapter = get_adapter(provider)
    except KeyError as e:
        receipt["test_tail"] = [f"unknown provider: {e}"]
        receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
        return receipt
    try:
        code = adapter.generate(build_prompt(assignment), max_tokens, remaining())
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

    # 2b. Make the worktree a coherent test crate (absolute dep paths,
    # lib.rs declaring the generated module).
    try:
        setup_test_crate(assignment["worktree"], unit_id)
    except (ValueError, OSError, worktree_mod.WorktreeError) as e:
        receipt["test_tail"] = [f"crate setup failed: {e}"[:2000]]
        receipt["elapsed_secs"] = round(time.monotonic() - t0, 3)
        return receipt

    # 3. Test with hard timeout.
    exit_code, output, timed_out = run_tests(
        assignment["test_cmd"], assignment["worktree"], remaining()
    )
    receipt["exit_code"] = exit_code
    receipt["timed_out"] = timed_out
    receipt["test_tail"] = tail_lines(output, 60)
    receipt["test_pass"] = (exit_code == 0 and not timed_out)

    # 3b. Bounded repair: ONE attempt, same provider, compiler/test errors
    # fed back. Skipped on timeout (a hung test is not a code error to fix)
    # and when less than 180s of budget remains (a repair needs a generate
    # plus a test run; starting one that cannot finish wastes the receipt).
    # Best-effort by design: ANY repair failure leaves the original failure
    # receipt intact, so a repair bug can never lose a unit's result.
    if not receipt["test_pass"] and not timed_out and remaining() > 180:
        try:
            with open(written, "r", encoding="utf-8") as f:
                current = f.read()
            fixed = adapter.generate(
                build_repair_prompt(assignment, current, receipt["test_tail"]),
                max_tokens,
                remaining(),
            )
            receipt["repair_attempts"] = 1
            if fixed and fixed.strip():
                scoped_write(assignment["worktree"], unit_id, fixed)
                exit_code, output, timed_out = run_tests(
                    assignment["test_cmd"], assignment["worktree"], remaining()
                )
                receipt["exit_code"] = exit_code
                receipt["timed_out"] = timed_out
                receipt["test_tail"] = tail_lines(output, 60)
                receipt["test_pass"] = (exit_code == 0 and not timed_out)
                receipt["repair_outcome"] = (
                    "fixed" if receipt["test_pass"] else "still_failing"
                )
            else:
                receipt["repair_outcome"] = "empty_repair"
        except Exception as e:  # noqa: BLE001 — repair must never kill the receipt
            receipt["repair_attempts"] = 1
            receipt["repair_outcome"] = f"repair_error: {type(e).__name__}"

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
