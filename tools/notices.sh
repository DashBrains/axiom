#!/usr/bin/env bash
# Write the third-party notices that ship with a release image, into
# target/notices/:
#   THIRD-PARTY-NOTICES.txt    every registry crate of the workspace (host
#                              tools included) and of the bootloader's UEFI
#                              stage, with its license text (cargo-about,
#                              about.toml), and what cargo-about cannot
#                              find: the bootloader's font, its MIT
#                              copyright line, and compiler_builtins
#   RUST-LIBRARY-NOTICES.html  the Rust standard library's notices, as the
#                              pinned toolchain ships them
#
# Usage: tools/notices.sh
# Fails on a crate whose license about.toml does not accept, and on a crate
# with no license file that this script does not know.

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

# Prints one entry of PART 3. Usage: notice TITLE LICENSE-FILE
notice() {
    printf '%s\n%s\n\n' "================================================================================" "$1"
    cat "$2"
    printf '\n'
}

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

sysroot="$(rustc --print sysroot)"
readonly rust_notices="$sysroot/share/doc/rust/COPYRIGHT-library.html"
readonly builtins_license="$sysroot/lib/rustlib/src/rust/library/compiler-builtins/LICENSE.txt"
readonly bootloader_license="${stage%/*}/bootloader-$version/LICENSE-MIT"
readonly font_license=docs/licenses/noto-sans-mono-OFL.txt
for file in "$rust_notices" "$builtins_license" "$bootloader_license" "$font_license"; do
    [[ -f "$file" ]] || fail "no $file"
done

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

# The crates whose license cargo-about filled in from a template. Each is
# MIT OR Apache-2.0, and PART 3 or its authors name the copyright holder.
unlicensed="$(awk '
    /^====/ { crates = "" }
    /^  .* https:\/\/crates\.io\/crates\// { crates = crates $1 "\n" }
    /^Copyright \(c\) <year>/ { printf "%s", crates }
' "$out/workspace.txt" "$out/uefi-stage.txt" | sort -u)"
for crate in $unlicensed; do
    case "$crate" in
        bootloader_api | bootloader-boot-config | bootloader-x86_64-common | bootloader-x86_64-uefi) ;;
        usize_conversions | xmas-elf | zero) ;;
        *) fail "$crate ships no license file; find its copyright line and add it here" ;;
    esac
done
grep -q '^  noto-sans-mono-bitmap ' "$out/uefi-stage.txt" ||
    fail "the UEFI stage no longer embeds Noto Sans Mono; drop its license"

{
    cat <<'HEADER'
Third-party notices for Axiom

Axiom's own code is under the licenses its source states (MPL-2.0 by
default). An Axiom image also contains third-party code, listed here with
its licenses. Each crate's source is at the address beside its name.

Part 1 covers the crates that Axiom's programs, kernel and host tools link.
Part 2 covers the UEFI bootloader stage. Part 3 covers code and data that
neither list shows. RUST-LIBRARY-NOTICES.html, published beside this file,
covers the Rust standard library.

A crate that ships no license file appears with the standard text of its
license, and a placeholder for the copyright line. Each of those crates is
also available under the Apache License 2.0, whose text is below. Their
authors are named beside them, or in part 3 for the bootloader's crates.

PART 1: THE AXIOM WORKSPACE

HEADER
    cat "$out/workspace.txt"
    printf 'PART 2: THE UEFI BOOTLOADER STAGE (bootloader-x86_64-uefi %s)\n\n' "$version"
    cat "$out/uefi-stage.txt"
    printf 'PART 3: OTHER NOTICES\n\n'
    notice "The bootloader crates (bootloader*, bootloader_api $version)" "$bootloader_license"
    notice "Noto Sans Mono, embedded by noto-sans-mono-bitmap" "$font_license"
    notice "compiler_builtins, part of the Rust toolchain" "$builtins_license"
} >"$out/THIRD-PARTY-NOTICES.txt"
cp "$rust_notices" "$out/RUST-LIBRARY-NOTICES.html"
rm -r "$out/fetch" "$template" "$out/workspace.txt" "$out/uefi-stage.txt"

echo "$out"
