# Axiom Agent Instructions

## Project

Axiom is a bootable Rust operating-system prototype for `x86_64`, developed
incrementally under QEMU. The near-term goal is Axiom 0.1: a reproducible UEFI
boot, serial diagnostics, memory and task foundations, an interactive shell,
and a typed object/handle table.

The authoritative implementation plan is `docs/BUILD_SPEC.md`. The current
repository state and milestone handoff are recorded in `docs/status.md`.

## Start of every task

1. Read this file, `docs/ARCHITECTURE.md`, `docs/BUILD_SPEC.md`,
   `docs/invariants.md`, and `docs/status.md` before editing.
2. Inspect the existing repository and test commands. Treat working code and
   tests as authoritative evidence of the current state.
3. Identify the single requested milestone or narrowly scoped task.
4. Confirm its prerequisites are present. If they are not, stop and report the
   mismatch instead of silently implementing missing future work.

## Milestone discipline

- Implement only the requested milestone. Do not start the next milestone.
- Preserve all previously passing acceptance tests.
- Make the smallest coherent change that satisfies the milestone.
- Do not perform unrelated refactors, dependency upgrades, renames, or cleanup.
- Do not replace working boot or architecture code merely because another
  approach is more familiar.
- Respect every “Stop before” boundary in `docs/BUILD_SPEC.md`.
- Distinguish implemented and verified behavior from proposed future design.

## Source layout

- Put every crate and source file where `docs/ARCHITECTURE.md` §13 says it
  belongs: `kernel/`, `system/`, `drivers/`, `runtime/`, `sdk/`,
  `protocols/`, `tools/`, `tests/`, or `docs/`. Never recreate `crates/`.
- Kernel code goes in a subsystem directory (`kernel/src/<subsystem>/`);
  only `main.rs` sits directly in `kernel/src/`.
- Do not create empty placeholder directories. Create a documented
  directory when its first code lands.
- If new code fits no documented place, stop and propose a layout change.
  Update §13 and `tools/check-layout.sh` together, in the same change.
- `tools/check-layout.sh` (the first step of `tools/ci.sh`) must pass.

## Architecture boundaries

- Keep architecture-specific code under `kernel/src/arch/<arch>/` behind
  narrow interfaces.
- Keep the kernel entry point focused on initialization and orchestration.
- Keep interrupt and panic paths bounded, non-blocking, and allocation-free.
- Interrupt handlers may acknowledge hardware and update minimal shared state;
  they must not execute arbitrary task or shell logic.
- Treat handles as opaque index/generation tokens, never pointers.
- Validate handle slot, generation, object kind, and rights at every lookup.
- Keep shared ABI and protocol types independent of private kernel structures.
- Do not describe the prototype as a microkernel until process isolation and
  IPC boundaries actually exist.

## Rust and unsafe code

- Prefer safe Rust for all code that does not require privileged instructions,
  raw hardware access, context switching, or page-table manipulation.
- Every `unsafe` block requires a nearby `SAFETY:` comment stating the invariant
  that makes the operation valid.
- Keep `unsafe` blocks as small as possible; do not mark whole modules or large
  functions unsafe for convenience.
- Avoid `unwrap`, `expect`, and panicking indexing in kernel runtime paths.
  Tests intentionally exercising fatal behavior are exceptions.
- Return structured errors across subsystem boundaries.
- Do not allocate in interrupt, exception, panic, or early-boot paths unless
  that path explicitly documents an initialized allocator and permits it.

## Dependencies

- Use only dependencies required by the current milestone.
- Prefer small, maintained, `no_std`-compatible crates with clear ownership of
  unsafe code.
- Pin toolchain and boot-critical versions so clean builds are reproducible.
- Record a new dependency and its purpose in `docs/status.md`.
- Do not introduce a framework to solve a problem that the current milestone
  does not yet have.

## Verification

Run the narrowest relevant checks during development and the complete set of
existing checks before declaring the task complete. At minimum, use the commands
currently documented by the repository for:

```text
formatting
workspace/unit tests
image build
headless QEMU acceptance tests
```

Never claim hardware, boot, exception, timing, or shell behavior was verified
if it was only compiled. If QEMU or a required tool is unavailable, mark the
milestone blocked and report exactly which check could not run.

Tests must terminate deterministically. QEMU tests need a timeout and a defined
success/failure exit path; they must not depend on manual window interaction.

## Subagents

- Prefer handing work to subagents whenever it can be done on its own,
  and especially to run independent work in parallel: investigations,
  measurements, scratch builds, reviews, documentation passes, and
  checks that do not touch the same files.
- Spin subagents up freely. Any model may be used, but prefer a smaller
  one such as Sonnet. Never use Haiku.
- Give each subagent a complete brief: the goal, the relevant files and
  rules (this file applies to it too), what it may change, and what to
  report back.
- The lead agent stays responsible for the task: it reviews a
  subagent's results before relying on them, and never claims
  verification a subagent did not actually perform.
- Never let parallel work collide: no two agents edit the same files at
  once, and nothing edits the tree while a mutation run, a full check
  run, or a copy for the Linux container is in progress.
- Subagents do not commit; commits stay with the lead agent, when the
  user asks.

## Required handoff

Before finishing a milestone, update `docs/status.md` with:

- milestone name and `complete` or `blocked` state;
- exact verification commands and results;
- changed files and their purpose;
- architectural decisions or new dependencies;
- concrete known limitations;
- the next milestone, explicitly marked as not started;
- if the milestone completes a release horizon in `docs/BUILD_SPEC.md`, the
  release to cut (version and `docs/releases/vX.Y.Z.md`), ready for the
  user to approve.

The final response must summarize the outcome, list verification performed,
and disclose anything incomplete or unverified.

## Commit rule

Never add a `Co-authored-by` trailer or otherwise identify an agent, model, or
tool as a co-author of a commit.
