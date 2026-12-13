#!/bin/bash
# Idempotent start: bridge runs in tmux session "rcode-telegram".
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
if tmux has-session -t rcode-telegram 2>/dev/null; then
  echo "already running (tmux: rcode-telegram)"
  exit 0
fi
tmux new-session -d -s rcode-telegram -c "$DIR" \
  "python3 bridge.py >> bridge.log 2>&1"
sleep 2
tail -n 5 "$DIR/bridge.log" || true
echo "started (tmux: rcode-telegram, log: $DIR/bridge.log)"
