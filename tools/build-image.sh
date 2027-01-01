#!/usr/bin/env bash
# Build the user programs and the kernel, and wrap them into a UEFI-bootable
# disk image. The programs (static ELFs for a target of their own, always built
# with the release profile to fit the RAM file system) are packed by
# `mkinitramfs` into the initramfs archive that the bootloader delivers as the
# ramdisk; the kernel installs them in /bin.
#
# Usage: tools/build-image.sh [--arch ARCH] [--target TRIPLE] [--release] [--test] [--test-case NAME]
#   --arch ARCH      x86_64 (default) or aarch64
#   --target TRIPLE  target of the kernel (default: x86_64-unknown-none)
#   --test            build with the `qemu-test` feature for the plain boot test
#   --test-case NAME  build test case NAME (kernel feature `test-NAME`)
# Prints the path of the generated image on the last line of stdout.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

arch=""
target=""
usage="usage: $0 [--arch ARCH] [--target TRIPLE] [--release] [--test] [--test-case NAME]"
profile="debug"
suffix=""
cargo_args=()
arm_case=""
arm_count=0
while (($#)); do
    case "$1" in
        --arch)
            if (($# < 2)) || [[ -z "$2" ]]; then
                echo "error: --arch needs an architecture" >&2
                exit 2
            fi
            arch="$2"
            shift
            ;;
        --target)
            if (($# < 2)) || [[ -z "$2" ]]; then
                echo "error: --target needs a triple" >&2
                exit 2
            fi
            target="$2"
            shift
            ;;
        --target=*)
            target="${1#--target=}"
            if [[ -z "$target" ]]; then
                echo "error: --target needs a triple" >&2
                exit 2
            fi
            ;;
        --release)
            profile="release"
            cargo_args+=(--release)
            ;;
        --test)
            arm_case=boot
            arm_count=$((arm_count + 1))
            suffix="-test"
            cargo_args+=(--features qemu-test)
            ;;
        --test-case)
            if (($# < 2)) || [[ -z "$2" ]]; then
                echo "error: --test-case needs a name" >&2
                exit 2
            fi
            arm_case="$2"
            arm_count=$((arm_count + 1))
            suffix="-test-$2"
            cargo_args+=(--features "test-$2")
            shift
            ;;
        *)
            echo "$usage" >&2
            exit 2
            ;;
    esac
    shift
done

if [[ -n "$arch" ]]; then
    arch_target="$(image_target_for_arch "$arch")"
    if [[ -n "$target" && "$target" != "$arch_target" ]]; then
        echo "error: --arch $arch selects $arch_target, but --target specifies $target" >&2
        exit 2
    fi
    target="$arch_target"
fi
case "$target" in
    "") target="$AXIOM_DEFAULT_TARGET" ;;
    "$AXIOM_DEFAULT_TARGET" | "$AXIOM_ARM64_TARGET") ;;
    *)
        echo "error: unsupported image target '$target' (supported: $AXIOM_DEFAULT_TARGET $AXIOM_ARM64_TARGET)" >&2
        exit 2
        ;;
esac

if [[ "$target" == "$AXIOM_ARM64_TARGET" ]]; then
    if ((arm_count > 1)); then
        echo "error: select only one ARM64 test case" >&2
        exit 2
    fi

    loader_target=aarch64-unknown-uefi
    target_dir="${CARGO_TARGET_DIR:-target}"
    cargo_home="${CARGO_HOME:-$HOME/.cargo}"
    export RUSTC_WRAPPER="$repo_root/tools/rustc-stable-metadata.sh"
    profile_args=()
    if [[ "$profile" == release ]]; then
        profile_args+=(--release)
    fi
    test_args=()
    case "$arm_case" in
        "") ;;
        boot)
            suffix="-test"
            test_args=(--features qemu-test)
            ;;
        breakpoint | panic) test_args=(--features "test-$arm_case") ;;
        *)
            echo "error: ARM64 test cases are boot, breakpoint and panic" >&2
            exit 2
            ;;
    esac

    remap="rustflags=[\"--remap-path-prefix=${cargo_home}=/cargo\", \"--remap-path-prefix=${repo_root}=/axiom\"]"
    export AXIOM_IMAGE_TARGET="$loader_target"
    cargo build --target "$loader_target" --config "target.$loader_target.$remap" \
        -p axiom-loader ${profile_args[@]+"${profile_args[@]}"}

    export AXIOM_IMAGE_TARGET="$target"
    cargo build --target "$target" --config "target.$target.$remap" \
        -p kernel ${profile_args[@]+"${profile_args[@]}"} ${test_args[@]+"${test_args[@]}"}

    image="$target_dir/axiom-uefi-$target-${profile}${suffix}.img"
    cargo run -q -p boot-image -- "$target_dir/$target/$profile/kernel" "$image" \
        --loader "$target_dir/$loader_target/$profile/axiom-loader.efi" >&2
    echo "$image"
    exit 0
fi

