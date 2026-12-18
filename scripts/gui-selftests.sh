#!/usr/bin/env bash
# Run mdview's window-driving self-tests against the committed fixtures.
#
# These tests open a real GTK window, so they need a display. On a headless machine / CI:
#     xvfb-run -a scripts/gui-selftests.sh
# Usage: scripts/gui-selftests.sh [path/to/mdview]   (default: target/release/mdview)
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=$(realpath "${1:-${MDVIEW_BIN:-$root/target/release/mdview}}")
[ -x "$bin" ] || { echo "mdview binary not found: $bin (run: cargo build --release -p mdview)" >&2; exit 2; }
if [ -z "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
    echo "no display: run under a display server, e.g. xvfb-run -a $0" >&2
    exit 2
fi

# The tests edit files (reload) and write images, so work on a copy.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp -r "$root/crates/mdview/tests/fixtures/." "$tmp/"

failed=0
run() { # run NAME DIR ARGS...   (NAME is the prefix of the "<NAME> SELFTEST: PASS" line)
    local name=$1 dir=$2
    shift 2
    echo "== $name self-test"
    local out
    out=$(cd "$tmp/$dir" && MDVIEW_SIZE=900x1000 timeout 180 "$bin" "$@" 2>&1)
    local rc=$?
    echo "$out" | grep -E "^  (PASS|FAIL)|SELFTEST" || true
    if ! echo "$out" | grep -q "^$name SELFTEST: PASS"; then
        echo "!! $name self-test FAILED (exit $rc)"
        echo "$out" | tail -n 25
        failed=1
    fi
}

run NAV nav --test-nav a.md
run RELOAD reload --test-reload sample.md
run THEME theme --test-theme parity.md
run RESIZE resize --test-resize table.md

if [ "$failed" -eq 0 ]; then echo "all GUI self-tests passed"; else echo "GUI self-tests FAILED"; fi
exit "$failed"
