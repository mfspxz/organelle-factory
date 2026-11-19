#!/usr/bin/env python3
"""Shared job store for the Deterministic Organelle Factory.

Imported by server.py (REST + web UI) and mcp_server.py (MCP).
Python stdlib only.

Hash-chained provenance: the raw input text is SHA-256 hashed on ingest
(genesis hash). Every receipt the scheduler/workers produce carries the
input hash forward; the final bundle re-presents it alongside the inputs
that derived from it. What goes in gets hashed, what comes out carries
the hash.
"""

import hashlib
import json
import os
import time
import uuid

BASE = os.path.dirname(os.path.abspath(__file__))


def _job_dir(job_id):
    return os.path.join(BASE, "jobs", job_id)


def _atomic_write(path, text):
    tmp = path + ".tmp-%d" % os.getpid()
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(text)
    os.replace(tmp, path)


def input_hash_of(text):
    """Genesis hash: SHA-256 of the raw input instruction bytes."""
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def create_job(work_order_text):
    """Ingest raw work-order text. Returns (job_id, input_hash)."""
    input_hash = input_hash_of(work_order_text)
    job_id = str(uuid.uuid4())
    jdir = _job_dir(job_id)
    os.makedirs(jdir, exist_ok=True)
    _atomic_write(
        os.path.join(jdir, "input.json"),
        json.dumps({
            "input_hash": input_hash,
            "input_text": work_order_text,
            "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        }, indent=2) + "\n",
    )
    # Scheduler contract input: workorder.txt alongside input.json.
    _atomic_write(os.path.join(jdir, "workorder.txt"), work_order_text)
    return job_id, input_hash


def append_progress(job_id, line):
    with open(os.path.join(_job_dir(job_id), "progress.log"), "a", encoding="utf-8") as f:
        f.write(line.rstrip("\n") + "\n")


def mark_done(job_id, exit_code):
    _atomic_write(os.path.join(_job_dir(job_id), "done"), str(int(exit_code)))


def get_status(job_id):
    jdir = _job_dir(job_id)
    if not os.path.isdir(jdir):
        return "missing"
    if os.path.isfile(os.path.join(jdir, "done")):
        return "done"
    return "running"


def _read_exit_code(job_id):
    try:
        with open(os.path.join(_job_dir(job_id), "done"), encoding="utf-8") as f:
            return int(f.read().strip() or 0)
    except (OSError, ValueError):
        return None


def _read_json(path):
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except (OSError, json.JSONDecodeError):
        return None


def collect_bundle(job_id):
    """Provenance bundle. Missing files -> empty lists; never raises."""
    jdir = _job_dir(job_id)
    bundle = {
        "job_id": job_id,
        "input_hash": None,
        "input_text": None,
        "status": get_status(job_id),
        "exit_code": _read_exit_code(job_id),
        "units": [],
        "compositions": [],
        "test_results": None,
    }
    if bundle["status"] == "missing":
        return bundle

    genesis = _read_json(os.path.join(jdir, "input.json"))
    if isinstance(genesis, dict):
        bundle["input_hash"] = genesis.get("input_hash")
        bundle["input_text"] = genesis.get("input_text")

    units_dir = os.path.join(jdir, "receipts", "units")
    if os.path.isdir(units_dir):
        for name in sorted(os.listdir(units_dir)):
            if name.endswith(".receipt.json"):
                parsed = _read_json(os.path.join(units_dir, name))
                if parsed is not None:
                    bundle["units"].append(parsed)

    receipts_dir = os.path.join(jdir, "receipts")
    if os.path.isdir(receipts_dir):
        for name in sorted(os.listdir(receipts_dir)):
            if name.startswith("composition") and name.endswith(".json"):
                parsed = _read_json(os.path.join(receipts_dir, name))
                if parsed is not None:
                    bundle["compositions"].append(parsed)

    bundle["test_results"] = _read_json(os.path.join(jdir, "test_results.json"))
    return bundle


def list_job_ids():
    d = os.path.join(BASE, "jobs")
    if not os.path.isdir(d):
        return []
    return sorted(os.listdir(d))
