# Project rules

Axiom is a bootable `x86_64` Rust OS developed under QEMU. It combines a `no_std` kernel, ring-3 user programs and services, and host tools. See `Cargo.toml` for workspace settings and `docs/BUILD_SPEC.md` for roadmap state.

Read `rust-toolchain.toml` and `.cargo/config.toml` for the pinned toolchain and target flags; `feature-unification = "package"` keeps host features out of bare-metal builds.

## Sources of truth

Code and tests outrank stale docs. Read the latest entry in `docs/status.md` first, then read what the task touches.

| Task touches | Document |
| --- | --- |
| Milestone or roadmap item | `docs/BUILD_SPEC.md` (milestone, rules, regression checks) |
| Memory, paging, interrupts, handles, syscalls, scheduling, devices, files, channels, or networking | Matching section of `docs/invariants.md` |
| New crate or directory, component interface, ABI, or protocol | `docs/ARCHITECTURE.md` (§13 for layout) and `docs/adr/` |
| QEMU cases, image build, or host scripts | `docs/BUILD_SPEC.md` ("Regression checks", "Engineering notes carried forward") |

## Workflow and layout

- BUILD_SPEC "Non-negotiable rules" apply to every change.
- Implement one milestone per run (BUILD_SPEC rule 2), follow its scope, and never start the next milestone.
- Inspect code and tests first. If prerequisites are missing or docs contradict the code, stop and report the mismatch instead of implementing missing work.
- Place every file where `docs/ARCHITECTURE.md` §13 specifies. `tools/check-layout.sh` enforces top-level entries, area directories, workspace membership, and rule 8 (no inline assembly or `x86_64::` outside `kernel/src/arch/`). Stop and propose a layout change if new code fits no documented path.
- Update `docs/ARCHITECTURE.md` or `docs/invariants.md` and add an ADR in `docs/adr/` for any architectural boundary, invariant, or public ABI change. Update affected docs in the same change and separate verified behavior from proposed design.
- Cite an ADR (`ADR 0018`) or invariant (`V12`) in comments only where needed for a non-obvious constraint.
- Separate logical steps inside a function (setup, guards, main work, result) with blank lines.

## Replaced pack rules

- `rust` ("Crates and modules", `<module>.rs` beside `<module>/`) does not apply to kernel subsystems. Kernel subsystems use `kernel/src/<subsystem>/mod.rs`, with only `main.rs` directly in `kernel/src/`, as `tools/check-layout.sh` enforces.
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
- Validate every user pointer, syscall number, length, handle, ELF field, device descriptor, packet field, and on-disk field before acting (`docs/BUILD_SPEC.md` rule 4, U6).
- Ring 3 has no SSE, and boot archives must come from `tools/build-image.sh` for reproducibility (BUILD_SPEC "Engineering notes carried forward").

## Lints and dependencies

- Every crate inherits `[workspace.lints]` in `Cargo.toml` and `clippy.toml`. Crates needing `unsafe` opt out once at the crate root with `#![expect(unsafe_code, reason = "...")]` (never `#![allow(unsafe_code)]`, because `allow_attributes = "warn"` fails CI).
- Never weaken lint levels, add `#[allow]`, add `#[ignore]`, delete tests, or loosen CI to pass a check.
- Record every new dependency and its purpose in `docs/status.md`, and satisfy `deny.toml` (`cargo deny check`).

## Working commands and validation

Run targeted checks for what you changed. GitHub CI (`.github/workflows/ci.yml`) runs `tools/ci.sh checks`, `tools/ci.sh miri`, and `tools/ci.sh qemu` on `ubuntu-24.04`. Milestones run `tools/ci.sh all` (BUILD_SPEC "Regression checks"). After changing `tools/*.sh`, run the changed scripts under macOS bash 3.2, because CI runs only on Linux.

| Command | Checks |
| --- | --- |
| `tools/check-layout.sh` | Source layout (`docs/ARCHITECTURE.md` §13) and rule 8 |
| `cargo fmt --all --check` / `shellcheck tools/*.sh` | Formatting and shell lint |
| `cargo deny check` | Advisories, bans, licenses, and sources (`deny.toml`) |
| `cargo clippy --workspace --all-targets [--features kernel/test-<case>] -- -D warnings` | Workspace or one kernel test feature Clippy |
| `cargo test -p <crate>` | One crate's host tests (`cargo test --workspace --exclude kernel` for all) |
| `tools/build-image.sh [--release] [--test] [--test-case NAME]` | Release user programs, initramfs, and UEFI image |
| `tools/test-serial.sh [--release] [CASE...]` | Named or all QEMU cases (`AXIOM_NET_PORT` shifts UDP 47201/47202) |
| `tools/ci.sh checks` | Layout, fmt, shellcheck, metadata, cargo-deny, all Clippy features (`lint-all-cases`), host tests, release image |
| `tools/ci.sh miri` / `qemu` / `all` | Miri on VirtIO drivers (`virtio-core`, `virtio-blk`, `virtio-net`), all QEMU cases, or full sequence |
| `tools/run-qemu.sh [--release] [--keep-disk] [--net \| --internet]` | Interactive QEMU boot (not a deterministic check) |

- Report preexisting failures separately with their output. Never fix unrelated code or hide a failure.
- Milestones and releases also run `tools/test-serial.sh --release`, the Ubuntu 24.04 container check, and the interactive smoke test.
- `.github/workflows/release.yml` triggers on `vX.Y.Z` tags, checks `Cargo.toml` version and `docs/releases/vX.Y.Z.md`, runs `tools/ci.sh all` and `tools/test-serial.sh --release`, and publishes the UEFI image.

## Required handoff and commits

Before finishing a milestone or any behavior change, add a `docs/status.md` entry with:

- task or milestone name and `complete` or `blocked` state (mark `blocked` if QEMU, the toolchain, or a required tool is missing);
- exact verification commands and results;
- changed files and their purpose;
- architectural decisions or new dependencies;
- concrete known limitations;
- for a milestone, the next milestone marked not started;
- for a completed release horizon, the release version and `docs/releases/vX.Y.Z.md` ready for approval.

Summarize the outcome, list verification performed, and disclose anything incomplete or unverified in the final response. Use `release:` as the Conventional Commit prefix for release commits.
