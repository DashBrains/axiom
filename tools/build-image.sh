#!/usr/bin/env bash
# Build the user programs and the kernel, and wrap them into a UEFI-bootable
# disk image. The programs (static ELFs, always built with the release
# profile to fit the RAM file system) are packed by `mkinitramfs` into the
# initramfs archive that the bootloader delivers as the ramdisk (ADR 0014);
# the kernel installs them in /bin.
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

# Archive name = crate name without the `user-` prefix.
readonly programs=(user-hello user-sh user-ls user-cat user-write user-edit user-mkdir user-rm user-rmdir user-stat user-sync user-wc user-wcd user-netd user-ping user-net user-host user-nc user-fetch user-date user-crash)
program_args=()
pack_args=()
for program in "${programs[@]}"; do
    program_args+=(-p "$program")
    pack_args+=("${program#user-}=target/x86_64-unknown-none/release/$program")
done
# Panic locations in registry crates (`fetch`'s TLS stack) carry this
# machine's cargo home. Remap it so the archive is identical across hosts
# (ADR 0029). The kernel gets the same flags, so the crates it shares with
# the programs are not rebuilt between the two builds.
# rustc gets each crate's `-C metadata` from a host-independent hash
# (`tools/rustc-stable-metadata.sh`), for the same reason.
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
export RUSTC_WRAPPER="$repo_root/tools/rustc-stable-metadata.sh"
remap=(--config "target.x86_64-unknown-none.rustflags=[\"--remap-path-prefix=${cargo_home}=/cargo\"]")
cargo build --release "${remap[@]}" "${program_args[@]}"
cargo build "${remap[@]}" -p kernel ${cargo_args[@]+"${cargo_args[@]}"}

kernel_elf="target/x86_64-unknown-none/${profile}/kernel"
initramfs="target/initramfs.img"
image="target/axiom-uefi-${profile}${suffix}.img"

cargo run -q -p mkinitramfs -- "$initramfs" "${pack_args[@]}" >&2
cargo run -q -p boot-image -- "$kernel_elf" "$image" --ramdisk "$initramfs" >&2
echo "$image"
