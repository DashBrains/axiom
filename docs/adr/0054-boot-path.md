# ADR 0054: Boot path

- Status: accepted
- Date: 2026-12-29

## Decision and scope

Axiom gets its own boot loader. It is a UEFI application in Rust, with one design for x86-64
and ARM64. It loads the kernel and passes it a record that Axiom defines.

ARM64 uses it from its first boot on, to load one kernel from a fixed path, and gets no other boot
path. x86-64 stays on the `bootloader` crate until the common loader work. The loader uses the `uefi`
crate, version 0.42.0. ARM64 tests end QEMU through semihosting, in test images only and under QEMU's
own emulation. ACPI first is the plan on ARM64, and the ARM64 memory record decides it.

| Part | Built by | Needs first |
| --- | --- | --- |
| Loader for one kernel, handoff header, ARM64 image, test exit | ARM64 boot bring-up, Foundations stage | This record |
| Final page tables, memory map, boot archive, and firmware table in the handoff, and firmware that starts the loader at EL2 | ARM64 user mode, memory, and interrupts, Service boundary stage | ARM64 boot bring-up |
| x86-64 on the same loader, choice of an entry, the boot state, removal of the `bootloader` crate | Common loader work, Safe to keep stage | A written contract for boot, rollback, and recovery |
| Installed layout and neighbouring systems | Installer, Safe to keep stage | Common loader |
| Trial boots with a limit, recovery entry | System generations and recovery work, Safe to keep stage | Installer |
| Signature checks, measurements, rollback floor | Verified boot and rollback protection work, Hardware, ARM64 and trust stage | System generations |

The first row comes with this record. The rest is planned. This record does not define the boot
state, the signature format, or an installed disk layout. The ESP is the EFI system partition, a FAT
volume. A generation is one immutable system image, see [the design](../DESIGN.md), section 18.

## The options

- **A. An Axiom loader.** A UEFI application that Axiom writes and maintains.
- **B. Limine.** An existing loader for both architectures. It can load the kernel through
  its own boot protocol (B1), or start a second UEFI program that Axiom writes (B2).
- **C. Direct load.** QEMU's `-kernel` option starts the kernel's ELF file without firmware.

| Criterion | A. Axiom loader | B1. Limine, own protocol | B2. Limine starts an Axiom stage | C. Direct load |
| --- | --- | --- | --- | --- |
| Generations with a bounded fallback | Axiom owns the state, the count, and the promotion | A one-time entry gives a bound of one attempt. [L1] Promotion, a durable failure record, and the choice of the next generation need Axiom code outside it. | As A, in the stage | None |
| Recovery | The loader starts it by itself or on request | A menu entry that a person picks | As A, in the stage | None |
| Other systems' entries | Own directory and boot entry | The same, and it can start other loaders [L1] | As B1 | Does not apply |
| Verified chain with the user's key | The firmware checks the loader. The loader checks the rest. | Supported. The hash of the configuration is inside the signed loader, and the configuration has a hash for each file. [L2] | The firmware checks both programs. The stage checks the rest. | None |
| TPM measurements | Axiom calls the firmware's TPM protocol [T1] | Supported as an option [L2] | Limine and the stage each measure their part | None |
| Page tables, firmware workarounds, EL2 | Axiom writes them | Present. The kernel starts at EL1, or at EL2 with VHE. [L4] | Axiom writes them for its stage | No firmware, MMU off |
| Same inputs, same bytes | Built from source by the pinned toolchain | A pinned release file is the same everywhere. A rebuild from source needs a C toolchain. [L3] | As A and B1 together | No loader and no disk. The kernel must still be reproducible. |
| Dependencies | Rust crates, see below | A release file, or its source and a C toolchain, BSD-2-Clause [L3] | Those of A and B1 | None |
| Code to maintain | The whole loader | A configuration, an adapter for the protocol, the state outside it | A configuration and most of A | A second kernel entry |
| Replaces the `bootloader` crate on x86-64 | Yes | Yes | Yes | No |
| Tried | A prototype on macOS | No | No | A prototype on macOS |

