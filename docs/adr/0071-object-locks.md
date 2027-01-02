# ADR 0071. Object locks

**Status:** Proposed. **Date:** 2027-01-01.

## Decision

Give each process, address space, native channel pair and wait set its own
lock. A local round holds the caller's process lock through the round. It
locks the space for its user-memory work and takes one pair or set as needed.
A round that uses the arena directory, global state or several owners of one
class starts under `OBJECTS`. Keep the ABI, error order and teardown rules.

Keep the nonmoving arena slabs and root job accounting. The directory admits
and removes objects. Follow [ADR 0062](0062-several-cpus.md) for scheduling
and interrupts, [ADR 0067](0067-root-job-accounting.md) for charges, and
[ADR 0068](0068-growing-handle-tables.md) for the table limit.

## Evidence and stop conditions

The release smoke tests used QEMU 8.2.2 with nested KVM on GitHub hosts.
The 32-byte echo is the one-vCPU median. Each mixed block runs 64 RPCs and
four duplicate, close, map and unmap cycles per pair. The mixed ratio is
four times the one-pair median divided by the four-pair median in one boot.

| Host CPU | Configuration | Echo p50 (µs) | Mixed ratio |
| --- | --- | ---: | ---: |
| AMD EPYC 9V74 | Global kernel, `fc0c542` | 3.92 | 0.92× |
| AMD EPYC 9V45 | Global kernel, `fc0c542` | 3.51–3.77 | 1.04–1.10× |
| AMD EPYC 9V74 / 7763 | Local channels, global walks | 2.73 / 3.54 | 1.66× / 1.75× |
| Intel Xeon 6975P-C | Local channels, global walks | 3.19 | 1.16× |
| AMD EPYC 9V74 | Local walks, with and without set code | 2.69–2.72 | 1.93–2.00× |
| AMD EPYC 9V45 | Local walks, with and without set code | 2.58–2.67 | 2.18–2.27× |

The local wait-set route reached 1.93–1.99× on EPYC 9V74 and 2.20× on
EPYC 9V45. Its global route in those boots reached 0.84–0.85× and 1.00×.
The prototype cached endpoint bindings and used one outstanding call and
one watcher per pair. These are smoke results. [ADR 0065](0065-performance-gate.md)
defines qualification and the other budgets.

In a matched one-vCPU guest instruction trace, caller identity reduced echo
from 21,210 to 20,822 instructions and object holds from 21 to 17. In each
preparatory step the one-vCPU echo may rise by at most 3% against the prior
step. Before the first local path the total may rise by at most 6% against
the pre-series base. Starting with the first local path, each step must fit
the pre-series one-vCPU instruction count. Check with release counters off.
Pause rollout if the qualified four-to-one mixed ratio falls below **1.40×**
after channels and wait sets run locally, including the wait-set diagnostic.
The ADR 0065 gate also applies.

## Owners and order

Within rank 2, acquire `OBJECTS`, process, space, pair, then set. A CPU
may hold distinct instances of one class in any order only while holding
`OBJECTS`. Resolve aliases to one acquisition, including two handles to a
set or space and both ends of a pair. The checker records lock instance
identity, permits that same-class rule, and rejects a repeated instance,
an inverted class, or a new rank-2 owner after a higher rank. It works
without allocation for 1,024 locks that are released in any order. Global callers
take `OBJECTS` first. Drop every guard before a park, hardware confirmation
or detached destruction. Interrupt handlers keep their bounded atomic path.

| State | Owner |
| --- | --- |
| Directory, generations, job ledger, non-channel reference counts, teardown and dependencies, thread lifecycle, foreign bindings, reports and tickets | `OBJECTS` |
| Legacy channels, shared words and their space index, file turns and file objects, driver port admission, wall clock, interrupt-source directory | `OBJECTS` |
| `Process.state`, `Process.started` and `Process.address_space` | `OBJECTS` |
| Handle table, admission mark that the end sets under `OBJECTS`, live membership, input claim, handle-change waiters, call cleanup link and reserved reply slots | Process |
| ABI, label, process, space, root, thread and slot | Published under the scheduler claim |
| Runnable state, marks, claims, page and wake outcomes, saved context | Scheduler |
| Mapping intervals and marks, private user page tables and their charge, end mark, page waiters and per-space word waiters | Space. The hardware still accesses entries atomically. |
| Root registry, shared tables, frame and backing allocation | `MEMORY` |
| Both native ends, logical counts, queues, carries, waiter lists, watcher presence, call IDs and phases | Pair |
| Arming, source membership and global-source count, watcher nodes, timers, ready order, close bit and waiters | Set. Also hold the source owner for linked watcher changes. |
| `USED_ENTRIES`, `Process.set_entries`, `Process.closing_sets`, closed-list link `WaitSet::next`, `UNSETTLED`, shared word starts | `OBJECTS`. The closed-list lock still guards its head and tail. |
| `PAYLOAD_BYTES`, `NEXT_LABEL` | Their atomic counters |
| Driver and interrupt-source state and IRQ signals | The existing driver and source locks and atomics |

