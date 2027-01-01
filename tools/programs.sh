# shellcheck shell=bash
# The user programs of the image: their target, the cargo settings that build
# or check them, and their list. `tools/build-image.sh` and `tools/ci.sh` source
# this file after they set `repo_root`. The compiler flags of the target are in
# `.cargo/config.toml`.
#
# The target file gives programs SSE2 (ADR 0059). `core` and `alloc` are built
# from the library source of the pinned toolchain, because no toolchain has them
# for this target.
#
# shellcheck disable=SC2034  # the sourcing scripts use these
: "${repo_root:?set repo_root before sourcing tools/programs.sh}"

# Cargo names the target after its file, also in `.cargo/config.toml` and below
# `target/`.
readonly AXIOM_PROGRAM_TARGET=x86_64-axiom-user
readonly AXIOM_PROGRAM_TARGET_FILE="$repo_root/runtime/targets/$AXIOM_PROGRAM_TARGET.json"
# Where a release build puts the programs.
readonly AXIOM_PROGRAM_DIR="target/$AXIOM_PROGRAM_TARGET/release"

readonly AXIOM_PROGRAM_SETTINGS=(
    --target "$AXIOM_PROGRAM_TARGET_FILE"
    -Zjson-target-spec
    "-Zbuild-std=core,alloc"
    -Zbuild-std-features=compiler-builtins-mem
)

# Every program of the image. Package and program have the same name.
readonly AXIOM_PROGRAMS=(
    user-hello user-sh user-ls user-cat user-write user-edit user-mkdir user-rm
    user-rmdir user-stat user-sync user-wc user-wcd user-netd user-ping user-net
    user-host user-nc user-fetch user-date user-crash
)
# Packages whose programs only a test case packs.
readonly AXIOM_TEST_PACKAGES=(
    user-delegate-spawn user-devicetest user-disk-client user-disk-driver user-memtest user-threadtest
    user-linux-launcher user-linux-probe-server user-performance
)
