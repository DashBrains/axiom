#!/usr/bin/env bash
# Boot matched Axiom and Linux guests or replay saved performance evidence.
set -u

script=${BASH_SOURCE[0]}
case "$script" in
    */*) directory=${script%/*} ;;
    *) directory=. ;;
esac
if ! cd -- "$directory/.." 2>/dev/null; then
    echo "Performance harness failed. Could not enter the repository." >&2
    exit 4
fi
if ! command -v python3 >/dev/null 2>&1; then
    echo "Performance harness failed. Python 3.10 or newer is required." >&2
    exit 4
fi

shopt -s execfail
exec python3 -E -S -B tests/integration/performance/run.py "$@"
exit 4