The process control holds the member IDs, the live slots eligible for a
handle-change wake, the input claim, and call cleanup registrations with
their reply slots. Start publishes a live slot and the reaper removes it
before reusing its backing. A handle change wakes those live slots except
word waiters. The pair guards the reply route and payload.

## Lifetime and admission

A running claim supplies the thread identity and borrowed Process and Space
controls. The thread retains its process, and the process retains its space.
Publish the controls before the thread runs and clear them after its last claim.
Under Process, a live table entry supplies its object. The native binding cache
stores the full handle and object ID with the Pair address and side. Each hit
still checks kind and rights in the table. A removed slot advances its generation
or retires, so stale entries can remain until overwritten. A call uses its
existing logical endpoint reference across its wait. Allocate stable,
charged controls before local access. Each end's arena reference owns the
shared pair until both ends lose their last reference. Mark the peer side
closed in that pair before retiring its directory slot. A local reader
uses the protected control and the pair's peer state. Bare ID resolution
and a possible final release use `OBJECTS` and the applicable owners.
An ordinary native send with no transfers and a native receive with no
handle capacity and a handle-free front can acquire Process, Space, and
one Pair from a running claim and its cached binding. Both sides must
be unwatched. Space protects the validated pages through the copy. The
queue effect and its wakes share the Pair hold. Any refusal drops the
guards and starts the global path, which owns error precedence and page
waits.
Global native send, receive, and call acquire Process, Space, and Pair
in that order. The same Pair guard spans the last queue or call check,
the copy and the commit. The global path drops Pair and Space before
publishing wait-set notifications. Native waiter lists drain under Pair,
including on retirement. The legacy lists and the wait-set source list
remain under `OBJECTS`. The list's presence flag lives in Pair and covers
paused entries too.
The release driver drains a detached ring outside Pair and restores the
empty backing under Pair if an end survives. Keeping one
end keeps both rings and the pair control charged to their original job.
Pair owns a lazy ID table per end and guards the active call state.
The process owns the stable, charged allocation and the member's
reserved reply slots. A live ID lends the record and its generational
caller place under Pair. The call retains the caller's end. Cleanup
withdraws the use of the ID under Pair, detaches the owner under
Process, and frees the record before returning the logical reference.
Process stores four directly indexed prepared-reference entries beside
the handle table. A committed global start checks the exact handle and
endpoint generations and lends one counted arena reference to one
caller. A collision or a busy entry still permits a fresh global retain.
An idle reference carries no rights. Close and move discard it before
withdrawing rights, and process end discards idle entries before its
rights walk. An evicted or removed loan stays with its call through
cleanup. Cleanup returns the spare under Process only when the original
entry still names the borrower. Otherwise it uses the ordinary arena
release after dropping local guards.
Retiring an end detaches its ID table under Pair and returns the table's
charge after freeing it.

An address-space arena entry owns a charged control. Each user-memory
helper may borrow or retain it during one round under `OBJECTS`. The
space lock guards its live root, range table, end mark and page and
word waiters. A physical-alias walk retains the root through this guard.
A ticket validates both buffers under one object hold, then checks or
copies through one space at a time. The start-record writer and the
test page-change hook take the same owner.

Each page-table group of a wide change takes the target's space lock
and the existing `MEMORY` owner. It drops the guards before a pause or shootdown. A CPU
waiting for the space lock with interrupts masked can acknowledge a
pending confirmation through the ticket-lock relax function without
taking another lock. End detaches the root and mappings for bounded
reclamation. A retained arena entry still pays for the control after the
root is detached. An unfinished change retains the entry across groups.

Move locally used backing out of any arena borrow that would alias a
local access. Distinct field guards must permit global
directory activity without giving out overlapping mutable references.
Keep the controls funded until synchronous destruction and dependent
release finish. Keep the existing close and reaper paths. The live claim,
handle or call reference supplies the lifetime during each bounded round.

