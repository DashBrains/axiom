# Architecture decision records

An architecture decision record (ADR) explains a choice that future
maintainers and callers need to understand. It states the rule, why Axiom
chose it, what it costs, and how to check it. [Axiom design](../DESIGN.md)
describes the target. [Architecture](../ARCHITECTURE.md) and
[Invariants](../invariants.md) describe the current implementation.

Write an ADR before changing an architectural boundary, an invariant, or
a public ABI. This includes a public layout, syscall number, object kind,
right, or error code that user code already consumes. Record a change to a
public service protocol or other durable compatibility contract the same
way. Keep the affected design, architecture, and invariants current with
the change. See [Development](../DEVELOPMENT.md).

## Template

Use the next unused number and a short subject in the filename. Include:

1. Title, status, and date.
2. Decision and its scope. Identify any part that is still planned.
3. Context, reason for the choice, and relevant rejected alternatives.
4. Consequences, including what a named future change will replace.
5. Invariants, tests, evidence still needed, and links to earlier decisions.

Use **proposed** for a decision under review, **accepted** for an approved
decision, and **superseded** for one replaced by a later accepted ADR.
Link the records in both directions when superseding a decision. Acceptance
records the choice. Tests and the status log record implementation evidence.

## Active records

| ADR | Decision |
| --- | --- |
| [0032](0032-privileged-kernel-and-core-services.md) | Privileged kernel and core services |
| [0033](0033-kernel-abi-transition.md) | One kernel ABI transition before 1.0 |
| [0034](0034-architecture-boundary-and-kernel-execution.md) | Target architectures and kernel execution |
| [0035](0035-boot-artifacts-and-program-validation.md) | Boot artifacts and program validation |
| [0036](0036-file-authority-and-storage.md) | File authority and storage |
| [0037](0037-device-access-and-dma.md) | Device access and DMA ownership |
| [0038](0038-user-space-networking.md) | User-space networking and application protocols |
| [0039](0039-https-clock-and-entropy.md) | HTTPS authentication, clock, and entropy |
| [0040](0040-qualification-and-release-evidence.md) | Qualification and release evidence |
| [0041](0041-editions-and-linux-compatibility.md) | Editions and Linux compatibility |
| [0042](0042-component-licensing.md) | Licenses by component class |
| [0043](0043-service-message-format.md) | Service message format and derived encoders |
| [0044](0044-kernel-abi-version-and-entry-library.md) | Kernel ABI version, entry library, and the one break |
| [0045](0045-memory-objects-and-user-copy.md) | Memory objects, mappings, and user copy |
| [0046](0046-handles-and-messages.md) | Handles and messages |
| [0047](0047-kernel-architecture-interface.md) | Kernel architecture interface |
| [0048](0048-jobs-and-quotas.md) | Jobs and quotas |
| [0049](0049-revocation-domains.md) | Revocation domains |
| [0050](0050-exceptions-and-foreign-execution.md) | Exceptions and foreign execution |
| [0051](0051-system-manifest-and-settings.md) | System manifest and settings |
| [0052](0052-service-lifecycle.md) | Service lifecycle |
| [0053](0053-event-log-and-audit.md) | Event log and audit |
| [0054](0054-boot-path.md) | Boot path |
| [0055](0055-x86-64-interrupts-and-acpi.md) | x86-64 ACPI, APIC, and message interrupts |
| [0056](0056-ext4-feature-profile.md) | ext4 feature profile and reader |
| [0057](0057-framebuffer-emergency-output.md) | Framebuffer emergency output |
| [0058](0058-ext4-writes-journal-and-durability.md) | ext4 writes, journal, and durability |
| [0059](0059-threads-thread-local-storage-and-vector-state.md) | Threads, thread-local storage, and vector state |
| [0060](0060-device-access-from-user-space.md) | Device access from user space |
| [0061](0061-atomic-waits-wait-sets-timers-and-clocks.md) | Atomic waits, wait sets, timers, and clocks |
| [0062](0062-several-cpus.md) | Several CPUs behind one kernel lock |
| [0063](0063-delegated-process-control.md) | Delegated process control |
| [0064](0064-forwarding-linux-system-calls.md) | Forwarding Linux system calls |
| [0065](0065-performance-gate.md) | Performance gate (proposed) |
| [0066](0066-linux-service-stop-controls.md) | Linux service stop controls |
| [0067](0067-root-job-accounting.md) | Root job accounting |
| [0068](0068-growing-handle-tables.md) | Growing handle tables |
| [0069](0069-kernel-heap-backing.md) | Kernel heap backing |
| [0070](0070-detached-channel-queues.md) | Detached channel queues and reaper readiness |
| [0071](0071-object-locks.md) | Object locks (proposed) |
| [0072](0072-ipc-root-accounting.md) | Native IPC backing charges |

[Archived records 0001–0031](../archive/adr/README.md) retain their
numbers and original decisions. The archive index traces them to the
active records.

## Upcoming records

The driver-framework license, ARM64 boot path,
Base-with-Linux package set, SSH account mapping, desktop toolkit, and
native portals also have decisions left to record.