No option ran on Ubuntu, and no rebuild was compared between hosts. That time and risk are not measured.

### Why A

One policy says which generation starts, how often, when recovery starts, and what is trusted. It
must agree with Axiom's update service and rollback protection. With A, one program owns it.

B1 saves the most work now. Limine has page tables, workarounds for firmware faults, entry at
EL2, measured boot, and a bound of one attempt. With A, Axiom writes all of these. The cost of
B1 is a second owner. The hash of the configuration, which names each kernel with its
hash, is part of the signed loader. So with verified boot on, each new generation needs a
changed loader with a new signature. That follows from the documents and was not tried.

B2 avoids the new signature. The firmware checks the second program, so a fixed menu leaves
Limine unchanged. [L2] But the stage then owns trial state, recovery, and trust, which is most
of A, behind one more program. B1 also follows a protocol that moves. Revisions 0 to 5 are
deprecated and 6 is current. [L4] Eight releases came out from 2026-10-27 to 2026-12-16. [L3]

C is the smallest start. It needs a kernel entry with the MMU off that is deleted later, and it
tests nothing of the path that real machines use. A tests firmware, image, and handoff early.

## The loader

1. Refuse to go on at EL2, while the loader can still print.
2. Read the kernel from the volume that the loader itself came from, and check it, see below.
3. Allocate one span of pages of type `EfiLoaderCode`, copy the segments, clear the rest, and apply the
   relocations. On ARM64, clean the data cache and invalidate the instruction cache.
4. If the firmware has the memory attribute protocol, make code read-only and executable, data writable
   and not executable, and constants and all unused pages of the span read-only and not executable.
5. Close all files and protocols, free what is not needed, and fill the record. Only then allocate
   a buffer for the memory map, with spare room.
6. Get the memory map and call `ExitBootServices`. If the key is stale, do both again, with
   at most four attempts in total. [U3]
7. Mask all interrupts in `DAIF` and enter the kernel.

**Failures.** Before the first call of `ExitBootServices`, a failure prints one line that names
the step and the file, if the firmware gave the loader a console. The loader then frees everything
it owns, also the kernel pages whose permissions it changed, and returns an error to the firmware.
This includes a failure of the first `GetMemoryMap`. If restoring permissions or freeing pages fails
during that cleanup, the loader prints a second line and resets the machine. A panic in the loader
also resets through the runtime services. The loader leaves the firmware's watchdog running, so a
hang in the loader ends in a reset. After the first call of `ExitBootServices`, even a failed one, the firmware may be
partly shut down. The loader then calls only `GetMemoryMap` and `ExitBootServices`, allocates
nothing, and prints nothing through the firmware. If the attempts run out, the map no longer fits,
or either call returns any other error, it resets the machine through the runtime services. If
the reset returns, it masks interrupts and stops the CPU.

**Page permissions.** The tested firmware lacks the attribute protocol and lets loader code pages be
written and executed. Axiom enforces page permissions once the ARM64 memory work has its page tables.

**The kernel file.** The kernel is a position-independent ELF file. The loader accepts only
this subset, with a fixed limit for each count and size, and with overflow checks on sums:

- 64-bit, little-endian, for the machine of the loader, without an interpreter, shared
  libraries, or thread-local data.
- Page-aligned load segments in ascending order, none empty, without overlap, and none both
  writable and executable. The file part is inside the file and not larger than the memory part.
- An entry point inside the file part of an executable load segment.
- Only relative relocations. The dynamic section and the relocation table lie in the file part of
  a load segment, and the dynamic section has the same size in the file and in memory. Each target is aligned and lies fully inside a writable load segment, and each
  result points into the kernel.

This contract is for the kernel only. `elf-check` stays the check for user programs. The loader
reads each file once, into memory that it owns, and every later check, measurement, and use
works on that copy. The first version checks no signature, but this order holds from the start.

### Source and dependencies

