#!/bin/sh
# guard.sh — factory-remediator daemon guard (SPEC §9.3, capreg-sock pattern).
#
# The remediator has NO internal timer (Zack's standing order). This
# guard is invoked by an eventd watch / hook and runs ONE daemon
# cycle: heartbeat touch + one sweep. It is safe to run concurrently
# (flock) and never arms anything.
#
# Usage: guard.sh <config.json>
# Exit codes mirror the CLI: 0 clean, 2 attention, 1 usage/error,
# 3 environment.

set -u

CONFIG="${1:-}"
if [ -z "$CONFIG" ]; then
  echo "usage: guard.sh <config.json>" >&2
  exit 1
fi

BIN="$HOME/workspace/organelle/factory/remediator/target/debug/factory-remediator"
# Prefer the shared-target build if the crate-local one is absent.
if [ ! -x "$BIN" ]; then
  BIN="$HOME/workspace/organelle/factory/shared-target/remediator-build/debug/factory-remediator"
fi
if [ ! -x "$BIN" ]; then
  echo "factory-remediator binary not built (run cargo build in the remediator crate)" >&2
  exit 3
fi

STATE_DIR="$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['state_dir'])" "$CONFIG" 2>/dev/null)"
if [ -z "$STATE_DIR" ]; then
  echo "cannot read state_dir from $CONFIG" >&2
  exit 1
fi
mkdir -p "$STATE_DIR"

LOCK="$STATE_DIR/daemon.lock"
exec 9>"$LOCK"
if ! flock -n 9; then
  echo "remediator daemon cycle already running" >&2
  exit 0
fi

# Single cycle, dry-run: daemon never executes repairs.
"$BIN" --config "$CONFIG" daemon
exit $?
