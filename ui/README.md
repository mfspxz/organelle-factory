# Organelle Factory — REST API + MCP + Web UI

Programmatic access to the Deterministic Organelle Factory. Three doors, one store (`jobs.py`): the web UI calls the same API a script would.

## Run

```
cd ~/workspace/organelle/factory/ui
python3 server.py [port]      # default port 8090
```

Open http://localhost:8090.

The scheduler binary is expected at
`~/workspace/organelle/factory/scheduler/target/release/organelle-factory`
(override with `FACTORY_BIN`).

## API contract

| Method | Path | Body / notes |
|---|---|---|
| `GET` | `/` | web UI (calls the same API below) |
| `POST` | `/build` | `{"work_order": "<text>"}` → `202 {"job_id", "input_hash"}` |
| `GET` | `/events/{job_id}` | SSE: progress lines; `event: done` with `{"exit_code"}` then closes |
| `GET` | `/result/{job_id}` | provenance bundle JSON; `404` if job missing |

Errors are JSON, never tracebacks. Scheduler binary missing → `503 {"error": "scheduler not built yet", ...}`.

`POST /build` spawns:

```
organelle-factory --work-order <jobdir>/workorder.txt --workdir <jobdir> --input-hash <hex>
```

stdout lines stream to `<jobdir>/progress.log`; the exit code lands in `<jobdir>/done`.

## MCP server

Line-delimited JSON-RPC over stdio:

```
python3 mcp_server.py
```

MCP client config:

```json
{"command": "python3",
 "args": ["/home/hatch/workspace/organelle/factory/ui/mcp_server.py"]}
```

Tools: `build` (`{"work_order": string}` → `{"job_id", "input_hash"}`),
`get_result` (`{"job_id": string}` → provenance bundle).

## Provenance model

Hash-chained, no laundering. On ingest, the raw instruction text is
SHA-256 hashed — the **genesis hash** — and stored with the text in
`jobs/<id>/input.json`. Every work-unit receipt carries `input_hash`
(worker copies it from the assignment); every composition receipt carries
the input hash plus its constituent unit hashes; the final bundle returns
the input hash, the input text, all unit receipts
(`jobs/<id>/receipts/units/*.receipt.json`), composition receipts
(`jobs/<id>/receipts/composition*.json`), and `test_results.json`.
What goes in gets hashed; what comes out carries the hash.
