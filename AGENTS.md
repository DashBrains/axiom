# Axiom Agent Instructions

These rules apply to every agent and every change, so that code reads the
same whoever wrote it. Architecture and invariants live in the documents
below, not here.

## Project

Axiom is a bootable Rust operating system for `x86_64`, developed under
QEMU: a `no_std` kernel, user programs and services in ring 3, and host
tools that build and test the image. Releases up to 0.5 are complete; what
follows is not planned yet (`docs/BUILD_SPEC.md`).

## Documents

Code and tests are the evidence of the current state; they outrank stale
text. Read `docs/status.md` (latest entry) for every task, then what the
task touches:

| Task touches | Read |
|---|---|
| a milestone or roadmap item | `docs/BUILD_SPEC.md`: the milestone, rules, regression checks |
| memory, paging, interrupts, handles, syscalls, scheduling, devices, files, channels, networking | the matching section of `docs/invariants.md` |
| a new crate or directory, an interface between components, the ABI, a protocol | `docs/ARCHITECTURE.md` (§13 for layout) and `docs/adr/` |
| QEMU cases, the image build, host scripts | BUILD_SPEC "Regression checks" and "Engineering notes carried forward" |

## Workflow

- Identify the single requested milestone or narrowly scoped task, and do
  only that. Do not start the next milestone; respect every "Stop before"
  in `docs/BUILD_SPEC.md`.
- Inspect the code and tests first. Confirm the prerequisites exist; if
  they do not, or the documents contradict the code, stop and report the
  mismatch instead of silently implementing missing work.
- Make the smallest coherent change that completes the task. No unrelated
  refactors, dependency upgrades, renames, or cleanup unless the task is
  one. Do not replace working boot or architecture code merely because
  another approach is more familiar.
- Put every file where `docs/ARCHITECTURE.md` §13 says it belongs. If new
  code fits no documented place, stop and propose a layout change.
- A change to an architectural boundary, an invariant, or a public ABI
  updates `docs/ARCHITECTURE.md` or `docs/invariants.md` and adds an ADR in
  the same change.
- Update the documents that describe changed behavior in the same change.
  Distinguish implemented and verified behavior from proposed design.

## Commands

| Command | Checks | Time (warm cache) |
|---|---|---|
| `tools/ci.sh all` | everything CI runs: `checks`, `miri`, then `qemu` | ~11 min |
| `tools/ci.sh checks` | layout, fmt, shellcheck, metadata, cargo-deny, clippy for the image, every kernel test feature, and all of them at once, host tests, release image | ~25 s |
| `tools/ci.sh miri` | the VirtIO drivers' host tests under Miri | ~6 min |
| `tools/ci.sh qemu` / `tools/test-serial.sh [--release] [CASE...]` | the QEMU cases (all, or the named ones) | ~5 min all |
| `cargo clippy --workspace --all-targets [--features kernel/test-<case>] -- -D warnings` | one clippy configuration | seconds |
| `cargo test -p <crate>` | one crate's host tests | seconds |
| `tools/build-image.sh [--release] [--test-case NAME]` | builds an image | seconds |
| `tools/run-qemu.sh` | boots the image interactively (not a check) | |

Times are from an Apple M2 Pro (12 cores). A cold build after `cargo clean`
takes a few minutes longer. Before declaring a milestone
complete, also run the extra checks in BUILD_SPEC "Regression checks"
(`--release`, the Ubuntu container, the smoke test).

## Where rules apply

| Area | Paths | Notes |
|---|---|---|
| Kernel | `kernel/` | every rule, plus "Kernel code" below |
| `no_std` libraries | `kernel/<library>/`, `drivers/`, `protocols/`, library crates in `system/` and `runtime/` | many parse untrusted input |
| User programs and services | `system/shell/`, `system/utilities/`, `system/networking/netd` | `no_std`, release profile, a panic exits the program |
| Host tools | `tools/*/` | `std`; a top-level `String` error is fine |
| Tests | `#[cfg(test)]`, `kernel/src/tests/` | may `unwrap`, `expect`, index, and panic: that is how a test fails |
| Scripts | `tools/*.sh` | must run under macOS bash 3.2 (BUILD_SPEC notes) |

The three sections that follow apply to all code, scripts included.

## Simplicity and design

- Choose the simplest complete solution to the current requirement. Read
  nearby code and reuse existing helpers before adding another
  implementation. Fix the cause of a problem rather than layering
  workarounds over it.
- A review finding names an example. Fix its cause and every instance of the
  pattern, not only the cited line.
- Do not reinvent the wheel. Use the language's standard facilities first
  (in Rust, `core`/`alloc`: iterators, `core::sync::atomic`, `core::cell`,
  `core::fmt`), then a small maintained dependency, before hand-rolling an
  equivalent, unless an ADR records why.
- Give each domain rule, constant, or table one authoritative definition and
  derive the rest from it.
- Represent each piece of state once. Do not keep a second copy refreshed
  by polling, duplicate fields, or parallel structures that can disagree.
  (Polling a device for its own state is fine.)