Check the process and scheduler marks after taking the effect owners.
Process end marks under the process lock and marks threads under the
scheduler lock. A future job kill adds the Acquire checks on the retained
ancestor chain. Unmapping keeps CR3 publication and remote confirmation
before table reuse. Validate and copy own user pages under the space lock
through their physical alias. Keep heap growth and shared mapping global.
An eligible send uses the existing heap. It stages the charge before
Pair when its length precludes a reply, and after classification when
its prefix could select a reply. Refusal returns the draft before replay.
Receive frees the consumed payload after releasing the owners.

Workers of one Linux service serialize their local kernel rounds on the
service process lock. They can park independently and other processes
can enter their own pairs. Measure this case with several workers in one
service. A later step can shorten the process hold after it establishes
a lifetime for the specific admitted binding through commit.

## Global paths and calls

Transfers and carries, close, duplicate, process install, map and unmap,
two processes, two spaces and possible final releases stay global.
A local round that needs a global owner drops its guards and retries
before an effect. Keep one kernel copy of any descriptor used to route.
A watched close or move removes entries under their source and set owners
in the hold that removes the exact handle. Close drops the caller's guard
before a release that may take that owner again. Process end, fault unbind
and fault answer drop the caller's guard before an effect that can end the
caller. A move uses its existing guard to wake handle waiters.
The waiter clears its scheduler wake flag before checking the table.
A change before the check is visible to the waiter. A change after
the check sets the scheduler wake flag before or after the park.

Finish user reads before releasing the caller's space for a target
process mutation in thread create, thread start and fault answer. Acquire
target process guards before space guards if both are needed together.
Fault copy and space query resolve distinct space owners under `OBJECTS`
and keep their existing error order. Receive resolves the endpoint before
length and overlap. Object wait resolves its handle before condition
bits and checks supported conditions before access.

Before any local sends, put call state and routing under the pair. The
process owns the call cleanup record and the reserved receive slots.
Closing or moving the call handle revokes use of that exact binding. The
hold that takes the handle out marks the call. A reply reads that mark and
never the caller's table, so it needs no process lock after a space lock.
Revocable handles stay global until their authority can be checked at
commit. Choose the send path under the pair before reading a reply
prefix. A reply with no transfers to a waiting call with no reserved
slots can publish under Pair and wake the exact caller in that hold.
Delivery takes Space before Pair and accepts an arrived byte-only
reply. A local wait unlinks and registers under Pair and drops all
guards before parking. Clearing its sticky wake preserves PageWait.
A running caller can start a byte-only call locally with a cached binding
and idle prepared reference. Process pins the handle and Space protects
the descriptor, request and checked output mappings. Under Pair, both ends
must be unwatched and the peer and ID table must admit the request. The
kernel reserves the IPC batch and tries the mapped heap. It checks the
deadline after allocation and copy. Refusals free all drafts before
replaying the global start, which keeps its error order.

The commit lends the reference, publishes the Process record and Pair ID,
clears the sticky wake, and links the caller before pushing the request
and waking the server under Pair. The caller drops the guards before it
parks. It removes the link in the next round even if a reply arrived first.
A refusal or page wait after commit continues the same call globally.

A native `object_wait` can check readiness and link under Process and
Pair. It returns bits in a register. It uses one link at its own end for
readability and one at its peer for room or reader loss. Resume rechecks
the full handle and unlinks under Pair. Losing the handle wakes the
waiter. If the cached binding is unavailable, withdraw the saved links
under `OBJECTS` using their generational endpoint IDs. Watched pairs
and other object kinds use the global wait through return.

## Rights withdrawal

Keep O7's one-hold rights withdrawal at the 1,024-slot cap. Apply the
real reader and writer subtraction and set close in that hold. Keep
`Stage::Sets` ahead of signals and handle release, including the wait
for explicit closed sets. Publication changes counts and close bits.
Later steps still notify peers, detach unread queues and release their
contents. Keep the frozen table for the reaper's ordered walk.

The hold walks the withdrawal index three times. The first walk takes the
lock of every native pair and applies the counts. The second takes the lock
of every wait set and sets its close bit. The third releases them all. An
index can name both ends of one pair, and one end or set more than once. A
mark in the pair or set, owned by `OBJECTS`, says that this hold has its
lock already. The first record that meets it takes the lock, the third walk
clears the mark and releases it once. No record of the locks is kept
elsewhere. While wait sets still use `OBJECTS`, the second walk closes
their entries under that owner, with all affected pair tickets still held. All owners
change before any of them is visible to a local round, so the rights
disappear at one moment. Waiting for a pair or set is bounded
by one local hold, and no local holder waits for `OBJECTS` or a second pair.

At the current cap, a one-vCPU QEMU TCG release trace counted 74,090 guest
instructions in the existing hold for 512 native pairs and 74,058 for 510
pairs and four empty sets. Measure the three walks before any local channel
path is enabled. They may take at most 250,000.

