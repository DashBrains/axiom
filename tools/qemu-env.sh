# shellcheck shell=bash
# Shared QEMU and UEFI firmware discovery for tools/*.sh. Source, don't run.
#
# Environment:
#   QEMU, OVMF_CODE, OVMF_VARS
#              x86-64 emulator, firmware code, and variable-store template.
#   QEMU_AARCH64, AAVMF_CODE, AAVMF_VARS
#              ARM64 emulator, firmware code, and variable-store template.
#              Defaults are qemu-system-<architecture> and the installed
#              firmware with its matching variable store.
#   AXIOM_CPUS   x86-64 virtual CPUs (default: 1).
#   AXIOM_ACCEL  x86-64 QEMU accelerator: tcg (default) or kvm (x86-64 Linux
#                host with a usable /dev/kvm). ARM64 uses tcg only.
#   AXIOM_NET_PORT
#              UDP port of QEMU's end of the test network; netpeer uses the
#              next one (default: 47201). Use a different value for each of
#              several runs at once.

# shellcheck source=tools/programs.sh
source tools/programs.sh

readonly AXIOM_DEFAULT_TARGET="x86_64-unknown-none"
readonly AXIOM_ARM64_TARGET="aarch64-unknown-none-softfloat"

image_target_for_arch() {
    case "$1" in
        x86_64) echo "$AXIOM_DEFAULT_TARGET" ;;
        aarch64) echo "$AXIOM_ARM64_TARGET" ;;
        *)
            echo "error: unsupported architecture '$1' (supported: x86_64 aarch64)" >&2
            return 2
            ;;
    esac
}

find_aavmf() {
    local candidates=() path
    if command -v brew >/dev/null 2>&1; then
        candidates+=("$(brew --prefix qemu 2>/dev/null)/share/qemu/edk2-aarch64-code.fd")
    fi
    candidates+=(
        /usr/share/AAVMF/AAVMF_CODE.fd
        /usr/share/qemu/edk2-aarch64-code.fd
    )
    for path in "${candidates[@]}"; do
        if [[ -f "$path" ]]; then
            echo "$path"
            return 0
        fi
    done
    return 1
}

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

# Finds the variable-store template beside the firmware code, including the
# different names used by Homebrew edk2 and distro OVMF/AAVMF packages.
find_firmware_vars() {
    local dir name candidate
    dir="$(dirname "$ovmf_code")"
    name="$(basename "$ovmf_code")"
    for candidate in "${name/x86_64-code/i386-vars}" "${name/aarch64-code/arm-vars}" "${name/CODE/VARS}" "${name/code/vars}"; do
        if [[ "$candidate" != "$name" && -f "$dir/$candidate" ]]; then
            echo "$dir/$candidate"
            return 0
        fi
    done
    return 1
}

# Sets `net_guest_port` (QEMU's end of the test network) and `net_peer_port`
# (netpeer's) from AXIOM_NET_PORT, or exits with an error.
resolve_net_ports() {
    local port="${AXIOM_NET_PORT:-47201}"
    if ! [[ "$port" =~ ^[1-9][0-9]*$ ]] || ((port > 65534)); then
        echo "error: AXIOM_NET_PORT must be a port number from 1 to 65534" >&2
        exit 2
    fi

    # shellcheck disable=SC2034 # read by the scripts that source this file
    net_guest_port=$port
    # shellcheck disable=SC2034 # read by the scripts that source this file
    net_peer_port=$((port + 1))
}

# Verifies that the host can run x86-64 KVM guests through /dev/kvm.
validate_kvm_host() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"
    if [[ "$os" != Linux || "$arch" != x86_64 ]]; then
        echo "error: AXIOM_ACCEL=kvm requires an x86_64 Linux host with /dev/kvm (host is $os $arch)" >&2
        exit 1
    fi
    if [[ ! -c /dev/kvm ]]; then
        echo "error: AXIOM_ACCEL=kvm requires /dev/kvm, which is not available on this host" >&2
        exit 1
    fi
    if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
        echo "error: AXIOM_ACCEL=kvm cannot access /dev/kvm (read/write permission required)" >&2
        exit 1
    fi
    if ! ( : <> /dev/kvm ) 2>/dev/null; then
        echo "error: AXIOM_ACCEL=kvm could not open /dev/kvm for read/write" >&2
        exit 1
    fi
}