- Do not build a generic engine (traits, schedulers, registries) for a
  single caller. Within a component, work with domain values directly; do
  not turn objects into IDs only to look them up again. Handles and ids that
  cross a trust boundary are the exception. Introduce a trait when a second
  real implementation exists or a boundary genuinely needs one.
- Avoid flag-driven helpers. Replace `bool` parameters with an enum or split
  the function; if shared code accumulates caller-specific branches, split
  or inline the distinct behavior.
- Delete what you replace: remove fields, variants, docs, and tests that only
  described old behavior.
- For substantial interface changes, sketch a direct solution and at least
  one materially different alternative, then choose by actual callers and
  complexity. Routine edits need no design exercise.

## Functions and control flow

- Entry points orchestrate. `kernel_main`, a program's `main`, and subsystem
  entry points read top to bottom as a short sequence of well-named steps.
  Branching, loops, data shaping, and cleanup belong inside the named steps,
  not in the orchestrator or a forwarding layer. A closure passed to a
  helper that holds a lock or resource for its duration (`with_fs`) is
  fine when the closure is one step.
- Keep each function focused on one coherent responsibility. Extract helpers
  that name a domain action or isolate a boundary, not merely to shorten a
  function.
- Prefer guard clauses, early returns, `?`, and `let ... else` over nested
  `match`/`if let`. Handle invalid and exceptional cases first, then let the
  main path read linearly.
- Prefer straightforward loops and named steps over long iterator chains,
  nested closures, or dense boolean expressions; name meaningful conditions.
- Functions named like queries (`is_*`, `has_*`, getters) must not have side
  effects.
- Prefer a named configuration struct over more than three positional
  parameters or several parameters of the same type. Interfaces whose shape
  is fixed elsewhere (syscall registers, hardware layouts) are exempt.

## Readability and layout

- Code must not be dense. Separate logical steps inside a function (setup,
  guards, main work, result) with blank lines.
- Name a value when the name clarifies a step; return a single call directly
  instead of binding it to a variable returned on the next line.
- Use one name per concept and distinct names for distinct concepts.
- Comments explain constraints, hardware quirks, invariants, or tradeoffs the
  code cannot express. Do not narrate obvious steps, restate signatures, add
  decorative dividers, or keep commented-out code.
- Comments describe the code as it is, not its history. Do not label code
  with milestones (`M19`) or restate an ADR; history belongs in git,
  `docs/status.md`, and the ADR itself. Cite an ADR or invariant (`ADR 0018`,
  `V12`) only where the reader needs it to understand a non-obvious
  constraint.

## Rust

### Types and data modeling

- Make invalid states unrepresentable. Model mutually exclusive states with
  enums carrying their data, not `bool` flags plus `Option` fields. Match
  exhaustively; avoid `_ =>` arms on enums you own so new variants surface as
  compile errors.
- Parse, don't validate. Validate untrusted values once, at the boundary,
  into newtypes with `TryFrom` or checked constructors (addresses, frame
  numbers, rights, sizes), then pass the newtype inward. Inside the boundary,
  trust the types instead of re-checking along the call chain.
- If the compiler needs an unreachable branch, restructure so the type
  carries the fact rather than adding `unreachable!()` or a defensive check.
- Use `From`/`TryFrom` instead of narrowing `as` casts. Use `checked_*`,
  `wrapping_*`, or `saturating_*` deliberately for address and size
  arithmetic; never rely on silent overflow.
- Keep visibility as narrow as possible (`pub(crate)`, `pub(super)`). Public
  items are contracts.
- Follow the Rust API Guidelines for naming (`new`, `as_`/`to_`/`into_`,
  `try_`, `iter`), and derive common traits (`Debug`, `Clone`, `Copy`,
  `PartialEq`, `Eq`) where they are meaningful.
- Public items get `///` docs when callers need a contract, with `# Errors`,
  `# Panics`, and `# Safety` sections where applicable.

### Errors and panics

- Return structured errors across subsystem and crate boundaries: an error
  enum per subsystem. Error types that cross a crate boundary or reach a
  user implement `core::fmt::Display` and `core::error::Error`. Do not use
  strings or integers as errors, except a host tool's top-level error.
- Propagate with `?`. Recover only where the caller can take a meaningful
  action. Never silently discard a `Result`: a deliberate discard states why
  (`#[expect(clippy::let_underscore_must_use, reason = "...")]` or a helper
  whose name says the failure is irrelevant).
- No `unwrap` or `expect` outside tests. Use `?`, `let ... else`, or a typed
  error.
- No panicking indexing or slicing on untrusted data (packets, disk
  contents, ELF images, device responses, user memory); use `get`,
  `split_at_checked`, or a parser type.
- A panic is only for a broken internal invariant with no recovery, such as
  a failed boot step or a fault handler; its message names the invariant.
  Never answer a broken invariant with a silent no-op.

### Unsafe code

- Prefer safe Rust for all code that does not require privileged
  instructions, raw hardware access, context switching, or page-table
  manipulation. A crate that needs `unsafe` says so once at its root.
- Every `unsafe` block requires a nearby `SAFETY:` comment stating the
  invariant that makes the operation valid. Every `unsafe fn` documents its
  caller obligations in a `# Safety` doc section.