| New directory | Content |
| --- | --- |
| `kernel/loader/` | The UEFI program, with `test = false` and `bench = false`. It cannot run on the host, and either harness would add a second panic handler. |
| `kernel/loader/core/` | A `no_std` library with host tests: the ELF check, the relocation, and the bounded loop of step 6, which takes the two firmware calls as arguments |
| `kernel/boot-handoff/` | The record, a `no_std` library that the loader and the kernel share |

The loader is built for `aarch64-unknown-uefi`, later also for `x86_64-unknown-uefi`. The kernel
is built for `aarch64-unknown-none-softfloat`, so the compiler never uses vector registers that an
entry does not save. Its link flags make it position-independent and separate its load segments on
4 KiB boundaries. The loader is linked with a fixed PE timestamp and without debug data. In a probe,
two links of one program differed in both.

| Way to call the firmware | Adds to the lock file | Assessment |
| --- | --- | --- |
| `uefi` 0.42.0, 2026-12-07 | `uefi`, `uefi-raw`, `uefi-macros`, `uguid`, `ucs2`, `ptr_meta`, `ptr_meta_derive` | Chosen. Safe wrappers for files, memory, and the TPM protocol. |
| `uefi-raw` 0.18.0, 2026-12-07 | `uefi-raw`, `uguid` | Rejected. Types only, so Axiom would write every unsafe call. |
| `r-efi` 7.2.0 | `r-efi` | Rejected for the same reason |

`uefi` and `uefi-raw` offer MIT or Apache-2.0. [R1] `ucs2` 0.3.3 is under MPL-2.0, so `deny.toml`
gets an exception that names `ucs2`. The x86-64 image already contains `uefi` 0.38.0 and `ucs2` through
the `bootloader` crate. `uefi` made five 0.x releases between 2026-06-22 and 2026-12-07, and
each may break callers, so the version is pinned exactly.

Step 6 does not use the crate's `exit_boot_services`. That unsafe function panics if it cannot
allocate the map, tries twice, then resets, and never returns an error. [R2] The loader calls
the two raw services, so that the limit is Axiom's and a host test can reach every outcome.

## The handoff

The kernel starts at the entry point of its ELF file, in this state on ARM64. "Interim" rows
belong to version 0 of the record, and the ARM64 memory work replaces them.

| Item | State |
| --- | --- |
| `x0` | Physical address of the record, aligned to 8 bytes. Interim. |
| MMU and caches | On, with the firmware's identity mapping and 4 KiB pages. Interim. |
| Mapped memory | The kernel, the page with the record, and the registers of the serial port. Interim. |
| Exception level and interrupts | EL1, all masked in `DAIF` |
| Kernel memory | Loaded, relocated, unset data cleared, instruction cache clean |
| Stack, vector table, other registers | Undefined. Boot services have ended. |

UEFI promises an identity mapping of RAM while boot services run, [U2] but not of device
registers. So the interim rows hold only for the firmware and QEMU versions that the tests use.
The kernel's entry is assembly that uses no stack. It masks interrupts, sets its own stack and
vector table, and only then calls Rust.

At EL2, the prototype's first exception went to the firmware. So the first version refuses EL2, and the
tests start at EL1. The ARM64 memory work handles EL2. Its record decides the kernel's level then.

### The record

| Offset | Size | Field | Reader |
| ---: | ---: | --- | --- |
| 0 | 8 | Magic number | The kernel entry refuses a wrong value |
| 8 | 4 | Version, 0 for now | The kernel entry refuses another version |
| 12 | 4 | Size of the record in bytes | The kernel entry refuses any value but 16 in version 0 |

Version 0 is only this header of 16 bytes, with `#[repr(C)]` and little-endian fields. It lies in a
page of its own, of type `EfiLoaderData`, which is mapped until the kernel has checked it. The
first kernel keeps no reference to it. Version 0 can change in every build, because one build
makes both sides. The common loader work turns the record into a contract, before an installed
loader starts a kernel from another build.

Following [ADR 0047](0047-kernel-architecture-interface.md), each later field comes with its
first reader. The ARM64 memory work must keep these rules of ADR 0047 for the map and archive:

