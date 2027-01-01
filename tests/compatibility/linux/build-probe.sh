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
    local repo_root=$PWD rust_src rust_commit
    # shellcheck source=tools/programs.sh
    source tools/programs.sh
    rust_src="$(rustc --print sysroot)/lib/rustlib/src/rust"
    rust_commit="$(rustc -vV | sed -n 's/^commit-hash: //p')"
    local remap="rustflags=[\"--remap-path-prefix=$repo_root=/axiom\", \"--remap-path-prefix=$rust_src=/rustc/$rust_commit\"]"
    local action=build args=()
    if [[ "$mode" == lint ]]; then
        action=clippy
        args=(-- -D warnings)
    fi
    AXIOM_IMAGE_TARGET="$AXIOM_PROGRAM_TARGET_FILE" \
        RUSTC_WRAPPER="$repo_root/tools/rustc-stable-metadata.sh" \
        cargo "$action" --release -p linux-performance "${AXIOM_PROGRAM_SETTINGS[@]}" \
        --config "target.$AXIOM_PROGRAM_TARGET.$remap" ${args[@]+"${args[@]}"}
    if [[ "$mode" == build ]]; then
        cp "$AXIOM_PROGRAM_DIR/linux-performance" target/linux-probes/performance-build
    fi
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
        if [[ "$mode" == lint ]]; then
            build_performance
        fi
        ;;
    *) echo "usage: $0 [build|lint] [probe|startup|io|performance]" >&2; exit 2 ;;
esac
