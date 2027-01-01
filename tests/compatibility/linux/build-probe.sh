#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/../../.."
mode="${1:-build}"
case "$mode" in
    build) compiler=rustc ;;
    lint) compiler=clippy-driver ;;
    *) echo "usage: $0 [build|lint] [probe|startup|io|performance]" >&2; exit 2 ;;
esac

build() {
    local name=$1 source=$2 relocation=$3
    shift 3
    "$compiler" --edition 2024 --target x86_64-unknown-none --emit link \
        -C opt-level=s -C panic=abort -C "relocation-model=$relocation" \
        -C link-arg=--no-dynamic-linker -C link-arg=-e -C link-arg=_start \
        --deny warnings --deny clippy::undocumented_unsafe_blocks \
        "$@" "$here/probes/$source.rs" -o "target/linux-probes/$name-$mode"
}

build_performance() {
    build performance performance static --remap-path-prefix="$PWD=/axiom" \
        -Ztranslate-remapped-path-to-local-path=no
}

umask 077
mkdir -p target/linux-probes
case "${2:-all}" in
    probe) build write-exit write_exit static ;;
    startup) build startup startup pic -C link-arg=-pie ;;
    io) build io-probe io static ;;
    performance) build_performance ;;
    all)
        build write-exit write_exit static
        build startup startup pic -C link-arg=-pie
        build io-probe io static
        build_performance
        ;;
    *) echo "usage: $0 [build|lint] [probe|startup|io|performance]" >&2; exit 2 ;;
esac
