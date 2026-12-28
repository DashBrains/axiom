# ADR 0040: Qualification and release evidence

- Status: accepted
- Date: 2026-12-28

## Decision

Qualify each feature against its stated machine and scope. Passing on QEMU
qualifies a QEMU-only claim. A claim about a physical machine needs a test on
that machine. Label simulated lid and battery evidence as simulated firmware.
Full S3 sleep is required for x86-64 only. Game controllers move to stretch
scope if an emulated controller does not work. The feature matrix records
`open`, `partial`, `implemented`, or `qualified`. Only `qualified`
closes a required 1.0 item. Moving a required item to stretch scope needs
a recorded decision.

Use the same check driver locally and in CI. QEMU tests check expected exit
status and serial output under a watchdog. The exit port is compiled into
test images only. Interactive cases wait for the expected output before
sending input. Network regression tests use the repository's scripted host
peer and check both peer and guest behavior. Use QEMU's user networking
for separate Internet smoke checks.

Releases require a tag matching the workspace version, release notes, and the
release checks before publication. Build on GitHub-hosted runners. Publish
the image with checksums and third-party notices. Pin third-party actions
and limit publication permissions to the release workflow.

## Why and alternatives

A serial transcript helps diagnose failure, and the case's exit status
confirms which path ended the guest. A live network or TAP setup would
add dependencies on the host, Internet services, or administrator access.
The loopback peer can script malformed traffic, loss, routing, and
certificate cases and verify what the guest sends. A manual release build
would bypass the shared validation path.

## Consequences

Keep the runner and fixtures deterministic. The x86-64 harness uses a
separate test image as needed, per-case expected statuses, serial transcripts,
and a loopback datagram link for the peer. Start interactive input after
the prompt or the case's expected output. CI on Linux and local checks on
macOS exercise different host environments. See
[Development](../DEVELOPMENT.md) for commands and
[the public roadmap](../roadmap.md) for the reference platforms.

## Evidence and history

[`tools/ci.sh`](../../tools/ci.sh),
[`tools/test-serial.sh`](../../tools/test-serial.sh),
[the CI workflow](../../.github/workflows/ci.yml), and
[the release workflow](../../.github/workflows/release.yml) define the
checks. The QEMU `boot`, `panic`, and `shell` cases cover the distinct
success, expected fatal, and reboot paths. Host peer tests and the
network QEMU cases exercise the isolated topology, including the router
in `route`. The target qualification matrix records future results.

Restates
[0002](../archive/adr/0002-qemu-test-mode.md),
[0008](../archive/adr/0008-ci-and-releases.md),
[0023](../archive/adr/0023-test-network-topology.md), and the test decisions
from [0006](../archive/adr/0006-interactive-serial-shell.md) and
[0030](../archive/adr/0030-routing-and-user-networking.md).