- The map keeps the order and the extents that the firmware reported.
- Data that the kernel still reads stays valid for its life. UEFI lets the kernel reuse
  boot-services memory, so such data is copied out of it or reserved.
- The kernel image, page tables, stacks, boot data, and the archive are never called usable.

### What the first ARM64 kernel runs

It has its own short boot entry, which checks the header, prints, runs one test case, and ends. The
panic handler prints through the architecture's emergency writer, because `console` is not there.
It fills no `BootData` and never calls the common boot sequence, which needs a memory map and
paging. This is a transitional exception to ADR 0047, and the ARM64 memory work removes it.

| Used from the architecture interface | Waits for the ARM64 memory work |
| --- | --- |
| Emergency serial output, vector table and kernel exception entry, return from a breakpoint, terminal halt, test exit | The common modules `boot`, `console`, `devices`, `memory`, `process`, `scheduler`, `syscall`, `filesystem`, `ipc`, `objects`, and `tests` |

QEMU documents only the start of flash and of RAM as fixed. [Q1] The first kernel uses the
constant `0x0900_0000` for the serial port, and the runner fixes the machine to `virt-8.2`, which
QEMU 8.2 and 11.1 both have. The ARM64 memory work reads the firmware's tables.

## Image and runner

The ARM64 branch of `tools/build-image.sh` builds only the loader and the kernel, no user programs or
boot archive. The image's name contains the target. x86-64 stays the default. The image has a
protective MBR, a GPT, and one FAT ESP. The loader is `\EFI\BOOT\BOOTAA64.EFI`. The firmware uses that
name when a boot option points to a volume and names no file. [U1] Only the boot test shows that it
finds the VirtIO disk. The kernel is `\axiom\kernel` on the same ESP. The image tool uses `fatfs` and
`gpt`, which are in the lock file today, and fixed dates and identifiers.

| Part of the QEMU run | macOS (Homebrew) | Ubuntu 24.04 |
| --- | --- | --- |
| Firmware, read-only flash [Q3] [P1] | `edk2-aarch64-code.fd` | `/usr/share/AAVMF/AAVMF_CODE.fd` |
| Variable store, a fresh writable copy per boot | `edk2-arm-vars.fd` | `/usr/share/AAVMF/AAVMF_VARS.fd` |

Both hosts use the machine `virt-8.2`, the CPU `cortex-a72`, TCG, and a `virtio-blk-pci` disk.
`tools/test-serial.sh --arch aarch64` accepts only these cases. The line patterns are those of x86-64.
The ARM64 emulator and firmware have their own override variables, `QEMU_AARCH64`, `AAVMF_CODE`, and
`AAVMF_VARS`, so an override for x86-64 does not reach these cases. CI runs the debug cases, and the
release workflow runs the release cases.

| Case | Lines, each exactly once | Status |
| --- | --- | ---: |
| `boot` | `Axiom: booted` | 33 |
| `breakpoint` | `Axiom: booted`, then `EXCEPTION: BREAKPOINT at 0x...`, then `test breakpoint: returned` | 33 |
| `panic` | `Axiom: booted`, then `KERNEL PANIC at ...: intentional test panic` | 35 |

## Ending QEMU in tests

ARM64 test images end QEMU with the semihosting call `SYS_EXIT_EXTENDED`, the reason
`ADP_Stopped_ApplicationExit`, and a status. [S1] Only a kernel built with `qemu-test` contains the
call, and the runner adds `-semihosting-config enable=on,target=native`.

| QEMU status | Meaning | Result for these cases |
| ---: | --- | --- |
| 33 | The kernel reported success | Pass, if the lines also match |
| 35 | A panic or a fatal exception | Pass only for a case that expects it |
| 0 | Power off, or a reset under `-no-reboot`, for example by the loader | Fail |
| Other, or the time limit | QEMU failed, or the guest hangs | Fail |

The interactive x86-64 cases end with `reboot` and still expect 0. The PSCI call `SYSTEM_OFF` ends
this QEMU run with 0 after success and after a panic, so it stays the way to power off a normal
system. `pvpanic-pci` reports panic and shutdown as events, not as chosen statuses, and needs PCI. [Q4]

