# Contributing to Axiom

One person maintains Axiom, and the project is still an early prototype. Open a GitHub issue to discuss a large change before you write code.

## Setup and checks

Install the host prerequisites listed in [README.md](README.md#host-prerequisites). Running `tools/ci.sh checks` also requires `cargo-deny` 0.20.2, `cargo-about` 0.9.3 and ShellCheck.

Run the check script locally before you open a pull request. The script takes one of six targets:

- `tools/ci.sh checks` checks source layout, formatting, shell scripts with ShellCheck, workspace metadata, dependency policy with `cargo-deny`, Clippy across the workspace, every kernel test feature and the programs for their own target, host unit tests, the release image build, that the kernel uses no vector registers, that the programs use no crypto or AVX instructions and name no path of the build machine, and the third-party notices with `cargo-about`.
- `tools/ci.sh ext4` compares generated ext4 test volumes with e2fsprogs 1.47.0 or later. On macOS it uses Docker.
- `tools/ci.sh miri` runs the VirtIO driver host tests (`virtio-core`, `virtio-blk`, `virtio-net`) under Miri.
- `tools/ci.sh qemu [N/M]` runs every automated QEMU test case through `tools/test-serial.sh`, or shard `N` of `M`.
- `tools/ci.sh qemu-release [N/M]` runs the same QEMU cases against release builds, or shard `N` of `M`.
- `tools/ci.sh all` runs `checks`, `ext4`, `miri`, and `qemu` in order.

## Code standards and layout

Read these documents before changing code:

- [AGENTS.md](AGENTS.md) holds the project coding standards, lint policy, and verification workflow.
- [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) defines the non-negotiable rules and regression checks.
- [Source layout](docs/ARCHITECTURE.md#source-layout) defines where new files belong.

Include tests with every behavior change, and keep every existing host test and QEMU case passing. Write your own implementation. Do not copy or translate code from other operating systems.

## Commits and licensing

Use Conventional Commit subjects such as `feat`, `fix`, `refactor`, `test`, or `docs` followed by a colon and a short summary.

Axiom requires no contributor license agreement. Instead, sign off every commit under the [Developer Certificate of Origin](https://developercertificate.org) by passing `-s` to `git commit`. Signing off certifies that you wrote the work or have the right to submit it under the repository license.

You license your contributions under the license of the files you change. See the [License](README.md#license) section of `README.md` for the per-directory licenses.