# `tools/programs.sh` has the target, the settings, and the list. A test case
# can add programs of its own. The archive name drops the `user-` prefix.
packages=("${AXIOM_PROGRAMS[@]}")
programs=("${AXIOM_PROGRAMS[@]}")
case "$suffix" in
    -test-udev-stop | -test-udev-blk | -test-udev-set)
        packages+=(user-devicetest)
        programs+=(user-devicetest)
        ;;
    -test-udev-driver)
        packages+=(user-disk-driver user-disk-client)
        programs+=(user-disk-driver user-disk-client)
        ;;
    -test-mem-program | -test-msg)
        packages+=(user-memtest)
        programs+=(user-memtest)
        ;;
    -test-thread-program | -test-futex | -test-delegate-negative)
        packages+=(user-threadtest)
        programs+=(user-threadtest)
        ;;
    -test-waitset | -test-timers)
        packages+=(user-threadtest)
        programs+=(user-wait-sets)
        ;;
    -test-delegate-spawn)
        packages+=(user-delegate-spawn user-threadtest)
        programs+=(user-delegate-spawn user-start-report)
        ;;
    -test-exceptions)
        packages+=(user-threadtest)
        programs+=(user-fault-stack)
        ;;
    -test-linux-probe | -test-linux-stop | -test-linux-batch)
        packages+=(user-linux-probe-server user-linux-launcher)
        programs+=(user-linux-server user-linux-launcher)
        ;;
    -test-performance)
        if [[ "${AXIOM_LOCK_COUNTERS:-0}" == 1 ]]; then
            cargo_args+=(--features lock-study-counters)
            program_args+=(--features user-performance/lock-study-counters)
        fi
        packages+=(user-performance user-linux-probe-server user-linux-launcher)
        programs+=(user-performance user-linux-server user-linux-launcher)
        ;;
    -test-linux-applets | -test-linux-startup | -test-linux-io)
        packages+=(user-linux-probe-server user-linux-launcher)
        programs+=(user-linux-fixture-server user-linux-launcher)
        ;;
    -test-tickets)
        packages+=(user-threadtest)
        programs+=(user-foreign-service user-foreign-launcher)
        ;;
    -test-spawn)
        packages+=(user-threadtest)
        programs+=(user-start-report)
        ;;
    -test-tls)
        packages+=(user-threadtest)
        programs+=(user-tls-mixed user-tls-zeros user-tls-pages)
        ;;
esac
readonly packages programs
program_args=()
pack_args=()
archived=
case "$suffix" in
    -test-abi-version) archived=hello-1.0 ;;
    -test-delegate-end) archived=family-1.0 ;;
    -test-spawn) archived=start-1.0 ;;
esac
if [[ -n "$archived" ]]; then
    # A 1.0 program from the sources of a release, never built again.
    (cd tests/kernel/archived && shasum -a 256 -c SHA256SUMS >&2)
    pack_args+=(--archived "$archived" "$archived=tests/kernel/archived/$archived")
fi
for package in "${packages[@]}"; do
    program_args+=(-p "$package")
done
for program in "${programs[@]}"; do
    pack_args+=("${program#user-}=$AXIOM_PROGRAM_DIR/$program")
done

# Panic locations carry paths of this machine: the cargo home in crates from
# the registry, and the library source of the toolchain in `core` and `alloc`,
# which are built here for the programs. Replace both, so that the archive is
# the same on every host. The library gets the path that the toolchain's own
# builds have. rustc gets each crate's `-C metadata` from a host-independent
# hash (`tools/rustc-stable-metadata.sh`), for the same reason.
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
if [[ -d "$cargo_home" ]]; then
    # Absolute and without a slash at the end, as Cargo passes it on.
    cargo_home="$(cd "$cargo_home" && pwd)"
fi
library_source="$(rustc --print sysroot)/lib/rustlib/src/rust"
rust_commit="$(rustc -vV | sed -n 's/^commit-hash: //p')"
remap_cargo="\"--remap-path-prefix=${cargo_home}=/cargo\""
remap_library="\"--remap-path-prefix=${library_source}=/rustc/${rust_commit}\""
export RUSTC_WRAPPER="$repo_root/tools/rustc-stable-metadata.sh"

export AXIOM_IMAGE_TARGET="$AXIOM_PROGRAM_TARGET_FILE"
cargo build --release "${AXIOM_PROGRAM_SETTINGS[@]}" "${program_args[@]}" \
    --config "target.$AXIOM_PROGRAM_TARGET.rustflags=[$remap_cargo, $remap_library]"

export AXIOM_IMAGE_TARGET="$target"
cargo build --target "$target" --config "target.$target.rustflags=[$remap_cargo]" \
    -p kernel ${cargo_args[@]+"${cargo_args[@]}"}

kernel_elf="target/$target/${profile}/kernel"
initramfs="target/initramfs.img"
image="target/axiom-uefi-${profile}${suffix}.img"

cargo run -q -p mkinitramfs -- "$initramfs" "${pack_args[@]}" >&2
cargo run -q -p boot-image -- "$kernel_elf" "$image" --ramdisk "$initramfs" >&2
echo "$image"
