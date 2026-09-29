#!/usr/bin/env bash
# Build the user program and the kernel, and wrap them into a UEFI-bootable
# disk image. The user program (`user-hello`, a static ELF) is delivered as
# the bootloader ramdisk (ADR 0010).
#
# Usage: tools/build-image.sh [--release] [--test] [--test-case NAME]
#   --test            build with the `qemu-test` feature (exits QEMU via
#                     isa-debug-exit) for the plain boot test
#   --test-case NAME  build test case NAME (kernel feature `test-NAME`)
# Prints the path of the generated image on the last line of stdout.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

profile="debug"
suffix=""
cargo_args=()
while (($#)); do
    case "$1" in
        --release)
            profile="release"
            cargo_args+=(--release)
            ;;
        --test)
            suffix="-test"
            cargo_args+=(--features qemu-test)
            ;;
        --test-case)
            if (($# < 2)); then
                echo "error: --test-case needs a name" >&2
                exit 2
            fi
            suffix="-test-$2"
            cargo_args+=(--features "test-$2")
            shift
            ;;
        *)
            echo "usage: $0 [--release] [--test] [--test-case NAME]" >&2
            exit 2
            ;;
    esac
    shift
done

profile_args=()
if [[ "$profile" == release ]]; then
    profile_args=(--release)
fi
cargo build -p user-hello ${profile_args[@]+"${profile_args[@]}"}
cargo build -p kernel ${cargo_args[@]+"${cargo_args[@]}"}

kernel_elf="target/x86_64-unknown-none/${profile}/kernel"
user_elf="target/x86_64-unknown-none/${profile}/user-hello"
image="target/axiom-uefi-${profile}${suffix}.img"

cargo run -q -p boot-image -- "$kernel_elf" "$image" --ramdisk "$user_elf" >&2
echo "$image"
