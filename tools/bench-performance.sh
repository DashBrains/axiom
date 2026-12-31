#!/usr/bin/env bash
# Boot matched Axiom and Linux guests or replay a saved smoke run.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
runner=tests/integration/performance/run.py

if [[ "${1:-}" == --smoke && $# == 1 ]]; then
    status=0
    (
        # shellcheck source=tools/qemu-env.sh
        source tools/qemu-env.sh
        resolve_qemu_env x86_64
        export QEMU="$qemu" OVMF_CODE="$ovmf_code" OVMF_VARS="$ovmf_vars"
        exec python3 -B "$runner" --smoke
    ) || status=$?
    case "$status" in
        1 | 2 | 126 | 127) exit 4 ;;
        *) exit "$status" ;;
    esac
fi

exec python3 -B "$runner" "$@"
