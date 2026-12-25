#!/usr/bin/env bash
# Rebuild and relaunch the app whenever source files change.
#
# Rebuilds are incremental (about a second); while the app is closed, edits
# will bring it back up. Ctrl-C stops the watcher and the app.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

export PATH="$HOME/.cargo/bin:$PATH"

APP_BIN="$ROOT/target/debug/lazymediatools"
LOG_FILE="${TMPDIR:-/tmp}/lazymediatools-dev.log"
PID=""

cleanup() {
    if [[ -n "$PID" ]] && kill -0 "$PID" 2>/dev/null; then
        kill "$PID" 2>/dev/null || true
        wait "$PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fingerprint() {
    find src assets Cargo.toml Cargo.lock rust-toolchain.toml \
        -type f -printf '%T@ %p\n' 2>/dev/null | sort | sha256sum | cut -d' ' -f1
}

launch() {
    if [[ -n "$PID" ]] && kill -0 "$PID" 2>/dev/null; then
        kill "$PID" 2>/dev/null || true
        wait "$PID" 2>/dev/null || true
    fi
    echo "==> Launching app (log: $LOG_FILE)"
    "$APP_BIN" >"$LOG_FILE" 2>&1 &
    PID=$!
}

rebuild_and_launch() {
    echo "==> Change detected, rebuilding..."
    if cargo build --quiet; then
        launch
    else
        echo "!! Build failed; keeping the current window until the next change." >&2
    fi
}

last="$(fingerprint)"
rebuild_and_launch

while true; do
    sleep 0.5
    now="$(fingerprint)"
    if [[ "$now" != "$last" ]]; then
        # Let editors finish atomic saves before compiling.
        sleep 0.2
        settled="$(fingerprint)"
        if [[ "$settled" != "$now" ]]; then
            last="$settled"
            continue
        fi
        last="$now"
        rebuild_and_launch
    fi
    if [[ -n "$PID" ]] && ! kill -0 "$PID" 2>/dev/null; then
        PID=""
    fi
done
