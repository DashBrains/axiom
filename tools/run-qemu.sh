#!/usr/bin/env bash
# Build the UEFI image and boot it headless in QEMU with serial on this terminal,
# with the FAT32 data volume (target/fat-disk.img) as a read-only VirtIO
# block device, mounted at /disk.
#
# Usage: tools/run-qemu.sh [--release] [-- extra QEMU args...]
# Quit QEMU with Ctrl-A then X.
#
# Environment: QEMU, OVMF_CODE (see tools/qemu-env.sh).
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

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

resolve_qemu_env

image="$(tools/build-image.sh ${build_args[@]+"${build_args[@]}"} | tail -n 1)"
# The FAT32 data volume, rebuilt for every run and attached read-only.
rm -f target/fat-disk.img
prepare_data_disk fat target/fat-disk.img "$image"

echo "booting $image with $ovmf_code (quit: Ctrl-A X)" >&2
exec "$qemu" \
    "${qemu_machine_args[@]}" \
    -drive "format=raw,file=$image" \
    "${data_disk_args[@]}" \
    -nographic \
    ${qemu_extra[@]+"${qemu_extra[@]}"}
