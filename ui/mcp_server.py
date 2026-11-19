#!/usr/bin/env python3
"""Deterministic Organelle Factory — MCP server (stdio JSON-RPC).

Exposes the same job store as the REST server (jobs.py): programmatic
access to build + get_result. Python stdlib only.

Wire into an MCP client with:
  {"command": "python3", "args": ["/home/hatch/workspace/organelle/factory/ui/mcp_server.py"]}

Env:
  FACTORY_BIN   override path to the organelle-factory scheduler binary
"""

import json
import os
import subprocess
import sys
import threading

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import jobs  # noqa: E402

BASE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_BIN = os.path.expanduser(
    "~/workspace/organelle/factory/scheduler/target/release/organelle-factory"
)

SERVER_INFO = {"name": "organelle-factory", "version": "1.0.0"}


def factory_bin():
    return os.environ.get("FACTORY_BIN", DEFAULT_BIN)


def scheduler_available():
    binary = factory_bin()
    return os.path.isfile(binary) and os.access(binary, os.X_OK), binary


def run_factory(job_id, input_hash):
    """Background thread: same spawn path as POST /build."""
    jdir = os.path.join(BASE, "jobs", job_id)
    ok, binary = scheduler_available()
    if not ok:
        jobs.append_progress(job_id, "ERROR: scheduler binary not found: " + binary)
        jobs.mark_done(job_id, 503)
        return
    try:
        proc = subprocess.Popen(
            [binary,
             "--work-order", os.path.join(jdir, "workorder.txt"),
             "--workdir", jdir,
             "--input-hash", input_hash],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            cwd=os.path.join(BASE, ".."),
        )
        for line in proc.stdout:
            jobs.append_progress(job_id, line)
        exit_code = proc.wait()
    except Exception as e:
        jobs.append_progress(job_id, "ERROR: scheduler failed to start: %s" % e)
        exit_code = 1
    jobs.mark_done(job_id, exit_code)


TOOLS = [
    {
        "name": "build",
        "description": "Ingest a plain-text numbered-goal work order and start the factory build. Returns input_hash (genesis hash) and job_id.",
        "inputSchema": {
            "type": "object",
            "properties": {"work_order": {"type": "string"}},
            "required": ["work_order"],
        },
    },
    {
        "name": "get_result",
        "description": "Return the provenance bundle for a job: input_hash, input_text, status, exit_code, unit receipts, composition receipts, test results.",
        "inputSchema": {
            "type": "object",
            "properties": {"job_id": {"type": "string"}},
            "required": ["job_id"],
        },
    },
]


def error_response(req_id, code, message, data=None):
    err = {"code": code, "message": message}
    if data is not None:
        err["data"] = data
    return {"jsonrpc": "2.0", "id": req_id, "error": err}


def handle(request):
    req_id = request.get("id")
    method = request.get("method", "")
    params = request.get("params") or {}

    if method == "initialize":
        return {"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": params.get("protocolVersion", "2024-11-05"),
            "serverInfo": SERVER_INFO,
            "capabilities": {"tools": {}},
        }}

    if method == "notifications/initialized":
        return None  # notification: no response

    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": req_id, "result": {"tools": TOOLS}}

    if method == "tools/call":
        name = params.get("name", "")
        args = params.get("arguments") or {}

        if name == "build":
            work_order = args.get("work_order", "")
            if not isinstance(work_order, str) or not work_order.strip():
                return error_response(req_id, -32602,
                                     "work_order is required and must be non-empty text")
            ok, binary = scheduler_available()
            if not ok:
                return error_response(req_id, -32000, "scheduler not built yet",
                                      {"expected_binary": binary})
            job_id, input_hash = jobs.create_job(work_order)
            threading.Thread(target=run_factory, args=(job_id, input_hash), daemon=True).start()
            return {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text",
                             "text": json.dumps({"job_id": job_id, "input_hash": input_hash})}]}}

        if name == "get_result":
            job_id = args.get("job_id", "")
            if jobs.get_status(job_id) == "missing":
                return error_response(req_id, -32602, "unknown job")
            return {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text",
                             "text": json.dumps(jobs.collect_bundle(job_id))}]}}

        return error_response(req_id, -32602, "unknown tool: %s" % name)

    return error_response(req_id, -32601, "method not found: %s" % method)


def main():
    stdin = sys.stdin
    stdout = sys.stdout
    # readline() loop, not `for line in stdin`: the iterator protocol does
    # hidden readahead and blocks on a pipe that stays open.
    while True:
        line = stdin.readline()
        if line == "":
            break
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            stdout.write(json.dumps(error_response(None, -32700, "parse error")) + "\n")
            stdout.flush()
            continue
        try:
            response = handle(request)
        except Exception as e:  # never a traceback on the wire
            response = error_response(request.get("id"), -32603, "internal error",
                                      {"detail": str(e)})
        if response is not None:
            stdout.write(json.dumps(response) + "\n")
            stdout.flush()


if __name__ == "__main__":
    main()
