# ADR 0042: Licenses by component class

- Status: accepted
- Date: 2026-12-28

## Decision

Use MPL-2.0 as the default for Axiom code, including the kernel, drivers,
and services. Use MIT OR Apache-2.0
for the shared protocol crates, including the kernel ABI, the native
runtime, and SDK crates. Use CC-BY-4.0 for documentation. Keep the Axiom
name and logo separate. Decide the driver-framework license class in its own
ADR before that work. See [repository license terms](../../README.md#license).

Use the Developer Certificate of Origin for contributions. Study other
operating systems through research notes that cite the relevant files.
Write the Axiom implementation independently, without copying or
translating source. The project does not require a separate clean-room
team.

When distributing Alpine images, plan to ship source for their GPL packages
alongside the release. Review the distribution details when the Alpine work
starts.

## Why and alternatives

The project chose file-level copyleft so independent drivers and services
can use their own licenses. Dual licensing the
interfaces and SDK gives their consumers a permissive choice. The DCO
records the contributor's right to submit the change without introducing
a contributor license agreement.

## Consequences

Declare licenses in crate manifests. Preserve third-party license notices
and include the linked components' notices with releases. Current
repository obligations and the contribution procedure are in
[Contributing](../../CONTRIBUTING.md).

## Evidence

[The layout checker](../../tools/check-layout.sh) checks that each
workspace crate declares a license. The license checks and
[notice generator](../../tools/notices.sh) run through
[`tools/ci.sh`](../../tools/ci.sh). The
[release workflow](../../.github/workflows/release.yml) publishes the
notices. Validate Alpine source delivery when the distribution workflow
exists.
