#!/usr/bin/env bash
# Build the kernel and wrap it into a UEFI-bootable disk image.
#
# Usage: tools/build-image.sh [--release]
# Prints the path of the generated image on the last line of stdout.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

profile="debug"
cargo_profile_args=()
case "${1:-}" in
    "") ;;
    --release)
        profile="release"
        cargo_profile_args=(--release)
        ;;
    *)
        echo "usage: $0 [--release]" >&2
        exit 2
        ;;
esac

cargo build -p kernel ${cargo_profile_args[@]+"${cargo_profile_args[@]}"}

kernel_elf="target/x86_64-unknown-none/${profile}/kernel"
image="target/axiom-uefi-${profile}.img"

cargo run -q -p boot-image -- "$kernel_elf" "$image" >&2
echo "$image"
