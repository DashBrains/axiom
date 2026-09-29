#!/usr/bin/env bash
# Build the UEFI image and boot it headless in QEMU with serial on this terminal.
#
# Usage: tools/run-qemu.sh [--release] [-- extra QEMU args...]
# Quit QEMU with Ctrl-A then X.
#
# Environment:
#   OVMF_CODE  Path to an x86_64 UEFI firmware code image (auto-detected if unset).
#   QEMU       QEMU binary to use (default: qemu-system-x86_64).
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

build_args=()
qemu_extra=()
while (($#)); do
    case "$1" in
        --release) build_args+=(--release) ;;
        --)
            shift
            qemu_extra=("$@")
            break
            ;;
        *)
            echo "usage: $0 [--release] [-- extra QEMU args...]" >&2
            exit 2
            ;;
    esac
    shift
done

qemu="${QEMU:-qemu-system-x86_64}"
if ! command -v "$qemu" >/dev/null 2>&1; then
    echo "error: $qemu not found; install QEMU (see README.md)" >&2
    exit 1
fi

find_ovmf() {
    local candidates=()
    if command -v brew >/dev/null 2>&1; then
        candidates+=("$(brew --prefix qemu 2>/dev/null)/share/qemu/edk2-x86_64-code.fd")
    fi
    candidates+=(
        /usr/share/qemu/edk2-x86_64-code.fd
        /usr/share/OVMF/OVMF_CODE_4M.fd
        /usr/share/OVMF/OVMF_CODE.fd
        /usr/share/edk2/x64/OVMF_CODE.4m.fd
        /usr/share/edk2/ovmf/OVMF_CODE.fd
    )
    local path
    for path in "${candidates[@]}"; do
        if [[ -f "$path" ]]; then
            echo "$path"
            return 0
        fi
    done
    return 1
}

ovmf_code="${OVMF_CODE:-}"
if [[ -z "$ovmf_code" ]]; then
    if ! ovmf_code="$(find_ovmf)"; then
        echo "error: x86_64 UEFI firmware not found; set OVMF_CODE (see README.md)" >&2
        exit 1
    fi
fi
if [[ ! -f "$ovmf_code" ]]; then
    echo "error: OVMF_CODE=$ovmf_code does not exist" >&2
    exit 1
fi

image="$(tools/build-image.sh ${build_args[@]+"${build_args[@]}"} | tail -n 1)"

echo "booting $image with $ovmf_code (quit: Ctrl-A X)" >&2
exec "$qemu" \
    -machine q35 \
    -m 256M \
    -drive "if=pflash,format=raw,readonly=on,file=$ovmf_code" \
    -drive "format=raw,file=$image" \
    -nographic \
    -no-reboot \
    ${qemu_extra[@]+"${qemu_extra[@]}"}
