# ADR 0035: Boot artifacts and program validation

- Status: accepted
- Date: 2026-12-28

## Decision

Keep host image tools separate from freestanding programs. Build through
`tools/build-image.sh` with the pinned toolchain and resolve target features
per package so host-only features cannot enter the bare-metal build. For the
x86-64 prototype, a separate host tool wraps the kernel and ramdisk in a UEFI
image using the pinned bootloader. The same host tool creates a GPT image
with the Axiom UEFI loader and its kernel on the ARM64 system partition.
ADR 0054 defines the ARM64 image and loader.

Build the programs in the release profile. The boot archive has one canonical
encoding, and the supported host builds must produce identical archive bytes
from the same inputs. The packer validates each program under the same policy
as the loader. The loader validates the complete executable before mapping
it, initializes pages before exposure, enforces write xor execute, and
releases resources on failure. Programs start with explicit grants.

## Why and alternatives

A root-package build script would hide the target build inside a host build
and conflict with the workspace-only root. A canonical archive simplifies
complete validation and byte comparison. The older single-program ramdisk
could not carry the shell and its tools. A separate executable namespace
looked up by name would give program loading an ambient source of authority.

## Consequences

Host-specific paths and crate metadata must stay out of the archive. The
archive comparison covers the boot archive. The release workflow identifies
the published image by checksum. The current kernel reads the ramdisk as
read-only, rejects a malformed archive before installing programs, and
validates executable files again when spawned. See
[Axiom design](../DESIGN.md) for the target boot sequence.

## Until replaced

- Axiom already uses its own loader for ARM64. The common loader work moves x86-64 to that path.
- The supervisor and the user-space process loader take over normal program installation and start. The kernel retains the supervisor bootstrap. With the calls of [ADR 0063](0063-delegated-process-control.md), which are not built yet, the creator of a process checks its file, and the kernel checks only the mappings.
- The static loader checks a thread-local segment and leaves it to the runtime of the program ([ADR 0059](0059-threads-thread-local-storage-and-vector-state.md)). The Linux service adds its own loader for dynamic Linux programs.

## Evidence and history

U2–U3, U10–U12, O5, and R1–R5 in [Invariants](../invariants.md) describe
today's implementation. [`elf-check`](../../system/process/elf-check/src/tests.rs)
and [`initramfs`](../../system/process/initramfs/src/tests.rs) have host tests.
The `elf`, `elf-malformed`, `process`, and `spawn`
[QEMU cases](../../tools/test-serial.sh) exercise the loader. Archive
reproducibility is checked by comparing bytes from host builds.

Restates
[0001](../archive/adr/0001-uefi-image-workflow.md),
[0010](../archive/adr/0010-static-elf-loading.md),
[0014](../archive/adr/0014-initramfs-archive.md), and the program-start and
reproducible-build portions of
[0015](../archive/adr/0015-user-spawn-and-process-abi.md) and
[0029](../archive/adr/0029-tls-dependency-review-and-https.md).