# Sets `qemu_accel` from AXIOM_ACCEL (default: tcg) and validates it for $1.
resolve_accel() {
    local arch="$1"
    qemu_accel="${AXIOM_ACCEL:-tcg}"
    case "$qemu_accel" in
        tcg) ;;
        kvm)
            if [[ "$arch" != x86_64 ]]; then
                echo "error: AXIOM_ACCEL=kvm is only supported for x86_64, not $arch" >&2
                exit 2
            fi
            validate_kvm_host
            ;;
        *)
            echo "error: AXIOM_ACCEL must be 'tcg' or 'kvm' (got '$qemu_accel')" >&2
            exit 2
            ;;
    esac
}

# Selects the x86-64 topology and accelerator arguments. TCG uses one
# emulation thread per virtual CPU; KVM runs one host thread per virtual CPU
# natively and rejects the TCG-only `thread=multi` option.
resolve_cpu_topology() {
    qemu_cpus="$1"
    if ! [[ "$qemu_cpus" =~ ^[1-9][0-9]{0,2}$ ]] || ((qemu_cpus > 255)); then
        echo "error: AXIOM_CPUS must be a CPU count from 1 to 255" >&2
        exit 2
    fi
    if [[ "${qemu_accel:-tcg}" == kvm ]]; then
        # shellcheck disable=SC2034 # read by the scripts that source this file
        qemu_topology_args=(-smp "$qemu_cpus" -accel kvm)
    else
        # shellcheck disable=SC2034 # read by the scripts that source this file
        qemu_topology_args=(-smp "$qemu_cpus" -accel "tcg,thread=multi")
    fi
}

# Sets `qemu`, `qemu_accel`, `ovmf_code`, `ovmf_vars`, `qemu_machine_args`,
# `qemu_cpu_args`, `net_guest_port`, and `net_peer_port`, or exits with an
# error. The CPU is QEMU's default model with RDRAND added: the kernel's
# entropy source, which TCG emulates from the host's random numbers and KVM
# passes through from the host CPU.
resolve_qemu_env() {
    local arch="$1" find_code=find_ovmf cpu
    local qemu_override=QEMU code_override=OVMF_CODE vars_override=OVMF_VARS
    resolve_accel "$arch"
    if [[ "$arch" == aarch64 ]]; then
        find_code=find_aavmf
        qemu_override=QEMU_AARCH64
        code_override=AAVMF_CODE
        vars_override=AAVMF_VARS
    else
        resolve_net_ports
    fi

    qemu="${!qemu_override:-qemu-system-$arch}"
    if ! command -v "$qemu" >/dev/null 2>&1; then
        echo "error: $qemu not found; install QEMU (see README.md)" >&2
        exit 1
    fi

    ovmf_code="${!code_override:-}"
    if [[ -z "$ovmf_code" ]]; then
        if ! ovmf_code="$("$find_code")"; then
            echo "error: $arch UEFI firmware not found; set $code_override (see README.md)" >&2
            exit 1
        fi
    fi
    if [[ ! -f "$ovmf_code" ]]; then
        echo "error: $code_override=$ovmf_code does not exist" >&2
        exit 1
    fi
    ovmf_vars="${!vars_override:-}"
    if [[ -z "$ovmf_vars" ]]; then
        if ! ovmf_vars="$(find_firmware_vars)"; then
            echo "error: no UEFI variable store beside $ovmf_code; set $vars_override (see README.md)" >&2
            exit 1
        fi
    fi
    if [[ ! -f "$ovmf_vars" ]]; then
        echo "error: $vars_override=$ovmf_vars does not exist" >&2
        exit 1
    fi

    # shellcheck disable=SC2034 # read by the scripts that source this file
    qemu_topology_args=()
    if [[ "$arch" == aarch64 ]]; then
        qemu_machine_args=(-machine "virt-8.2,virtualization=off" -accel tcg -nic none)
        cpu=cortex-a72
    else
        qemu_machine_args=(-machine q35)
        resolve_cpu_topology "${AXIOM_CPUS:-1}"
        cpu="qemu64,+rdrand"
    fi
    # shellcheck disable=SC2034 # read by the scripts that source this file
    qemu_cpu_args=(-cpu "$cpu")
    # shellcheck disable=SC2034 # read by the scripts that source this file
    qemu_machine_args+=(
        -m 256M
        -drive "if=pflash,format=raw,readonly=on,file=$ovmf_code"
        -no-reboot
    )
}

