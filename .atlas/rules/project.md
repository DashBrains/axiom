# Project rules

Axiom boots a `no_std` Rust kernel and ring-3 programs on x86-64 QEMU. See `Cargo.toml` for workspace settings and `docs/roadmap.md` for the public roadmap.

Read `rust-toolchain.toml` and `.cargo/config.toml` for the pinned toolchain and target flags; `feature-unification = "package"` keeps host features out of bare-metal builds.

## Sources of truth

Code and tests outrank stale docs. Read the latest entry in `docs/status.md` first, then read what the task touches.

| Task touches | Document |
| --- | --- |
| Milestone | Its brief and `docs/DEVELOPMENT.md` |
| Memory, paging, interrupts, handles, syscalls, scheduling, devices, files, channels, or networking | Matching section of `docs/invariants.md` |
| New crate, directory, interface, ABI, or protocol | `docs/ARCHITECTURE.md` ("Source layout"), `docs/DESIGN.md`, and `docs/adr/` |
| QEMU, image build, or scripts | `docs/DEVELOPMENT.md` ("Regression checks", "Engineering notes") |

## Workflow and layout

- Follow the non-negotiable rules in `docs/DEVELOPMENT.md`. Implement only the briefed milestone (rule 2) and follow its scope and stop conditions.
- Inspect code and tests first. If prerequisites are missing or docs contradict the code, stop and report the mismatch instead of implementing missing work.
- Follow "Source layout" in `docs/ARCHITECTURE.md`. `tools/check-layout.sh` checks allowed paths, workspace membership, and rule 8. Stop and propose a layout change if code fits no documented path.
- For any boundary, invariant, or public ABI change, add an ADR in `docs/adr/` and update affected design, architecture, and invariant docs in the same change. Distinguish verified behavior from proposed design.
- Cite an ADR (`ADR 0018`) or invariant (`V12`) in comments only where needed for a non-obvious constraint.
- Separate logical steps inside a function (setup, guards, main work, result) with blank lines.

## Replaced pack rules

- For kernel subsystems, use `kernel/src/<subsystem>/mod.rs` instead of the `rust` pack module layout. Only `main.rs` sits directly in `kernel/src/`.
- The `rust` pack's `lib.rs` wiring rule applies to new crates; do not split existing crate roots unless the task asks.

## Target classes

| Area | Paths | Rules |
| --- | --- | --- |
| Kernel | `kernel/` | All rules plus Kernel invariants below. |
| `no_std` libraries | `kernel/<library>/`, `drivers/`, `protocols/`, library crates in `system/` and `runtime/` | Parsers of untrusted input add `indexing_slicing` and `string_slice` at the crate root. |
| User programs | `system/shell/`, `system/utilities/`, `system/networking/netd` | `no_std`, built in release; a panic exits the program. |
| Host tools | `tools/*/` | `std`; a top-level `String` error is fine. |
| Tests | `#[cfg(test)]`, `kernel/src/tests/` | May `unwrap`, `expect`, index, and panic. `kernel/src/tests/` is feature-gated, so `clippy.toml` test exemptions miss it; use narrow `#[expect(..., reason = "...")]`. |
| Scripts | `tools/*.sh` | Pass `shellcheck` and macOS bash 3.2. |

## Kernel invariants and pitfalls

- Interrupt, exception, panic, and early-boot paths are bounded, non-blocking, and allocation-free, and take no lock interrupted code may hold (A5, I1, I3). Handlers acknowledge hardware and update minimal shared state without running task or shell logic.
- Never yield the CPU while holding a lock (S2), and follow the lock order (A6).
- Validate every user pointer, syscall number, length, handle, ELF field, device descriptor, packet field, and on-disk field before acting (`docs/DEVELOPMENT.md` rule 4, U6).
- Ring 3 may use x87, SSE, and SSE2. The scheduler saves them when a user thread leaves that has not finished, and loads them when one comes (I7). The kernel is soft-float. The programs are built for `x86_64-axiom-user`, which has SSE and SSE2 (`tools/programs.sh`). Use `tools/build-image.sh` for reproducible boot archives.

## Lints and dependencies

- Every crate inherits `[workspace.lints]` in `Cargo.toml` and `clippy.toml`. Crates needing `unsafe` opt out once at the crate root with `#![expect(unsafe_code, reason = "...")]` (never `#![allow(unsafe_code)]`, because `allow_attributes = "warn"` fails CI).
- Record every new dependency and its purpose in `docs/status.md`, and satisfy `deny.toml` (`cargo deny check`).

## Working commands and validation

Run targeted checks. CI runs the `checks`, `ext4`, `miri`, `qemu`, and `qemu-release` targets of `tools/ci.sh` on Ubuntu 24.04. Milestones run `tools/ci.sh all`. Exercise changed scripts through their normal entry points under macOS bash 3.2.

| Command | Checks |
| --- | --- |
| `tools/check-layout.sh` | Source layout and rule 8 |
| `cargo fmt --all --check` / `shellcheck tools/*.sh` | Formatting and shell lint |
| `cargo deny check` | Advisories, bans, licenses, and sources (`deny.toml`) |
| `cargo clippy --workspace --all-targets [--features kernel/test-<case>] -- -D warnings` | Workspace or one kernel test feature Clippy |
| `cargo test -p <crate>` | One crate's host tests (`cargo test --workspace --exclude kernel` for all) |
| `tools/build-image.sh [--release] [--test] [--test-case NAME]` | Release user programs, initramfs, and UEFI image |
| `tools/test-serial.sh [--release] [CASE...]` | Named or all QEMU cases (`AXIOM_NET_PORT` shifts UDP 47201/47202) |
| `tools/ci.sh checks` | Layout, fmt, shellcheck, metadata, cargo-deny, all Clippy features (`lint-all-cases`), host tests, release image, no vector registers in its kernel, third-party notices |
| `tools/ci.sh ext4` | Compare `mkext4` test volumes with e2fsprogs 1.47.0 or later. macOS uses Docker. |
| `tools/ci.sh miri` / `qemu` / `qemu-release` / `all` | Miri on VirtIO drivers (`virtio-core`, `virtio-blk`, `virtio-net`) and the program heap (`program-heap`), all QEMU cases, the same cases in release, or `checks`, `ext4`, `miri`, and `qemu` in sequence |
| `tools/run-qemu.sh [--release] [--keep-disk] [--net \| --internet]` | Interactive QEMU boot (not a deterministic check) |

- Never weaken a lint, test or CI step to make a check pass.
- Report preexisting failures separately with their output. Never fix unrelated code or hide a failure.
- Milestones also run `tools/ci.sh qemu-release`, the Ubuntu 24.04 container check, and the interactive smoke test.
- `.github/workflows/release.yml` triggers on `vX.Y.Z` tags, checks `Cargo.toml` version and `docs/releases/vX.Y.Z.md`, runs `tools/ci.sh all` and `tools/ci.sh qemu-release`, and publishes the UEFI image.

## Required handoff and commits

Before finishing a milestone or any behavior change, add a `docs/status.md` entry with:

- task or milestone name and `complete` or `blocked` state (mark `blocked` if QEMU, the toolchain, or a required tool is missing);
- exact verification commands and results;
- changed files and their purpose;
- architectural decisions or new dependencies;
- concrete known limitations;
- for a milestone, the next milestone marked not started;
- for a completed release horizon, the release version and `docs/releases/vX.Y.Z.md` ready for approval.

Use `release:` as the Conventional Commit prefix for release commits.
