#!/usr/bin/env bash
# RUSTC_WRAPPER for `tools/build-image.sh`: make `-C metadata` of the
# crates for the target in AXIOM_IMAGE_TARGET, a triple or a target file, the
# same on every host. `core` and `alloc` are among them for the programs.
#
# Cargo mixes the host triple into the metadata of host units (build
# scripts, proc macros), and from there into every crate that depends on
# one: every program (each has a `build.rs`) and crates like `heapless`.
# rustc derives symbol hashes from the metadata and orders generic
# instances by symbol name, so the order, and with it LLVM's output,
# changed between macOS and Linux (`edit` by chance, `fetch` always).
#
# For a target crate, replace cargo's value with a hash of what names the
# crate apart from the host: package, version, crate name and type, and
# features. Within one program's graph these are unique (features resolve
# per package); a clash would fail the build, not change it. Everything
# else (host units, `rustc -vV`) is passed through untouched.
set -euo pipefail

rustc="$1"
shift

target=""
prev=""
for arg in "$@"; do
    if [[ "$prev" == "--target" ]]; then
        target="$arg"
    fi
    prev="$arg"
done
# A target file has a path, which cargo can write in another way.
image_target="${AXIOM_IMAGE_TARGET:-}"
if [[ -z "$target" ]] || [[ "$target" != "$image_target" && ! "$target" -ef "$image_target" ]]; then
    exec "$rustc" "$@"
fi

key="${CARGO_PKG_NAME:-}|${CARGO_PKG_VERSION:-}"
features=()
prev=""
for arg in "$@"; do
    case "$prev" in
        --crate-name | --crate-type) key+="|$prev=$arg" ;;
        --cfg) [[ "$arg" == feature=* ]] && features+=("$arg") ;;
    esac
    prev="$arg"
done
if ((${#features[@]})); then
    key+="|$(printf '%s\n' "${features[@]}" | LC_ALL=C sort | tr '\n' ',')"
fi

if command -v sha256sum >/dev/null; then
    digest="$(printf '%s' "$key" | sha256sum)"
else
    digest="$(printf '%s' "$key" | shasum -a 256)"
fi
metadata="${digest:0:16}"

args=()
prev=""
for arg in "$@"; do
    if [[ "$prev" == "-C" && "$arg" == metadata=* ]]; then
        arg="metadata=$metadata"
    elif [[ "$arg" == -Cmetadata=* ]]; then
        arg="-Cmetadata=$metadata"
    fi
    args+=("$arg")
    prev="$arg"
done
exec "$rustc" "${args[@]}"
