# ADR 0069. Object locks

**Status:** Proposed. **Date:** 2027-01-01.

## Decision

Give each process, address space, native channel pair, and wait set its own
lock. A round that needs the directory, global state, or several owners
of one rank takes `OBJECTS` and then the owners it touches. A local round
can take the caller's process and space locks and one pair directly.
A local set report visits one source at a time. Walk a locked address
space's own page tables through the physical alias.
Split wait-set publication as part of the channel work. Keep the ABI, the
error order, and the teardown guarantees.

Keep the nonmoving arena slabs and root job accounting. The directory
still owns object admission and retirement. The object locks protect stable
records, with one lock discipline for both local and global callers. Follow
[ADR 0062](0062-several-cpus.md) for scheduling and interrupt boundaries and
[ADR 0067](0067-root-job-accounting.md) for charges.

## Evidence and stop conditions

Twelve counter-free release smoke runs used QEMU 8.2.2 with nested KVM on
GitHub hosts. There were three runs per configuration, on the CPU models
available to the runners. The 32-byte echo reports the one-vCPU median.
The mixed case runs one or four independent pairs in a four-vCPU guest.
Each block has 64 RPCs and four duplicate, close, map, and unmap cycles per
pair. The throughput ratio is four times the one-pair block median divided
by the four-pair block median in the same boot.

| Host CPU | Configuration | Echo p50 (µs) | Four-to-one mixed throughput |
| --- | --- | ---: | ---: |
| AMD EPYC 9V74 | Global kernel, `fc0c542` | 3.92 | 0.92× |
| AMD EPYC 9V45 | Global kernel, `fc0c542` | 3.51–3.77 | 1.04–1.10× |
| AMD EPYC 9V74 / 7763 | Local channel path, global page walks | 2.73 / 3.54 | 1.66× / 1.75× |
| Intel Xeon 6975P-C | Local channel path, global page walks | 3.19 | 1.16× |
| AMD EPYC 9V74 | Local page walks, with and without the wait-set code | 2.69–2.72 | 1.93–2.00× |
| AMD EPYC 9V45 | Local page walks, with and without the wait-set code | 2.58–2.67 | 2.18–2.27× |

On the image with wait sets, the server with a local set reached 1.93–1.99×
on EPYC 9V74 and 2.20× on EPYC 9V45. The global set path in those same
boots reached 0.84–0.85× and 1.00×, respectively. The split with local walks
has yet to run on the Xeon. The smoke runs provide measurements.
[ADR 0065](0065-performance-gate.md) gives the qualification and verdict.

The prototype caches the endpoint binding, has one outstanding call and
one watcher per test pair, and omits retirement. It pays an atomic pin
increment and decrement per intercepted syscall. The normal 9V74 echo
gained about 1.2 µs. Budget 0.2–0.35 µs of that for real handle and route
checks, 0.1–0.2 µs for lifetime and release work, and 0.1–0.25 µs for
registration and publication. These are estimates. The runs did not
isolate each cost. An extra 0.4–0.8 µs would consume about a third to two
thirds of the gain and put the production echo at 3.1–3.5 µs on that host
model. The four global payload charge updates per echo remain.

Expect 1.5–1.9× aggregate mixed throughput on the measured AMD models.
This allows the new work to cost more per call with four pairs than with
one. Check it on matched hosts with release builds and counters off.
Pause the rollout if a qualified mixed ratio falls below **1.40×** after
both channel and wait-set paths run locally, including the wait-set
diagnostic. Pause any step with a repeatable one-vCPU regression against
its matched base. The 1.25× gate and the other ADR 0065 budgets still apply.

A read-mostly arena would shorten lookup while the long call rounds and
page walks still serialize. An admission gate would stop unrelated pairs
during each bounded global hold. The mixed case exercises those holds on
every memory cycle. Local owners leave unrelated pairs running and give
mapped memory its own serialization point.

## Owners and order

Keep the existing outer ranks. Split rank 2 into `OBJECTS`, process,
space, set, pair, and the set's ready queue, in that order. Take multiple
owners of one rank only under `OBJECTS`, by stable ID within the rank.
Update the debug lock checker to enforce that exception. Take one ready
queue at a time. Drop every guard before parking, confirming a removal,
or doing detached destructor work. Interrupt handlers retain their
existing bounded atomic path.

