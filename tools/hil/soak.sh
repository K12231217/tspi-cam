#!/bin/sh
# 10-minute (default) 1080p30 + IMU soak on the board.
# Usage: tools/hil/soak.sh [seconds] [actionctl]
# Runs in the foreground; Ctrl-C still sends record.stop through the trap.
set -eu

SECONDS_TO_RUN=${1:-600}
ACTIONCTL=${2:-/opt/tspi-cam/current/bin/actionctl}
RECORD_ROOT=${TSPI_RECORD_ROOT:-/mnt/rec/records}

"$ACTIONCTL" start

cleanup() {
    "$ACTIONCTL" stop || true
}
trap cleanup INT TERM

sleep "$SECONDS_TO_RUN"
"$ACTIONCTL" stop

latest=$(ls -td "$RECORD_ROOT"/rec-* 2>/dev/null | head -1)
if [ -z "$latest" ]; then
    echo "no recording directory under $RECORD_ROOT" >&2
    exit 1
fi
python3 "$(dirname "$0")/check_record.py" "$latest"
