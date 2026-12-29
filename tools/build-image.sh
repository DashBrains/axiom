#!/usr/bin/env bash
# Build the user programs and the kernel, and wrap them into a UEFI-bootable
# disk image. The programs (static ELFs, always built with the release
# profile to fit the RAM file system) are packed by `mkinitramfs` into the
# initramfs archive that the bootloader delivers as the ramdisk;
# the kernel installs them in /bin.
#
# Usage: tools/build-image.sh [--target TRIPLE] [--release] [--test] [--test-case NAME]
#   --target TRIPLE  freestanding target (default: x86_64-unknown-none)
#   --test            build with the `qemu-test` feature (exits QEMU via
#                     isa-debug-exit) for the plain boot test
#   --test-case NAME  build test case NAME (kernel feature `test-NAME`)
# Prints the path of the generated image on the last line of stdout.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

target="$AXIOM_DEFAULT_TARGET"
profile="debug"
suffix=""
cargo_args=()
while (($#)); do
    case "$1" in
        --target)
            if (($# < 2)); then
                echo "error: --target needs a triple" >&2
                exit 2
            fi
            target="$2"
            shift
            ;;
        --target=*)
            target="${1#--target=}"
            ;;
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
            echo "usage: $0 [--target TRIPLE] [--release] [--test] [--test-case NAME]" >&2
            exit 2
            ;;
    esac
    shift
done

if [[ "$target" != "$AXIOM_DEFAULT_TARGET" ]]; then
    echo "error: unsupported image target '$target' (supported: $AXIOM_DEFAULT_TARGET)" >&2
    exit 2
fi

# Archive name = crate name without the `user-` prefix.
readonly programs=(user-hello user-sh user-ls user-cat user-write user-edit user-mkdir user-rm user-rmdir user-stat user-sync user-wc user-wcd user-netd user-ping user-net user-host user-nc user-fetch user-date user-crash)
program_args=()
pack_args=()
for program in "${programs[@]}"; do
    program_args+=(-p "$program")
    pack_args+=("${program#user-}=target/$target/release/$program")
done
# Panic locations in registry crates (`fetch`'s TLS stack) carry this
# machine's cargo home. Remap it so the archive is identical across
# hosts. The kernel gets the same flags, so the crates it shares with
# the programs are not rebuilt between the two builds.
# rustc gets each crate's `-C metadata` from a host-independent hash
# (`tools/rustc-stable-metadata.sh`), for the same reason.
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
export RUSTC_WRAPPER="$repo_root/tools/rustc-stable-metadata.sh"
export AXIOM_IMAGE_TARGET="$target"
remap=(--config "target.$target.rustflags=[\"--remap-path-prefix=${cargo_home}=/cargo\"]")
cargo build --release --target "$target" "${remap[@]}" "${program_args[@]}"
cargo build --target "$target" "${remap[@]}" -p kernel ${cargo_args[@]+"${cargo_args[@]}"}

kernel_elf="target/$target/${profile}/kernel"
initramfs="target/initramfs.img"
image="target/axiom-uefi-${profile}${suffix}.img"

cargo run -q -p mkinitramfs -- "$initramfs" "${pack_args[@]}" >&2
cargo run -q -p boot-image -- "$kernel_elf" "$image" --ramdisk "$initramfs" >&2
echo "$image"
