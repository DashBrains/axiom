# ADR 0008: Continuous integration and releases

- Status: accepted (after Axiom 0.1)
- Date: 2026-09-29

## Context

Axiom 0.1 was verified only on the maintainer's macOS machine. Publishing
it needs the same checks to run automatically on every change, and a
repeatable way to build and publish a release image. The repository is on
GitHub (`DashBrains/axiom`).

## Decision

- **Single source of truth:** `tools/ci.sh` (`checks`, `qemu`, `all`) runs the
  required checks from `BUILD_SPEC.md`. Workflows call it instead of
  duplicating commands, so local and CI runs match. It discovers the kernel's
  test features from `crates/kernel/Cargo.toml`, so new QEMU cases get their
  clippy pass automatically.
- **Runner:** GitHub-hosted `ubuntu-24.04`. The pinned toolchain comes from
  `rust-toolchain.toml` through `rustup toolchain install`, and QEMU and OVMF
  come from Ubuntu's `qemu-system-x86` and `ovmf` packages. The existing
  firmware discovery (`tools/qemu-env.sh`) already covers Ubuntu's OVMF paths.
  No KVM is required; TCG is enough.
- **CI workflow:** runs on pushes to `main`, pull requests, and manual
  dispatch. Two parallel jobs (checks, and QEMU), each with a 30-minute
  timeout. Serial logs are uploaded on failure, and stale runs are cancelled
  per ref.
- **Release workflow:** runs on a `vX.Y.Z` tag.
  - Checks first: the tag must equal the workspace version, and
    `docs/releases/<tag>.md` must exist.
  - Then the full `tools/ci.sh all` and `tools/test-serial.sh --release`.
  - Then `gh release create --verify-tag` publishes the release image as
    `axiom-<tag>-x86_64-uefi.img` plus `SHA256SUMS`.
  - Release notes are written by hand, not generated.
- **Supply chain:** third-party actions are pinned to full commit SHAs, with
  the version in a comment. The default token is read-only, and only the
  release job gets `contents: write`.

## Consequences

- A release can only come from a tag whose commit passes every check.
  Publishing needs no local credentials beyond pushing the tag.
- The release image is built on Linux in CI, not on the maintainer's machine.
  Builds are not guaranteed to be bit-for-bit reproducible, and the published
  `SHA256SUMS` identifies the exact artifact.
- CI cannot catch macOS-only regressions in the scripts (bash 3.2). Run
  `tools/ci.sh` locally on macOS before releasing.
- Pinned action SHAs need manual updates.