# Sets the attachment for the generated UEFI boot image.
prepare_boot_drive() {
    local arch=$1 image=$2
    if [[ "$arch" == aarch64 ]]; then
        boot_drive_args=(
            -drive "if=none,id=boot,format=raw,readonly=on,file=$image"
            -device "virtio-blk-pci,drive=boot"
        )
    else
        # shellcheck disable=SC2034 # read by the scripts that source this file
        boot_drive_args=(-drive "format=raw,file=$image")
    fi
}

# Gives one boot a fresh copy of the firmware's variable store at $1: sets
# `firmware_vars_args`. Without a variable store, OVMF keeps its variables
# in an `NvVars` file on the first writable FAT volume it finds, which
# would be the data disk.
prepare_firmware_vars() {
    cp "$ovmf_vars" "$1"
    chmod u+w "$1"
    # shellcheck disable=SC2034 # read by the scripts that source this file
    firmware_vars_args=(-drive "if=pflash,format=raw,file=$1")
}

# The test network: sets `network_args`, a VirtIO NIC (MAC
# 52:54:00:12:34:56) whose only neighbor is tools/netpeer, over QEMU's
# dgram netdev on 127.0.0.1 (QEMU on UDP `net_guest_port`, the peer on
# `net_peer_port`).
# `romfile=` removes the NIC's option ROM, so the firmware never tries
# network boot. Firmware with a built-in VirtIO network driver (Ubuntu's
# OVMF) still starts its IPv6 stack on some boots and sends a neighbor
# solicitation or two before the kernel resets the device; netpeer logs
# frames before the guest's first as the firmware's.
prepare_network_args() {
    # shellcheck disable=SC2034 # read by the scripts that source this file
    network_args=(
        -netdev "dgram,id=net0,local.type=inet,local.host=127.0.0.1,local.port=$net_guest_port,remote.type=inet,remote.host=127.0.0.1,remote.port=$net_peer_port"
        -device "virtio-net-pci,netdev=net0,disable-legacy=on,romfile=,mac=52:54:00:12:34:56"
    )
}

# The real Internet, for interactive sessions only: sets
# `network_args`, the same NIC on QEMU's user networking (slirp). QEMU
# leases 10.0.2.15/24 with router 10.0.2.2 and DNS server 10.0.2.3, and
# carries the guest's outbound TCP and UDP (and ping, where the host
# allows unprivileged ICMP sockets) through the host's own sockets.
# Nothing reaches the guest from outside. IPv6 is off: the guest has none.
prepare_internet_args() {
    # shellcheck disable=SC2034 # read by the scripts that source this file
    network_args=(
        -netdev "user,id=net0,ipv6=off"
        -device "virtio-net-pci,netdev=net0,disable-legacy=on,romfile=,mac=52:54:00:12:34:56"
    )
}

# Builds the FAT32 volume at $1 with the release `hello` at bin/hello;
# `--anchors` next adds the test PKI's trust anchors at etc/anchors, and
# `--public-anchors` Mozilla's store with them (written by netpeer from the
# pinned `webpki-roots`); further arguments go to mkfatdisk first
# (`--nearly-full N`).
build_fat_disk() {
    local disk=$1
    shift
    local extras=("bin/hello=$AXIOM_PROGRAM_DIR/user-hello")
    if [[ "${1:-}" == --anchors ]]; then
        extras+=("etc/anchors=tools/netpeer/certs/anchors")
        shift
    elif [[ "${1:-}" == --public-anchors ]]; then
        cargo run -q -p netpeer -- --write-anchors target/anchors-public --public
        extras+=("etc/anchors=target/anchors-public")
        shift
    fi
    cargo run -q -p mkfatdisk -- "$@" "$disk" "${extras[@]}"
}