| State | Owner |
| --- | --- |
| Arena slots and generations, non-channel logical counts, job ledger, process teardown and dependencies, thread object lifecycle, foreign fault bindings, reports and tickets | `OBJECTS` |
| Legacy channels, process and thread condition registrations, file turns and their objects, direct port requests and `ports::ACTIVITY`, wall clock, interrupt-source directory `USERS` | `OBJECTS`. A granted file turn owns its I/O. |
| Process handle table, lifecycle mark, live thread membership, local handle-change registrations, per-thread call cleanup links and reserved reply slots | Process lock |
| Published ABI, label, thread identity and slot, and live process/space links | Immutable while the running scheduler claim supplies them |
| Runnable state, thread marks and wake/page outcomes, claims and saved context | Existing scheduler lock and CPU/slot publication |
| User limits and root identity | Immutable during the live space lease |
| Mapping intervals and change marks, private user page-table entries, page/change waiters and private word records | Space lock. Entries also use hardware-atomic access. |
| Root registry, shared kernel tables, frames and backing allocation | `MEMORY`. Mapping and hardware confirmation retain their bounds. |
| Both native ends, queues and carries, logical counts, waiters, watcher links, call IDs, call phases and payloads | Pair lock |
| Entry identity and arming, timer heap and source membership | Set lock |
| Ready order and membership, explicit close bit and set park registrations | That set's ready-queue lock |
| Shared word records and both of their registration links, including the list indexed by space | `OBJECTS` |
| `ipc::PAYLOAD_BYTES`, `NEXT_LABEL` | Their own atomics. |
| `wait_set::USED_ENTRIES`, `UNSETTLED`, shared `word::STARTS` | Counters serialized by `OBJECTS`. |
| Driver state, interrupt-source state and IRQ signals | Existing driver and source locks and signal atomics |
| Temporary pin count and retired bit, detached release record and its charge | Atomic state of the control record. One worker or closer owns the detached work. |

The scheduler's running claim supplies the caller's live process and thread
links and the ABI. User handles still resolve in the caller's actual table.
An admitted space walk holds the space lock from validation to the last
alias access. The live root and the physical alias let it use the ordinary
permission checks and dirty marks without `MEMORY`. Mapping edits and
fault changes use the same space lock. Free retired tables only after
existing CR3 claims and removal confirmations have cleared.

Use the same guards on the global path. Charged allocation and release
transitions keep `OBJECTS`, so the controlled ledger recount can visit one
owner at a time and count live and detached backing. A transfer takes the
owners of the
tables and all affected pairs before changing any of them. A send touches
its own pair and at most eight carried pairs. Global duplicate, close, map,
and unmap still own the directory and logical memory/space references
under `OBJECTS`. On local entry, acquire the effect owners, then check the
process and scheduler marks. End of process publishes its mark while
holding the process lock and marks its threads under the scheduler lock.
Future job kill must also check the Acquire-loaded, monotonic marks of
the caller's retained ancestor chain at that admission point. A round
that observed the chain clear can order before a concurrent mark. This
requires its effect to stay inside the admitted owner guards. The root
ledger has no asynchronous ancestor kill today.

## Lifetime, waits, and call ordering

Every local pointer comes from a scheduler claim, a handle under its
process lock, or an already-owned record. Directory lookup by bare ID
requires `OBJECTS` and a generation check. If a bounded round drops the
supplying guard before taking another owner, it takes a pin while the
supplying guard still proves a live reference. Check admission and use an
acquire-release increment and decrement. Scope pins to a bounded round.
The prototype paid two atomic updates per intercepted syscall. Production
also checks the pointer supplier and the retired bit on a pin, and needs
the final-release case. Measure the count and wait for the atomics.

A pin protects backing. Rights and logical references can still end. A
local release that may be final keeps its reference, drops its guards,
and finishes under `OBJECTS` and the object owner. That hold removes the
directory slot, preserves its generation rule, and publishes a funded
release record before setting `RETIRED` with `fetch_or(AcqRel)`.
A zero prior count hands the record to the side that retired it. Otherwise the last
`fetch_sub(AcqRel)` that reads `RETIRED | 1` hands off the same record.
Only that side queues or runs the finalization. A parked closer holds an
independent completion reference. It checks completion and registers
under the completion queue lock, then drops it before parking. A marked
closer hands off to the reaper. Publish completion after the ordered
release, dependent releases and refund required by O3/O7/W2.