- Keep `unsafe` blocks as small as possible: one unsafe operation per block.
  Wrap unsafe operations in safe abstractions that enforce their invariant
  once, so callers stay safe. Keep `unsafe_op_in_unsafe_fn` enabled.
- Do not use `static mut`. Use atomics, `spin`-style locks, or once-cells
  with documented initialization.

### Lints

- Formatting and Clippy pass with warnings denied. Never weaken a check to
  make it pass: no lowered lint levels, `#[allow]`, `#[ignore]`d or deleted
  tests, or loosened CI steps.
- A genuinely necessary suppression is `#[expect(lint, reason = "...")]` on
  the smallest item. Code that exists only under some features uses
  `#[cfg_attr(not(feature = "..."), expect(dead_code, reason = "..."))]`.

## Kernel code

- Interrupt, exception, panic, and early-boot paths are bounded,
  non-blocking, and allocation-free, and take no lock that interrupted code
  may hold (invariants A5, I1, I3). Handlers acknowledge hardware and update
  minimal shared state; they never run task or shell logic.
- Never give up the CPU while holding a lock (S2); follow the lock order
  (A6).
- Never trust a user pointer, syscall number, length, handle, ELF field,
  device descriptor, packet field, or on-disk field before validation
  (BUILD_SPEC rule 4). Validate everything before acting (U6).
- Hardware access (port I/O, MMIO, MSRs) goes through a typed wrapper; its
  `SAFETY:` comment names the device, the register, and why access is valid
  now.
- ABI and protocol types have an explicit `#[repr(...)]`; changing a layout
  user code consumes needs an ADR (BUILD_SPEC rule 9).

Read BUILD_SPEC "Engineering notes carried forward" before touching the
image build, QEMU cases, or scripts: ring 3 has no SSE, archives must be
built by `tools/build-image.sh` to be reproducible, per-package feature
unification keeps host features out of the kernel, and scripts run under
bash 3.2.

## Dependencies

- Use only dependencies the current task requires.
- Prefer small, maintained, `no_std`-compatible crates with clear ownership of
  unsafe code. Disable default features you do not need.
- Pin the toolchain (`rust-toolchain.toml`) and boot-critical versions so
  clean builds are reproducible. Commit `Cargo.lock`.
- Record a new dependency and its purpose in `docs/status.md`.
- Do not introduce a framework to solve a problem the code does not yet
  have.

## Verification

- `tools/ci.sh all` must pass before a task is complete. During development,
  run the narrowest relevant checks from "Commands".
- Add or update tests for changed behavior in the same change; add a
  regression test for each bug fix.
- When moving a validation or safety responsibility, the new owner must exist
  in the same change; otherwise keep the old check. Test what now happens to
  input the removed check used to reject.
- Test observable behavior and meaningful failure cases, not private helpers
  or a mirror of the implementation.
- If a failure predates your change, report it separately with its output;
  do not fix unrelated code or hide it.
- Never claim hardware, boot, exception, timing, or shell behavior was
  verified if it was only compiled. If QEMU, the pinned toolchain, or a
  required tool is unavailable, mark the task blocked and report exactly
  which check could not run.
- Tests must terminate deterministically. QEMU tests need a timeout and a
  defined success/failure exit path; they must not depend on manual window
  interaction.

## Subagents

- Hand work to subagents whenever it can be done on its own, especially
  independent work that can run in parallel: investigations, measurements,
  scratch builds, reviews, documentation passes, and checks that do not
  touch the same files.
- Any model may be used, but prefer a smaller one such as Sonnet. Never use
  Haiku.
- Give each subagent a complete brief: the goal, the relevant files and
  rules (this file applies to it too), what it may change, and what to
  report back.
- The lead agent stays responsible for the task: it reviews a subagent's
  results before relying on them, and never claims verification a subagent
  did not actually perform.
- Never let parallel work collide: no two agents edit the same files at
  once, and nothing edits the tree while a mutation run, a full check run,
  or a copy for the Linux container is in progress.
- Subagents do not commit; commits stay with the lead agent, when the user
  asks.

## Required handoff

Before finishing a milestone or any task that changes behavior, add an
entry to `docs/status.md` with:

- the task or milestone name and `complete` or `blocked` state;
- exact verification commands and results;
- changed files and their purpose;
- architectural decisions or new dependencies;
- concrete known limitations;
- for a milestone, the next one, explicitly marked as not started;
- if it completes a release horizon in `docs/BUILD_SPEC.md`, the release to
  cut (version and `docs/releases/vX.Y.Z.md`), ready for the user to
  approve.

The final response must summarize the outcome, list verification performed,
and disclose anything incomplete or unverified.

## Git

- Use Conventional Commit subjects (`feat:`, `fix:`, `refactor:`, `test:`,
  `docs:`, `build:`, `ci:`, `chore:`, `perf:`, `style:`, `revert:`,
  `release:`).
- Never add a `Co-authored-by` trailer or otherwise identify an agent, model,
  or tool as a co-author of a commit.
- Stage explicit task-related paths; never `git add .`. Inspect the staged
  diff before committing. Do not amend, rebase, or force-push existing work
  without authorization.
