# ADR 0010: Static ELF programs from the ramdisk

- Status: accepted (M8)
- Date: 2026-09-29

## Context

M8 replaces M7's hand-assembled test code with a workspace-built,
statically linked program. There is no filesystem yet, and ADR 0001 rules
out nested cargo builds and `-Z bindeps`. Every ELF field is hostile input.
The x86_64-unknown-none target links static PIEs by default, but M8 accepts
only `ET_EXEC`.

## Decision

- **`system/utilities/hello`:** a `no_std`, `no_main` binary. It uses
  `forced-target = "x86_64-unknown-none"` like the kernel, and `abi` is its
  only dependency.
  - Codegen stays position-independent (RIP-relative, so it works at any
    address).
  - Its `build.rs` passes `-T link.ld --no-pie --strip-debug` to this binary
    only, producing a static `ET_EXEC`. The kernel remains a static PIE.
  - `link.ld` places `.text`, `.rodata`, and `.data`/`.bss` on separate pages
    starting at `0x80_1000_0000` in the user window. The result is three
    single-permission `PT_LOAD`s (R+X, R, R+W), about 15 KiB in debug.
- **Entry convention:** `_start` runs in ring 3 with a WRITE-only console
  handle in `rdi` and a 16-byte-aligned stack, and uses only the M7 syscall
  ABI. It prints `hello from user mode` and exits 42.
- **Delivery:**
  - `tools/build-image.sh` builds `user-hello` (same profile) before the
    kernel.
  - `boot-image --ramdisk <file>` passes it to `UefiBoot::set_ramdisk`.
  - The bootloader maps the ramdisk supervisor-only, read-write, and
    no-execute in the kernel's half, and reports its frames as non-usable.
  - The kernel reads `BootInfo.ramdisk_addr`/`ramdisk_len` once (in
    `loader::init`) and never writes the ramdisk.
  - Every image, normal and test, carries it.
- **Validation (`system/process/elf-check`):** `no_std`, no dependencies, no `unsafe`,
  and host-tested with 24 tests. It is policy-driven (window, reserved
  ranges, page budget) and knows nothing about the kernel.
  - **Header:** ELF64, little-endian, version 1, `ET_EXEC`, `EM_X86_64`,
    56-byte program headers, and 1–16 headers inside the file.
  - **Segment types:** `PT_LOAD` is loaded. `PT_INTERP`, `PT_DYNAMIC`,
    `PT_SHLIB`, and `PT_TLS` are rejected. Other types are ignored (notes,
    `PT_GNU_STACK`, `PT_GNU_RELRO`, and so on).
  - **Each `PT_LOAD`:**
    - non-empty, with `filesz <= memsz`;
    - its file range inside the image, with overflow checked;
    - `[vaddr, vaddr + memsz)` inside the window;
    - no page in the loader's stack-and-guard range;
    - `p_offset ≡ p_vaddr (mod 4096)`;
    - not W+X.
  - **Across segments:** no two segments share a page. The entry point lies
    inside an R+X segment. At most 8 loadable segments and 48 pages in total.
- **Loading (`kernel/src/loader.rs`):**
  - Validate first, and map nothing until the whole image passes.
  - Then map page by page: R+X → `UserPage::Code`, R → `UserPage::ReadOnly`
    (new: read-only, no-execute), R+W → `UserPage::Data`. Copy only the
    file-backed bytes; the rest of each zeroed frame is the BSS.
  - Map the guarded user stack, delegate a WRITE console handle, and enter
    through M7's `run_at`.
  - A mapping failure drops the context, which unmaps whatever was mapped.
- **Embedded M7 programs** are now compiled into test kernels only. The
  `usermode` shell command runs the ramdisk ELF.

## Consequences

- One program per boot image. A multi-program initramfs arrives with M12.
- No relocations are applied: only fully linked `ET_EXEC` images load, and
  PIE (`ET_DYN`) is rejected.
- `PT_GNU_RELRO` is ignored, so relocated-read-only data stays writable. With
  no dynamic relocations this costs nothing today.
- Loading takes frames that are never reclaimed until M9: 7 per run for
  `user-hello` (3 segment pages and 4 stack pages), plus page tables the first
  time.
