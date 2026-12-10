#!/usr/bin/env bash
# Runs Orrery under a virtual X display and saves a screenshot.
# Usage: scripts/screenshot.sh <out.png> [seconds-to-wait] [xdotool key sequence...]
set -euo pipefail
OUT=${1:?output png}
WAIT=${2:-6}
shift $(( $# >= 2 ? 2 : $# ))
DISPLAY_NUM=${ORRERY_DISPLAY:-:99}
if ! pgrep -f "Xvfb $DISPLAY_NUM" >/dev/null; then
  Xvfb "$DISPLAY_NUM" -screen 0 1440x900x24 >/dev/null 2>&1 &
  sleep 1
fi
BIN=${ORRERY_BIN:-target/debug/orrery}
DISPLAY=$DISPLAY_NUM "$BIN" >"${ORRERY_LOG:-${OUT%.png}.log}" 2>&1 &
PID=$!
cleanup() {
  kill "$PID" 2>/dev/null || true
  wait "$PID" 2>/dev/null || true
}
trap cleanup EXIT
sleep "$WAIT"
for keys in "$@"; do
  DISPLAY=$DISPLAY_NUM xdotool $keys || true
  sleep 1.5
done
DISPLAY=$DISPLAY_NUM import -window root "$OUT"
