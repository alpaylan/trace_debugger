#!/usr/bin/env bash
# Drive the "logs -> database" shot: left pane runs the order pipeline, right
# pane shows the SQLite rows appearing in lockstep. Uses tmux if available.
#
#   scripts/demo.sh [db] [DEMO_DELAY_MS]
#
# Then, for the "database -> debugger" shot, open the produced DB:
#   - VS Code:  Run and Debug -> "Trace: Open <db>"  (point dbPath at it)
#   - Web UI:   cargo run --bin server -- --db-path <db> --static-dir web/dist
set -e
cd "$(dirname "$0")/.."
db="${1:-demo.db}"
export DEMO_DELAY_MS="${2:-500}"   # a touch slower than default, nice for film

echo "building demo…"
cargo build --example demo --quiet

if command -v tmux >/dev/null 2>&1; then
  tmux kill-session -t trace-demo 2>/dev/null || true
  # Left pane: the app emitting logs. Right pane: the DB filling up.
  tmux new-session  -d -s trace-demo -x 230 -y 52 \
    "./target/debug/examples/demo '$db'; echo; echo '(done — press any key)'; read -n1"
  tmux split-window -h -t trace-demo "sleep 0.8; scripts/watch_db.sh '$db'"
  tmux select-layout -t trace-demo even-horizontal
  tmux select-pane   -t trace-demo.0
  tmux attach        -t trace-demo
else
  echo
  echo "tmux not found — run these in two side-by-side terminals:"
  echo "  left)   DEMO_DELAY_MS=$DEMO_DELAY_MS ./target/debug/examples/demo '$db'"
  echo "  right)  scripts/watch_db.sh '$db'"
fi