A local wait clears its old wake, rechecks authority and readiness, and
registers under all owners that can make it ready. These are process and
pair for a channel handle, and process and space for its buffer pages.
Close or move unlinks the exact handle's registrations and wakes the
affected threads, including a close that leaves other writers. A resumed
wait uses its still-live supplier or consumes the detached registration
result. A raw ID for legacy cleanup takes the directory path. A wait uses
no temporary pin across a park. An active call keeps its existing logical
endpoint reference through its wait and can unlink by that reference.

The pair owns reply eligibility, phase and the cached wake slot. The
process owns the running thread's cleanup link and reply slot reservations
in a separate record. The reaper takes that link when the thread stops.
`take_handle` invalidates the exact slot's eligibility under continuous
process and pair guards, even when a move keeps `READ`. A future
`handle_replace` retaining the right updates the binding. Revocable
handles use the global path until it can enforce the effective guard at
commit. A reply racing its deadline or cancellation uses the pair phase
and existing discard rules. Delivery acquires space before pair, even when the reply is already there.

Follow [ADR 0045](0045-memory-objects-and-user-copy.md) and
[ADR 0046](0046-handles-and-messages.md). Receive checks the endpoint
before length and overlap. Object wait resolves the handle before checking
condition bits, and checks supported watches before access. Send chooses
its path under the pair before reading the reply prefix. Preserve a single
kernel copy of any descriptor needed to choose a route. A fallback never
rereads the descriptor or replays an effect.

## Rights withdrawal at process end

After the last live thread stops and devices are handled, the reaper
prepares withdrawal from the frozen handle index. It visits up to 16
records per hold under `OBJECTS` and the process lock, taking one pair
at a time. Each affected pair has room for pending reader and writer
subtractions at both ends, linked to the process's one withdrawal flag.
A single reaper work item stages a withdrawal at a time. A frozen table
cannot add to or subtract from its contribution while the reaper walks it.
The reaper folds or clears all pending records before staging another
process. Its existing process reference keeps the flag alive.

One release store under `OBJECTS` publishes the flag after preparation.
Every pair effect, including readiness rechecks, samples the flag with
Acquire under the pair lock and applies both ends' deltas to that view.
A bounded local effect that sampled the old view orders before the
publication. A global effect serializes with the store via `OBJECTS`.
The preparatory rounds change no visible rights. Later rounds notify
watchers, fold the deltas once, and detach unread queues and carried
references as in O7. The flag also closes the process's sets logically.
Splice its prelinked open sets into the ordered close queue in the
publication hold. Explicitly closed sets keep their earlier queue place.
Finish set removal and the remaining teardown before settlement.

Locking every touched pair at once could also publish atomically. It would
take up to 1,024 acquisitions and releases under `OBJECTS` today, or
65,536 at the handle table's maximum. See [ADR 0068](0068-growing-handle-tables.md). Even one saved pointer per lock
would take 8 KiB or 512 KiB. The staged scheme instead takes up to 64 or
4,096 preparatory groups, and up to that many folding groups. It has one
publication store and bounds each hold independently of the table size.
Budget 24 bytes of pending state per pair on 64-bit targets before
alignment. Include it in the paid pair backing at creation. Measure
close latency when several ended processes queue for publication.

## Wait sets

Use pair-owned links with a stable borrow of the set's ready queue, entry
number, arming generation and condition mask. Closing a set keeps its
backing until every link is removed under set then pair. A link adds no
logical set handle. Holding pair keeps the destination alive through
publication. Before releasing pair, append the notification to the set's
preallocated ready queue under its lock and wake its waiter there. One
linked position per entry coalesces signals. This path needs neither the
set's entry lock nor the directory. Keep the existing bound of 128
watchers per object and measure the longest publication.

