#!/usr/bin/env bash
# Samples the TCP and UDP listeners on a macOS runner while the integration cases run. With several host slots, the
# samples show any listener that panoramic does not declare as an endpoint, and that another slot could collide with.
#
# Usage: macos-listener-sampler.sh start <output file> | stop
set -euo pipefail

readonly PID_FILE=/tmp/saluki-listener-sampler.pid
# The amd64 runners persist between jobs, so the sampler stops by itself if no `stop` comes.
readonly MAX_SECONDS=1800

case "${1:-}" in
    start)
        out="${2:?usage: $0 start <output file>}"
        mkdir -p "$(dirname "$out")"
        (
            deadline=$((SECONDS + MAX_SECONDS))
            while [ "$SECONDS" -lt "$deadline" ]; do
                {
                    date -u +%Y-%m-%dT%H:%M:%SZ
                    lsof -nP -iTCP -sTCP:LISTEN -iUDP 2>/dev/null || true
                } >> "$out"
                sleep 2
            done
        ) </dev/null >/dev/null 2>&1 &
        echo "$!" > "$PID_FILE"
        ;;
    stop)
        if [ -f "$PID_FILE" ]; then
            kill "$(cat "$PID_FILE")" 2>/dev/null || true
            rm -f "$PID_FILE"
        fi
        ;;
    *)
        echo "usage: $0 start <output file> | stop" >&2
        exit 2
        ;;
esac
