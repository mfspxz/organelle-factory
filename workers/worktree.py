"""Isolated worktree management for factory worker units.

Each bounded work unit gets its own git worktree, branched from the
factory repo HEAD, so LLM-generated code can never silently overwrite
another unit's work. Hard rule: this module NEVER runs
`git reset`, `git stash`, or `git clean` anywhere — work is only ever
added (new worktrees, new commits by the worker process itself) or
removed within the sandboxed worktrees/ directory.
"""
from __future__ import annotations

import hashlib
import os
import re
import shutil
import subprocess

__all__ = ["WorktreeError", "create", "collect", "destroy", "REPO_ROOT", "WORKTREES_ROOT"]

REPO_ROOT = os.path.realpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
WORKTREES_ROOT = os.path.join(REPO_ROOT, "worktrees")

_UNIT_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$")

# Never collected as artifacts: VCS pointers and build outputs.
_SKIP_NAMES = {".git", "target", "__pycache__", "node_modules", ".DS_Store"}


class WorktreeError(Exception):
    """Worktree lifecycle failure."""


def _git(*args: str, timeout: int = 120) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(
            ["git", *args],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as e:
        raise WorktreeError(f"git {' '.join(args)} timed out") from e
    except OSError as e:
        raise WorktreeError(f"git not runnable: {e}") from e


def _scoped(path: str) -> str:
    """Resolve path and prove it lives strictly inside worktrees/.

    Raises WorktreeError on any escape attempt (.., symlinks, the root itself).
    """
    resolved = os.path.realpath(path)
    root = os.path.realpath(WORKTREES_ROOT)
    if resolved == root or not resolved.startswith(root + os.sep):
        raise WorktreeError(f"path escapes worktrees sandbox: {path!r}")
    return resolved


def _check_unit_id(unit_id: str) -> str:
    if not isinstance(unit_id, str) or not _UNIT_ID_RE.match(unit_id):
        raise WorktreeError(
            f"invalid unit_id {unit_id!r}: must match [A-Za-z0-9][A-Za-z0-9_-]{{0,63}}"
        )
    return unit_id


def create(unit_id: str) -> str:
    """Create an isolated worktree for a unit, from repo HEAD.

    Returns the absolute worktree path. Raises WorktreeError if the
    worktree already exists or git fails. Never overwrites.
    """
    _check_unit_id(unit_id)
    path = os.path.join(WORKTREES_ROOT, unit_id)
    if os.path.lexists(path):
        raise WorktreeError(f"worktree already exists (refusing to overwrite): {path}")
    os.makedirs(WORKTREES_ROOT, exist_ok=True)
    result = _git("worktree", "add", "--detach", path, "HEAD")
    if result.returncode != 0:
        raise WorktreeError(
            f"git worktree add failed for {unit_id}: {result.stderr.strip()[:400]}"
        )
    return os.path.realpath(path)


def collect(path: str) -> list[dict]:
    """Walk a worktree and hash every file: [{path, sha256}].

    Paths are relative to the worktree root, sorted. VCS pointers and
    build-output directories are skipped.
    """
    root = _scoped(path)
    if not os.path.isdir(root):
        raise WorktreeError(f"not a directory: {path!r}")
    artifacts: list[dict] = []
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames[:] = sorted(d for d in dirnames if d not in _SKIP_NAMES)
        for name in sorted(filenames):
            if name in _SKIP_NAMES:
                continue
            full = os.path.join(dirpath, name)
            if not os.path.isfile(full) or os.path.islink(full):
                continue
            rel = os.path.relpath(full, root)
            h = hashlib.sha256()
            try:
                with open(full, "rb") as f:
                    for chunk in iter(lambda: f.read(65536), b""):
                        h.update(chunk)
            except OSError as e:
                raise WorktreeError(f"cannot hash {rel}: {e}") from e
            artifacts.append({"path": rel, "sha256": h.hexdigest()})
    return artifacts


def destroy(path: str, keep_on_failure: bool = False) -> dict:
    """Remove a worktree. Only ever touches paths under worktrees/.

    If keep_on_failure is True, the worktree is left in place for
    inspection and nothing is removed. Otherwise the worktree is
    unregistered with `git worktree remove --force` (artifacts must have
    been collected first) and any residue deleted. Returns a status dict.
    """
    root = _scoped(path)
    if keep_on_failure:
        return {"removed": False, "kept": True, "path": root}
    if not os.path.lexists(root):
        return {"removed": False, "kept": False, "path": root, "note": "already gone"}
    result = _git("worktree", "remove", "--force", "--", root)
    _git("worktree", "prune")
    if os.path.lexists(root):
        # Git left residue (e.g. not a registered worktree): scoped rmtree.
        _scoped(root)  # re-verify before deleting
        if os.path.isdir(root) and not os.path.islink(root):
            shutil.rmtree(root, ignore_errors=False)
        else:
            os.unlink(root)
    return {"removed": True, "kept": False, "path": root}