# Attaches a data disk: sets `data_disk_args`.
#   $1 kind:
#      fixture   a fresh, writable copy of the tools/mkdatadisk block
#                fixture at $2
#      fat       the FAT32 volume from tools/mkfatdisk, built once at $2,
#                attached read-only
#      linux-*   a private read-only FAT32 volume for a Linux fixture suite
#      fat-rw    the same volume, built fresh at $2, writable
#      fat-web   the same, with Mozilla's store and the test anchors at
#                etc/anchors, for interactive sessions
#      fat-tls   the same, with the TLS trust anchors at etc/anchors, for
#                the sessions that use HTTPS
#      fat-full  the same, nearly full (`mkfatdisk --nearly-full 64`),
#                built fresh at $2, writable
#      keep      the image already at $2, writable: a later boot of the
#                same disk
#   $3 the boot image, which must never be the data disk.
# Every built disk is deterministic, and every attachment carries the
# serial the kernel requires before it writes (`axiom-data`).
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
                build_fat_disk "$disk"
            fi
            readonly=",readonly=on"
            ;;
        linux-probe)
            tests/compatibility/linux/build-probe.sh build probe || return
            rustc --edition 2024 --target x86_64-unknown-none --emit link \
                -C opt-level=s -C panic=abort -C relocation-model=static \
                -C link-arg=--no-dynamic-linker -C link-arg=-e -C link-arg=_start \
                --deny warnings tests/kernel/linux-launcher/probes/fs_base.rs \
                -o target/linux-probes/fs-base || return
            (umask 077; cargo run -q -p mkfatdisk -- "$disk" \
                write-exit=target/linux-probes/write-exit-build fs-base=target/linux-probes/fs-base) || return
            readonly=",readonly=on"
            ;;
        linux-stop)
            mkdir -p target/linux-probes || return
            rustc --edition 2024 --target x86_64-unknown-none --emit link \
                -C opt-level=s -C panic=abort -C relocation-model=static \
                -C link-arg=--no-dynamic-linker -C link-arg=-e -C link-arg=_start \
                --deny warnings tests/kernel/linux-launcher/probes/stop.rs \
                -o target/linux-probes/stop || return
            (umask 077; cargo run -q -p mkfatdisk -- "$disk" stop=target/linux-probes/stop) || return
            readonly=",readonly=on"
            ;;
        linux-startup | linux-applets | linux-io)
            local suite="${kind#linux-}" binary program fixtures=tests/compatibility/linux
            case "$suite" in
                startup)
                    "$fixtures/build-probe.sh" build startup || return
                    program=startup
                    binary=target/linux-probes/startup-build
                    ;;
                io)
                    "$fixtures/build-probe.sh" build io || return
                    program=io-probe
                    binary=target/linux-probes/io-probe-build
                    ;;
                applets)
                    program=busybox
                    binary="$(python3 -B "$fixtures/reference.py" fetch)" || return
                    ;;
            esac
            (umask 077; cargo run -q -p mkfatdisk -- "$disk" \
                "$program=$binary" "$suite.recipe=$fixtures/$suite.recipe") || return
            readonly=",readonly=on"
            ;;
        fat-rw) build_fat_disk "$disk" ;;
        fat-tls) build_fat_disk "$disk" --anchors ;;
        fat-web) build_fat_disk "$disk" --public-anchors ;;
        fat-full) build_fat_disk "$disk" --nearly-full 64 ;;
        keep)
            if [[ ! -f "$disk" ]]; then
                echo "error: no data disk to keep at $disk" >&2
                exit 1
            fi
            ;;
        *)
            echo "error: unknown data disk kind $kind" >&2
            exit 1
            ;;
    esac
    # shellcheck disable=SC2034 # read by the scripts that source this file
    data_disk_args=(
        -drive "if=none,id=data,format=raw,file=$disk$readonly"
        -device "virtio-blk-pci,drive=data,serial=axiom-data,disable-legacy=on"
    )
}
