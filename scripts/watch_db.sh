#!/usr/bin/env bash
# Live view of a trace DB filling up — the right pane of the "logs -> database"
# shot. Works without the `watch` binary (pure shell loop). WAL mode lets this
# read while the collector writes.
db="${1:-demo.db}"
while true; do
  clear
  printf 'events landing in %s\n\n' "$db"
  sqlite3 "$db" "SELECT printf('%3d  [%-5s]  %-22s  %s', id, level, coalesce(file,'')||':'||coalesce(line,''), message) FROM events ORDER BY id DESC LIMIT 16;" 2>/dev/null \
    || printf '  (waiting for the first events…)\n'
  printf '\n  total: %s events   %s spans\n' \
    "$(sqlite3 "$db" 'SELECT count(*) FROM events' 2>/dev/null || echo 0)" \
    "$(sqlite3 "$db" 'SELECT count(*) FROM spans'  2>/dev/null || echo 0)"
  sleep 0.3
done
