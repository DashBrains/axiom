# ADR 0070. Detached channel queues and reaper readiness

- Status: accepted
- Date: 2027-01-01

## Decision and scope

A channel queue owns its release record from channel creation. The record
holds the queue backing, the channel creator's charge, and one work link. Legacy
queues keep their fixed message storage. Native queues store their four
slots in the record allocation. Returning an arena slot does not refund the
queue. Its charge ends when the heap can reuse the queue backing.

The close or reaper step that takes a queue drives its release. Each linked
record carries the teardown process, when present, for last-close dependencies.
The driver keeps the chain locally until it finishes or sees its stop mark.
Detaching work needs no scheduler lookup. The queue must be empty when the
driver frees it. The driver gives back the native payload buffers
first. It then takes references from the newest message and from the last
handle of that message. Each reference is released in its own objects hold.
A queue detached by that release goes ahead of the remaining references.
This preserves the order of the previous stack array without copying the
references out of the queues. When a native reader closes with an empty
queue, the endpoint retains that backing until its last reference goes.

The queue planner continues to enforce X5. The largest pending chain has
31 references in the parent queue and 32 in the child queue. A send can
also commit up to eight independent queue detachments in transfer order.
The existing process and wait-set completion rules still apply.

The kernel builds a record in place in its heap memory. Passing the message
slots by value through the allocation closures took about 7 KiB of the
16 KiB kernel stack in a debug build.

## Reaper readiness

Each objects work list sets an atomic hint when it becomes nonempty and
clears it when it removes its last entry. Both stores use release ordering
and occur under the same writer lock. A later producer therefore cannot be
overwritten by a late clear from the consumer. The scheduler publishes a
bit for each stopped thread after releasing its last CPU claim, and clears
that bit under the scheduler lock before its slot can be reused.

The boot CPU reads these publications with acquire ordering. After a remote
publication the producer uses the idle-mask fence before checking whether
the boot CPU needs a nudge. The boot CPU sets its idle bit and fences before
looking again. Either that look sees the work or the producer sees the idle
bit and sends the nudge. Device deadlines use their existing publication.
The reaper checks each queue's hint before taking the lock for that queue.
An idle turn takes no object or scheduler lock. The boot CPU still checks for runnable threads in its scheduler turn.

## Alternatives and costs

An array of copied references consumes stack in proportion to the message
limits. A separately allocated node at close could fail after rights have
already been withdrawn. Using the queue itself keeps detachment
allocation-free. A native queue uses a single backing allocation. A legacy
queue needs a small header allocation beside its existing message storage.

A single hint that the reaper clears after an empty pass can lose a
concurrent enqueue. The queue owners clear their own hints inside the same
hold used by their producers. A stopped-slot bitmap also preserves the
scheduler's lowest-slot-first reaping order.

## Evidence and remaining work

`smp-holds` exercises the largest pending chain. `jobs-root` recounts
legacy and native chain records at controlled points before freeing
native payloads and between reference releases.
The native fixture wraps the ring and releases a payload with no handles.
`smp-ipc` checks idle turns, the hint after one of two closed sets is reaped,
and remote publication of stopped slots.

## Handoff and disk turns

A marked driver moves its remaining chain to its thread object under
`OBJECTS`. It can stop and return its scheduler slot. The ready list holds
a reference to the thread even if its last handle closes. The process
waits for the chain before starting teardown. Queue records keep their
original charges and completion links. In recount builds each detached
backing and its payer are published under `OBJECTS` at detachment, including
staged sends. The release hold stages payloads for freeing outside the lock
before the next reference. A child job's ring stays in the work item through
the payload refund, including when it carries no handles. The following step
frees or restores the ring before completing the work item. The recount waits
for the staged refunds. Ring restore and refund stay under `OBJECTS`.

A ready job that releases the last file or directory reference leaves the
pin on the disk FIFO. One prepaid waiter joins the existing turn order
for its head and rejoins at the tail after each close. A shell wait uses
its own waiter. The turn grant publishes and nudges the boot CPU. That
grant gets one step in the reaper's six-way rotation, within five other
steps even with 128 processes and 1,024 threads ready. Each visit to the
ready queue advances one job. New arrivals cannot postpone the grant.
Before the grant, earlier disk owners and waiters get their own turns.

The queue charge follows [ADR 0048](0048-jobs-and-quotas.md) and
[ADR 0067](0067-root-job-accounting.md). The reaper uses the idle protocol in
[ADR 0062](0062-several-cpus.md#work-for-the-kernel-thread).
