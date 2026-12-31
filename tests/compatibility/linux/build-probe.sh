#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/../../.."
mode="${1:-build}"
case "$mode" in
    build) compiler=rustc ;;
    lint) compiler=clippy-driver ;;
    *) echo "usage: $0 [build|lint]" >&2; exit 2 ;;
esac

umask 077
mkdir -p target/linux-probes
"$compiler" --edition 2024 --target x86_64-unknown-none --emit link \
    -C opt-level=s -C panic=abort -C relocation-model=static \
    -C link-arg=--no-dynamic-linker -C link-arg=-e -C link-arg=_start \
    --deny warnings --deny clippy::undocumented_unsafe_blocks \
    "$here/probes/write_exit.rs" -o "target/linux-probes/write-exit-$mode"