A wait holds process, space and set. Clear the old wake with the ready
queue locked. Peek the queue, release its lock, and take the source's
owner for the level recheck through event copy. Update the queue under
its lock in that order. Snapshot the scan boundary, so every entry seen
in a round is seen once and arrivals join the next scan. Recheck the queue
and register under its lock before parking. Add and change link and sample under set and source.
Remove invalidates the arming generation and unlinks the entry. An explicit
close bit or the owner's published withdrawal flag rejects signals. Preserve W2–W4, including ready order, the scan
limit, once, and keeping entries when the output's pages cannot be supplied.

For a set with global sources, take `OBJECTS` first for its report round.
Native publishers still take only pair and the ready queue. Timers use
the existing due order. Preserve the polled-device path and the IRQ bit
take-before-count protocol. IRQ handlers never take these locks. Exercise
channel-only sets as used by `wcd` and hybrid sets as used by `netd` and
the Linux service.

## Delivery and verification

Cap each change at 800 changed lines, including tests and invariant
updates. Split a row before it exceeds that cap. Until a path becomes
local, keep its current outer lock as well as its new owners. Every row
must preserve behavior and pass a matched one-vCPU regression check.
Use the merged prerequisites for the base. Keep the global send route
for a peer with a call table until reply classification moves. Keep the
global route for watched pairs until local publication lands. Choose the
route before reading user payload.

| Order | Change and check |
| --- | --- |
| 1 | Publish caller identity and remove the redundant ABI lookup. Check trap, compatibility, and process entry/exit. This can start now in the dispatcher and scheduler. Coordinate the small process publication call site. |
| 2a | Move the process table to a stable lock. Keep directory references global. Check handle rights and growth. |
| 2b | Move process admission and handle-change state. Check end versus a sibling's commit. Synchronize this with bounded release work before enabling local effects. |
| 3a | Give the space its mapping lock. Cover mutation, mark, and teardown. Check protect, unmap, and multi-CPU confirmation. |
| 3b | Use the pinned root and physical alias for own-space checks and copies. Check absent and changing pages, permissions and dirty marks. Base the walker change on the merged heap work. |
| 4a | Publish stable pair controls and the retirement and completion mechanism. Keep global routing. Check both last-pin orders and synchronous close. Build on bounded release work. |
| 4b | Move endpoint queues, waiters and counts into the pair. Check carries and live-peer loss with global routing. |
| 4c1 | Prelink a process's open sets for batched close. Preserve explicit close order under global routing. |
| 4c2 | Stage channel deltas in bounded groups and exercise the inactive path. Keep the old withdrawal as the effective path. |
| 4c3 | Activate the shared publication and fold the deltas. Check both ends, other writers, set close, and one cut across all pairs. |
| 4d | Move ordinary native waits, then zero-transfer send and receive in separate changes. Check invalidation, page pauses, and error precedence. |
| 4e | Introduce pair call state and separate reservations under global routing. Check slot cleanup, abandoned IDs and reply classification. |
| 4f | Move call commit, then reply delivery in separate changes. Keep a common path for transfers. Check sibling close, timeout, early reply and stop. Measure plain and mixed IPC here. |
| 5a | Move watcher links and the ready queue while all reports stay global. Check W2–W4 and the close order. |
| 5b | Move native publication, then local reporting in separate changes. Keep hybrid reports under their global owners. Measure again with both set workloads and the real services. Apply the rollout stop here. |

At each measurement, collect matched one- and four-vCPU evidence for
echo, mixed IPC, and switch. Check release smoke and the qualified gate
where the inputs permit it. Include overlap and longest holds. Use
deterministic hooks for the mark, publication, recheck, and reclamation
races. A pause with a lock held must be released by a test CPU that takes
none of those owners. Test pair independence and both orders of each
effect. Update the affected invariant text as each mechanism lands.

## Private words

On EPYC 9V74 the slowest secondary pair's switch p50 was 6.84 µs on the
global kernel and 6.94–7.21 µs on the two final prototype runs. Those runs
kept word waits on the global path. Measure private words after the channel
and set work. Give each space its private waiter list, per-space order and
linked private records. Keep shared records and their space index under
`OBJECTS`. The space lock must cover the private atomic compare and
registration, exact wake selection, and withdrawal on unmap or permission
loss. A marked chosen thread passes its wake on under the same lock.
Keep the existing scheduler handoff. Keep the current alignment and window checks
on the private wake. Check exact wake counts, unmap, and reuse before
measuring the four-pair switch and the one-pair median. Shared words
remain a separate change.
