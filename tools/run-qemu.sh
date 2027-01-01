#!/usr/bin/env bash
# Build the UEFI image and boot it headless in QEMU with serial on this terminal,
# with the FAT32 data volume (target/fat-disk.img) as a writable VirtIO
# block device, mounted at /disk.
#
# Usage: tools/run-qemu.sh [--arch ARCH] [--release] [--keep-disk] [--net | --internet]
#                          [-- extra QEMU args...]
#   --arch ARCH x86_64 (default) or aarch64. ARM64 has serial output only.
#   --keep-disk  boot the data volume left by the previous run (what it
#                wrote persists) instead of a fresh one
#   --net        attach a VirtIO NIC whose only neighbor is tools/netpeer
#                (10.0.2.2, started here, log target/netpeer.log), as in
#                the network test cases; `ping 10.0.2.2` works
#   --internet   attach the same NIC to QEMU's user networking instead: the
#                real Internet, outbound only, through the host's sockets;
#                no test uses it
# Quit QEMU with Ctrl-A then X.
#
# Environment: QEMU, OVMF_CODE, OVMF_VARS, AXIOM_CPUS (default 4),
# AXIOM_ACCEL (tcg or kvm), and AXIOM_NET_PORT for x86-64.
# QEMU_AARCH64, AAVMF_CODE, and AAVMF_VARS for ARM64. See tools/qemu-env.sh.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

arch=x86_64
build_args=()
qemu_extra=()
keep_disk=0
net=0
internet=0
usage="usage: $0 [--arch ARCH] [--release] [--keep-disk] [--net | --internet] [-- extra QEMU args...]"
while (($#)); do
    case "$1" in
        --arch)
            if (($# < 2)); then
                echo "$usage" >&2
                exit 2
            fi
            arch="$2"
            shift
            ;;
        --release) build_args+=(--release) ;;
        --keep-disk) keep_disk=1 ;;
        --net) net=1 ;;
        --internet) internet=1 ;;
        --)
            shift
            qemu_extra=("$@")
            break
            ;;
        *)
            echo "$usage" >&2
            exit 2
            ;;
    esac
    shift
done

if ((net && internet)); then
    echo "$usage" >&2
    exit 2
fi

image_target_for_arch "$arch" >/dev/null
if [[ "$arch" == aarch64 ]]; then
    if ((keep_disk || net || internet)); then
        echo "error: ARM64 does not provide a data disk or guest network" >&2
        exit 2
    fi
    build_args+=(--arch "$arch")
fi
AXIOM_CPUS="${AXIOM_CPUS:-4}" resolve_qemu_env "$arch"

image="$(tools/build-image.sh ${build_args[@]+"${build_args[@]}"} | tail -n 1)"
prepare_boot_drive "$arch" "$image"
if [[ "$arch" == aarch64 ]]; then
    prepare_firmware_vars target/aarch64-vars.fd
    echo "booting $image with $ovmf_code (quit: Ctrl-A X)" >&2
    "$qemu" "${qemu_machine_args[@]}" ${qemu_topology_args[@]+"${qemu_topology_args[@]}"} "${qemu_cpu_args[@]}" "${firmware_vars_args[@]}" \
        "${boot_drive_args[@]}" -nographic ${qemu_extra[@]+"${qemu_extra[@]}"}
    exit
fi

# The FAT32 data volume, writable: fresh for every run unless kept.
if ((keep_disk)) && [[ -f target/fat-disk.img ]]; then
    prepare_data_disk keep target/fat-disk.img "$image"
else
    prepare_data_disk fat-web target/fat-disk.img "$image"
fi

prepare_firmware_vars target/ovmf-vars.fd

net_args=()
if ((net)); then
    cargo build -q -p netpeer
    target/debug/netpeer --listen "127.0.0.1:$net_peer_port" --guest "127.0.0.1:$net_guest_port" \
        --log target/netpeer.log --seconds 86400 &
    peer_pid=$!
    trap 'kill "$peer_pid" 2>/dev/null || true' EXIT
    prepare_network_args
    net_args=("${network_args[@]}")
elif ((internet)); then
    prepare_internet_args
    net_args=("${network_args[@]}")
fi

echo "booting $image with $ovmf_code (quit: Ctrl-A X)" >&2
"$qemu" \
    "${qemu_machine_args[@]}" \
    "${qemu_topology_args[@]}" \
    "${qemu_cpu_args[@]}" \
    "${firmware_vars_args[@]}" \
    "${boot_drive_args[@]}" \
    "${data_disk_args[@]}" \
    ${net_args[@]+"${net_args[@]}"} \
    -nographic \
    ${qemu_extra[@]+"${qemu_extra[@]}"}
