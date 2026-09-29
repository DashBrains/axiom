# ADR 0001: UEFI image workflow

- Status: accepted (M0)
- Date: 2026-09-28

## Context

The build spec calls for UEFI boot via the `bootloader` crate under QEMU/OVMF,
a Cargo workspace whose root manifest is workspace-only, and workspace-wide
`cargo clippy --workspace --all-targets`. The kernel is `no_std`/`no_main` and
must build for bare metal, while the image builder must run on the host.

The upstream `bootloader` 0.11 template builds images from a root package's
build script using artifact dependencies (`-Z bindeps`). That needs a root
package, conflicting with a workspace-only root, and hides the kernel build
inside a build script.

## Decision

- Use `bootloader` / `bootloader_api` 0.11.17, pinned exactly, UEFI only
  (`default-features = false, features = ["uefi"]`); no BIOS image.
- The kernel crate (`crates/kernel`) sets `forced-target =
  "x86_64-unknown-none"` (nightly `per-package-target` feature), so
  workspace-wide commands build it for bare metal and host crates for the
  host. Its binary target has `test = false` and `bench = false`.
- A small host binary (`crates/boot-image`) turns the kernel ELF into a UEFI
  disk image with `bootloader::UefiBoot::create_disk_image`.
- `tools/build-image.sh` runs both steps; `tools/run-qemu.sh` builds and boots
  the image headless (`-nographic`, serial on stdio) with OVMF as read-only
  pflash.

## Consequences

- No `-Z bindeps` is required.
- The workspace depends on the unstable `per-package-target` cargo feature; if
  it changes, fall back to building the kernel with an explicit `--target` and
  excluding it from `default-members`.
- Building the image requires network access on the first build, because the
  `bootloader` build script compiles its UEFI stage from crates.io.

## Update (M2): per-package feature resolution

`forced-target` does not separate dependency features by target. Once the
kernel gained `x86_64` (which depends on `bitflags`), the host-only
`bitflags/std` feature enabled through `boot-image` → `bootloader` →
`tempfile` → `rustix` was unified into the kernel's bare-metal copy, and
`cargo build --workspace` failed. `.cargo/config.toml` now enables the nightly
`feature-unification = "package"` resolver setting, so each package gets only
the features that it and its own dependencies request. If that setting
changes, the fallback above (explicit `--target`, kernel outside
`default-members`) still applies.
