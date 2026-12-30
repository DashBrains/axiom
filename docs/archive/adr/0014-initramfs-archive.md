# ADR 0014: Initramfs archive and programs in `/bin`

- Status: accepted (M12)
- Date: 2026-09-30

## Context

M8 shipped one ELF program as the bootloader ramdisk. M12 needs several
programs: a user shell and its tools, found by name, without embedding each
one in kernel code. The ramdisk is still the only way to deliver them
(`boot-image --ramdisk`), so it has to hold an archive. The kernel parses it
at boot, so the format has to be simple to validate completely.

## Decision

**Format.** A flat, canonical archive (`system/process/initramfs`, `no_std`,
host-tested), little-endian:

| Part | Size | Contents |
|---|---|---|
| Header | 16 bytes | magic `AXINITRD`, version `u16` = 1, count `u16`, reserved `u32` = 0 |
| Table | count × 48 | name `[u8; 32]` (NUL-padded), offset `u32`, length `u32`, reserved `[u8; 8]` = 0 |
| Data | — | each file at the next 16-byte boundary after the previous one (the first after the table), zero-padded; the archive ends at the boundary after the last file |

**Rules.**
- Names are 1–32 bytes of `[a-z0-9._-]`, never `.` or `..`, in strictly
  ascending byte order, so they are unique and the order is fixed.
- There are at most 32 files, each at most 512 KiB (the RAM file system's
  file limit).
- **One valid encoding.** Offsets are not free: each must be the canonical
  one. Padding must be zero, and nothing may follow the final padding, so a
  set of files has exactly one valid encoding. That makes builds
  reproducible (checked by rebuilding and comparing) and leaves the parser
  nothing to interpret.
- **Validated up front.** `Archive::parse` validates everything, so later
  access (`entries`, `get`) cannot fail. Its host tests cover every header
  and entry field, bounds, padding, trailing bytes, and single-byte flips.

**Build.**
- The host tool `mkinitramfs` packs programs as `name=path` pairs, after
  running `elf-check` on each under the kernel's loading policy.
- The policy comes from `abi::process` (the stack reservation and the
  48-page budget), so it cannot drift from the kernel's.
- `tools/build-image.sh` packs the eight programs (`cat`, `crash`, `hello`,
  `ls`, `mkdir`, `sh`, `stat`, `write`), named after their crates without
  the `user-` prefix.
- **Release builds only.** The programs are always built with the release
  profile, even for debug kernel images. Debug builds total about 630 KB,
  most of the RAM file system's 1 MiB budget; release builds total about
  130 KB.
- **Link flags.** User programs link with `-z norelro`, and
  `.data.rel.ro` sits in `.rodata`. A static non-PIE program relocates
  nothing at run time, and lld's RELRO segment would otherwise share a
  page with `.bss`, which `elf-check` refuses.
- **Reproducible across hosts.** User programs also link with
  `--strip-all`. Their symbol names hash the package ID, which includes the
  checkout path. With symbols kept, the archive built on macOS and in the
  Linux container differed only in `.strtab`. Stripped, the two are
  byte-identical (checked). *Amended in M23:* `fetch` was the first
  program to keep panic locations inside `core`, which name the toolchain
  by its absolute path on the build machine: rustc stores them as
  `/rustc/<commit>/…`, then translates them to the local `rust-src`.
  `.cargo/config.toml` now passes
  `-Ztranslate-remapped-path-to-local-path=no` for `x86_64-unknown-none`,
  so they stay `/rustc/<commit>/…` on every host. (Cargo's `trim-paths =
  "all"` was tried first: it fixed `fetch` but changed `edit`'s code on
  Linux only.) *Amended in M25:* the symbol hashes, not the checkout path,
  were the remaining risk: cargo's crate metadata depends on the host
  triple, which reorders generic instances. `tools/build-image.sh` now
  gives target crates host-independent metadata and remaps the cargo home
  (ADR 0029). *Amended with ADR 0059:* the programs are now built for
  `x86_64-axiom-user`, with `core` and `alloc` from the local `rust-src`.
  Their panic locations are real paths there, so the script also remaps the
  library source to `/rustc/<commit>`, the form above. The flag in
  `.cargo/config.toml` applies to both targets. `tools/check-programs.sh`
  refuses a program that still names a path of the build machine.

**Where programs live: copied into `/bin`.**
- At boot, `loader::install_boot_programs` parses the archive completely.
  It then creates `/bin` in the RAM file system and writes each program that
  passes `elf-check` into it. A malformed archive creates nothing, and a
  malformed program is reported and skipped.
- Programs are then ordinary files. Spawning one needs a `File` handle with
  `READ` (ADR 0015), like reading any other file, so running a program needs
  a capability, like everything else (V1). Programs on the M14 data disk
  will spawn the same way.
- The cost is RAM-file-system budget (about 156 KiB of blocks today).
  Loading also reads through the VFS into a bounded heap buffer, instead of
  from one slice.

**Rejected alternatives.**
- *Keep the archive as a separate, read-only program namespace looked up by
  name.* It's simpler and uses no file-system budget. But `spawn` would take
  a name instead of a handle, giving execution an ambient namespace outside
  the capability model.
- *`cpio` (newc).* It's well known, but has textual numeric fields,
  optional trailers, and many ways to encode the same content: more to
  validate, and no canonical form. The format can change later, since the
  archive is a build artifact, not a user ABI.

## Consequences

- `/bin` is writable through any root handle with `WRITE`, so a program can
  replace a file there. Spawn validates every image again (U10), so a bad
  file fails to load instead of misbehaving. Per-node permissions are out of
  scope.
- The installed programs use RAM-file-system space for as long as the system
  runs. The `fs` case measures usage relative to boot.
