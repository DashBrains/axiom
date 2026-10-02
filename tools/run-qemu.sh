#!/usr/bin/env bash
# Build the UEFI image and boot it headless in QEMU with serial on this terminal,
# with the FAT32 data volume (target/fat-disk.img) as a writable VirtIO
# block device, mounted at /disk.
#
# Usage: tools/run-qemu.sh [--release] [--keep-disk] [-- extra QEMU args...]
#   --keep-disk  boot the data volume left by the previous run (what it
#                wrote persists) instead of a fresh one
# Quit QEMU with Ctrl-A then X.
#
# Environment: QEMU, OVMF_CODE, OVMF_VARS (see tools/qemu-env.sh).
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

build_args=()
qemu_extra=()
keep_disk=0
while (($#)); do
    case "$1" in
        --release) build_args+=(--release) ;;
        --keep-disk) keep_disk=1 ;;
        --)
            shift
            qemu_extra=("$@")
            break
            ;;
        *)
            echo "usage: $0 [--release] [--keep-disk] [-- extra QEMU args...]" >&2
            exit 2
            ;;
    esac
    shift
done

resolve_qemu_env

image="$(tools/build-image.sh ${build_args[@]+"${build_args[@]}"} | tail -n 1)"
# The FAT32 data volume, writable: fresh for every run unless kept.
if ((keep_disk)) && [[ -f target/fat-disk.img ]]; then
    prepare_data_disk keep target/fat-disk.img "$image"
else
    prepare_data_disk fat-rw target/fat-disk.img "$image"
fi

prepare_firmware_vars target/ovmf-vars.fd

echo "booting $image with $ovmf_code (quit: Ctrl-A X)" >&2
exec "$qemu" \
    "${qemu_machine_args[@]}" \
    "${firmware_vars_args[@]}" \
    -drive "format=raw,file=$image" \
    "${data_disk_args[@]}" \
    -nographic \
    ${qemu_extra[@]+"${qemu_extra[@]}"}
