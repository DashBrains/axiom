#!/usr/bin/env bash
# Write the third-party notices that ship with a release image, into
# target/notices/:
#   THIRD-PARTY-NOTICES.txt    every registry crate of the workspace (host
#                              tools included) and of the bootloader's UEFI
#                              stage, with its license text (cargo-about,
#                              about.toml)
#   RUST-LIBRARY-NOTICES.html  the Rust standard library's notices, as the
#                              pinned toolchain ships them
#
# Usage: tools/notices.sh
# Fails on a crate whose license about.toml does not accept.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

readonly out=target/notices
readonly template="$out/notices.hbs"

fail() {
    echo "notices.sh: $*" >&2
    exit 1
}

rm -rf "$out"
mkdir -p "$out/fetch/src"

# The UEFI stage's source: `bootloader`'s build script installs the crate of
# its own version. A cached build leaves no source behind, so fetch it
# through a manifest that only names it.
version="$(sed -n '/^name = "bootloader"$/{n;s/^version = "\(.*\)"$/\1/p;}' Cargo.lock)"
[[ -n "$version" ]] || fail "no bootloader version in Cargo.lock"
cat >"$out/fetch/Cargo.toml" <<MANIFEST
[package]
name = "fetch-uefi-stage"
version = "0.0.0"
edition = "2024"

[dependencies]
bootloader-x86_64-uefi = "=$version"

[workspace]
MANIFEST
touch "$out/fetch/src/lib.rs"
cargo fetch --quiet --manifest-path "$out/fetch/Cargo.toml"

stage=""
for directory in "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"bootloader-x86_64-uefi-$version"; do
    if [[ -f "$directory/Cargo.lock" ]]; then
        stage="$directory"
    fi
done
[[ -n "$stage" ]] || fail "bootloader-x86_64-uefi $version has no Cargo.lock in the registry cache"

rust_notices="$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html"
[[ -f "$rust_notices" ]] || fail "the toolchain has no $rust_notices"

cat >"$template" <<'TEMPLATE'
{{#each licenses}}
================================================================================
{{{name}}} ({{{id}}})

Used by:
{{#each used_by}}
  {{{crate.name}}} {{{crate.version}}}  https://crates.io/crates/{{{crate.name}}}/{{{crate.version}}}{{#if crate.authors}}  by {{#each crate.authors}}{{#unless @first}}, {{/unless}}{{{this}}}{{/each}}{{/if}}
{{/each}}

{{{text}}}

{{/each}}
TEMPLATE

cargo about generate --locked --fail --workspace \
    --config about.toml --output-file "$out/workspace.txt" "$template"
cargo about generate --locked --fail --manifest-path "$stage/Cargo.toml" \
    --config about.toml --output-file "$out/uefi-stage.txt" "$template"

{
    cat <<'HEADER'
Third-party notices for Axiom

Axiom's own code is under the licenses its source states (MPL-2.0 by
default). An Axiom image also contains third-party code, listed here with
its licenses. Each crate's source is at the address beside its name.

The first part covers every crate the Axiom workspace uses, including crates
that only its build and test tools use. The second part covers the UEFI
bootloader stage. RUST-LIBRARY-NOTICES.html, published beside this file,
covers the Rust standard library.

A crate that ships no license file appears with the standard text of its
license, and a placeholder for the copyright line. The copyright is held by
the crate's authors, named beside it when its manifest names them.

PART 1: THE AXIOM WORKSPACE

HEADER
    cat "$out/workspace.txt"
    printf 'PART 2: THE UEFI BOOTLOADER STAGE (bootloader-x86_64-uefi %s)\n\n' "$version"
    cat "$out/uefi-stage.txt"
} >"$out/THIRD-PARTY-NOTICES.txt"
cp "$rust_notices" "$out/RUST-LIBRARY-NOTICES.html"
rm -r "$out/fetch" "$template" "$out/workspace.txt" "$out/uefi-stage.txt"

echo "$out"
