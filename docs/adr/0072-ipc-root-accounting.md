# ADR 0072. Native IPC backing charges

- Status: accepted
- Date: 2027-01-01

## Decision

Use the atomic counter that enforces the 1 MiB payload allowance as the
root job's counter for native IPC backing. Its low word counts payload
capacity, including reserved replies. Its high word counts call table
and call record layouts. Only the low word has an admission limit.
Both words fit in one atomic update. A nonempty ordinary send reserves
and refunds on the same cache line it previously used for the payload
allowance. The refund takes no objects lock.

The destination channel's job owns the queued request or ordinary
message. The caller's channel job owns the lazy call ID table. The
calling thread's job owns the reply buffer and call record. User programs
currently run in root. For a child job the same charge also updates the
job's node chain. A call admits the charges together.
The caller's handle table pays for its backing, including the slots
reserved for replies.

Each charge travels with its allocation through queue detachment,
receive, and call completion. Drops free the allocation first. A payload in
flight inside one system call may briefly outlive its job. Its node chain
keeps the ancestor counters correct and retains up to 1,792 bytes of
uncharged node memory across CPUs (J1). A
discarded reply needs no new payload buffer. An abandoned call returns
its reply backing and leaves its endpoint's ID table available for late
replies. Empty native payloads and legacy sends use their existing
prepaid queue backing.

## Alternatives

Inlining small payloads would grow every native queue slot and call
record. It could save heap operations for small messages. The exact
shared allowance would still need its per-message atomic update.
Caching allowances per queue would add local state and a refill path.
Holding unused credits against the shared allowance could introduce
early failures. Keeping the exact allowance would keep its shared
update even when the local cache has room.

## Verification

The debug recount reads actual queue slots, call table layouts, thread
call records, reply capacity, and detached queues at controlled
checkpoints. The `msg`, `msg-call` and `jobs-root` cases cover refusal,
ordinary delivery, abandonment, late replies and queue detachment.
