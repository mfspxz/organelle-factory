#!/usr/bin/env python3
"""Deterministic Organelle Factory — REST API + web UI.

Serves index.html and exposes the build API. Python stdlib only.

  python3 server.py [port]        # default port 8090

Env:
  FACTORY_BIN   override path to the organelle-factory scheduler binary
                (default: ~/workspace/organelle/factory/scheduler/target/release/organelle-factory)

All paths go through jobs.py — the web UI calls the same store as the MCP server.
"""

import json
import os
import re
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import jobs  # noqa: E402

BASE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_BIN = os.path.expanduser(
    "~/workspace/organelle/factory/scheduler/target/release/organelle-factory"
)
JOB_ID_RE = re.compile(r"^[0-9a-f-]{36}$")


def factory_bin():
    return os.environ.get("FACTORY_BIN", DEFAULT_BIN)


def scheduler_available():
    binary = factory_bin()
    return os.path.isfile(binary) and os.access(binary, os.X_OK), binary


def send_json(handler, code, obj):
    body = json.dumps(obj).encode("utf-8")
    handler.send_response(code)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)


def run_factory(job_id, input_hash):
    """Background thread: run scheduler, stream stdout into progress.log."""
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
    except Exception as e:  # recorded in the job log, never raised to a client
        jobs.append_progress(job_id, "ERROR: scheduler failed to start: %s" % e)
        exit_code = 1
    jobs.mark_done(job_id, exit_code)


class Handler(BaseHTTPRequestHandler):
    server_version = "OrganelleFactoryUI/1.0"

    def log_message(self, *args):
        pass  # failures are recorded in job logs, not the console

    def _path(self):
        return urlparse(self.path).path

    def _job_id(self, prefix):
        job_id = self._path()[len(prefix):]
        if not JOB_ID_RE.match(job_id):
            send_json(self, 400, {"error": "bad job id"})
            return None
        if jobs.get_status(job_id) == "missing":
            send_json(self, 404, {"error": "unknown job"})
            return None
        return job_id

    def do_GET(self):
        try:
            path = self._path()
            if path == "/":
                self._serve_index()
            elif path.startswith("/events/"):
                self._serve_events()
            elif path.startswith("/result/"):
                job_id = self._job_id("/result/")
                if job_id is not None:
                    send_json(self, 200, jobs.collect_bundle(job_id))
            else:
                send_json(self, 404, {"error": "not found"})
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as e:
            send_json(self, 500, {"error": "internal error", "detail": str(e)})

    def do_POST(self):
        try:
            if self._path() == "/build":
                self._start_build()
            else:
                send_json(self, 404, {"error": "not found"})
        except Exception as e:
            send_json(self, 500, {"error": "internal error", "detail": str(e)})

    # -- routes ---------------------------------------------------------

    def _serve_index(self):
        try:
            with open(os.path.join(BASE, "index.html"), "rb") as f:
                body = f.read()
        except FileNotFoundError:
            send_json(self, 500, {"error": "index.html missing"})
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _start_build(self):
        length = int(self.headers.get("Content-Length", 0) or 0)
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw.decode("utf-8") or "{}")
        except json.JSONDecodeError:
            send_json(self, 400, {"error": "invalid JSON"})
            return

        work_order = payload.get("work_order", "")
        if not isinstance(work_order, str) or not work_order.strip():
            send_json(self, 400, {"error": "work_order is required and must be non-empty text"})
            return

        ok, binary = scheduler_available()
        if not ok:
            send_json(self, 503, {
                "error": "scheduler not built yet",
                "detail": "expected binary at %s" % binary,
            })
            return

        job_id, input_hash = jobs.create_job(work_order)
        threading.Thread(target=run_factory, args=(job_id, input_hash), daemon=True).start()
        send_json(self, 202, {"job_id": job_id, "input_hash": input_hash})

    def _serve_events(self):
        job_id = self._job_id("/events/")
        if job_id is None:
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "keep-alive")
        self.end_headers()

        log_path = os.path.join(BASE, "jobs", job_id, "progress.log")
        offset = 0
        try:
            while True:
                if os.path.isfile(log_path):
                    with open(log_path, "r", encoding="utf-8") as f:
                        f.seek(offset)
                        for line in f:
                            self.wfile.write(("data: %s\n\n" % line.rstrip("\n")).encode("utf-8"))
                        offset = f.tell()
                    self.wfile.flush()
                if jobs.get_status(job_id) == "done":
                    bundle = jobs.collect_bundle(job_id)
                    self.wfile.write(
                        ("event: done\ndata: %s\n\n" % json.dumps(
                            {"exit_code": bundle["exit_code"]})).encode("utf-8")
                    )
                    self.wfile.flush()
                    return
                time.sleep(0.5)
        except (BrokenPipeError, ConnectionResetError):
            pass


def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8090
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print("organelle factory UI on http://127.0.0.1:%d" % port, flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