Semihosting lets a trusted guest use files of the host. It is on only for test images that Axiom
built, and only for privileged code, which is QEMU's default. In QEMU 11.1.2 it works only under
TCG, QEMU's own emulation, [Q2] so ARM64 tests use TCG. If it is missing, the exit instruction
raises an exception, and a handler that calls the exit again loops forever. So the kernel
remembers that it is ending. A second attempt prints one line, masks interrupts, and stops.

## What the loader must allow for

- **Fallback.** The loader records an attempt durably before it starts a trial generation, up to
  a limit. If it cannot, it starts the last good generation that the trust and rollback rules
  still allow, or else recovery. A power cut leaves the old or the new record.
- **Writers.** The loader counts attempts, and the running system reports that a generation is
  healthy. The chosen storage must let both write safely.
- **Recovery.** Its entry does not depend on the active generation or its state, and the trust
  rules apply to it. A person can choose it. The loader starts it when no generation is allowed.
- **Neighbours.** An installed loader has its own directory and boot entry. It does not take over
  `\EFI\BOOT\` from another system.
- **Trust.** With verified boot on, the loader starts nothing that it did not check: kernel,
  archive, and what selects them. An unsigned image stays possible and says so.
- **Migration.** An installed system can turn on verified boot later and keep its user data. If a
  design cannot do that, it needs a decision before the installer writes a disk.
- **Measurement.** The loader measures what it starts, before boot services end. The rollback floor
  is a separate rule. Without a supported TPM and firmware, a documented weaker profile applies.
- **Input.** ESP data is untrusted. Its readers are bounded, do not panic, and have host tests.

## Alternatives

- **`systemd-boot`.** It counts attempts in entry names, [D1] but like B2 it starts UEFI programs.
- **The kernel as a UEFI program.** The firmware would start each generation as its own boot
  entry, and `BootNext` allows one trial. [U4] Every kernel would carry firmware code, and
  fallback, recovery, and trust would depend on each machine's firmware.
- **Extending the `bootloader` crate.** Its documentation calls it an experimental x86-64
  loader, and its plan for ARM64 is an open issue. [B1]

## Consequences

Axiom maintains a loader that runs before every protection of the kernel, so a fault in it is
serious, and it grows until verified boot. Until x86-64 moves over, two loaders exist.

## Changes to other documents and settings

- [ADR 0047](0047-kernel-architecture-interface.md): the transitional exception for the first
  ARM64 kernel, and the target conditions in `kernel/src/main.rs`. `bootloader_api` and `x86_64`
  stay unconditional, because the pinned Cargo still panics when they are not.
- [ADR 0035](0035-boot-artifacts-and-program-validation.md): its common loader is this one.
  [Invariants](../invariants.md): the entry state on ARM64, once it is built.
- [Architecture](../ARCHITECTURE.md), "Source layout", and `tools/check-layout.sh`: the new
  directories, and target conditions in `kernel/src/main.rs` only, for crate attributes such as
  `abi_x86_interrupt`, the module list with `alloc`, and the writer of the panic handler.
- [Development](../DEVELOPMENT.md), the image and test scripts, and CI: the ARM64 branch, its
  firmware, and the packages `qemu-system-arm` and `qemu-efi-aarch64`.
- `deny.toml`: the exception for `ucs2`. `rust-toolchain.toml`: both ARM64 targets. `about.toml`:
  both, when a release first contains an ARM64 image. Until then the notices of a release still
  list the loader's crates, because the notice tool keeps the dependencies that a workspace crate
  always has, and the pinned Cargo panics when they are limited to ARM64. No notice is missing. `.cargo/config.toml`: the link flags above, and
  `-Ztranslate-remapped-path-to-local-path=no` for both.

## Open decisions

| Decision | Proposal | Owner | Deadline |
| --- | --- | --- | --- |
| Who builds the kernel's first page tables | Open. The owner must give the kernel the map and the stable physical mapping of ADR 0047 before the common boot sequence. | ARM64 memory record | Before that work |
| At which level the kernel starts when the firmware starts the loader at EL2 | None yet | ARM64 memory record | Before that work |
| ACPI or device tree first on ARM64. QEMU's firmware offers one of them, never both. [E1] | ACPI first is the plan, because the x86-64 platform work needs a bounded reader anyway | ARM64 memory record | Before that work |
| Where the boot state lives: a file on the ESP, UEFI variables, or an area that the installer reserves | None yet | Common loader contract | Before the installer writes a disk |
| How the loader checks a generation: by the firmware's key list, or by a key inside the signed loader | A key inside the loader. The user then signs the loader once, and updates need no private key of the user. With the key list, each generation needs a signature that the firmware accepts. | Common loader contract, then verified boot record | Before the installer writes a disk |
| ARM64 firmware with Secure Boot for tests on macOS | None yet | Verified boot record | Before that work |

## Invariants, tests, and evidence

| Test | Shows |
| --- | --- |
| The three cases from the GPT image, debug and release, on macOS and Ubuntu | Lines and statuses as in the table, and the interim rows of the handoff |
| Host tests of the ELF check, one for each rule, and a file cut at every header field | A named error, no panic, and no write outside the kernel |
| The first `GetMemoryMap` fails, before any exit call | The loader's line, everything freed, and an error returned to the firmware |
| Host tests of step 6: a stale key once, stale keys until the limit, a map that no longer fits, and any other error of either call after the first exit call | One retry, then a jump. In the other cases a reset, and no other firmware call. |
| A test loader that always passes a stale key | No banner, and status 0 after the reset, which counts as a failure |
| An image without the kernel, one with a damaged kernel, and `virtualization=on` | The loader's line for that step, and no banner |
| Wrong magic number, wrong version, and sizes 15 and 17 in the record | The kernel's line that names the refused header, no test case, and status 35. The status alone is not enough. |
| The `boot` image without semihosting | The line of the terminal halt exactly once, then the time limit |
| Fresh builds in separate build directories, on macOS and Ubuntu 24.04 | The same bytes for the kernel, the loader, and the disk |
| Cargo's target selection for ARM64, without a build | The explicit target reaches the manifests of the kernel and of every user program. The user runtime still uses x86-64 registers, so the programs are not built. |
| All x86-64 cases | No change |

Evidence on 2026-12-29, from the implementation, on arm64 macOS with QEMU 11.1.2 and its ARM64
firmware, and in an Ubuntu 24.04 container with its `qemu-system-arm` and `qemu-efi-aarch64`:

- The three cases pass in debug and release on both hosts, with the statuses 33, 33, and 35. All
  x86-64 cases pass, and the x86-64 boot archive keeps its SHA-256.
- Fresh release builds in two build directories give the same bytes, and the same bytes on both
  hosts: the loader `570d88fa...`, the kernel `fa2279be...`, and the disk `2213e3e2...`.
- The host tests cover each rule of the kernel file and each path of step 6. Each of 36 changes
  that removes one rule or path makes a test fail.
- Forced failures on macOS: a wrong record ends with its line and 35; four stale keys reset; a
  failed first map prints its line and frees all four allocations; a failed cleanup prints both
  lines and resets; a missing or damaged kernel and a start at EL2 print the loader's line and no
  banner; without semihosting the halt line appears once. Moving the vector table or reporting a
  panic as success makes its case fail.

Not verified: firmware with the attribute protocol, a loader without a console, Secure Boot or a
TPM on ARM64, and real boards. QEMU's ARM64 firmware lists no Secure Boot. [Q3] Ubuntu has a
secure build. [P1]

## Sources

Checked on 2026-12-29.

- UEFI 2.11: U1 [3.5.1.1](https://uefi.org/specs/UEFI/2.11/03_Boot_Manager.html#removable-media-boot-behavior), and "Load Option Processing" in the UEFI Forum's [source of chapter 3](https://github.com/UEFI/UEFI-Specification-Release/blob/UEFI_2.11/source/03_Boot_Manager.rst#L68). U4 `BootNext`, in the same section of that [source](https://github.com/UEFI/UEFI-Specification-Release/blob/UEFI_2.11/source/03_Boot_Manager.rst#L62). U2 [2.3.6](https://uefi.org/specs/UEFI/2.11/02_Overview.html#aarch64-platforms) and [7.2](https://uefi.org/specs/UEFI/2.11/07_Services_Boot_Services.html#memory-allocation-services). U3 [7.4.6](https://uefi.org/specs/UEFI/2.11/07_Services_Boot_Services.html#efi-boot-services-exitbootservices). T1: TCG [EFI Protocol Specification](https://trustedcomputinggroup.org/wp-content/uploads/EFI-Protocol-Specification-rev13-160330final.pdf), revision 00.13, 2016.
- QEMU 11.1.2: Q1 [`virt.rst`](https://github.com/qemu/qemu/blob/v11.1.2/docs/system/arm/virt.rst). Q2 [`emulation.rst`](https://github.com/qemu/qemu/blob/v11.1.2/docs/about/emulation.rst#semihosting). Q3 [firmware descriptor](https://github.com/qemu/qemu/blob/v11.1.2/pc-bios/descriptors/60-edk2-aarch64.json). Q4 [`pvpanic.rst`](https://github.com/qemu/qemu/blob/v11.1.2/docs/specs/pvpanic.rst). Direct load of an ELF file: QEMU 8.2.2 [`boot.c`](https://github.com/qemu/qemu/blob/v8.2.2/hw/arm/boot.c).
- S1: Arm [semihosting](https://github.com/ARM-software/abi-aa/blob/2026Q3/semihosting/semihosting.rst), 2026Q3. Relocations: Arm [ELF for AArch64](https://github.com/ARM-software/abi-aa/blob/2026Q3/aaelf64/aaelf64.rst), 2026Q3. EDK II `edk2-stable202402`: E1 [`PlatformHasAcpiDtDxe.c`](https://github.com/tianocore/edk2/blob/edk2-stable202402/OvmfPkg/PlatformHasAcpiDtDxe/PlatformHasAcpiDtDxe.c),
- Limine 12.12.0: L1 [configuration](https://github.com/Limine-Bootloader/Limine/blob/v12.12.0/CONFIG.md) and [one-time entry](https://github.com/Limine-Bootloader/Limine/blob/v12.12.0/common/lib/bli.c). L2 [usage](https://github.com/Limine-Bootloader/Limine/blob/v12.12.0/USAGE.md). L3 [release](https://github.com/Limine-Bootloader/Limine/releases/tag/v12.12.0) and [installation](https://github.com/Limine-Bootloader/Limine/blob/v12.12.0/INSTALL.md). L4 [boot protocol](https://github.com/Limine-Bootloader/limine-protocol/blob/877c2d4c50e170575f8b8e7fbf7b8fa89b1dc157/PROTOCOL.md) of 2026-11-14.
- D1: systemd, [Automatic Boot Assessment](https://systemd.io/AUTOMATIC_BOOT_ASSESSMENT/). B1: `bootloader` [README](https://github.com/rust-osdev/bootloader) and [issue 242](https://github.com/rust-osdev/bootloader/issues/242), last changed 2026-09-23.
- R1: crates.io, [`uefi` 0.42.0](https://crates.io/crates/uefi/0.42.0), [`uefi-raw` 0.18.0](https://crates.io/crates/uefi-raw/0.18.0), [`ucs2` 0.3.3](https://crates.io/crates/ucs2/0.3.3), [`r-efi` 7.2.0](https://crates.io/crates/r-efi/7.2.0). R2: [`boot.rs`](https://github.com/rust-osdev/uefi-rs/blob/uefi-v0.42.0/uefi/src/boot.rs#L1859-L1895) of `uefi` 0.42.0. P1: Ubuntu 24.04 [`qemu-system-arm`](https://packages.ubuntu.com/noble-updates/qemu-system-arm) and the [file list](https://packages.ubuntu.com/noble-updates/all/qemu-efi-aarch64/filelist) of `qemu-efi-aarch64`.