A staged withdrawal is required before the handle-table cap rises.
That change must preserve one rights-visibility cut and bound the holds
independently of the larger cap.

## Wait sets

Keep the ready list, timers, arming, close state and nodes in one set
lock. Pair publication holds the pair and visits one set at a time. It
uses the live source and set records to wake the registered threads.
Global sources use `OBJECTS` and each set. Add, change, remove and
teardown that edit source lists stay global. Source-list edits hold the
source owner and the set of each edited node, including neighboring
nodes in other sets. Unlink before freeing a slot. Closed sets receive
no signals. Keep the existing entry limits and accounting.

Hold the caller's process and space for a reporting round. Check the
set's global-source count before an effect and retry mixed or global
sets under `OBJECTS`. Track the count with source edits so classification
needs no scan of cold entries. The global
route still follows pair-before-set for a native source. Snapshot the
ready tail and promote due timers under the set, using one clock read
and the existing 128-look budget. Peek the next native entry under the
set, drop it, then hold the pair and retake the set. Verify the entry,
arming and front before checking the condition. Keep both guards
through copying the event and dequeue, rotation or pause. A change
cannot coalesce into a node that this look will subsequently drop.
`ONCE` clears the watch mask used by the publisher in the same node.

Check changing ranges before touching ready state. If an output page
is absent, keep a ready event queued and register the page wait under
the space. A spurious node can leave under its source and set guards.
Timers report under the set, and rotation stops at the original tail.
Register an empty-set waiter under the set in the final empty check.
Preserve interrupt signal order, timer deadlines and periodic network
polling on the global route. W1 word waits keep their existing owner.

## Delivery

Keep each change within 800 changed lines. Split an over-limit row
before implementation. Preparatory rows use the existing global entry points, including the
alias walker before local IPC. Use synthetic checks for owner order before there are local
syscall races. From the first local path, use deterministic hooks for
competing effects and keep helpers outside the owners they coordinate.

| Order | Change and check |
| --- | --- |
| 1 | Publish caller identity. Check trap entry, ABI compatibility and process end. |
| 2a | Teach the lock checker about instances. Mark a call when its handle leaves the table, and let replies read the mark. Check both orders of reply and close. |
| 2b | Move process admission and tables into stable, charged controls. Fix release and target-owner order. Check rights, growth and end. |
| 2c | Move live membership, input claims, handle-change wakes, call cleanup links and reserved reply slots under the process lock. |
| 4 | Install pair controls under the global path. Check each end's independent retirement, carries and sustained backing. |
| 3 | Move stable space backing and the guarded alias walk. Copy helpers scope the space guard to each check or copy. Check copy faults, protect, unmap and remote confirmation. |
| 5 | Put call state in the pair under the global path. Add the withdrawal in three walks and measure it at the cap, with both ends of a pair, repeated handles and sets between pairs. Check routing, ordered rights loss and settlement. |
| 6a | Publish borrowed claimant controls and cache native bindings under the global path. Check handle and thread-slot reuse and measure the warmed echo. |
| 6c | Audit global channel effects and take the owning locks through validation and commit. Check cross-owner teardown and rights withdrawal. |
| 6b | Move native waiters and watcher presence under Pair after the generational waiter lists land. Check add versus publication and wake versus park. |
| 6d | Enable zero-transfer local send and receive. Check sibling close and independent pairs. |
| 6e | Enable local call rounds. Check deadlines, revocation, carried-reply fallback and cleanup. |
| 6g | Commit a warm byte-only call locally and link its first wait under Pair. Check rollback, peer loss, and the server wake. |
| 6h | Clear the claimant's sticky wake under the readiness owner. Check early wakes and slot reuse. |
| 6i | Compare, link and select private word waits under Space. Check mapping withdrawal, FIFO and passing a chosen wake after stop. |
| 7 | Move wait-set ownership, then enable pair-only reports and publication. Check W2–W4, hybrid retry, absent pages, and the plain and set mixed workloads. |

Measure matched echo, mixed IPC and switch at one and four vCPUs.
Record longest holds and verify the existing ABI and invariants at each
step. Space owns private compare, registration, wake selection and mapping
withdrawal. A cursor links to the next part even if a waiter is removed.
Shared compare and wake still use `OBJECTS`.

The claimant clears its atomic wake bit while holding the owner across its
readiness check and registration. The owner orders publication against
that clear. Scheduler orders exact-generation wake, park and promotion.
Those locks order the payload and scheduler state, so wake-bit accesses
use Relaxed. Page refusal keeps its Scheduler hold.
