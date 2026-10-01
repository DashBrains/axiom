# shellcheck shell=bash
# Shared QEMU and UEFI firmware discovery for tools/*.sh. Source, don't run.
#
# Environment:
#   OVMF_CODE  Path to an x86_64 UEFI firmware code image (auto-detected if unset).
#   QEMU       QEMU binary to use (default: qemu-system-x86_64).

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

# Sets `qemu`, `ovmf_code`, and `qemu_machine_args`, or exits with an error.
resolve_qemu_env() {
    qemu="${QEMU:-qemu-system-x86_64}"
    if ! command -v "$qemu" >/dev/null 2>&1; then
        echo "error: $qemu not found; install QEMU (see README.md)" >&2
        exit 1
    fi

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

    qemu_machine_args=(
        -machine q35
        -m 256M
        -drive "if=pflash,format=raw,readonly=on,file=$ovmf_code"
        -no-reboot
    )
}

# Attaches a data disk: sets `data_disk_args` (ADR 0016, ADR 0017).
#   $1 kind: `fixture` (a fresh, writable copy of the tools/mkdatadisk block
#      fixture at $2) or `fat` (the FAT32 volume from tools/mkfatdisk, built
#      once at $2 with the release `hello` at bin/hello, attached read-only)
#   $3 the boot image, which must never be the data disk.
# Both are deterministic, and both carry the serial the kernel requires
# before it writes (`axiom-data`).
prepare_data_disk() {
    local kind=$1 disk=$2 boot_image=$3 readonly=""
    if [[ "$disk" -ef "$boot_image" || "$disk" == "$boot_image" ]]; then
        echo "error: the data disk must not be the boot image ($disk)" >&2
        exit 1
    fi
    case "$kind" in
        fixture) cargo run -q -p mkdatadisk -- "$disk" ;;
        fat)
            if [[ ! -f "$disk" ]]; then
                cargo run -q -p mkfatdisk -- "$disk" \
                    "bin/hello=target/x86_64-unknown-none/release/user-hello"
            fi
            readonly=",readonly=on"
            ;;
        *)
            echo "error: unknown data disk kind $kind" >&2
            exit 1
            ;;
    esac
    data_disk_args=(
        -drive "if=none,id=data,format=raw,file=$disk$readonly"
        -device "virtio-blk-pci,drive=data,serial=axiom-data,disable-legacy=on"
    )
}
