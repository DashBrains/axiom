# ADR 0033: One kernel ABI transition before 1.0

- Status: accepted
- Date: 2026-12-28

## Decision

Add the mechanisms for the new kernel ABI beside the existing calls. Move
process loading, file operations, and NIC access to services. Settle revocation
before the freeze. Exercise the candidate with a Linux canary and with the
service and ARM64 gates before removing the old interface. Check the candidate
on both reference architectures.

Make one versioned break to kernel ABI 2. The break removes the old calls,
their kernel code, and the legacy build switch and boot profile. There are
no ABI 1 compatibility shims. After the break, freeze the ABI and make changes
additively. The release identifies the incompatible changes and how programs
migrate. See [Axiom design](../DESIGN.md).

The transition preserves the capability model. Each process resolves handles
in its own protected table. A lookup checks validity, kind, and required
rights. Stale handles cannot regain authority and delegation cannot widen it.
User pointers and lengths must pass validation before the kernel acts.
Every queued or held object reference has an owner. Destruction follows
release of the last reference and runs outside the object-table lock.
Refused transfers leave the queue and handle tables unchanged. The peer
can observe endpoint closure.

## Why and alternatives

Breaking the ABI before the service cutover would force callers through two
migrations. Freezing it before the canary and cross-architecture tests would
lock in untested choices. Permanent shims would keep privileged file and NIC
paths that the service boundary removes.

## Consequences

Once normal boot uses the services, one build switch keeps the old kernel code
available for the legacy boot profile until ABI 2. Each device and writable
volume has one owner at boot. Archived ABI 1 binaries exercise the legacy path
during the transition and must be refused with a version error after the
break. The freeze waits if the evidence falls short.

## Until replaced

- The ABI break retires the path-based file calls, raw NIC calls, and kernel
  program-loading call with their legacy conventions and object kinds.
- The ABI break retires the old copied-message calls and close-to-kill
  process lifetime. ABI 1 transfers require `DUPLICATE`. They keep peer links
  non-owning and queue references acyclic with one level of endpoint nesting.
  The bounded `wait_any` observes readiness without consuming a message.

## Evidence and history

The current authority and ownership checks are H1–H7, U6, O1–O5, X1–X6,
and R3–R5 in [Invariants](../invariants.md). The
[handle-table](../../kernel/handle-table/src/lib.rs),
[object-arena](../../kernel/object-arena/src/lib.rs), and
[message-queue](../../kernel/message-queue/src/lib.rs) host tests and the
`user-negative`, `handles`, `process`, `spawn`, `ipc`, and `services`
[QEMU cases](../../tools/test-serial.sh) cover the current contract. The freeze
requires layout tests for each published type and exercised guarantees on both
reference architectures. See the [ADR index](README.md) for the ABI shape,
memory, message, and revocation decisions still to be specified.

Restates the lasting authority and validation rules from
[0007](../archive/adr/0007-abi-and-handle-table.md),
[0009](../archive/adr/0009-ring-3-and-syscall-boundary.md),
[0011](../archive/adr/0011-processes-and-reclamation.md),
[0015](../archive/adr/0015-user-spawn-and-process-abi.md),
[0020](../archive/adr/0020-channels-and-first-service.md), and
[0021](../archive/adr/0021-multi-source-waits-endpoint-transfer-services.md).
