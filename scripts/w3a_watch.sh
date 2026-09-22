#!/usr/bin/env bash
# Wait for enough clean, priority-routed migrated tape, then evaluate W3A.
#
# --since is the migration-priority cutover. Tape before it is biased: only 15%
# of migrations kept a recorder slot, and the ones that did are not a random
# sample. Old and new tape must never be mixed.
#
# Reads the journal read-only, so it is safe alongside the running recorder.
set -u
CUTOVER="${1:-1790105842879}"
MIN_N="${2:-100}"
MIN_CLUSTERS="${3:-10}"
INTERVAL="${4:-900}"
OUT=data/w3a_result.txt
LOG=data/w3a_watch.log

cd "$(dirname "$0")/.." || exit 1
echo "$(date -u +%FT%TZ) watching for >= ${MIN_N} clean migrations AND >= ${MIN_CLUSTERS} time-window clusters per period, since ${CUTOVER}" >> "$LOG"

while true; do
  if python3 scripts/w3a_eval.py --since "$CUTOVER" --min-n "$MIN_N" --min-clusters "$MIN_CLUSTERS" > "$OUT" 2>&1; then
    {
      echo ""
      echo "THRESHOLD REACHED at $(date -u +%FT%TZ)"
    } >> "$OUT"
    echo "$(date -u +%FT%TZ) threshold reached, evaluation written to $OUT" >> "$LOG"
    exit 0
  fi
  # Keep a one-line heartbeat so progress is visible without running the eval.
  grep -E '^  clean sample' "$OUT" 2>/dev/null \
    | sed "s|^|$(date -u +%FT%TZ) |" >> "$LOG"
  sleep "$INTERVAL"
done
