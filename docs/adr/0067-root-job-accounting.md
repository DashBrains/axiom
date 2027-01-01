# ADR 0067. Root job accounting

- Status: accepted
- Date: 2026-12-31

[ADR 0048](0048-jobs-and-quotas.md) specifies jobs and limits. The first
implementation observes the storage of the existing kernel objects and
execution records while admission still uses the existing checks.

A single root ledger lives in the x86-64 object arena under `OBJECTS`. Every
process and object uses that payer. Charge tokens follow reservations, slots,
live records, and detached backing. The ledger prices live uses of the fixed
pools and boxes from their Rust layouts and the size of the mapped kernel
stack. The arithmetic library includes checked deltas for batches with shared
ancestors. The running kernel has one payer.

A release returns the slot charge when the arena can reuse the slot. The box
charge follows the value through deferred destruction. The fault record and
the thread's use of a stack, scheduler slot, and saved context end after the
scheduler has dropped the last CPU claim. Address-space metadata is free when
its registration leaves the root registry. The existing page-table teardown
then continues outside the object lock.

Taking a heap-wide measurement would cover shared allocator space but would
lose the identity and lifetime of an individual object. Scanning on each
allocation would also lengthen the object lock holds. Keep the production
ledger incremental. At controlled points, rebuild its total independently
from live records and arena reservations and check it against the ledger.
The test also inspects a detached registration before it can be reused.

[Kernel invariants](../invariants.md#root-job-accounting) lists the storage
this implementation observes. [Status](../status.md) records verification.
