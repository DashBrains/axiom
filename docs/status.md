# Axiom status

## M45 step 11a. Review follow-up and the cleanup thread

Complete. The detached queue registry records the payer of each queue, and the
recount uses it. A handed-off queue keeps its charge through release. An empty
ring of a child job stays in the reaper's work until its payloads are freed,
and the next turn refunds the ring before the process can settle (ADR 0070).
ADRs 0067 and 0072 record the payer rules and the accepted lifetime of an IPC
payload in flight. No dependency was added.

- `tools/test-serial.sh stop limits msg-call jobs-root smp-holds smp-ipc smp-files mem-negative delegate-end last-close tickets waitset`
  passed in 14 debug boots. After the change of the settlement order
  `jobs-root stop smp-holds smp-ipc limits` passed again.
- Kernel Clippy passed in production, with all test features together and with
  each of the 99 test features alone. Host tests of `job-accounting` and `abi`,
  formatting, layout and shell lint passed.
- A deliberate early refund of the ring failed `jobs-root`. So did charging the
  wrong job for a process, a message or a call.
- Known limit, older than this step: ending a process with 255 threads that
  never started holds `OBJECTS` for about 491,000 instructions. The limit is
  250,000. Cleanup in steps is a separate change.

## M45 step 11a-2. Per-job ownership, process inheritance, and local IPC payers

Complete. Wired `JobId` ownership across processes, threads, address spaces,
handles, member chunks, memory objects, channels, wait sets, devices, pins,
fault ports, files/directories, and native IPC per ADR 0048 and ADR 0072.
Children inherit their maker's job; `processes` counts live processes up
ancestors from `publish` to `process::end`, while process charges keep the job
alive until `reaper::release_settled` frees `PROCESS_BYTES`. Replaced `&mut Root`
in `commit_part` and `address_space.rs` with `&mut ObjectArena`; implemented
`IpcPayer::of`, immutable `Shared::payer`, and `ProcessLocal::ipc_payer` (zero
`Arc` clones at depth 1). Extended recount and `jobs-root` with per-job
attribution, depth-3 lifecycle, and sibling calls. No new dependency is added.

- Changed: `kernel/src/{objects,memory,ipc,devices,process,syscall,tests}/`,
  `tools/test-serial.sh`, `docs/{invariants,status}.md`.
- Verification: `jobs-root`, `limits`, `mem-negative`, `msg`, `msg-call`,
  `smp-ipc`, `threads`, `stop`, `thread-program`, `futex`, `delegate-end`,
  `services`, `exceptions` and others passed in debug, seven of them in release
  too. Host tests, layout and all-features Clippy passed. A memory charge and its
  refund take 161 instructions with the root alone and 2,607 at depth 8.
- Next: M45 step 11b not started.

## M45 step 11a-1. Kernel job store, ABI records, and per-job IPC counters

Complete. Added `ObjectKind::Job = 20`, `JobLimits` (32 B), and `JobInfo` (72 B)
with layout tests (`version::CURRENT` stays 1.26). Added `Object::Job` and a
depth-8 job tree in `objects/jobs.rs` with an inline root fast path, per-job
`own_bytes`, self-reference lifetime, iterative upward cascade, non-root root-bucket
transfers, and lock-free `Arc<IpcNode>` per-job IPC chains with iterative drop.
Extended `job-recount` to verify every job's `own_bytes`, subtree totals,
`child_jobs`, and IPC usage; added depth-8, depth-3 charge/IPC, outliving-handle,
and 7-ancestor cascade checks to `jobs-root`. No new dependency is added.

- Changed: `protocols/kernel-abi/src/{lib,job}.rs`, `kernel/job-accounting/src/lib.rs`,
  `kernel/src/objects/{jobs,mod,handles}.rs`, `kernel/src/process/mod.rs`,
  `kernel/src/ipc/mod.rs`, `kernel/src/syscall/{ipc,messages,message_call,object_wait,wait_set}.rs`,
  `kernel/src/tests/{hooks,jobs_root,msg_call,tcp}.rs`, `tools/test-serial.sh`,
  `docs/adr/{0048-jobs-and-quotas,0067-root-job-accounting}.md`, `docs/{invariants,status}.md`.
- Verification: with step 11a-2, in one change.
- Next: M45 step 11a-2 not started.

## M45 step 5c. Queue handoff and reaper disk turns

Complete. A marked driver gives its detached queues to the reaper through
its thread object. The process waits for that work before teardown.
The reaper serves deferred closes in FIFO order through one prepaid disk
waiter. Recount includes detached backing and payload in every state.

Changed `kernel/Cargo.toml`, `kernel/src/arch/x86_64/cpu_start.rs`,
`kernel/src/objects/{device,fault_port,jobs,mod,reaper}.rs`,
`kernel/src/ipc/{mod,queue,recount}.rs`, `kernel/src/process/mod.rs`,
`kernel/src/filesystem/{mod,turn}.rs`, `kernel/src/scheduler/{idle,mod,wait_list}.rs`,
`kernel/src/tests/{hooks,jobs_root,msg,smp_files,smp_fixture,smp_holds,smp_ipc,smp_ipc/multi}.rs`,
`tools/test-serial.sh`, `docs/{ARCHITECTURE,invariants,status}.md` and ADRs 0062 and 0070.
No dependency was added. Per-job payer retirement is outside this step.

Kernel Clippy passed with production and all test features. Debug
`tools/test-serial.sh stop jobs-root smp-holds smp-ipc smp-files last-close
delegate-end limits` passed 10 boots on port 50331. The three deliberate
failures were caught. The deepest stack kept 1,096 bytes free.
`mem-negative tickets tickets-stop exceptions udev-reset` passed too. With a
fragmented kernel heap one release step holds `OBJECTS` for at most 68,047
instructions and the handoff for 68,689, both below the limit of 250,000.

## M44 object locks, step 6i. Private word waits under Space

Complete. Space owns private compare, registration and wake selection.
The scheduler slot stores the pending address and outcome. Mapping changes
drain private and shared waiters in separate bounded holds.
Process end marks each thread, which withdraws its private registration
before stopping. W1, ADR 0061 and ADR 0071 record the ownership.

Debug `tools/test-serial.sh` passed 13 boots with `AXIOM_NET_PORT=50331
CARGO_INCREMENTAL=0`. The cases were `futex threads thread-program smp-ipc
limits stop linux-applets`. After correcting the mixed-drain fixture,
`futex` passed its one- and four-vCPU boots. An `AXIOM_CPUS=1` run also
passed `threads thread-program limits linux-applets`.

Clippy passed for the kernel with default features and with `test-futex`.
The private stop fixture caught an omitted wake pass-on. A scratch fixture
caught a stale cursor when a process ended during mapping withdrawal.

On one release TCG vCPU, the private two-handoff turnaround fell from
7,039 to 5,255 guest instructions and from 30 to 18 tickets across
OBJECTS, Process, Space and Scheduler. The shared turnaround measured
9,233 then 9,227 instructions and 38 tickets in both builds.

## M45 step 10b, piece 4. 1,024 user threads, O(1) call cleanup, and IPC counters

Complete. Published `CallerIdentity::member_index` (`scheduler/identity.rs`,
`process/mod.rs`) so `message_call`, `start_local`, and `ipc::calls::take` look
up `reply_cleanup_at` and `active_call_at` in O(1) with `ObjectId` checks.
Replaced `handles_changed`'s per-chunk `Space::word_waiters` walk with
`scheduler::wake_handle_waiters`, skipping `Block::Word` directly in `SCHEDULER`
so it stays O(1) per member and survives moving private word waits under `Space`.
Split packed `carries`/`queue_counts` on `ipc::pair::End` and legacy `Endpoint`
into `holds: u16` and `queued_in: u32`. Raised `KERNEL_STACK_SLOTS` from 32 to
1,024, prepared all 32 user stack leaf tables in `usermode::init`, deleted
`TestStackPool`, and updated `threads`, `threads-negative`, and `smp-ipc` to run
more than 32 (and up to 273) real ring-3 threads on real guarded stacks. No new
dependency is added.

- Changed: `kernel/src/scheduler/{identity,mod,wait_list}.rs`,
  `kernel/src/objects/{address_space,handles}.rs`, `kernel/src/process/{mod,usermode}.rs`,
  `kernel/src/syscall/{handles,messages,process,message_call,message_call/start_local}.rs`,
  `kernel/src/ipc/{mod,pair,calls}.rs`,
  `kernel/src/tests/{threads,threads_negative,futex/mod,smp_ipc/multi}.rs`,
  `docs/adr/{0062-several-cpus,0063-delegated-process-control,0067-root-job-accounting}.md`,
  `docs/{invariants,status}.md`.
- Verification: `tools/check-layout.sh`, `cargo fmt --all --check`, `cargo deny check`,
  workspace Clippy, host tests, and Clippy across touched kernel test features passed
  on a Mac. Full QEMU suite runs on the pull request; mutation and hold scripts run
  locally.
- Next: M45 step 11a not started.

## M45 step 10b, piece 3. Up to 256 threads in one process

Complete. Replaced `ProcessLocal::threads` and `replies` (`objects/handles.rs`)
with a growable 16-member chunk table capped at `PROCESS_THREADS = 256` until
jobs add per-job quotas. Chunk 0 is prepaid in `CONTROL_BYTES`; growth chunks
charge the process job, are checked by `jobs::assert_recount`, and refund in
`reaper::release_settled` and `drop_unshared`. Call-cleanup slots are
preallocated at thread creation so call commits allocate nothing. Each `Thread`
carries `MemberIndex` and every indexed lookup checks `ObjectId`. `process::end`,
`handles_changed`, `ports::publish`, and `calls::revoke` walk in 16-slot
batches; `scheduler::mark_places` marks one batch per `SCHEDULER` hold. No new
dependency is added.

- Changed: `kernel/src/objects/{handles,mod,ports,reaper,fault_port,device,jobs}.rs`,
  `kernel/src/process/{mod,usermode}.rs`, `kernel/src/scheduler/mod.rs`,
  `kernel/src/devices/reset.rs`, `kernel/src/tests/`, `docs/adr/{0063,0067}*.md`,
  `docs/{invariants,status}.md`.
- Verification: `tools/check-layout.sh`, `cargo fmt --all --check`, `cargo deny check`,
  workspace Clippy, host tests, and Clippy across touched kernel test features passed
  on a Mac. Touched QEMU cases run locally; the full suite runs on the pull request.
- Next: M45 step 10b, piece 4 not started.

## M45 step 10b, piece 2. Remove the 32-process cap and cap object watchers at 128

Complete. Removed the fixed `MAX_UNSETTLED = 32` process cap (`process/mod.rs`,
`objects/reaper.rs`) and enforced an explicit `wait_set::MAX_OBJECT_WATCHERS = 128`
per-object watcher cap in the counting pass of `wait_set_add` (returning
`OutOfMemory` like a full set, counting paused and closed entries). Also closed
the `job-recount`-only window between kernel stack pool updates and `stack_cache`
bucket transfers via `usermode::RecountQuiet` / `recount_guard` (no product-path
overhead). Processes are now bounded by 128 address-space roots (`MAX_ADDRESS_SPACES`),
2,048 arena objects (`OBJECT_LIMIT`), kernel heap, and 32 kernel stacks for started
threads until piece 4. No new dependency is added.

- Changed: `kernel/wait-set/src/{lib,watchers,tests}.rs`, `kernel/src/syscall/wait_set.rs`,
  `kernel/src/process/{mod,usermode}.rs`, `kernel/src/objects/{jobs,reaper}.rs`,
  `kernel/src/tests/{delegate_negative,waitset/{mod,limits}}.rs`, `tools/test-serial.sh`,
  `docs/adr/0061-atomic-waits-wait-sets-timers-and-clocks.md`, `docs/{invariants,status}.md`.
- Known limitation (shared-object watcher exhaustion): one program controlling 32
  processes with handles to a shared watchable object can add 4 entries per process
  and fill all 128 watcher slots. In the base system this can hit a shared channel
  endpoint (a duplicated reader or writer end; peer ends have separate watcher lists),
  a shared fault port, a shared device or network device, or a shared process/thread
  handle. A device interrupt cannot be exhausted this way because `interrupt_entries`
  already limits each interrupt to 1 entry (`Busy`). Another holder calling
  `wait_set_add` on the full object sees `OutOfMemory`, while `object_wait` and direct
  channel/fault calls still work. Fixed later by per-job quotas.
- Verification: `cargo test -p wait-set` and all-features Clippy passed on a Mac. The
  full suite in debug and release and `tools/ci.sh checks` run on the pull request.
- Next: M45 step 10b, piece 3 not started.

## M45 step 10b, piece 1. Dynamic kernel stacks, cache, and batched reclaim

Complete. User-thread kernel stacks are mapped on demand (four pages plus guard)
from 1,024 virtual slots above the seven permanent idle stacks, while the
program-visible live cap stays 32 until later pieces widen IPC counters. Free
stacks stay mapped for the next threads. Once 16 are free, the reaper gives
eight back with one `confirm_all` (`Confirmations::ask_all`) across all online
CPUs, so the kernel keeps at most 15 free stacks (240 KiB) and single exits
interrupt no CPU. Stack charges move into the kernel's `stack_cache`
bucket at reap time after checking no leaving CPU claim holds, and low-memory
paths (`Partial::reserve_resources`, `syscall::memory::create`,
`syscall::threads::create`) give the free stacks back with no locks held and interrupts
on. `process::stack_room` widens its armed user bitmap to 1,024 slots. No new
dependency is added.

- Changed: `kernel/cpu-state/src/access.rs`, `kernel/src/arch/x86_64/paging{,/roots}.rs`,
  `kernel/src/memory/mod.rs`, `kernel/src/objects/{mod,jobs,reaper}.rs`,
  `kernel/src/process/{mod,stack_room,usermode}.rs`, `kernel/src/scheduler/mod.rs`,
  `kernel/src/syscall/{memory,threads}.rs`, `kernel/src/tests/{mod,hooks,jobs_root,smp}.rs`,
  `tools/test-serial.sh`, `docs/adr/{0062-several-cpus,0067-root-job-accounting}.md`,
  `docs/{invariants,status}.md`.
- One-vCPU release `-icount` vs base `8f5ffd22`: thread start+end 53,976 cached
  (+0.35% vs 53,787), 55,246 cold (+2.71%); echo 14,870 (+0.02% vs 14,867);
  futex switch 7,016 (+0.04% vs 7,013); 8-stack batch `MEMORY` holds 3,296
  (unmap) and 4,729 (free).
- Verification: `threads`, `smp`, `jobs-root`, `memory`, `mem-negative`,
  `userland`, `delegate-spawn` and `limits` passed in default debug on a Mac. All three deliberate mistakes failed and were reverted. The full suite
  in debug and release and `tools/ci.sh checks` run on the pull request.
- Next: M45 step 10b, piece 2 (watcher cap) not started.

## M44 object locks, step 6h. Clear the sticky wake under its owner

Complete. The claimant clears its slot's atomic wake bit under the
registration owner. `scheduler/mod.rs` stores and resets the bit.
`scheduler/switch.rs` checks it when choosing and finishing a switch.
The scheduler still validates the full generation before a remote wake.
ADR 0071 and S6 record the ordering. No dependencies changed.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, the following passed
in release and in debug with default debug info.

```sh
/bin/bash tools/test-serial.sh smp smp-ipc smp-holds smp-stress threads futex \
  thread-program waitset msg-call ipc stop tickets tickets-stop fpu-preempt linux-applets
```

Debug also passed `msg limits delegate-spawn exceptions` in the same run.
Debug ran 31 boots. Release ran 18 across two runs. The disk guard
stopped release after ten cases, and the last five passed after cleaning
the build output. `/bin/bash tools/ci.sh checks` passed. A deliberate late clear in a scratch build failed the early-wake
assertion in `smp-ipc`. `msg-call` passed its reused-slot check.

The one-vCPU release TCG echo went from 13,292 to 13,266 guest instructions
and from ten to eight Scheduler tickets, with zero OBJECTS holds. The
extra switch through the boot thread accounts for two tickets above the
six-ticket goal. The two private futex handoffs went from 7,027 to 7,039
instructions and retained twelve Scheduler and six OBJECTS tickets.

The local call validates reply mappings even when their pages are absent.
The measured echo with that change takes 13,262 instructions and eight
Scheduler tickets. Debug `/bin/bash tools/test-serial.sh smp-ipc msg-call`
passed in three boots. Four deliberate regressions hit the expected checks.

## M44 object locks, step 6g part 2. Local native call start

Complete. An eligible native call validates under Process and Space, stages
the request from the mapped heap, and publishes its ID, queue entry, first
wait and server wake under Pair. A pre-commit refusal retries the global
validation after freeing the draft. A later refusal resumes the same call.

`syscall/message_call` shares staging across both starts and owns the first
park. `ipc` pins the borrowed Pair and `memory/heap` selects mapped-only
allocation. `objects/handles` lends the prepared reference. The `msg-call`
and `smp-ipc` fixtures check refusal, peer loss and the server wake under
a held global lock. ADR 0071 and the channel invariants record the rules.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
and `/bin/bash tools/test-serial.sh --release` each passed the 22 cases
listed in part 1 in 34 boots. Debug used default debug info. The deepest
stacks in `msg-call` and four-vCPU `smp-ipc` left 1,288 and
1,128 bytes free. `/bin/bash tools/ci.sh checks` passed. The tests
caught three deliberate faults in deadline, first wait and Pair ordering.

The one-vCPU release TCG echo fell from 15,027 to 13,451 guest
instructions and from three `OBJECTS` holds to zero. The 32-byte and
8,192-byte ordinary round trips retained their part 1 instruction counts.

## M44 object locks, step 6g part 1. Prepared call references

Complete. Process caches four counted endpoint references for native calls.
Close and move discard idle spares before rights loss. An evicted loan follows
the call through cleanup. ADR 0071 and X2 record the lifetime rules.
`objects/handles` and `syscall/message_call` manage loans. `ipc/calls` exposes
the cleanup handle, and `syscall/user_memory` identifies a running claim.
`objects/{mod,jobs,reaper}` handles removal and recount. `process/mod` and
the direct fixture moves pass the arena to close. `tests/msg_call` and
`tools/test-serial.sh` test and count the new checks.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
and `/bin/bash tools/test-serial.sh --release` each passed 22 cases in 34 boots
with `smp-ipc msg msg-negative msg-call ipc smp smp-holds stop threads waitset
limits jobs-root services udev-set timers fault-wait linux-applets smp-stress
delegate-spawn exceptions delegate-end udev-restart`. Debug used default debug
info. `/bin/bash tools/ci.sh checks` passed. The three reference mutations were
caught by `msg-call`. Debug `msg-call` had at least 1,688 bytes of stack free.

The matched one-vCPU release TCG echo fell from 15,240 to 15,027 guest
instructions and from four to three `OBJECTS` holds. The local call start
in part 2 is unstarted.

## M44 object locks, step 6f. Local native object waits

Complete. A cached, unwatched native end checks readiness and registers
under Process and Pair. A combined readable and peer wait uses two
links. Resume withdraws them under Pair, or through the original
generational endpoint IDs after a lost binding. Other object waits
continue under `OBJECTS`. The syscall returns readiness bits in a
register. ADR 0071 and the invariants record the lock and wake rules.

With port 50331 and `CARGO_INCREMENTAL=0`, `tools/test-serial.sh`
passed 20 default-debug cases in 32 QEMU boots and 18 release cases in
21 boots. `tools/ci.sh checks` passed. All three deliberate faults in
Pair registration, link withdrawal and peer-loss readiness were caught.

The matched one-vCPU release TCG echo fell from 16,104 to 15,144
instructions and from six to four `OBJECTS` holds. The two server wait
rounds account for the removed holds.

## M44 object locks, step 6e. Local replies, delivery and parks

Complete. A native reply with no transfers can publish to a waiting
zero-slot call under Pair and wake the exact caller generation there.
A committed call can register and withdraw its peer waiter under Pair,
then copy a byte-only reply under Space and Pair. Refusals resume the
same call globally. Call cleanup frees the charged owner before releasing
the retained endpoint. Test recount now includes the interval between
call or queue detachment and refund.

The message syscalls share the local admission checks. The call ID table
lends the Process-owned record under Pair, and the scheduler preserves
the page-wait state during a local park. ADR 0071 and the invariants
record the lifetime and lock order.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `tools/test-serial.sh`
passed 26 cases in 47 boots per profile, with default debug info and
with `--release`. `tools/ci.sh checks` passed. All five deliberate
faults in call routing, deadlines, wakes and lifetime failed their
expected checks. The SMP test completed receive, reply and delivery
while a disjoint Pair and `OBJECTS` were held.

One-vCPU release TCG measured 16,105 instructions for the 32-byte echo,
down from 18,932, and six `OBJECTS` holds, down from ten. Call start
uses three of the six holds. The longest measured Pair hold for an
8 KiB reply was 2,369 guest instructions.
The instruction goal passed. The six holds exceed the five-hold goal.
Default-debug stack headroom was 1,752 bytes for `msg-call` and
1,128 bytes for `delegate-spawn`.

## M45 step 10a, part 2c-2. 1,024 thread slots, bounded drains, and large tests

Complete. The scheduler directory now supports 1,024 user thread slots across
64 nonmoving 16-slot slabs while programs remain capped at 32 live threads by
the fixed kernel stack pool (`KERNEL_STACK_SLOTS`, `StackMask`, and
`process/stack_room.rs`) until dynamic kernel stacks land. Every 1,024-thread
hold stays below 250,000 instructions in release one-vCPU instruction counts:
`promote_ready_waiters` caps promotions to 64 per hold and resumes on the next
switch without a new signal or tick, `WaitList::wake_all_many` deduplicates
multi-list drains with a 128-byte slot bitmap, `filesystem::turn::Waiters::hand_over`
batches marked waiters in groups of 16, and `wait_set::add` releases `Pair`
before waking `WaitSet::waiters` under `OBJECTS`. No new dependency is added.

- `kernel/src/scheduler/{mod,wait_list}.rs`: 1,024 slots (`MAX_SLABS = 64`),
  64-waiter `PROMOTE_LIMIT`, linear `drain_batches`/`pop_front`, fast-path
  `wake_exact`, and `WaitList::wake_all_many`.
- `kernel/src/ipc/{mod,pair}.rs`, `kernel/src/objects/{address_space,mod,wait_set}.rs`,
  `kernel/src/filesystem/turn.rs`: `HOLD_MASK` const asserts tied to
  `KERNEL_STACK_SLOTS`, deduplicated multi-list drains, batched disk-turn
  handover for marked waiters, and `DeferredWake` dropping `Pair` before
  `wait::wake` in `wait_set::add`.
- `kernel/src/process/{mod,usermode}.rs`, `kernel/src/tests/smp_ipc/multi.rs`,
  `tools/test-serial.sh`: test-owned heap kernel stacks (`TestStackPool`) for
  40 waiters on four CPUs, 272 ring-3 threads across more than 16 slabs, 80
  expired timed waiters above `PROMOTE_LIMIT`, and 1,025th-slot refusal with
  full return.
- `docs/adr/0062-several-cpus.md`, `docs/invariants.md`: updated 1,024-slot
  directory, 1,024-waiter hold numbers, and `wait_set::add` pair release.

Verification (QEMU TCG, `AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`):
`tools/ci.sh checks` passed; `tools/test-serial.sh` passed all 23 cases in
default debug and all 23 cases in `--release`. Release one-vCPU `-icount`
measured 18,707 instructions for echo (`message-round-trip-1`, -1.19% vs base
18,932) and 7,013 for private futex switch (`switch-1`). Both deliberate
mistakes (leaving a `WaitLink` at thread end; skipping generation comparison on
wake) failed deterministically and were reverted.

Known limitations: programs remain capped at 32 live threads by the fixed
ring-0 kernel stack pool until dynamic kernel stacks land. Next: M45 step 10b
(not started).

## M44 object locks, step 6e. Active call record ownership

Complete for the ownership change. The process owns each active call's
charged allocation beside its reserved reply slots. Pair guards access
to the call state. The thread keeps a global lookup link. Cleanup
unlinks the record before freeing its backing and refunding its charge.

`ipc/calls.rs` owns the allocation and guarded access. The process
control owns the cleanup entries, the syscall detaches before freeing,
and the job recount walks the Process owners. No dependency was added.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `tools/test-serial.sh`
passed 26 cases in 47 boots per profile, with default debug info and
with `--release`. `tools/ci.sh checks` passed. A deliberate free of a
linked record triggered the ownership assertion.

The matched one-vCPU release TCG echo rose from 18,837 to 18,932
instructions with ten `OBJECTS` holds in each image. Local reply,
delivery and park are unstarted.

## M44 object locks, step 6d. Local byte-only channel messages

Complete. A running thread can send ordinary bytes or receive a
handle-free front under Process, Space and one Pair. The cached binding
uses the live handle and both generations. A watched side, refusal, or
reply prefix restarts globally before any queue or output effect.
The test recount fences local rounds and detached IPC refunds.

The message syscall owns admission and replay. The handle table lends
the binding. IPC owns the queue and recount, and the SMP fixture checks
their races. ADR 0071 and the invariants record the owners.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `tools/test-serial.sh`
passed 26 cases in 47 boots per profile, with default debug info
and with `--release`. `tools/ci.sh checks` passed. All five deliberate
faults failed their assertions. The SMP test held Pair and `OBJECTS`
while a disjoint pair completed send and receive.

One-vCPU release TCG measured 3,369 instructions for the 32-byte pair
(5,048 before), with zero `OBJECTS` holds. The call echo rose from
18,654 to 18,837 instructions (0.98%). The longest measured 8 KiB Pair
hold was 3,058 instructions. Local replies and parks are unstarted.

## M45 step 10a, part 2c-1b. Bounded-part word wakes and mapping ends

Complete. Word wakes, pass-on wakes from marked threads, and mapping ends now
walk FIFO `WaitList` queues in bounded parts (at most 64 nodes per hold; 2 in
the `futex` test kernel) while preserving oldest-first order, exact wake counts,
and store visibility. Each registration takes a monotonic `WordWait::order`
under `OBJECTS`; hold 1 fixes that order as its cutoff so late registrations
cannot starve termination. Between holds, a walk parks a prepaid marker node
(`wait_links[0]` for user threads, `KernelSlot::walk_cursor` for the kernel
thread) skipped by foreign walks, drains, counts, and `is_empty` while `Drop`
still requires an empty list; teardown drains unlink markers with waiters, and
a marked waker removes its marker and returns `Ended`. No new dependency is added.

- `kernel/src/scheduler/{mod,wait_list}.rs`: `KernelSlot::walk_cursor`, marker
  insert/take, foreign-marker skipping, and marker-aware `Drop`.
- `kernel/src/objects/{word,wait,address_space}.rs`, `kernel/src/syscall/atomic.rs`:
  `Walk`, `WakeWalk`, `wake_step`, `finish_wake`, `wake_unmarked`, `end_in_step`
  (keeping `self.span` `Changing` until the final hold), and single-waiter fast path.
- `kernel/src/tests/futex/mod.rs`, `tools/test-serial.sh`: private/shared
  between-parts tests (late registration, timeout, marked waiter/waker, foreign
  marker, multi-part `end_in`, drained object; `futex` 286 to 299 checks).
- `docs/adr/0061-atomic-waits-wait-sets-timers-and-clocks.md`, `docs/invariants.md`
  (S7, W1): document bounded-part word wakes and markers.

Verification (`AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`, default debug):
`tools/ci.sh checks` passed (boot archive SHA-256
`bc4e01c98cdbb4166f1733bc70ddee9eec40823d867bda660f909386816a7fad`); debug passed
all 17 cases (`futex smp smp-ipc threads stop timers mem-objects mem-negative
mem-program smp-unmap smp-holds linux-applets fault-wait delegate-end delegate-smp
user-copy msg-call`) and `--release` all 16 (without `msg-call`). Release 1-vCPU
`-icount` medians (4,096 samples): `empty-call-1` 181, `message-round-trip-1`
18,578, `switch-1` 7,081, `futex-wake-1` 784 (-0.13% vs 785). Per-waiter hold
cost (`PART_LIMIT = 64`): ~89/90 insns walked, 423/638 woken, 384/569 ended
(~41k insns max per 64-node hold, under 250,000 at 1,024 waiters). Three
deliberate defects failed `futex` deterministically and were reverted. Known
limitation: scheduler slot cap stays 32 until part 2c-2. Next milestone: M45
step 10a, part 2c-2 (1,024-slot cap), not started.

## M45 step 10a, part 2c-1a. Intrusive disk turns and removal of non-channel thread masks

Complete. File and disk turns now use intrusive non-allocating FIFO `WaitList`
queues (`File::turn_waiters` and `filesystem::turn::Waiters::disk`, backed by
each user slot's prepaid `wait_links[0]` and one static link in `KernelSlot`
for `ThreadPlace::KERNEL`), replacing the fixed `[Option<Waiter>; USER_THREADS + 1]`
array. Every turn owner and waiter is identified by generational `ThreadPlace`
(`DISK_OWNER: AtomicU64`, `File::turn_owner: ThreadPlace`,
`Block::CleanupTurn { place }`, `owns_disk(ThreadPlace)`, and
`kernel_wait_for_disk(ThreadPlace)`). Handover skips non-cleanup waiters that
are already marked to stop (waking them without transferring ownership), while
a waiter marked after handover passes the turn on under `OBJECTS` so the turn
is neither lost nor given twice. Remaining non-channel `ThreadSet` uses are
removed: `ProcessLocal::live` is deleted and `process::live_threads` derives
generational `LiveThreads` (`<= 16` places) from `ProcessLocal::threads`,
`scheduler::set_ports` and `process::handles_changed` act on `ThreadPlace`
slices, `idle::Wake::for_threads` becomes `Wake::for_place`, single-thread
test wakes use `scheduler::wake_slot`, and `KERNEL_STACKS_USED` / `TakenStacks`
use a private 32-bit `StackMask` in `process/usermode.rs`. Channel waiters
already use `WaitList` (object locks, step 6b), so `ThreadSet` and
`scheduler::wake(ThreadSet)` are gone. No new dependency is added.

- `kernel/src/filesystem/turn.rs`, `kernel/src/objects/mod.rs`,
  `kernel/src/syscall/fs.rs`, and `kernel/src/devices/block.rs` migrate file
  and disk turns to `WaitList` and generational `ThreadPlace`.
- `kernel/src/scheduler/{wait_list,mod,idle,switch,thread_set}.rs` add the
  kernel-thread link and `const ALLOW_KERNEL` helpers (`push_back_once`,
  `remove_single`, `pop_front`) keeping user `WaitList` paths branch-free,
  switch `set_ports` and `CleanupTurn` to `ThreadPlace`, replace
  `Wake::for_threads` with `Wake::for_place`, and remove `thread_set.rs`.
- `kernel/src/objects/{handles,ports}.rs` and
  `kernel/src/process/{mod,usermode}.rs` remove `ProcessLocal::live`, add
  `LiveThreads` and `StackMask`, and move `handles_changed` (`#[inline(never)]`)
  and `ports::publish` to `ThreadPlace`.
- `kernel/src/tests/smp_files.rs`, `tools/test-serial.sh`, and 8 other test
  files update single-thread wakes and live-thread queries and add checks for
  4-thread multi-CPU disk-turn FIFO order, remote-CPU marked waiters, and
  handover skipping an already-marked waiter (`smp-files` 30 to 32 checks,
  `smp-files-2` 3 to 5 checks).
- `docs/invariants.md` (A6, S7, V5) records the intrusive turn queues,
  `LiveThreads`, and `StackMask`.

Verification (`AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`, debug without
`CARGO_PROFILE_DEV_DEBUG`): `tools/ci.sh checks` passed (boot archive SHA-256
`bc4e01c98cdbb4166f1733bc70ddee9eec40823d867bda660f909386816a7fad`); debug
(default debug info) passed all 32 cases (`smp smp-ipc smp-holds threads futex
waitset timers stop serial-input udev-reset udev-set udev-stop udev-negative
udev-restart udev-driver fault-wait tickets tickets-stop jobs-root
linux-applets smp-files services mem-objects msg msg-call limits delegate-spawn
exceptions fs fat disk fat-write`), and `--release` passed all 27 cases.
Default-debug static stack peaks on `test-stop` keep >= 1,024 B free:
`channel_call` 15,352 B (1,032 B free), `SPAWN` 15,288 B (1,096 B free), and
`address_space_map` 11,840 B (4,544 B free). Matched 1-vCPU `-icount` release
medians (4,096 samples vs part 2b-1b): `empty-call-1` 181 (181),
`message-round-trip-1` 18,983 (19,031, -0.25%), `switch-1` 7,091 (7,091, 0.0%),
`futex-wake-1` 785 (785, 0.0%). A deliberate defect omitting the marked-waiter
skip in `Waiters::hand_over` failed `smp-files` deterministically at
`handover skips a waiter already marked to stop` (`(true, false) != (false, true)`).

Known limitations: the scheduler slot cap stays at 32 and word wakes and
mapping ends still run in a single hold (bounded-part word wakes and `end_in`
follow in part 2c-1b; raising the slot cap to 1,024 follows in part 2c-2).

Next milestone: M45 step 10a, part 2c-1b (bounded-part word wakes and mapping
ends), not started.

## M45 step 10a, part 2b-1b. Intrusive word waiter lists and removal of scheduler::members

Complete. Address-space and memory-object word waiters now use the intrusive
FIFO `WaitList` (`SpaceState::word_waiters` under `Space`,
`MemoryObject::word_waiters` under `OBJECTS`), replacing `ThreadSet` and
removing `scheduler::members` and its `[Option<Member>; USER_THREADS]` stack
array. `word::wake` and `word::end_in` walk the FIFO list once in oldest-first
order (across all address spaces for shared words), unlinking matched waiters
under `OBJECTS -> Space` (one space at a time) and waking in 16-place batches
under `SCHEDULER` inside `#[inline(never)]` frames. `process::handles_changed`
skips word waiters by walking `SpaceState::word_waiters` directly, and
`fault_port::request` scans live unmarked slots via
`scheduler::find_unmarked_thread`. Destroyed address spaces and memory objects
drain their word waiter lists under their own locks before freeing storage, and
ending a process wakes only its own space's word waiters. Channel waiters remain
on `ThreadSet`. No new dependency is added.

- `kernel/src/scheduler/{wait_list,mod}.rs` store `thread: ObjectId` in
  `WaitLink`, add cursor/unlink helpers (`head_link`, `entry`, `unlink_id`,
  `for_each`), and replace `Member`/`members` with `find_unmarked_thread`.
- `kernel/src/objects/{wait,word,address_space,memory_object,mod,fault_port}.rs`
  and `kernel/src/process/mod.rs` migrate `Event::Word`, `word::wake`,
  `word::end_in`, `handles_changed`, and `fault_port::request`, and drain word
  lists on teardown (`SpaceState::{end,detach}`, `drain_wait_lists`,
  `release_mapped`).
- `kernel/src/tests/futex/mod.rs` and `tools/test-serial.sh` add checks for
  oldest-first shared wakes across two address spaces and process end waking
  only its own word waiters (`futex` 284 to 286 checks).
- `docs/invariants.md` (S7) and `docs/adr/0062-several-cpus.md` record the
  intrusive word waiter lists.

Verification (`AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`, debug without
`CARGO_PROFILE_DEV_DEBUG`): `tools/ci.sh checks` passed (boot archive SHA-256
`bc4e01c98cdbb4166f1733bc70ddee9eec40823d867bda660f909386816a7fad`); debug
(default debug info) passed all 28 cases (`smp smp-ipc smp-holds threads futex
waitset timers stop serial-input udev-reset udev-set udev-stop udev-negative
udev-restart udev-driver fault-wait tickets tickets-stop jobs-root
linux-applets smp-files services mem-objects msg msg-call limits delegate-spawn
exceptions`), and `--release` passed all 23 required cases. Default-debug
static stack peaks on `mem-objects`, `msg-call`, and `stop` keep >= 1,024 B
free: `channel_call` 15,224 B / 15,352 B (1,160 B / 1,032 B free), `SPAWN`
15,288 B (1,096 B free), and `address_space_map` 11,712 B / 11,840 B (4,672 B /
4,544 B free). Matched 1-vCPU `-icount` release medians (4,096 samples vs part
2b-1a / part 2a): `empty-call-1` 181 (181), `message-round-trip-1` 19,031
(19,605 / 20,570, -2.9% / -7.5%), `switch-1` 7,091 (7,776 / 8,189, -8.8% /
-13.4%), `futex-wake-1` 785 (1,207, -35.0%). One-hold release `-icount` wake of
30 shared word waiters across two spaces measured 16,938 instructions (~565 per
waiter, ~18k at 32 threads; at 1,024 threads in part 2c, shared word wakes will
need round-splitting or lookup reduction to stay under 250,000 instructions).

## M44 object locks, step 6b. Channel waiters and watcher presence

Complete. Native channel waiters now link and drain under Pair. Legacy
channels use the same intrusive lists under `OBJECTS`, which every path
still holds. `wait_any` links once per native end, and `object_wait` uses
one link for the peer's writable and closed conditions. Final close drains
before directory retirement. Immediate close and release decide last-writer
loss and drain in their existing Pair hold. Transfers carry that decision
into publication. Process-end wakes run in the notification step after
the rights walk. Native wait-set add snapshots under Pair after setting
presence, and the last unlink clears presence under Pair.

The implementation replaces channel waiter storage in `ipc/` and updates
its callers in `objects/` and `syscall/`. The object arena exposes the
live endpoint to the before-retirement callback. The wait-set crate
notifies the watcher owner after the last unlink. The SMP IPC and stop
fixtures check registration, teardown and slot reuse. ADR 0071 and the
invariants record the new owners. There are no new dependencies.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed the 22 step 6b cases in 34 boots per profile, with default
debug info and with `--release`. Four deliberate mistakes hit their test
assertions. `/bin/bash tools/ci.sh checks` passed.

The matched one-vCPU QEMU TCG release echo rose from 18,393 to 18,541
instructions (0.80%). The default-debug echo left 2,912 bytes of stack.
The handle-growth estimate left 1,432 bytes with the timer allowance.
Step 6d, the local send and receive rounds, is unstarted. The scheduler
wake-clear helper is deferred to step 6e.

## M44 object locks, step 6c. Global native IPC effects

Complete. Global native send, receive, and call hold Process, Space, and
Pair through their final checks, copy, and commit. Close and transfer
use the endpoint's Pair when revoking calls, withdrawing rights, and
detaching queue storage. The global path releases Pair and Space before
waking peers. The waiter ownership change is unstarted.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `msg msg-negative msg-call ipc smp smp-ipc smp-holds stop threads
delegate-end tickets-stop waitset limits jobs-root linux-applets services
delegate-spawn exceptions mem-objects` in 29 boots with default debug
info and 29 boots with `--release`. The four-CPU run passed both races
against close and process withdrawal. Four deliberate guard releases
triggered the matching test assertions. `/bin/bash tools/ci.sh checks`
passed.

The one-vCPU QEMU TCG release trace counted 20,122 instructions per
32-byte echo, down from 20,805 on the joined base. The longest measured
Pair hold was 28,996 instructions in the synthetic 64 KiB probe. The
default-debug echo left 2,656 bytes of kernel stack. The handle-growth
call chain estimate left 1,736 bytes, or 1,064 with the timer allowance.

## M44 kernel stack room check

Complete. Test kernels (`qemu-test`) now fill user-thread kernel stacks,
secondary-CPU idle stacks and the boot stack with a non-zero pattern before
first use, scan upwards from each guard page on slot reclaim and at case end,
skip unused slots, panic if fewer than 512 bytes remained untouched, and print
one `Axiom: stack: deepest N of M bytes` line per case. Normal kernels compile
none of this code. `tools/test-serial.sh` checks that line on every normally
ending x86-64 case. Added `kernel/src/process/stack_room.rs`, wired hooks in
`boot`, `process`, `usermode`, `cpu_start`, `shell`, `arch/x86_64`, `memory`
and `tests`, and documented the check in `docs/DEVELOPMENT.md`. No dependency
is added.

With `AXIOM_NET_PORT=50501 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `boot` (1 and 4 CPUs), `mem-objects mem-negative msg-call stop threads
spawn limits fault-wait jobs-root linux-applets services fat-write netd smp-ipc
userland` in default debug (deepest 15,376 of 16,384 bytes in `spawn`), and
`--release` passed `mem-objects msg-call stop limits smp-ipc` (deepest 4,496 of
16,384 bytes). Clippy (all x86-64 test features, normal, `qemu-test`, release
and ARM64), `cargo fmt --all --check`, `shellcheck tools/*.sh` and
`tools/check-layout.sh` passed. Deliberate faults confirmed panics for a deep
user syscall leaving 272 bytes free and for scanning an unused slot, and
confirmed `tools/test-serial.sh` fails if the summary line is missing.

## M45 step 10a, part 2b-1a. Intrusive waiter lists for non-channel, non-word owners

Complete. Address-space page waits, processes, threads, fault ports, devices,
interrupts, and wait sets now hold waiters in an intrusive FIFO `WaitList`
backed by `MAX_WAIT` prepaid per-slot `WaitLink` nodes in `ThreadSlot`. Each
`WaitLink` is guarded strictly by its list's owning lock (never `SCHEDULER`),
with no `OBJECTS` assumption in `WaitList`. Each `Wait` assigns distinct link
indices `0..MAX_WAIT` and withdraws under every owner's lock before reusing a
link or stopping; destroyed objects drain their lists under their own lock
before storage is freed, `WaitList::drop` asserts emptiness, and `take_stopped`
and `release_created` assert no link remains linked. `drain_batches` /
`wake_all` are `#[inline(never)]` with a 16-place (128-byte) stack batch and
match exact `ThreadPlace` generations via `wake_places` / `refuse_page_places`.
Channel and word waiters remain on `ThreadSet`. No new dependency is added.

- `kernel/src/scheduler/{wait_list,mod,idle}.rs`, `kernel/src/objects/wait.rs`,
  `kernel/src/objects/{address_space,mod,reaper,fault_port,device,wait_set}.rs`,
  `kernel/src/process/mod.rs`, and `kernel/src/tests/{hooks,linux_cost}.rs` add
  `WaitList` and migrate the 9 owners with teardown drains.
- `kernel/src/tests/smp_ipc/multi.rs` and `tools/test-serial.sh` add 4-CPU
  checks for 30 waiters on one `WaitList`, concurrent 2-CPU multi-object wake,
  and stopping while linked in three lists (`smp-ipc-2` 8 to 11 checks).
- `docs/invariants.md` (S7) and `docs/adr/0062-several-cpus.md` record the
  intrusive waiter lists.

Verification (`AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`, debug without
`CARGO_PROFILE_DEV_DEBUG`): `tools/ci.sh checks` passed; debug (default debug
info) passed all 28 cases (`smp smp-ipc smp-holds threads futex waitset timers
stop serial-input udev-reset udev-set udev-stop udev-negative udev-restart
udev-driver fault-wait tickets tickets-stop jobs-root linux-applets smp-files
services mem-objects msg msg-call limits delegate-spawn exceptions`), and
`--release` passed all 23 required cases; after the `Wait::withdraw` fast path,
kernel Clippy and core debug/release cases (`smp smp-ipc futex waitset stop
tickets tickets-stop udev-stop`, plus deep-stack debug `msg msg-call limits
delegate-spawn exceptions`) re-passed. Matched 1-vCPU `-icount` release medians
(4,096 samples vs part 2a base): `empty-call-1` 181 (181),
`message-round-trip-1` 19,605 (20,570, -4.7%), `switch-1` 7,776 (8,189, -5.0%),
`futex-wake-1` 1,207 (1,207). Deliberate faults (both reverted): skipping
withdrawal when marked panicked `smp-ipc` at `kernel/src/scheduler/mod.rs:792`
(status 35); dropping generation checks in `wake_places_with` panicked `smp` at
`kernel/src/tests/smp.rs:431` (status 35).

## M44 object locks, step 6a. Claim anchors and native bindings

Complete. Running claims now carry borrowed Process and Space controls through
a CPU-local `!Send` `RunningClaim` guard whose debug borrow count is checked on
every park, switch, slot change and return to user mode. The test-only
synthetic lookup lives in a cold out-of-line helper, and `HandleState::allocate`
initializes the new process control in a separate helper after allocation so
default-debug `channel_call` and `SPAWN` chains keep at least 1,024 bytes free
on the 16 KiB kernel stack (1,152 B in `mem-objects`, 1,024 B in `msg-call` and
`stop`, and 1,120 B in `SPAWN`). Native send, receive and call resolve the
handle and its rights before reading the prepaid four-entry Pair cache. A
closed slot advances its generation or retires, so stale entries can stay in
the cache. Hits also carry immutable channel limits. `cache_bindings` warms
both read-only and write-only handles and checks that missing rights return
`AccessDenied`. Every IPC round still enters through `OBJECTS`. No dependency
is added.

With `AXIOM_NET_PORT=50501 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `mem-objects msg-call stop mem-negative threads msg msg-negative limits
smp-ipc spawn` in 11 debug boots with default debug info, and `--release`
passed `msg-call stop smp-ipc` in 4 boots. Kernel Clippy (all test features
with `lint-all-cases`, default, focused test features and `--release`),
`cargo fmt --all --check` and `/bin/bash tools/check-layout.sh` passed.
Deliberately ignoring a cached handle's generation, retaining a reaped slot's
anchors, and skipping the rights check on a cache hit each failed `msg-call`
at its expected check.

A one-vCPU QEMU TCG release trace with cache counters off counted 20,046
instructions per 32-byte echo across all 16 samples with 13 `OBJECTS` holds
(after merging the signal-gated polled dispatch work; 20,799 prior on the
pre-merge branch). The native waiter cut is unstarted.

## M45 step 10a, part 2a. Signal-gated polled dispatch and process-scoped port updates

Complete. Polled waiters are no longer walked on quiet switches: every polled
signal producer (console input publication and interrupt signal raising)
stores its own state with Release and then increments `POLLED_EPOCH` with
Release. `promote_ready_waiters` reads `POLLED_EPOCH` with Acquire before
walking `polled`, skips `polled` when the epoch matches `polled_seen_epoch`
and `clock::ticks() < polled_earliest_deadline`, and updates
`polled_seen_epoch` under `SCHEDULER` after the walk. Both `polled` and
`timed` walks keep only future deadlines (`deadline > now`) in the next-walk
minimum so an expired waiter whose CPU still holds a leaving claim triggers no
extra walk before `switch::finish` promotes it. `Block::deadline()` now
includes `Block::Interrupt` deadlines so timed interrupt waiters wake on time
without a signal. Ready waiters still claimed during a walk are promoted by
`switch::finish`. Promoted polled waiters whose condition another thread
consumed are returned from `runnable` to their blocked queue with their
deadline intact inside `first_runnable`. No per-hold promotion cap is added
because 1,024 expired waiters take well under 250,000 instructions (to be
measured at 1,024 threads in part 2c). `scheduler::set_ports` now walks only
the driver process's live threads (at most 16) instead of all installed slots,
and `device_ports` and `device_stop` run `ports::publish` through
`with_handle_effect` so the caller's process lock is released before
`ports::publish` locks it. No new dependency is added.

- `kernel/src/console/input.rs`, `kernel/src/arch/x86_64/interrupt_signals.rs`,
  and `kernel/src/scheduler/mod.rs` add `POLLED_EPOCH`, `polled_seen_epoch`,
  `polled_earliest_deadline`, future-only next-walk deadline tracking for
  `polled` and `timed`, `Block::Interrupt` deadline tracking, consumed waiter
  re-parking in `first_runnable`, and process-scoped `set_ports`.
- `kernel/src/objects/ports.rs` passes `process.lock_handles().local.live` to
  `scheduler::set_ports`; `kernel/src/syscall/device.rs` moves
  `ports::publish` in `device_ports` and `device_stop` into
  `with_handle_effect` so it does not re-lock the caller's process lock.
- `kernel/src/scheduler/clock.rs`, `kernel/src/tests/smp_ipc.rs`, and
  `tools/test-serial.sh` add checks for quiet-switch skip, signal during walk,
  signal between look and park (asserting at `Point::Saved` that the reader
  does not leave in `Blocked(Input)`), consumed waiter return with intact
  deadline, deadline wakeup with no signal, and no extra walk for an expired
  claimed polled waiter across two looks at the same tick and epoch (`smp-ipc`
  28 to 32 checks).
- `docs/invariants.md` (S7, D12) and `docs/adr/0062-several-cpus.md` record
  the signal-gated polled walk, future-only next-walk deadlines, and
  process-scoped port updates.

Verification (`AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`, debug without
`CARGO_PROFILE_DEV_DEBUG`): `/bin/bash tools/ci.sh checks` passed;
`/bin/bash tools/test-serial.sh` passed all 14 initial cases (`smp smp-ipc
smp-holds threads futex waitset timers stop serial-input udev-reset udev-set
tickets-stop jobs-root linux-applets`) in debug (default debug info) and
`--release`. After the `syscall/device.rs` fix, `udev-negative udev-stop
udev-restart udev-blk udev-driver smp-ipc` passed in debug. After the
next-walk deadline fix and test updates, `tools/check-layout.sh`,
`cargo fmt --all --check`, kernel Clippy (`--workspace --all-targets`,
`--features kernel/test-smp-ipc`, and
`--features kernel/lint-all-cases,<every test feature>`),
`/bin/bash tools/test-serial.sh smp-ipc timers serial-input udev-stop` in debug
(default debug info), and `/bin/bash tools/test-serial.sh --release smp-ipc`
passed. Deliberate fault checks (both reverted): reading `POLLED_EPOCH` after
the walk panicked `smp-ipc` at `kernel/src/tests/checks.rs:49` (status 35);
removing `deadline > now &&` from the `polled` walk in `promote_ready_waiters`
panicked `smp-ipc` at `kernel/src/tests/checks.rs:49` with
`left: (1, 1, Err(TimedOut)), right: (1, 0, Err(TimedOut))` (status 35).
Matched 1-vCPU `-icount` release echo and private futex switch remain within
budget. Parts 2b and 2c are not started.

## M44 object locks, step 5. Pair calls and rights withdrawal

Complete. Native pairs guard call routes, phases and revocation, and
each end owns its lazy wire ID table. The caller keeps the allocation
for cleanup and its process keeps the reply slots. Delivery takes
Space before Pair and uses the existing global route for carried
handles. `calls::take` inspects the phase and removes the route or
carry holds under one pair guard before detaching `thread.reply`.
`UserMemory::copy_space` requires a `PagesPresent` proof, and
`read_part_in` and `write_part_in` take a non-optional `CopySpace`.
End withdraws native channel counts, closes wait sets and releases
pair tickets in three walks under `OBJECTS`. Debug builds check that
every native pair in the table stays held on the current CPU during
walk two and is free after walk three. Withdrawal tests in `limits`
cover both single-slab and later-slab tables with both ends, repeated
handles of different rights, a write-only handle whose reader stays
live in the peer, a legacy channel and a wait set between two pairs
(51 checks in `limits`). Removing iterator chains in `next_run`,
replacing `Vec::splice` in `MappingTable::replace`, writing the map
change through an out-parameter with an out-of-line request reader,
and initializing `HandleState` in place keep the `address_space_map`
debug call chain 3,776 bytes below the 16 KiB kernel stack limit.
This change adds no dependency.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `msg msg-negative msg-call ipc smp smp-ipc smp-holds smp-lock stop
threads delegate-end delegate-spawn tickets-stop waitset limits jobs-root
linux-stop linux-applets exceptions delegate-negative services thread-program`
in 53 boots with default debug info and 53 boots with `--release`.
The first `limits` boot hit the 60-second timeout in the later heap tests.
The same test passed on retry. `/bin/bash tools/ci.sh checks` passed.
After the follow-up fixes, `AXIOM_NET_PORT=50501 CARGO_INCREMENTAL=0`
passed `mem-objects limits msg-call stop jobs-root spawn memory` in
both default debug (without `CARGO_PROFILE_DEV_DEBUG`) and `--release`,
along with kernel Clippy across all test features, `cargo fmt --all --check`
and `tools/check-layout.sh`. Deliberate faults for taking a pair twice,
subtracting a count twice, releasing an unheld ticket, dropping kept
tickets across walk two, clearing `reader` on a write-only withdrawal
and skipping repeated same-side handles each failed `limits`.

A one-vCPU QEMU TCG release trace with counters off counted 20,720 to
20,995 guest instructions per 32-byte echo (+1.33%) before joining
with the scheduler slabs, and 20,820 to 20,826 (+0.03%, 169 below
20,995) after the join and follow-up fixes. The longest withdrawal
held `OBJECTS` for 140,249 guest instructions in both interrupt
settings. Local channel and call rounds are unstarted.

## M45 step 10a, part 1. Growing scheduler slabs, generational claims, and intrusive queues

Complete. Scheduler user slots now live in nonmoving 16-slot heap slabs
indexed through a static atomic directory, starting with one boot slab of 16
slots and growing to two slabs for the current 32-thread cap. Each slot holds
a `ThreadPlace` (`u64` packing a 16-bit index and a 48-bit generation starting
at 1). Slots never retire; at 10,000 thread starts per second on one slot, the
48-bit generation takes 892 years to exhaust. Per-CPU `Claims` in `cpu-state`
store active and leaving `ThreadPlace` values in fixed per-CPU storage and
require an exact generation match on lookup and release. Four mutually
exclusive intrusive queues (`runnable`, `timed`, `polled`, `stopped`) replace
full-table scans on switches and wakes. Newly ready and yielding threads
append to `runnable`, `choose` promotes ready polled and expired timed waiters
before popping the head, and the boot CPU gives the kernel thread a turn when
`runnable` is empty, a tick elapsed since it left, a stopped thread awaits
reaping, or boot user turns reach the live slot count. Scheduler slabs are
reserved under `OBJECTS`, initialized in place on the heap outside `SCHEDULER`,
published under `SCHEDULER`, and charged to a vacant scheduler bucket in the
root ledger; thread creation moves one slot's charge to the thread, and thread
reclamation or cancellation returns it. `ThreadSet` stays a `u32` mask and the
machine cap stays 32 in this part; `KERNEL_STACK_SLOTS = 32` stays until
dynamic guarded stacks arrive. No new dependency is added.

- `kernel/cpu-state/src/{lib,claims}.rs` and
  `kernel/cpu-state/src/tests/{claims,switches}.rs` add `ThreadPlace(u64)`,
  fixed per-CPU `Claims` with exact generation matching, and updated host
  model tests including migration and reuse.
- `kernel/src/scheduler/{mod,switch,cpu,identity,idle,thread_set}.rs` add
  nonmoving 16-slot slabs with in-place heap initialization, cached
  `current_slot` pointers per CPU, per-slot `Published` caller identities,
  four intrusive queues, generational `wake_place`/`mark_place`/
  `is_place_marked`/`claimed_on_place`/`request_report`/`report_published`,
  and recount helpers.
- `kernel/src/objects/{mod,jobs,fault_port}.rs` add `scheduler_vacant` slab
  accounting (`install_boot_scheduler_slab`, `reserve_scheduler_slot`,
  `cancel_scheduler_slot`, `return_scheduler_slot_charge`), thread `place`,
  `stack_slot`, and `slot_charge`, generational fault-port calls, and full
  recount verification of installed slabs, allocated slots, vacant bytes, and
  live user slots.
- `kernel/src/process/{mod,usermode}.rs` wire scheduler slot reservation,
  `stack_top` handoff into `NewThread`, cancellation/reclamation, and smaller
  debug stack frames in `process::create` so `spawn` stays inside the 16 KiB
  kernel stack with debug info enabled.
- `kernel/src/tests/{smp,smp_ipc,jobs_root,hooks}.rs` and
  `tools/test-serial.sh` add `claim_generation_survives_migration`,
  `yielding_beside_polled_waiter`, and `scheduler_slab_growth_and_refusal`,
  and exclude retained scheduler slab backing from `resources()` and
  `resources_and_job()` comparisons while keeping exact `assert_recount`
  checks.
- `docs/invariants.md` (J1, J2, S7), `docs/adr/0062-several-cpus.md`,
  `docs/adr/0067-root-job-accounting.md`, and `docs/ARCHITECTURE.md` record
  the slabs, generation exhaustion bound, queues, and root accounting.

Verification (on base `d12efe68`, `AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`,
debug runs without `CARGO_PROFILE_DEV_DEBUG`):

- `cargo test -p cpu-state` passed (37 passed, 0 failed).
- `/bin/bash tools/ci.sh checks` passed (layout, rustfmt, shellcheck, 56
  performance harness host tests, cargo-metadata, cargo-deny, all Clippy
  targets and features including `lint-all-cases` and ARM64, all workspace
  host tests, release image boot archive SHA-256
  `bc4e01c98cdbb4166f1733bc70ddee9eec40823d867bda660f909386816a7fad`,
  vector-use check, program checks, and third-party notices).
- `/bin/bash tools/test-serial.sh smp smp-ipc smp-holds smp-stress threads threads-negative thread-program futex waitset timers stop tickets-stop delegate-end jobs-root limits msg msg-call exceptions linux-applets`
  passed all 19 cases (31 boots) with default debug info.
- `/bin/bash tools/test-serial.sh --release smp smp-ipc smp-holds smp-stress threads threads-negative thread-program futex waitset timers stop tickets-stop delegate-end jobs-root limits msg msg-call exceptions linux-applets`
  passed all 19 cases (31 boots).
- Deliberate fault checks (both reverted after verification): ignoring
  generation in `Claims::holder` and `Claims::release` failed host test
  `claim_generation_survives_migration_and_reuse` at
  `kernel/cpu-state/src/tests/claims.rs:135` and panicked QEMU `smp` at
  `kernel/src/tests/smp.rs:408` (status 35); returning a new slab's charge via
  `give_back` instead of `add_scheduler_vacant` panicked QEMU `jobs-root` at
  `kernel/job-accounting/src/lib.rs:349` (status 35).

Measurements on one QEMU TCG vCPU with `-icount shift=0,sleep=off` (release
build, 4,096 samples each, median guest instructions):

- `empty-call-1`: 188 to 181 (-3.72%).
- `message-round-trip-1` (32-byte echo): 20,199 to 20,019 (-0.89%).
- `switch-1` (private futex switch): 8,520 to 8,242 (-3.26%).
- `futex-wake-1`: 1,262 to 1,242 (-1.58%).

Known limitations: `ThreadSet` remains a `u32` mask, the machine cap remains
32 user threads, and `KERNEL_STACK_SLOTS = 32` remains fixed until dynamic
guarded stacks are introduced. Part 2 (`WaitList`, `word::wake`,
`filesystem/turn.rs`, `fault_port::request`, and raising the scheduler cap to
1,024 with 40- and 270-thread four-CPU tests) is not started.

Follow-up fixes tighten the tests and interfaces: `Claims::choose` is removed
so host tests exercise `Claims::claim_next`; `report_published` and
`is_place_marked` document and debug-assert `OBJECTS` ownership;
`yielding_beside_polled_waiter` runs a peer looping in ring-3 `YIELD` and
injects the console byte after handoff from the kernel thread so only the
user-mode yield can promote the reader before the next kernel turn;
`claim_generation_survives_migration` parks the replacement in an endless wait
and checks that the old place leaves it parked with its wake flag clear while
the current place resumes it; `scheduler_slab_growth_and_refusal` refuses
`stage_slab` directly, confirms the refusal count, and checks reserved and
committed totals. All three matching fault mutations failed as expected and
were reverted. `cargo test -p cpu-state`, `cargo fmt --all --check`,
`tools/check-layout.sh`, kernel Clippy with all test features, and
`smp smp-ipc jobs-root` in debug (default debug info) and `--release` passed.

## M44 object locks, step 3. Address-space controls

Complete. The stable control owns a space's root, range table, end mark,
and page and word waiters. The control has a fixed root-job charge.
A copy holds the space lock for its own check or physical-alias walk.
Table builds keep their existing count, promise and bounded groups. End
detaches the root and ranges for teardown. A retained entry pays for the
control until its last reference leaves. This change adds no dependency.

The changes are in the kernel's address-space, memory, process, waiter
and syscall paths, and in the mapping table's unmap preflight. Focused
fixtures check copies across a protection change and an unmap, two
processes using handles to the same space, word waits on aliases, and
end between table groups. They recount the backing before and after the
changes. The deliberate faults caught an access before lock acquisition
and a control refund while a change still retained the control.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `memory mem-objects mem-negative mem-program shm smp-unmap smp-holds
smp-ipc smp-lock delegate-spawn delegate-end delegate-negative tickets-negative
tickets-stop jobs-root limits stop futex thread-program linux-applets linux-stop
msg msg-call exceptions` in 64 boots with default debug info and in
64 boots with `--release`. `/bin/bash tools/ci.sh checks` passed.

A matched one-vCPU QEMU TCG release trace with counters off counted
20,833 to 20,979 guest instructions per 32-byte echo (+0.70%), 8,534 to
8,438 per private futex switch (−1.12%), 4,379 to 4,473 per one-page map
(+2.15%), and 4,408 to 3,554 per one-page unmap (−19.37%). Each activity
kept its prior number of `OBJECTS` holds. Local syscall rounds and the
move of call state under the pair lock are unstarted.

Follow-up checks tightened address-space test coverage: `jobs-root` checks
the heap delta of a space control, a refused space control on a drained heap,
and a refused root-registry growth on a drained heap; `mem-negative` ends a
real wide process, detaches its root, and closes its handle while a wide
change is paused between table groups, plus checks that a retained handle to
a detached space keeps only the control charged; `smp-unmap` races user
copies on CPU 1 with protect and unmap through a shared handle without a
prior mark and verifies the space lock on each read; `word::wake` asserts a
private key when private waiters are passed; `mapping-table` tests
`begin_unmap_with` directly; and `delegate-spawn` drops the child space lock
before locking the creator's space. All four targeted mutations failed their
tests and were reverted. `cargo test -p mapping-table` (36 passed), kernel
Clippy with default and all test features (`lint-all-cases` plus every
`test-*` feature), `cargo fmt --all --check`, `tools/check-layout.sh`, and
`AXIOM_NET_PORT=50491 CARGO_INCREMENTAL=0 /bin/bash tools/test-serial.sh`
passed `jobs-root mem-negative smp-unmap delegate-spawn futex` in 14 boots
with default debug info and in 14 boots with `--release`.

## M44 object locks, step 4. Native channel pair controls

Complete. Both ends share one charged pair control under `OBJECTS`.
It owns their queues, reader and writer counts, carry counts, and closed
marks. An end retires independently. Its surviving peer keeps the control
and both fixed rings charged. Detached queues drain outside the pair guard.
This change adds no dependency.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `msg msg-negative msg-call ipc smp smp-ipc smp-holds smp-lock stop
threads delegate-end delegate-spawn tickets-stop waitset limits jobs-root
linux-stop linux-applets exceptions delegate-negative services` with default
debug info, including the fixture reruns on `4c8d90b9`. Debug also passed
`thread-program`, for 53 boots across 22 cases. The 21 named cases passed
with `--release` in 52 boots. `/bin/bash tools/ci.sh checks` passed.
Both deliberate faults reached the expected ledger and lock checks.

The matched one-vCPU QEMU TCG trace with counters off measured 20,232 to
20,833 guest instructions (2.97%) per 32-byte echo on the first pass.
Both builds held `OBJECTS` 13 times per echo.

Follow-up fixes cut redundant pair acquisitions per round: `receive` checks
the front message or peer writers in one lock, `Call::peer_open` and call
and send peer checks use one lock, `conditions::changed` resolves waiter
places without locking the pair, and `WRITABLE` reads the peer side from
the endpoint's own pair control. `Pair::release` uses `Arc::into_inner`
and `Lock::into_inner` so one caller settles the charge atomically.
`ipc::finalize` asserts the retiring native queue is empty instead of
running an unreachable detach path. Redundant runtime pair-lock assertions
were removed and `is_held_here` narrowed back to hook builds. Host tests
in `object-arena` now cover `Arena::release_with`, and `jobs-root` adds
recounted coverage for both sides' payloads, unread retirement on the last
surviving end, bare-reference retirement, full queues, and sustained
post-close syscalls. All four targeted mutations failed their tests and
were reverted.

Against `7ab2e4ce`, the matched one-vCPU QEMU TCG trace with counters off
dropped from 20,833 to 20,542 guest instructions (-1.40%; +1.53% over
pre-step-4 base `4020fdb6`) per 32-byte echo, with 13 `OBJECTS` holds,
8,531 instructions for private futex switch, and 220 for empty syscall.
`cargo fmt --all --check`, `git diff --check`, `tools/check-layout.sh`,
`cargo test -p object-arena` (19 passed), kernel Clippy across default,
`lint-all-cases`, and all 99 individual test features, and
`AXIOM_NET_PORT=50481 CARGO_INCREMENTAL=0 /bin/bash tools/test-serial.sh`
(debug with default debug info and `--release`, 10 boots each) passed
`jobs-root msg msg-negative msg-call services waitset limits delegate-end
smp-ipc`. The move of stable space backing is unstarted.

## M44 object locks, step 2c. Process membership and call cleanup

Complete. The process control now owns member IDs, live slots eligible
for handle-change wakes, the console input claim, and call cleanup with
reply reservations. Every path still enters through `OBJECTS`, which
owns process state, the address space link and reply routing. The root
ledger charges the process control and the reply-slot array, and the
recount reads both allocations. This change adds no dependency.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `msg msg-negative msg-call ipc smp smp-ipc smp-holds smp-lock stop
threads delegate-end delegate-spawn tickets-stop waitset limits jobs-root
linux-stop linux-applets exceptions delegate-negative` with default debug
info. The same cases passed with `--release`. Each profile ran 51 boots.
`/bin/bash tools/ci.sh checks` passed. Deliberately omitting a handle wake
stranded the waiter. Deliberately keeping a reservation at process end
triggered the handle table's reclamation check.

Against the joined base `fee30d22`, the matched one-vCPU QEMU TCG trace
with counters off measured 20,260 to 20,384 guest instructions per 32-byte
echo (0.61%). Both builds held `OBJECTS` 13 times per echo. The step 3
move of stable address-space backing is unstarted.

After the join with the growing registry of address spaces, `jobs-root`,
`smp-ipc`, `limits` and `msg-call` passed in debug with debug info.

Follow-up tests cover an end between console `read` entry and its round
(`delegate-end`) and releasing the console input claim when `PROCESS_INSTALL`
moves the last readable handle (`stop`); both failed under their matching
mutations, and `AXIOM_NET_PORT=50481 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 /bin/bash tools/test-serial.sh delegate-end limits stop`
plus `--release` passed.

## M45 step 9b. Wide page tables, checked first, built and released in bounded steps

Complete. The fixed 515-table limit per address space is removed; grantable
frames above the 260-frame emergency reserve and root-job charge now bound
private page-table growth. Map and protect count exact missing page tables
before changing range records, computing missing subtrees in constant time and
pausing after at most 1,024 inspected parent slots so no hold of `MEMORY` or
`OBJECTS` exceeds 250,000 guest instructions. Needed table frames are promised
separately in `FrameAllocator` and subtracted from `available()` before
marking the range table, preventing heap growth inside `mark` from taking
promised table frames. Any refusal cancels the frame promise and charge
reservation immediately with zero effect. Small builds (at most 16 tables and
256 counted slots) install in the same hold. Larger builds install at most 32
tables and inspect at most 1,024 slots per hold while consuming only their own
promised budget (never building above the reserve) and committing each group's
charge inside the same object hold. If the target ends or a concurrent map
installs a shared parent between groups, remaining promised frames and charge
reservations are cancelled cleanly. Dead address spaces release private tables
from leaves to root in bounded postorder groups (at most 32 tables and 2,048
inspected slots per hold), returning each group's charge after its frames are
free. Native program limits, error order, and public interfaces are unchanged.
There are no new dependencies.

- `kernel/job-accounting/src/{lib,tests}.rs` adds `Reserved::commit_part` and
  unit coverage for partial commits alongside partial cancellations.
- `kernel/src/memory/frame.rs` adds `table_promised` tracking
  (`promise_tables`, `take_table_promised`, `cancel_table_promise`,
  `table_promised_frames`), excludes promised table frames from `available()`,
  and extends `test_overlapping_regions`.
- `kernel/src/arch/x86_64/paging.rs` removes `MAX_USER_TABLES` and replaces
  `needed_user_tables` / `install_user_tables` with bounded top-down
  `step_plan` (O(1) missing subtree math) and `install_tables_step` using a
  compact `next_virt` resume cursor.
- `kernel/src/memory/mod.rs` adds `TablePlan`, `PlanAdvance`, `PrepareTables`,
  `advance_table_plan`, `install_table_group`, `cancel_table_promise`,
  `MemoryStats::table_promised_frames`, and checks `table_promised_frames == 0`
  in `recount_frames`.
- `kernel/src/objects/{address_space,jobs}.rs` and
  `kernel/src/syscall/memory.rs` wire multi-hold preflight counting outside
  `OBJECTS`, `PendingTables` installation inside `Change::complete`, and
  `Reservation::commit_part`.
- `kernel/src/tests/{mem_negative,tickets_negative,mod}.rs` and
  `tools/test-serial.sh` add `wide_tables_exact_plan`,
  `wide_limit_refusal_no_table`, `wide_preflight_interleaved_end`, maps
  exceeding 515 tables with full postorder release, and frame-limit refusal
  checks.
- `docs/adr/0050-exceptions-and-foreign-execution.md`,
  `docs/adr/0063-delegated-process-control.md`,
  `docs/adr/0067-root-job-accounting.md`,
  `docs/adr/0069-kernel-heap-backing.md`, `docs/ARCHITECTURE.md`,
  `docs/DESIGN.md`, and `docs/invariants.md` (G2, G4, G5) record the updated
  preflight, build, and teardown rules.

Verification (with `AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`, debug runs
without `CARGO_PROFILE_DEV_DEBUG`):

- `/bin/bash tools/ci.sh checks` passed (layout, rustfmt, shellcheck, 56
  performance harness host tests, cargo-metadata, cargo-deny, all Clippy
  configurations including `lint-all-cases` and ARM64 targets, all host tests
  including 8 `job-accounting` tests, release image SHA-256
  `bc4e01c98cdbb4166f1733bc70ddee9eec40823d867bda660f909386816a7fad`,
  vector-use check, program checks, and third-party notices).
- `/bin/bash tools/test-serial.sh memory mem-objects mem-negative mem-program shm smp-unmap smp-holds delegate-spawn delegate-end jobs-root limits stop linux-applets msg msg-call exceptions tickets-negative`
  passed 16 of 17 debug cases (34 boots); `limits` hit a preexisting failure in
  the joined base (`kernel/src/tests/limits.rs:1219`, `left: (false, 27),
  right: (true, 27)`) where `ProcessControl` plus range/root backing pushes
  `UserContext::new()` to 27 crumbs against the exclusive `20 + extra` (27)
  upper bound while all 27 refusal steps leaked zero resources.
- `/bin/bash tools/test-serial.sh --release memory mem-objects mem-negative mem-program shm smp-unmap smp-holds delegate-spawn delegate-end jobs-root limits stop linux-applets msg msg-call exceptions tickets-negative`
  passed the same 16 of 17 release cases (34 boots); `limits` hit the same
  preexisting bound (`left: (false, 26), right: (true, 26)` against exclusive
  `20 + extra` = 26).
- Deliberate fault checks (both reverted after verification): subtracting 1
  from `needed` panicked `mem-negative` at `kernel/src/arch/x86_64/paging.rs:991`
  (`page-table installation exceeded its promised budget (G4)`); withholding 1
  cancelled promised frame on target end between building groups panicked
  `mem-negative` at `kernel/src/memory/mod.rs:1003` (`promised table frames
  differ from live changes`, left 1, right 0).
- After the `limits` bound was corrected in the base, `limits mem-negative
  thread-program delegate-negative jobs-root tickets-negative memory
  linux-applets` passed in debug with debug info.

Measurements on one QEMU TCG vCPU with `-icount shift=0,sleep=off` (release
build, 32 samples after warmup):

- Map and unmap of one page in a space with 8 ranges: before 2,574 map + 3,686
  unmap = 6,260 median guest instructions; after 2,154 map + 3,691 unmap =
  5,845 median guest instructions (-415 instructions, -6.63%).
- Longest single holds (guest instructions, all below 250,000): counting empty
  46-bit `USER_LIMITS` 160; counting sparse 128-L4 `USER_LIMITS` 27,260;
  counting 1,100 missing tables 202; multi-hold counting 1,024 present slots
  39,003; fast-path 16-table build 11,118; building 32 tables 21,888;
  installing past 1,024 present slots 77,877; postorder release of 1,122 dense
  tables 163,566; postorder release of 385 sparse 46-bit tables 77,910.

Known limitations:

- Temporary caps of 128 live roots, 1,024 ranges per address space, and 32
  unsettled processes remain until later job-quota work replaces them.
- Full CI suite (`tools/ci.sh all`), `ext4`, `miri`, Ubuntu 24.04 container
  check, and interactive smoke tests were left for CI and milestone integration.

Per-job memory quotas and removal of remaining temporary caps remain unstarted.

## M45 step 9a. Growing root registry and range records

Complete. The root registry now starts with 32 heap-allocated slots and grows
by doubling up to a temporary cap of 128 slots. Larger storage is reserved in
the root ledger, allocated outside `MEMORY`, copied to preserve each live
root's slot index and active CPU claims, and published in one step under
`MEMORY`. Replaced tables return to the heap before their charge is refunded.
A racing or failed growth frees any unused table and cancels its reservation.
System calls, switches, page faults, and mapping operations resolve a root
directly through its packed `RegisteredRoot` slot index without scanning the
registry. Address-space range records now grow in doubling steps up to a
temporary cap of 1,024 ranges per space, reserving the replacement buffer
before reallocation and refunding the replaced buffer afterward. Whole-range
and whole-window unmaps need no heap memory even at a full table. There are no
new dependencies and no ABI changes.

- `kernel/src/memory/mod.rs` replaces the fixed 32-slot array in `MEMORY` with
  `SpaceRegistry`, `RegisteredRoot`, `SpaceAddress`, `SpaceRange`, and
  `create_address_space_with`.
- `kernel/src/objects/{address_space,mod,jobs,page_fault}.rs`,
  `kernel/src/scheduler/{identity,switch}.rs`,
  `kernel/src/process/{mod,start}.rs`, and `kernel/src/syscall/user_memory.rs`
  carry `RegisteredRoot` on all runtime paths and track exact root-registry
  and range-record backing charges in the root ledger.
- `kernel/mapping-table/src/{lib,tests}.rs` raises `MAX_RANGES` to 1,024,
  exposes `Growth::allocation_bytes` and `Growth::replaced_bytes`, clamps
  growth to `MAX_RANGES`, and checks cut ends in constant time.
- `kernel/src/tests/{jobs_root,smp_unmap,mem_negative,mem_program}.rs` and
  `tools/test-serial.sh` test crossing both old limits with exact recount,
  whole-window unmap at full table with exhausted heap, failed root and range
  growth rollback, and concurrent reads from another CPU across root-registry
  growth.
- `docs/adr/0063-delegated-process-control.md`,
  `docs/adr/0067-root-job-accounting.md`, and `docs/invariants.md` (P7, J1,
  J2, J4, G3) record the new caps, direct lookup, and accounting rules.

Verification (with `AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0`, debug runs
without `CARGO_PROFILE_DEV_DEBUG`):

- `/bin/bash tools/ci.sh checks` passed (layout, rustfmt, shellcheck, 56
  performance harness host tests, cargo-metadata, cargo-deny, all Clippy
  configurations including `lint-all-cases`, all host tests including 34
  `mapping-table` tests, release image, vector-use check, program checks, and
  third-party notices).
- `/bin/bash tools/test-serial.sh mem-objects mem-negative mem-program shm smp-unmap smp-holds delegate-spawn delegate-end jobs-root limits stop linux-applets msg msg-call exceptions`
  passed all 15 debug cases across 32 boots (after updating `OBJECTS_LEFT` in
  `mem-program` to 128 to fit `Fillers::leaving` and `memtest`'s preallocated
  vector).
- `/bin/bash tools/test-serial.sh --release mem-objects mem-negative mem-program shm smp-unmap smp-holds delegate-spawn delegate-end jobs-root limits stop linux-applets msg msg-call exceptions`
  passed 14 cases on the first pass; `msg-call` hit a preexisting four-CPU
  hook race (`thread lost its committed call` at `kernel/src/ipc/calls.rs:192`)
  and passed on rerun (`RESULT case=msg-call result=pass boots=1 status=33`).
- Deliberate fault checks: dropping the root-registry growth charge panicked
  `jobs-root` at `kernel/src/objects/jobs.rs:379` (`the root registry charge
  differs from its backing`); dropping slot 0 during `SpaceRegistry::publish`
  panicked `jobs-root` at `kernel/src/memory/mod.rs:964` (`root registry free
  bitmap differs from its slots`).

Measurements on one QEMU TCG vCPU with `-icount shift=0,sleep=off` (release
build, 201 samples after 16 warmup rounds):

- Map and unmap of one page in a space with 8 ranges: before 2,583 map + 3,725
  unmap = 6,308 median guest instructions; after 2,590 map + 3,708 unmap =
  6,298 median guest instructions (-10 instructions, -0.16%).
- Longest `OBJECTS` hold across N ranges (256 vs 1,024 guest instructions):
  `find_free` 3,381 vs 13,365; front `reserve` shift 3,339 vs 10,405; front
  `unmap` splice 4,230 vs 11,296; `mapped_bytes` 2,608 vs 10,288;
  `take_object` last entry 2,269 vs 8,451; `begin_unmap` all ranges 9,005 vs
  30,817; `begin_protect` all mappings 30,618 vs 113,377 (all below 250,000).

Known limitations:

- Temporary caps of 128 live roots, 1,024 ranges per address space, 32
  unsettled processes, and 515 private page tables per address space remain
  until later job-quota and page-table preparation work removes them.
- Installed root-registry backing stays allocated up to the 128-slot cap
  (5,120 bytes) and stays charged to the root job.
- Full CI suite (`tools/ci.sh all`), `ext4`, `miri`, Ubuntu 24.04 container
  check, and interactive smoke tests were left for CI and milestone integration.

Page-table preflight and bounded release remain unstarted.

A later fix gives a change at a full range table the two records that it holds
before it ends. Without it the table grew without its charge. A host test
covers this. After the join with the locks and the other accounting work,
`jobs-root`, `mem-program` and `delegate-spawn` passed in debug with debug info.

`thread-program`, `limits` and `delegate-negative` assumed the old limits.
The first now asks for 1,100 ranges, the second counts the record of a
process's control, and the third leaves the kept root registry out of its
heap comparison.

## M44 object locks, step 2b. Process tables and admission

Complete. The process lock guards the stable handle table and admission
mark under `OBJECTS`. The root charge includes the shared control and its
reference counts. Close, end and fault unbind release the caller's
guard before a possible re-entry. This change adds no dependency.

With `AXIOM_NET_PORT=50331 CARGO_INCREMENTAL=0`, `/bin/bash tools/test-serial.sh`
passed `msg msg-negative msg-call ipc smp smp-ipc smp-holds smp-lock stop
threads delegate-end delegate-spawn tickets-stop waitset limits jobs-root
linux-stop linux-applets exceptions delegate-negative` with default debug
info. The same cases passed with `--release`. Each profile ran 48 boots.
`/bin/bash tools/ci.sh checks` passed. Two deliberate faults failed at
the expected lock-order and admission checks.

In a matched one-vCPU QEMU TCG trace, the 32-byte echo rose from 19,979
to 20,054 guest instructions (0.38%). Each build held `OBJECTS` 13 times.
The move of live membership and call cleanup is unstarted.

After the join with the accounting of messages, devices and wait sets, the
reaper frees a table slab under one process guard, and a new check compares
the charge of a process control with the heap. `jobs-root`, `delegate-end`
and `stop` passed in debug with debug info.

## M45 step 7. Wait-set and device pin accounting

Complete. Wait sets now charge their full prepaid entry and timer array
capacity alongside their boxed record at creation, and refund both only
after deallocation returns the backing to the heap. Device pins charge
their pinned bytes to the root ledger's pinned counter when retained,
keep that charge through detached resets and stuck devices, and refund
it when `release_pin` removes the pin after a confirmed reset and fence.
Admission limits, fixed caps, error order, and public interfaces are
unchanged. No new dependencies were added.

- `kernel/wait-set/` exposes the sizes of its two arrays. `kernel/src/objects/wait_set.rs`
  stages and commits the record and each array, as the heap rounds it,
  before handle installation, keeps the charge across every step of a
  closed set, and validates the closed queue during recounts.
- `kernel/job-accounting/` adds `Usage::pinned`. `kernel/src/objects/device.rs`,
  `kernel/src/devices/pins.rs`, and `kernel/src/devices/registry.rs` store
  a pinned-byte charge token on each `Pin` record inside the boot-allocated
  PCI registry entry, refund it in the object hold that removes the pin
  after a confirmed reset and fence, and walk pins and detached stopping
  or withdrawal work during recounts.
- `kernel/src/objects/jobs.rs` adds pinned reservations and extends the
  debug recount to live and closed wait sets, device pins, and detached
  device work. `kernel/src/tests/jobs_root.rs`, `kernel/src/tests/devices/stop.rs`,
  `kernel/src/tests/devices/reset.rs`, `kernel/src/tests/waitset/mod.rs`,
  and `tools/test-serial.sh` cover prepaid wait sets, duplicate and
  overlapping pins, stuck pins retaining memory objects, and recount
  checks across wait-set and device cases.
- `docs/adr/0067-root-job-accounting.md` and `docs/invariants.md` (J1 to
  J4, W2, D14) record the updated accounting rules.

With `AXIOM_NET_PORT=50471 CARGO_INCREMENTAL=0` and default debug info:

- `cargo test -p job-accounting -p wait-set` passed 8 and 23 host tests.
- `/bin/bash tools/ci.sh checks` passed.
- `/bin/bash tools/test-serial.sh --shard 1/3`, `--shard 2/3`, and
  `--shard 3/3` passed all 105 debug cases across 169 boots with default
  CPU and timeout settings. The screen-only framebuffer boot printed the
  missing serial-log warning and passed its screen checks.
- `/bin/bash tools/test-serial.sh --release waitset udev-blk udev-reset udev-set udev-stop udev-negative jobs-root limits smp-holds stop`
  passed 10 cases across 12 boots.
- After the charge of small timer arrays was corrected, `jobs-root` and
  `waitset` passed again in debug.
- Deliberate mutations for a lost pin charge (`udev-stop`), a doubled
  wait-set charge (`jobs-root`), and an early wait-set refund before
  heap drop (`jobs-root`) all failed their guest checks.

On one QEMU 11.1.2 TCG vCPU with `-icount shift=0,sleep=off` in release:

- Wait set with 16 entries (create and close, 64 samples): syscall
  median changed from 12,931 (create 5,906, close 7,025) to 12,938
  (create 5,904, close 7,034) virtual ticks; direct kernel median
  changed from 3,505 (create 1,386, close 2,119) to 3,512 (create 1,384,
  close 2,128) virtual ticks.
- Device pin and unpin of 16 pages (16 samples): `device_pin` median
  changed from 7,366 to 7,417 virtual ticks and `release_pin` median
  changed from 309 to 334 virtual ticks (sum 7,675 to 7,751 virtual
  ticks).

Known limitations: all charges still target the single root job with no
quota enforcement; fixed wait-set entry caps (2,048 per process, 8,192
total) and device pin caps (32 pins, 4,096 pages per device) remain
active until enforcement and cap removal. Next steps in the job quota
sequence remain unstarted on this branch.

## M44 object locks, step 2a. Lock instances and call revocation

Complete. The debug checker identifies each held lock by its instance
and counts owners by class. Under `OBJECTS`, it permits same-class
owners, rejects recursion and rank inversions, and supports release out
of order. No production lock uses the new classes yet.

Native calls carry a revocation bit set when their exact handle is
removed under `OBJECTS`. Reply admission uses that bit. The test uses
both reply orders and reuses a moved reader's handle slot before reply.
The change adds no dependency.

With port 50331, the command
`/bin/bash tools/test-serial.sh msg msg-negative msg-call ipc smp smp-ipc smp-holds smp-lock stop delegate-end tickets-stop waitset limits jobs-root linux-stop`
passed all 15 cases and 34 boots with debug info enabled. The same
cases passed with `--release`.
`/bin/bash tools/test-serial.sh delegate-spawn linux-applets exceptions`
passed 12 additional debug boots. `/bin/bash tools/ci.sh checks` exited 0.
The matched one-vCPU echo dropped from 20,822 to 20,723 guest
instructions, with 17 `OBJECTS` acquisitions in each build. Both
deliberate faults failed their intended checks.

A follow-up adds refused orders between the new classes, two locks of
each class, an owner lock that outlives `OBJECTS`, and two threads with a
call on one moved handle. The full debug and
release suites of CI run them.

- `kernel/src/synchronization/` has the checker and the lock classes.
- `kernel/src/ipc/calls.rs`, `kernel/src/objects/` and `kernel/src/syscall/`
  set and read the mark of a revoked call.
- `kernel/src/tests/{smp_lock,msg_call}.rs` and `tools/test-serial.sh` have
  the tests. `docs/invariants.md` has the rules (A6, X).

The process table step is unstarted.

## M45 step 6. Native IPC accounting

Complete. The destination channel pays for a queued native payload.
The caller's endpoint pays for its call ID table. The calling thread
pays for the reply buffer and call record. The root job supplies all
three charges today. One atomic update admits the call's IPC backing before
publication. Each allocation returns its charge after it is freed.
The existing 1 MiB payload limit remains in force.

- `kernel/src/ipc/` and `kernel/src/syscall/{messages,message_call}.rs`
  keep the charge with the queue payload, call table, or reply.
  `kernel/src/objects/` accounts for native IPC and recounts its actual
  backing at controlled checkpoints, including before detached payloads
  are freed.
- `kernel/Cargo.toml`, `kernel/src/tests/` and `tools/test-serial.sh`
  exercise call refusal, receive refusal, late replies and prepaid
  messages. ADR 0072 and the architecture, design and invariant docs
  record the accounting arrangement. There are no new dependencies.

On QEMU 11.1.2 with one TCG vCPU, `-icount shift=0,sleep=off` and
4,096 timed 32-byte calls, the median rose from 20,336 to 20,402 virtual
ticks, an increase of 0.32%. A prepaid inline prototype measured 20,156
ticks and a 4 KiB queue credit prototype measured 20,418 ticks. The atomic
implementation keeps the existing heap allocation and cap checks.

With `AXIOM_NET_PORT=50461 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`:

- `/bin/bash tools/ci.sh checks` passed.
- `/bin/bash tools/test-serial.sh` passed 105 cases across 169
  boots with default QEMU settings.
- `/bin/bash tools/test-serial.sh --release msg msg-negative msg-call jobs-root smp-ipc smp-holds limits stop delegate-end waitset`
  passed 10 cases across 11 boots.
- The early-refund, double-charge and missed-refund mutations each
  failed the independent IPC recount.

With `CARGO_PROFILE_DEV_DEBUG` unset,
`/bin/bash tools/test-serial.sh msg msg-negative msg-call jobs-root smp-ipc smp-holds limits stop delegate-end waitset delegate-spawn linux-applets exceptions`
passed 13 cases across 23 boots. `git diff --check` passed.

A finished call now frees its reply buffer before it releases other objects.
With that change `jobs-root`, `msg-call` and `msg` passed again in debug with
debug info.

The recount uses controlled checkpoints for detached work. Job hierarchy
and quota enforcement remain unstarted in native IPC. Device and wait-set
accounting is unstarted in this worktree.

## Fix: a slow disk flush no longer ends the volume

Complete. The kernel's disk driver gave each request 1 second. After a
timeout it resets the device and refuses all requests, so one slow flush on
the host made the volume fail until the next boot. A release run of
`fat-write` on GitHub failed this way with `Io` in a `rmdir`, which the log
fits but does not prove. The limit is now 10 seconds, and a timeout writes a
line to the log.

- `kernel/src/devices/block.rs` has the limit and the log line,
  `kernel/src/tests/block.rs` the name of the check.
- The device tests keep 1 second. They wait for a disk that cannot answer up to
  three times in one boot.
- A dead disk now takes 10 seconds to be reported. On one CPU no other thread
  runs in that time, as before.
- Checks: the cases `block` and `fat-write` run in the full debug and release
  QEMU suites of CI. They were not run on the development machine.

## M44 object locks, step 1. Caller identity

Complete. The scheduler publishes one caller record before a user slot
can run. Its CPU claim prevents the reaper from clearing or reusing the
slot until the thread has switched out. Syscall ABI admission, sender
labels, and caller address-space identity use that record. Handle and
object effects still use the existing objects lock. The change adds no
dependency.

With `AXIOM_NET_PORT=50331`, `/bin/bash tools/test-serial.sh` passed all
105 debug cases and 169 boots. The release command
`/bin/bash tools/test-serial.sh --release abi-version smp smp-ipc msg msg-call stop threads futex delegate-end exceptions linux-probe`
passed all 11 cases and 22 boots. `/bin/bash tools/ci.sh checks` exited 0.
The screen-only framebuffer boot reported its known missing serial log
and passed. The four-CPU scheduler case checked ABI isolation, slot reuse,
and process end during entry.

Both deliberate publication faults failed their intended assertions.
The first full debug run reused the deliberate stale-slot image for
`smp`. The full pass above used an isolated scratch target and freshly
rebuilt debug kernels.

In a matched one-vCPU QEMU TCG trace, echo instructions fell from 21,210
to 20,822 and `OBJECTS` holds from 21 to 17. Private futex switch
instructions fell from 9,334 to 9,081 and holds from 14 to 10. The empty
call fell from 222 to 214 instructions with zero holds in both builds.

The process-lock step is unstarted.

## M45 step 5b. Detached channel queues and idle reaper readiness

Complete for the detached queue representation and idle reaper readiness.
Queue backing retains its root charge after the arena releases the slot.
The record carries any process teardown dependency.
The release driver closes one carried reference per objects hold in
depth-first order. Native payload buffers are returned before their
carried references close. The change adds no dependency.

- `kernel/src/ipc/`, `kernel/message-queue/` and
  `kernel/src/syscall/messages.rs` own the recorded queues and transfer
  effects. `kernel/src/objects/` drives release and counts its backing.
- `kernel/src/objects/` and `kernel/src/scheduler/` publish the ready
  lists and stopped-slot bitmap. ADR 0070 records the lock and wake rules.
- `kernel/src/tests/` and `tools/test-serial.sh` check reverse release,
  a maximum chain of 63 pending references, the ledger during release,
  and an additional remote stop already queued when reaping starts.

With `AXIOM_NET_PORT=50441 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`:

- `/bin/bash tools/ci.sh checks` passed.
- `/bin/bash tools/test-serial.sh` passed 105 cases across
  169 boots with default CPU and timeout settings. The
  screen-only framebuffer boot printed the missing serial-log warning
  and passed its screen checks.
- `/bin/bash tools/test-serial.sh --release limits jobs-root last-close delegate-end stop msg msg-call tickets-stop waitset udev-stop smp-holds smp-files smp-lock` passed 13 cases across 28 boots.
- The lost-reference, duplicate-charge and late-clear mutations failed
  their guest checks. `git diff --check` passed.

On one QEMU 11.1.2 TCG vCPU with `-icount shift=0,sleep=off` and one
release codegen unit, the 32-byte round-trip median changed from 21,177
to 20,551 virtual ticks. The longest sampled carried-reference hold in
the full-queue fixture changed from 1,456 to 1,515 ticks. The
`release_all` frame changed from 856 to 712 bytes, including saved registers.

The driver still drains detached chains synchronously. Handoff from a
marked thread, independent progress while a release waits for disk,
and a recount of every published in-flight record are unstarted.

After heap growth integration, queue detachment uses no scheduler lookup.
A detached record carries the teardown dependency and rejects a drop
while work remains. Each reaper queue checks its own hint before taking
its lock. The native queue test covers wraparound and an empty-handle
payload. The idle test checks for lock attempts and the hint on a second
closed set.

- `/bin/bash tools/test-serial.sh limits jobs-root smp-holds smp-ipc last-close msg msg-call tickets-stop waitset delegate-end stop` passed 11 debug cases across 12 boots.
- The same cases with `--release` passed 11 cases across 12 boots.
- `/bin/bash tools/ci.sh checks` passed again.
- The matched 32-byte probe on the joined base and this follow-up measured
  20,275 and 20,336 median virtual ticks.

## M45 step 8. Kernel heap growth and reserve

Complete. The x86-64 heap starts
at 4 MiB and grows in 256 KiB extents on allocation shortage. The cap is
one eighth of usable RAM, with a 4 MiB floor and a 32 MiB ceiling. Boot
prepares the parent tables. Each extent is staged before publication and
is charged once as root-owned physical backing. The recount checks the
charge against the mapped leaves. There are no new dependencies.

- `kernel/src/memory/` and `kernel/src/arch/x86_64/paging.rs` own the backing,
  staging, frame reserve, and page-table changes. An ordinary frame
  allocation cannot take the last 260 unpromised frames. Heap growth and
  object promises leave 1,024. The frame-return bitmap, guarded stacks,
  and device state are prepaid. The aggregate 128K object-frame cap is gone.
- `kernel/src/{ipc,objects}/`, `kernel/src/process/loader.rs` and
  `kernel/mapping-table/` provision at allocation sites before publication.
  The allocator retains its first-fit behavior and takes only the heap lock.
  IPC allocates single records directly as boxes and reserves exact byte buffers.
- `kernel/src/tests/` and `tools/test-serial.sh` exercise rollback, the reserve,
  concurrent growth, growth during a pending unmap confirmation, refusal
  at the cap, and process exit at exhaustion. ADR 0069 records the trade-off
  behind retaining up to 32 MiB of mapped backing. Freed blocks remain
  reusable within that backing.

The matched QEMU 11.1.2 release runs used one TCG vCPU and
`-icount shift=0,sleep=off`. Over 4,096 native 32-byte round trips, the
median fell from 24,478 to 24,278 virtual ticks. One extent grew in 12,071
ticks, including a 12,001-tick memory hold and a 199-tick heap hold. The
longest hold in the native performance phase was 72,216 ticks for memory
in both runs. The longest heap hold fell from 308 to 213 ticks.

Verification used `AXIOM_NET_PORT=50451 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`.

- `/bin/bash tools/test-serial.sh limits` passed 49 checks and the heap
  fixtures on four CPUs. `/bin/bash tools/test-serial.sh` passed all 105
  debug cases and 169 boots with default CPU and timeout settings.
- `/bin/bash tools/test-serial.sh --release limits jobs-root handles msg msg-call mem-objects mem-negative smp-unmap smp-holds last-close stop delegate-end fat-write linux-applets`
  passed 14 cases and 23 boots. `mem-negative` also passed all 203 checks
  in a 768 MiB release guest, where a memory object exceeded the old frame cap.
- `/bin/bash tools/ci.sh checks` passed. `cargo test -p mapping-table` passed
  all 30 host tests.
- Isolated release guests rejected a lost extent charge, a growth that
  took frames from the reserve, and a failed growth that left a leaf
  mapped. Whole-extent reclamation and its early-return check are deferred.

### Review follow-up

Heap provisioning now bounds retries by the request size and CPU count,
checks the cap before committing pages, and reuses capacity published by
a peer. RAMFS calls the kernel's allocation policy when it needs more
buffer space for a write, create, mkdir, or rename. Range-table growth
uses the existing memory hold and preserves the pending page-table frame
budget. Boot prepares one leaf table at a time and the recount checks
the unused tail of the last table.

The pressure cases check a four-CPU shortage that installs one extent,
cross-CPU access, range-table growth, and RAMFS mutations. They also
exercise teardown of a process with a mapped object, handles spanning
multiple slabs, and a live channel after ordinary frame allocation has
stopped with 260 frames remaining. DMA still acquires a frame.

Until job quotas are enforced, one process can hold nearly 16 MiB of live
frame lists on an 8 GiB machine. It can fragment the shared heap and leave
other processes short of contiguous space. The kernel retains mapped
extents up to the heap cap.

With the same environment, the follow-up passed these checks.

- `/bin/bash tools/test-serial.sh limits memory mem-negative mem-objects smp-unmap jobs-root fat-write linux-applets`
  passed 8 debug cases in 17 boots.
- `/bin/bash tools/test-serial.sh --release limits memory mem-negative mem-objects smp-unmap jobs-root`
  passed 6 release cases in 14 boots.
- `/bin/bash tools/ci.sh checks` passed. `cargo test -p mapping-table -p vfs`
  passed 31 mapping-table and 29 VFS tests.

In an instrumented release `limits` guest on QEMU 11.1.2, the longest
`OBJECTS` hold during a growing map was 15,657 guest TSC ticks with one
instruction-counted vCPU. The longest hold across the measured fixture
was 550,464 ticks. On four vCPUs with multi-threaded TCG, the observed
maxima were 43,000 and 1,674,000 guest TSC ticks, respectively.
The full QEMU suite was left to hosted CI for the follow-up.

## M45 step 5a. Growing object arena

Complete. The arena uses fixed-size boxes for 256-slot slabs. Boot
installs 1,024 slots and the arena admits up to 2,048. Two bitmap levels
find the lowest free slot. A live record stays in place, and an exhausted
generation retires its slot. The kernel prepays slab backing. Each
reserved or occupied slot counts against its owner once.

- `kernel/object-arena/src/lib.rs` owns the slab directory, free bitmaps,
  generational identities and reservation lifecycle.
- `kernel/src/objects/` owns the slot charge, live counts and table-local
  withdrawal index. The index collects records, sorts them in place
  and joins equal identities when a table grows beyond its first slab.
- Wait-set and thread creation allocate their records before growing the
  destination handle table. Spawn checks result handle room before staging
  its published records. `address_space_self` requires only handle room.
- `kernel/src/tests/` and `tools/test-serial.sh` exercise failed, full and
  concurrent growth, later-slab reuse and rights withdrawal before the
  reaper closes individual handles. ADR 0067 records the arena and
  accounting design. The change adds no dependency.

Verification

- `cargo test -p object-arena` passed all 18 tests. In the initial
  implementation, independent mutations that moved a slab or accepted a
  stale generation failed the host tests. Two release guests rejected a
  missing slab charge and an output write before a refused channel create.
- With `AXIOM_NET_PORT=50441`, `AXIOM_CPUS=4 /bin/bash tools/test-serial.sh --repeat 20 limits`
  passed all 20 debug boots, with 49 checks per boot.
- With port 50441 and default CPU and timeout settings, `/bin/bash tools/test-serial.sh`
  passed all 105 debug cases and 169 boots, including later-slot reuse
  in `tickets-negative`. The screen-only framebuffer boot printed
  the runner's missing serial-log warning and passed its screen checks.
- With the same port and defaults,
  `/bin/bash tools/test-serial.sh --release limits jobs-root handles msg msg-call delegate-spawn delegate-end tickets waitset udev-negative smp-holds last-close stop mem-objects`
  passed 14 cases and 15 boots.
- `/bin/bash tools/ci.sh checks` passed on macOS with the pinned toolchain.

A matched single-codegen-unit release run on one TCG vCPU used
`-icount shift=0,sleep=off`. The 32-byte round-trip median was 20,426
virtual ticks on the flat arena, 21,669 on the first slab implementation,
and 21,209 on the fixed-box implementation. The remaining gap is 3.83%.
Direct lookup measured 20, 28 and 27 ticks. Growth fell from 5,101 to
1,398 ticks. Last release measured 184 ticks on the flat arena and 279
on both slab builds. It updates the two bitmap levels, returns the
slot's charge to the vacant bucket and updates the live count.

The heap can refuse growth before the cap. The last-close dependency
walk follows a chain of processes. Bounded detached release work
is unstarted.

## M44 step 7a. KVM performance gate

Complete. The performance guest probes share the case acknowledgement and
clock routines. The host runner uses four-second raw-clock brackets, exact
budget arithmetic, L3-aware CPU selection and active-vCPU interference checks.
It records power, placement and checksums for replay. The KVM workflow rejects
conflicting smoke inputs. The guide and gate decision record the setup and rules.

`python3 -B -m unittest discover -s tests/integration/performance` passed 56.
`cargo clippy --release -p kernel -p user-performance --features kernel/test-performance -- -D warnings`
and `/bin/bash tools/ci.sh checks` passed. With port 50371, Bash 3.2 smoke and
replay passed on QEMU 11.1.2 TCG. Gate refusal on macOS returned 3. Both earlier
hosted KVM smoke folders replayed. The revised smoke passed under KVM on a
GitHub machine (nested Xeon 6975P-C) with clock brackets 0.02% to 0.06% wide.
That run has no verdict. In it four pairs made 0.68 times the calls of one
pair, so the contention budget is expected to fail until the kernel's objects
lock changes. The laptop gate has not run. The change adds no dependency.

## M44 step 6. Mixed load and CI

Complete. Separate client and server processes share a CPU within each pair.
Each block checks 64 RPCs and four duplicate, close, map and unmap cycles.
A shared client page coordinates start, overlap and completion. CPU 0 times
through the slowest pair. Both guests verify resource release after the case.

- `tests/kernel/performance/`, `tests/compatibility/linux/probes/performance*.rs`
  and `kernel/src/{syscall/mod.rs,tests/performance.rs}` run the mixed load.
- `tests/integration/performance/` checks suite version 8 counts and cases and
  tests the stop budgets. `docs/{ARCHITECTURE.md,DESIGN.md,adr/0065-performance-gate.md}`
  describe the comparison. No Rust or Python dependency was added.
- `.github/workflows/ci.yml` runs the independent Performance smoke
  (emulation) job with a 15-minute limit. Failures upload serial logs and
  the manifest. The job installs `libarchive-tools` for `bsdtar`.

With port 50351, `/bin/bash tools/bench-performance.sh --smoke` passed
all four boots in 115.616 s on Ubuntu's QEMU 8.2.2 TCG and OVMF. Smoke
disables RDPID to avoid a decoder fault in that emulator and verifies CPU
tags with RDTSCP. Both guests verified overlap in all 256 four-pair
blocks and counted 17,408 RPCs and 1,088 memory cycles per client.
`/bin/bash tools/bench-performance.sh --replay target/performance/20270101T061906Z-30809edf`
reproduced the four summaries.

Axiom checks process exits on a changed tick. Linux checks for a dead
child after a prolonged wait. An injected exit on CPU 3 failed Axiom
0.940 s and Linux 0.668 s after the four-pair case marker. The rebuilt
kernel, initramfs and Linux probe hashes matched the clean builds.
`python3 -B -m unittest discover -s tests/integration/performance` passed 40.
The same command with `-s tests/compatibility/linux` passed 21.
`cargo clippy --release -p kernel --features test-performance -- -D warnings`
and `/bin/bash tools/ci.sh checks` passed, including ShellCheck and workspace tests.

Hosted timing for the independent job is pending. KVM qualification is unstarted.

## One codegen unit for release builds

Complete. `[profile.release]` in `Cargo.toml` now compiles each crate as one
codegen unit, so that the compiler can inline over module borders.

Instructions of one operation, measured on `1d3ff43` in emulation with one CPU
and an instruction clock (median of 3 boots, 12,288 samples). They are not times.

| Operation | 16 units | 1 unit |
| --- | ---: | ---: |
| Empty call | 207 | 191 |
| Message round trip, 32 bytes | 22,991 | 20,256 |
| Futex wake | 1,332 | 1,269 |
| Thread switch and back | 10,479 | 9,187 |
| Map 1 page / 512 pages | 5,466 / 61,165 | 4,592 / 54,670 |
| Unmap 1 page / 512 pages | 4,820 / 57,447 | 4,337 / 51,343 |
| Forwarded Linux write, 12 bytes | 21,403 | 19,082 |

- One new release build of the kernel takes 13.1 s instead of 5.2 s with four
  CPUs on the development host. Each release part on GitHub builds about 35
  kernels, so there are now five release parts instead of three
  (`.github/workflows/ci.yml`). The required check keeps its name.
- `tools/test-serial.sh --shard` balances any number of parts by time, and a
  part without a case passes. The three debug parts have the same cases as before.
- Link-time optimization gave less: 0 to 2% for `thin`, 0 to 10% for `fat`, and
  `fat` made the empty call slower.
- Two builds gave the same kernel and boot archive, bit for bit.

Verification with one unit on `1d3ff43`: `tools/ci.sh checks` and the release cases
`boot sched msg msg-call threads smp smp-lock smp-ipc double-fault`. GitHub runs the
whole release suite. The effect on real hardware is not measured.

## M44 step 5. Page fault and forwarded getuid

Complete. The one-vCPU probes check one recoverable write fault at the
same address per round and verify the resumed store. Axiom maps a
retained page through its native fault port. Linux allocates and clears
an anonymous page in the fault handler and discards it outside the
sample. Both run raw `getuid` from the same ELF. Axiom verifies each
validated answer from the existing Linux service and checks memory,
handles, objects and live tickets after settlement.

- `tests/kernel/performance/src/{fault.rs,main.rs,probe.rs,probe/fault.rs,words.rs}`
  run the native pager and share the faulting store and sample recorder.
- `tests/compatibility/linux/probes/{performance.rs,performance_fault.rs,performance_words.rs}`
  verify Linux faults and run the same UID code on both guests.
- `kernel/fault-port/src/records.rs` and
  `kernel/src/{arch/x86_64/user.rs,objects/fault_port.rs,process/mod.rs,syscall/fault.rs,tests/linux_probe.rs,tests/mod.rs,tests/performance.rs}`
  verify service answers and settlement and admit the launcher in the test.
- `tests/kernel/linux-launcher/src/main.rs`,
  `tests/kernel/linux-server/src/{frames.rs,lib.rs,main.rs}` and
  `tools/build-image.sh` use the existing launcher, worker and image tooling.
- `tests/integration/performance/{protocol.py,run.py,runner.py,test_performance.py}`
  attach the matched read-only disk and validate the suite version 7
  series and counters. `docs/{ARCHITECTURE.md,DESIGN.md,adr/0065-performance-gate.md}`
  describe both paths. The change adds no dependency.

Verification

- With port 50331, `/bin/bash tools/bench-performance.sh --smoke`
  passed all four release boots under QEMU 11.1.2 TCG.
  `/bin/bash tools/bench-performance.sh --replay target/performance/20270101T044521Z-371f85a1`
  reproduced the summaries. Both one-vCPU guests verified 4,353
  faults and 4,609 UID returns. Axiom verified 4,609 service answers.
- An answer without a map, a kernel-handled UID and a lost ticket
  each failed its one-vCPU mutation boot. The restored kernel and
  initramfs matched the clean smoke image.
- `/bin/bash tools/test-serial.sh linux-probe tickets exceptions`
  passed all three debug cases. `cargo test -p fault-port` passed
  63 tests. The Python performance and Linux fixture host suites passed
  34 and 21 tests.
- `cargo clippy --release -p kernel --features test-performance -- -D warnings`
  and `/bin/bash tools/ci.sh checks` passed.

The TCG runs verify the workload and cleanup. KVM timing and host
qualification remain open. Mixed load is unstarted.

## M45 step 2. Growing handle tables

Complete. Process and kernel handle tables acquire slabs of 256 slots,
with a temporary cap of 1,024 slots per table. The encoding can name
65,536 slots. Insertion chooses the lowest installed free index using
two bitmaps. The root job pays for slots, the directory and the
withdrawal index before allocation. Retired slots keep their backing
until teardown. Batch admission secures space after user buffers are
ready and before effects. Draft handle backing stays reserved until
publication.

- `kernel/handle-table/src/lib.rs` owns stable slots, the free index,
  reservations and retirement. `kernel/src/objects/handles.rs` owns the
  backing charge and the per-object withdrawal counts. The reaper
  preserves the single rights withdrawal hold, bounds each later scan
  to 256 slots, and releases slabs before settlement.
- Process creation, IPC, device, wait-set and syscall admission use that
  owner. A spawn prepares the first slab before other heap allocations,
  and reserves the result slot before taking the grant references or
  publishing the child. The ABI keeps its existing widths and errors.
  [ADR 0068](adr/0068-growing-handle-tables.md) records the design. The
  change adds no dependency.

Verification

- `cargo test -p handle-table` passed 31 tests. They include address
  stability, the installed free-count model and retirement at index 65,535.
- `/bin/bash tools/ci.sh checks` passed on macOS with the pinned toolchain.
- With `AXIOM_NET_PORT=50431 AXIOM_CPUS=1 AXIOM_TEST_TIMEOUT=120
  CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`,
  `/bin/bash tools/test-serial.sh limits jobs-root handles msg msg-negative msg-call delegate-spawn delegate-negative delegate-end fat-write waitset last-close stop smp-holds smp-ipc abi-version spawn ipc smp-files`
  passed 19 cases and 22 boots in each profile. The matrix includes the
  three archived 1.0 programs. The SMP IPC and file cases include
  four-CPU boots.
- With `AXIOM_NET_PORT=50431` and default CPU and timeout settings,
  `/bin/bash tools/test-serial.sh` passed 105 debug cases and 169 boots.
  `/bin/bash tools/test-serial.sh --release shell mem-program thread-program futex msg-call ping mem-negative limits waitset userland service jobs-root msg msg-negative delegate-spawn delegate-negative delegate-end ipc fs-negative linux-stop`
  passed 20 cases and 21 boots. `AXIOM_CPUS=4 /bin/bash tools/test-serial.sh limits smp-holds smp-ipc`
  passed three cases and four boots, including the fixed one-CPU SMP
  IPC boot. `limits` exercised the actual 1,024-slot cap, its refusal
  and slot reuse after close.
- With `AXIOM_CPUS=1` and the default timeout, the debug runner measured
  41, 16 and 24 wall seconds for `msg-call limits waitset`. The same
  cases took 41, 18 and 26 seconds on `3d5fa8c` before the change.
- Three scratch mutations failed as expected. Moving a slab failed the
  address-stability test with host exit 101. Losing a backing charge
  failed the root recount in `limits`. Moving a source before growth
  failed `delegate-negative`. Both guest failures exited 35.
- Paired release boots on QEMU 11.1.2 used one vCPU, single-threaded TCG and
  `-icount shift=0,sleep=off`. The median warm duplicate rose from 418 to
  492 virtual TSC ticks with three slots occupied and fell from 784 to 500
  with 64 occupied. A close at either occupancy fell from 5,377 to
  5,307, and a receive with one handle rose from 3,387 to 3,667. The
  first growth used 21,606 ticks. Teardown of 1,000 handles used 970,294
  ticks across 1,014 process holds, with 37,291 in the longest measured
  hold.

The bitmap and extra directory lookup add work for the shortest warm
table. The fixed heap can refuse growth before a table reaches 1,024
slots. The atomic withdrawal index uses the current 1,024-place arena.
The measurements cover emulation. Arena growth is unstarted.

## M44 step 4. Shared memory and maps

Complete. The four-vCPU probes share a 4 MiB buffer between CPUs 1 and 2.
Both use 4 KiB pages, check every checksum and count the buffer once.
The one-vCPU probes time map and unmap at one and 512 pages. They
verify frame identity, writability and removal outside the samples.
[ADR 0065](adr/0065-performance-gate.md#workloads-and-budgets) records
the two mapping paths and their page-table costs.

- `tests/kernel/performance/src/{main.rs,memory.rs,probe.rs,probe/memory.rs,probe/words.rs,words.rs}`
  share the workloads and use the native mapping and thread calls.
- `tests/compatibility/linux/probes/{performance.rs,performance_memory.rs,performance_words.rs}`
  use memfds and raw Linux mapping and thread calls.
- `kernel/src/tests/performance.rs` checks native page-table coverage
  and memory and object counts after the guest probes exit.
- `tests/integration/performance/{protocol.py,run.py,runner.py,test_performance.py}`
  check the new sample series and the byte count in suite version 6.
  `docs/{ARCHITECTURE.md,DESIGN.md,adr/0065-performance-gate.md}`
  describe the cases. The change adds no dependency.

Verification

- With port 50331, `/bin/bash tools/bench-performance.sh --smoke`
  passed all four QEMU 11.1.2 TCG boots. `/bin/bash tools/bench-performance.sh
  --replay target/performance/20270101T035047Z-9cf77aa1` reproduced them.
- `/bin/bash tools/ci.sh checks` passed, including all workspace host tests
  and Clippy for `kernel/test-performance`. The performance and Linux
  fixture host suites passed 33 and 21 tests respectively.
- Both guests rejected a changed buffer word, one missing page, and one
  leaked mapping. Inspection of the release ELFs found byte-identical
  store and checksum functions.

The TCG runs verify function and cleanup. They establish no speed budget.
Fault and forwarding are unstarted. KVM qualification remains open.

## Test order with several CPUs

Complete. Corrected multi-CPU ordering assumptions across eleven kernel test
cases and one shared stop helper. Every corrected case was proven to fail or
hang under a targeted delay at the race point, then verified to pass with the
same delay in place before the delay was removed. No kernel fault was found.
No new dependencies or ABI changes were added.

Changed files

- `kernel/src/scheduler/mod.rs` and `kernel/src/tests/hooks.rs`: widen
  `scheduler::is_reapable` to `thread-hooks` and make `hooks::has_stopped`
  check `is_reapable` so callers waiting before stepping the reaper wait until
  the stopped thread's CPU releases its claim. Expose `hooks::arm_for` for
  `test-msg`, and add `test-threads` create-hold hooks (`hold_creates`,
  `release_creates`, `creates_waiting`, `between_creates`) so parallel
  `memory_create` checks can pause without deadlocking `hold_changes`.
- `kernel/src/syscall/memory.rs`: call `hooks::between_creates` under
  `test-threads` between page-supply groups in `memory::create`.
- `kernel/src/tests/smp_ipc.rs`: keep `stops_in_the_window` checking raw
  `ThreadState::Stopped(_)` during switch windows before claim release.
- `kernel/src/tests/delegate_end.rs`: arm `console_reader` before posting
  `READ`, make `Family::start` wait with `turns_until` instead of running the
  reaper in `returned`, and wait for `parent` and `child` threads to become
  reapable in `old_program_leaves`.
- `kernel/src/tests/spawn.rs`: verify typed-ahead foreground shell input via a
  filesystem effect (`mkdir /ahead` followed by `hello` and `exit`) and wait
  for `sh` to start and be reaped instead of racing `console::input_available`.
- `kernel/src/tests/msg.rs`: target `b`'s slot with `arm_for` and wait for
  `b.is_done()` with `scheduler::yield_now()` before `b.finish()` in
  `waking_call_keeps_its_stack` so fault teardown on CPU 0 cannot race `b`'s
  resumed hook.
- `kernel/src/tests/last_close.rs`: hold mapping changes around `slow(4)` and
  the `middle` close wait in `chain`.
- `kernel/src/tests/threads_beside.rs`: hold mapping changes in
  `repeated_changes`, hold `memory_create` in `new_objects` until both threads
  pause mid-creation, and wait for `long` to park in `Block::Until` before
  reading its deadline in `shared`.
- `kernel/src/tests/fault_negative.rs`: wait for `has_stopped` (reapable)
  before stepping the reaper in `reaper_turns`.
- `kernel/src/tests/devices/driver.rs`: wait with `waits_in` for `client` to
  park in `Block::Message` inside `Manager::in_flight`.
- `kernel/src/tests/linux_probe.rs`: wait with `turns_until` for
  `scheduler::claimed_on(guest) == Some(peer)` after placing service threads
  in `place_spinner`.
- `kernel/Cargo.toml` and `kernel/src/tests/sched.rs`: enable `smp-user-hooks`
  for `test-sched`, place the spinner on `CpuIndex::BOOT` in
  `spinner_does_not_freeze_the_kernel`, and create and place both spinners on
  `CpuIndex::BOOT` before starting them in `two_spinners`.
- `docs/DEVELOPMENT.md`: document what tests may not assume when running with
  several CPUs.

Verification (macOS ARM64 host, bash 3.2.57, QEMU 11.1.2, ShellCheck 0.11.0, `AXIOM_NET_PORT=50421`)

- `tools/ci.sh checks`: passed layout, `cargo fmt --all --check`, ShellCheck,
  performance harness host tests (28 tests), `cargo metadata`, `cargo deny check`,
  workspace and per-feature Clippy including `lint-all-cases`, ARM64 and user
  program Clippy, host tests, release image build (boot archive SHA-256
  `18d97d9ec65244dc6892923ac60afac6e0c1dba109ee5d19554acd83e68ac99a`),
  `check-vector-use`, `check-programs`, and `notices.sh`.
- `tools/test-serial.sh --repeat 3 delegate-end spawn msg last-close threads exceptions limits udev-driver linux-stop sched udev-stop smp-ipc`:
  passed all 12 cases, 3 repeats each (36/36 debug runs).
- `tools/test-serial.sh --release delegate-end spawn msg last-close threads exceptions limits udev-driver linux-stop sched udev-stop smp-ipc`:
  passed all 12 cases in release (12/12 release runs).
- `AXIOM_CPUS=1 tools/test-serial.sh sched threads`: passed both cases on one CPU.

Known limitations

- Two speculative timing-margin items in `shm` and `netd` had no multi-CPU
  ordering bug and were left unchanged so limits were not raised without cause.

## M44 step 3. Switch and wake

Complete. Both guests run a private-word switch pair on each vCPU
and a standalone futex wake on CPU 0. Each series has 512 warm-up
operations, 4,096 samples and one untimed final exchange. The switch
probe checks both turns, CPU placement and per-thread switch counts.
Axiom reads switch-ins. Linux reads voluntary and involuntary
switches out.

- The switch pairs isolate their hot words on 128-byte boundaries.
  The responder uses RDPID for its in-sample CPU check when available.
  The test kernel dispatches the placement and counter fixture from
  the unassigned provisional-call path.
- Each wake sample records whether the waiter reached its user marker
  before the end stamp. The smoke runner reports counts and medians
  for both groups and keeps the combined median. A zero-wake rate
  above 1% marks the pair invalid after both guests finish. The smoke
  runner also checks wake accounting and nudges to inactive Axiom CPUs.
  Suite version 5 uses serial format 2 and includes the boot CPU count
  in each series name.

Changed files

- `tests/kernel/performance/src/{main.rs,words.rs,probe.rs,probe/clock.rs,probe/words.rs}`
  share the workloads, sampling, CPU checks and frame output.
- `tests/compatibility/linux/probes/{performance.rs,performance_words.rs}`
  supply the Linux thread and futex calls.
- `kernel/src/{process/mod.rs,syscall/mod.rs,tests/performance.rs}`
  supply the test placement, switch counters and nudge checks.
- `tests/integration/performance/{protocol.py,runner.py,run.py,test_performance.py}`
  validate and summarize the paired runs and replay.
- `docs/{ARCHITECTURE.md,DESIGN.md,adr/0065-performance-gate.md,status.md}`
  describe the workload and evidence. No dependency was added.

Verification

- With `AXIOM_NET_PORT=50331`, `/bin/bash tools/bench-performance.sh --smoke`
  passed all four QEMU 11.1.2 TCG boots. `/bin/bash tools/bench-performance.sh
  --replay target/performance/20270101T025039Z-5cad147b` reproduced the summaries.
- `python3.11 -B -m unittest discover -s tests/integration/performance`
  and the same command on Python 3.15 passed 32 tests each.
  `python3 -B -m unittest discover -s tests/compatibility/linux` passed
  21 tests. `/bin/bash tools/ci.sh checks` passed, including the full
  workspace host tests and all kernel case Clippy checks. Release
  Clippy also passed for `test-performance`, `test-smp`, `test-smp-ipc`
  and `test-futex`.
- Deliberate bad waiter counts, a wrong CPU-count suffix and an
  overshot waiter announcement were rejected. With 47 injected
  zero wakes in 4,656 attempts, all four guests finished and both
  smoke and replay returned 3.

The TCG runs verify the workload and stream. KVM clock and host
qualification remain unverified. Shared memory and maps are unstarted.

## M45 step 4. Live tickets and direct ports

Complete. The fault-port library issues opaque 64-bit tickets from 1 through
2^54 - 1. Each port indexes its delivered reports in a binary tree using
two links reserved in each thread's fault record. The tree follows ticket
bits from low to high and a lookup visits at most 55 nodes. A host test
checks the live and withdrawn tickets in a 4,096-thread fixture after
removing one third of its nodes. The arena still has 1,024 places.

The scheduler holds one range copy and one atomic hint per user slot. Start
copies the process's grants before the slot runs. A grant change updates
every slot with the driver's full identity in the same object hold. Reaping
clears both after the last CPU claim. The switch reads the incoming claimed
slot's hint after publishing the root. Renewal reads the running claimed
slot's ranges under the scheduler lock. Both check the full process identity,
including its generation. Bitmap masking and CPU confirmation keep their
existing order.

Forwarding cost

- Release QEMU 11.1.2 on Apple M2 Pro used one x86-64 vCPU, single-threaded
  TCG and `-icount shift=0,sleep=off`. Fenced TSC probes measured from the
  first to the hundredth `int 0x80` report in `tickets`, and from foreign
  entry until report handling returned for the 12-byte write in
  `linux-probe`. Three paired boots used the same firmware and fixtures.
  The medians were 1,519,560 to 1,516,392 guest instructions for 99 round
  trips (-0.21%) and 22,680 to 23,703 for the forwarded write (+4.51%, 75
  samples per build). The measured boots exited 33. The probes were removed.
- A paired build with the slot-based ports and original ticket code measured
  1,514,412 and 23,674 under the same settings. In that default build the
  port-only source variant accounts for 994 of the 1,023 additional write
  instructions.
- Replaying the 12-byte write at the original revisions reproduced
  22,680 to 23,703 instructions (+4.51%). Setting
  `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1` changed the comparison to 19,694
  to 19,813 (+0.60%). With the updated main and the review fixes, the
  default build measured 22,736 to 21,640 (-4.82%) and the one-unit build
  measured 18,875 to 19,021 (+0.77%). Each replay used 25 writes per build.
  Tracing the original builds showed three scheduler switches in each
  measured write. With default units, the branch made 60 out-of-line lock
  calls. In `clear_wake`, the baseline inlined the same lock acquisition.
  With one unit, ticket lookup and withdrawal accounted for 114 of the
  119 additional instructions. These are guest instruction counts under TCG.
  With the review fixes and one unit, the trace attributed 100 additional
  instructions to ticket search and 35 to the reaper, out of 146 total.

Changed files

- `kernel/fault-port/src/` owns the index, its lifecycle and host model.
  `kernel/src/objects/fault_port.rs` uses full thread identities.
- `kernel/src/objects/ports.rs`, `kernel/src/process/mod.rs`, and
  `kernel/src/scheduler/{mod,switch}.rs` publish, initialize, read and clear
  the range copies and hints. The port storage uses the existing scheduler
  lock and the 32 user slots. There are no new dependencies.
- The ticket, stop, and device tests and `tools/test-serial.sh` cover place
  reuse, stale hints and CPU confirmation. ADRs 0050, 0060 and 0062 record
  the decisions. ADRs 0050 and 0064 give the 264-byte limit for the saved
  fault record. ADR 0050 records the inter-delivery counts exposed by the
  global ticket sequence.
- The review fixes restore the driver-lifetime assertion in
  `kernel/src/objects/ports.rs` and check that the grant count fits below
  the CPU bitmap count. The fault-port tests check each live-ticket tree
  after every model step and exercise all unlink shapes and depth 54.

Verification

- `cargo test -p fault-port` passed 55 tests. Accepting an adjacent ticket
  failed the reuse test. Reducing the final ticket by one failed exhaustion.
  Matching a stale hint by arena place failed `udev-negative` on CPU 1 with
  guest exit 35. Renewal still found an empty range copy in that mutation.
  The three deliberate changes were reverted.
- `AXIOM_NET_PORT=50381 /bin/bash tools/test-serial.sh tickets tickets-negative tickets-stop tickets-stop-smp linux-stop linux-probe exceptions udev-negative udev-stop smp limits`
  passed all 11 cases in debug and with `--release`. Each profile ran
  21 boots, and every case ended with guest exit 33.
- `/bin/bash tools/ci.sh checks` passed. Builds used
  `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`.
- After the review fixes, `cargo test -p fault-port` passed all 62 tests.
  `AXIOM_NET_PORT=50381 AXIOM_CPUS=1 /bin/bash tools/test-serial.sh tickets tickets-negative tickets-stop tickets-stop-smp udev-negative udev-stop linux-probe`
  passed seven debug cases across eight boots.
  `AXIOM_NET_PORT=50381 AXIOM_CPUS=1 /bin/bash tools/test-serial.sh --release linux-probe`
  passed one release boot. Every boot exited 33. The harness kept its
  two- and four-CPU device cases and four-CPU ticket stop case.
  `/bin/bash tools/ci.sh checks` passed again.

Verification covers macOS host checks and x86-64 QEMU. Arena growth is unstarted.

## M45 step 3. Memory accounting

Complete. The x86-64 root job observes memory-object frames and their
lists, private program pages and loader file buffers, and address-space
tables and range capacity. Handles, mappings, and DMA pins share the memory object's
backing. Grants of access and device-register mappings do not add data
frames. Existing capacity checks govern admission.
[ADR 0067](adr/0067-root-job-accounting.md) describes the ownership.

- `kernel/src/memory/`, `kernel/src/objects/`, and the paging code reserve
  before acquiring backing and return charges in the existing release groups.
  The page-table registry preflight supplies the count of missing tables.
- `kernel/mapping-table/` reports the growth of allocated range storage.
  `kernel/job-accounting/` combines charges for one owner and returns
  portions of a charge as backing becomes reusable.
- `kernel/src/process/` counts the heap buffer for program files until the
  loader releases it. Program segments, stacks, and start data use the same
  frame owner as other memory objects.
- The recount walks page tables, checks frame ownership against allocator
  totals and object records, and accounts for named kernel frame uses.
  The kernel fixtures exercise draft cancellation, shared backing, protection
  of inaccessible memory, an ended changer, and pins that outlive handles.
  The change adds no dependency.

Verification

- `/bin/bash tools/ci.sh checks` passed on macOS with the pinned Rust
  toolchain. The gate included layout, formatting, ShellCheck, dependency
  policy, case-specific and combined Clippy, host tests, release image checks,
  and notices.
- With `AXIOM_NET_PORT=50401 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`,
  `/bin/bash tools/test-serial.sh jobs-root mem-objects mem-negative shm delegate-spawn delegate-end delegate-smp limits stop smp-unmap udev-stop linux-startup`
  covered all 12 cases in debug and release on QEMU 11.1.2. The first
  `stop` runs caught a recount taken with an unpublished draft still alive.
  `/bin/bash tools/test-serial.sh stop` and the same command with `--release`
  passed after limiting the recount to the checkpoint after the draft was
  freed. Each profile had 20 successful boots. The additional debug run
  `/bin/bash tools/test-serial.sh memory tickets-negative` passed both cases.
- Five isolated QEMU changes exited 35 when they omitted the frame list,
  page-table growth, range growth, or ELF source buffer, or charged a
  page table again on reuse.

The review round added debug checks for outstanding reservation and charge
tokens, made table reservation precede range edits, and included frame
promises in the recount. Draft roots and published roots now return
registration and table charges in the same groups.

- The same 12 debug and release cases passed again, with 20 boots per
  profile. `/bin/bash tools/test-serial.sh fault-wait` passed its debug boot.
  `/bin/bash tools/ci.sh checks` passed on the reviewed code.
- `cargo test -p job-accounting -p mapping-table` passed 37 host tests.
  `cargo test --release -p job-accounting` passed six tests and confirmed
  both release token types have no destructor.
- Three scratch mutations exited 35 when they dropped a committed charge,
  left a reservation after refused range growth, or leaked a frame promise.

The initial one-CPU TCG comparison measured 10 extra dispatch instructions
for the first map at both one page and 512 pages. The warmed runs measured
150 to 674 fewer instructions. The accounting change provides no known
cause for those decreases. Compiler code layout or inlining is the likely
explanation.

The ledger observes a single root payer. The existing capacity checks govern
admission. The recount runs at quiescent or explicitly staged checkpoints.
The instruction results cover emulated dispatch in QEMU TCG with
`-icount shift=0,sleep=off`. Hosted CI has not run this revision.

## M39 several CPUs, step 7

Complete, and with it the milestone. The five SMP cases passed 100 times each
under KVM on GitHub's hosted runners. The first two runs had found one fault in
the kernel, in the timer calibration, and one in a test. Both are fixed.

Run with 100 repeats (revision `e3f895e`,
<https://github.com/DashBrains/axiom/actions/runs/53075191655>)

- Command in each job: `tools/ci.sh kvm REPEATS CASE`, started with
  `gh workflow run kvm.yml -f repeats=100`. QEMU 8.2.2
  (`1:8.2.2+ds-0ubuntu1.20`) on Ubuntu 24.04, `-accel kvm`, `qemu64,+rdrand`.

| Case | Repeats | Boots | Host CPU | Host kernel |
| --- | --- | --- | --- | --- |
| `smp` | 100 | 100 | Intel Xeon 6973P-C | 7.0.0-1020-azure |
| `smp-ipc` | 100 | 200 | AMD EPYC 7763 | 7.0.0-1020-azure |
| `smp-files` | 100 | 200 | AMD EPYC 7763 | 7.0.0-1020-azure |
| `smp-lock` | 100 | 1,500 | Intel Xeon 6975P-C | 7.0.0-1018-aws |
| `smp-unmap` | 50 | 450 | Intel Xeon 6975P-C | 7.0.0-1018-aws |
| `smp-unmap` | 50 | 450 | AMD EPYC 7763 | 7.0.0-1020-azure |

- All 2,900 boots passed. No run was repeated.

First hosted KVM run (PR 109, revision `4e5473f`)

- `smp-unmap` passed twice on an AMD EPYC 7763 hosted runner.
- On Intel Xeon 6973P-C and 6975P-C hosted runners, some boots panicked
  with `interrupt setup failed: NoClockReference` while others passed.
- Cause: `kernel/src/arch/x86_64/calibration/measure.rs` required
  each sample point's two reference reads to stay within a fixed 20 µs
  gap (72 PM timer counts or 24 PIT counts), which nested VM exits on
  those hosts can exceed.

Second hosted KVM run (revision `2a76c08`, with the new calibration)

- `smp`, `smp-ipc`, `smp-lock` and `smp-files` passed twice each, on AMD
  EPYC 9V45, Intel Xeon Platinum 8573C and Intel Xeon 6975P-C.
- `smp-unmap` hung on the Xeon 6975P-C. The test made a page-table entry
  invalid with address bit 51. A CPU with 52 address bits accepts that bit,
  and KVM then retries the access without an end. The test now sets bit 13
  in an entry for a 2 MiB page, which every x86-64 CPU refuses.

Changed files

- `tools/qemu-env.sh`: reads and validates `AXIOM_ACCEL` (`tcg` default
  or `kvm`) in one place. Rejects unknown values, ARM64 with `kvm`, and
  hosts without a readable and writable `/dev/kvm`. Passes `-accel kvm`
  under KVM in place of `-accel tcg,thread=multi` while keeping `-machine q35`,
  `-cpu qemu64,+rdrand` (or per-session CPU overrides), and `-rtc`.
- `tools/test-serial.sh`: reports `accel=tcg` or `accel=kvm` on every
  `RESULT` line (dropping `cpu_thread=multi` under KVM), adds `--repeat N`
  (stopping at the first failure with its serial log) and `--list-cases`,
  and builds each image once when cases repeat.
- `tools/ci.sh`: adds `kvm [REPEATS [CASE...]]` (default 100 repeats of
  the five SMP cases on four CPUs), printing the host CPU model, kernel
  release, and QEMU version without machine or user names.
- `tools/run-qemu.sh`: documents `AXIOM_ACCEL` in its header comment.
- `.github/workflows/kvm.yml`: optional workflow triggered by
  `workflow_dispatch` (validated `repeats` up to 200 and optional
  space-separated x86-64 `cases`) and by pull requests touching the
  workflow or `tools/qemu-env.sh` (two repeats). Configures `/dev/kvm`
  with udev and splits the five cases across parallel jobs (splitting
  `smp-unmap` and `smp-lock` into two halves above 50 repeats).
- `kernel/src/arch/x86_64/calibration/measure.rs`,
  `kernel/src/arch/x86_64/calibration.rs`, and
  `kernel/src/arch/x86_64/interrupts.rs`: grows the calibration window
  distance to `max(frequency / 50, 2000 * first_gap)` (capped at 0.5 s
  for the PM timer and 45 ms for the PIT), accepts point gaps up to
  `max(today's limit, elapsed / 1000)` to preserve 0.1% relative accuracy
  without changing fast hosts, logs one allocation-free diagnostic line
  explaining both sources before `NoClockReference`, and adds host tests
  for 50 µs and 200 µs reads, above-cap gaps, slower last points, the
  PIT cap, and failure reasons. No new dependencies were added.
- `docs/DEVELOPMENT.md`, `docs/adr/0055-x86-64-interrupts-and-acpi.md`,
  and `docs/adr/0062-several-cpus.md`: document the accelerator switch,
  KVM target, workflow, QEMU 8.2 differences, and adaptive calibration
  bounds and worst-case boot cost (up to about 6.7 s if both sources
  exhaust all twelve capped windows).

Checks (macOS ARM64 host, bash 3.2.57, QEMU 11.1.2, ShellCheck 0.11.0)

- `rustc --edition 2024 --test -D warnings kernel/src/arch/x86_64/calibration/measure.rs -o target/apic-calibration-tests && target/apic-calibration-tests`
  passed (21 tests).
- `tools/ci.sh checks` passed formatting, layout, ShellCheck, performance
  harness host tests (27 tests), metadata, `cargo deny check`, workspace
  and per-feature Clippy, `lint-all-cases`, program and ARM64 Clippy,
  host tests, release image build, `check-vector-use`, `check-programs`,
  and `notices.sh`.
- `AXIOM_NET_PORT=50391 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 /bin/bash tools/test-serial.sh apic apic-pit apic-no-reference clock cpu-start`
  passed all 5 debug cases (`apic` 10 s, `apic-pit` 9 s, `apic-no-reference` 6 s
  logging `Axiom: timer calibration failed: PM disabled, PIT disabled`,
  `clock` 25 s, `cpu-start` 73 s).
- `AXIOM_NET_PORT=50391 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 /bin/bash tools/test-serial.sh --release apic apic-pit apic-no-reference clock cpu-start`
  passed all 5 release cases (`apic` 10 s, `apic-pit` 8 s,
  `apic-no-reference` 8 s, `clock` 22 s, `cpu-start` 66 s).
- `AXIOM_TEST_TIMEOUT=100 tools/test-serial.sh smp-unmap` passed its nine
  boots in emulation after the change of its reserved bit.
- Prior harness checks on the switch, dry-run QEMU arguments, workflow
  YAML and planner validation, `boot`, `smp`, `--repeat 2 boot`, and
  `--arch aarch64 boot` all passed.

Known limitations

- KVM runs the guest's CPUs on real ones, but its devices, firmware and
  interrupt controllers are QEMU's and KVM's. Axiom has not run on a machine
  without a hypervisor.
- The other cases have not run under KVM.
- The run used the hosts that GitHub assigned. `smp-ipc` and `smp-files` had
  100 repeats only on AMD, `smp` and `smp-lock` only on Intel. Each of them
  passed twice on the other vendor in the earlier runs.
- `actionlint` is not installed locally.

## M44 step 2. Empty call and message round trip

Complete. Both probes build with the pinned compiler at optimization
level 3, with integer overflow checks and the SSE and SSE2 baseline of
`x86_64-axiom-user`. Axiom measures native call zero and a 32-byte
`channel_call`. Linux measures syscall minus one and a 32-byte
`AF_UNIX SOCK_SEQPACKET` send and receive.

Both guests put the client and server on CPU 0. The probe checks the
client's CPU tag at every stamp and the server's tag before and after
its loop. Each case warms up 512 times and records 4,096 samples in
static memory. One untimed exchange lets the server wait again after
the last sample. The probes check call results, all echo bytes, peer
closure and cleanup. Linux prints the assertion message on panic.

- The shared probe records into caller-supplied buffers and writes each
  case's series and counters after measurement. The runner selects cases
  and counters for each topology. Suite version 3 uses serial format
  version 1. The Linux workspace package uses the existing target and
  adds zero external dependencies.
- The scheduler's test hook directs a readiness wake to the assigned CPU
  when it is idle. The four-CPU smoke boot recorded zero secondary nudges.
- Both stamps and the measured calls share an assembly block on each
  guest. Disassembly showed register moves, fences and the expected
  traps in those intervals.

Verification

- `/bin/bash tools/ci.sh checks`, `cargo clippy --workspace --all-targets
  --features kernel/test-performance -- -D warnings` and `/bin/bash
  tests/compatibility/linux/build-probe.sh lint performance` passed.
- `/bin/bash tools/test-serial.sh smp smp-ipc delegate-smp tickets-stop-smp`
  and the same command with `--release` passed all four cases each.
- With `AXIOM_NET_PORT=50331`, `/bin/bash tools/bench-performance.sh --smoke`
  passed all four QEMU 11.1.2 TCG boots. `/bin/bash tools/bench-performance.sh
  --replay target/performance/20270101T012028Z-3a5b3f95` reproduced the summaries.
- Python 3.10 and 3.15 passed 28 performance and 21 Linux harness tests
  each. `/bin/bash tools/check-programs.sh
  target/x86_64-axiom-user/release/user-performance
  target/linux-probes/performance-build` and `git diff --check` passed.
- A deliberate unplaced wake failed the four-CPU nudge check. An incorrect
  Linux empty call printed the failing assertion. Smoke exited 4 for both.
  The release archive excluded the probes and the release kernel had no
  performance stream markers.

The TCG runs verify workload and stream behavior. KVM clock and host
qualification remain unverified. The switch and wake workloads remain
unstarted.

## M45 step 1. Root job accounting

Complete. The root ledger observes live and reserved arena slots, boxed
records, address-space registrations, and thread stacks, saved state and
fault reports. Each charge follows its backing through publication and
teardown. Existing capacity checks govern admission.
[ADR 0067](adr/0067-root-job-accounting.md) records the implementation.

- `kernel/job-accounting/` provides checked arithmetic over a caller-owned
  job store. A batch combines charges at shared ancestors and commits one
  fixed-size charge per owner. Returning a charge walks at most eight
  levels. The root-only path needs no batch workspace.
- `kernel/src/objects/` and `kernel/src/process/` attach charges to
  existing lifetimes. The kernel reserves the draft process box and root
  registration under `OBJECTS`, then acquires them outside that lock.
  Free or retired arena slots have no live charge.
- `kernel/src/tests/` recounts live records alongside the root registry,
  scheduler slots and stack pool. Thread state determines fault storage.
  `jobs-root` checks reserved-slot cancellation and the heap baseline.
  No external dependency was added.

Verification

- `tools/ci.sh checks` passed on macOS with Bash 3.2 and the pinned Rust
  toolchain. The gate included workspace host tests, Clippy across case
  features and both architectures, release image checks, and notices.
  `cargo test -p job-accounting` passed all four tests.
  `tools/check-layout.sh`, `cargo fmt --all --check`, and
  `git diff --check` passed.
- With `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 AXIOM_NET_PORT=50321`,
  `AXIOM_CPUS=1 /bin/bash tools/test-serial.sh jobs-root limits stop threads delegate-end delegate-spawn linux-stop`
  passed in debug and with `--release` on QEMU 11.1.2.
  `AXIOM_CPUS=4 /bin/bash tools/test-serial.sh jobs-root` passed in both
  profiles. All 16 boots exited 33.
- Five isolated `jobs-root` boots caught a missing refund, duplicate
  charge, premature refund, leaked root registration, and fault box
  retained after thread stop. Each deliberate fault exited 35.

Paired one-CPU release runs under QEMU TCG used
`-icount shift=0,sleep=off` and 25 measured samples per variant.
Median syscall dispatch instructions rose from 2,095 to 2,455 (+360)
for thread creation, 2,954 to 3,083 (+129) for a channel pair,
and 10,425 to 10,598 (+173) for an empty native process.

Handle-table accounting is unstarted.

## M39 several CPUs, step 6d

Complete. The x86-64 serial suite defaults to four CPUs. Fixtures that
depend on an exact topology select it explicitly. The executor gives
ready user threads and the reaper a turn even when every round wakes it.

- `kernel/src/scheduler/` gives user and reaper work a turn after an
  executor wake. The four-CPU cases cover a secondary waking the
  executor each round, sleeps without fixed CPU placement, and one
  serial interrupt waking two secondary readers with their timers
  masked.
- `kernel/src/tests/` checks the actual phase of a mapping change,
  thread stop, service request, page arrival, or wait-set close before
  observing its effects. The x86-64 test hooks use the CPU and thread
  that own the action.
- `kernel/src/tests/smp_stress.rs` runs four unplaced processes on QEMU's
  `-cpu max`. A thread from each process records its CPU and meets the
  other three at a barrier in each of 96 rounds. The case requires that
  several CPUs ran the threads. It batches the ring transfers, checks
  every appended file record, and compares resource counts. The kernel
  prints seed `0x49b67d123df5ee91`.
- `futex`, `timers`, and `udev-set` use a second boot with four CPUs and
  the real clock for their user programs. The futex test waits for the
  first worker to park before it starts the second worker's turns.
  The scheduler's wait-set test query uses the same wake and deadline
  checks as scheduling.
- `tools/test-serial.sh` sets the default topology and balances the three
  CI shards using the actual boot count and estimated case duration.
  `tools/ci.sh` runs the one-CPU smoke cases in the last shard in both profiles.
  The README, development guide, ADR 0062,
  and invariants record the checks and the 15-minute shard budget. The
  change uses the existing workspace dependencies.

Checks

- `tools/ci.sh checks` passed formatting, layout, ShellCheck, dependency
  policy, per-case and combined Clippy, ARM64 Clippy, host tests,
  release-image checks, and notices.
- `tools/ci.sh qemu N/3` and `tools/ci.sh qemu-release N/3` passed all
  three shards with `AXIOM_CPUS` unset. Each profile ran 96 x86-64 cases
  and three ARM64 cases on QEMU 11.1.2. The longest measured local shard
  took 7 minutes 52 seconds.
- The `AXIOM_CPUS=1` timing runs covered the same cases in both profiles.
  Local case totals, including fixed topologies and ARM64, were
  1,214 seconds in debug and 1,066 seconds in release
  with the one-CPU request, and 1,378 and 1,269 seconds
  with the four-CPU default.
- Fifteen debug cases passed 20 runs each with four requested CPUs.
  Half the runs used eight host CPU load processes.
- QEMU 8.2.2 passed `smp smp-ipc smp-stress threads futex waitset timers udev-driver`.
  Deliberate faults in a scratch copy were detected by `smp-stress`,
  `smp`, and `smp-ipc`.

The follow-up also passed `tools/ci.sh checks` and
`tools/test-serial.sh [--release] smp-stress timers futex udev-set waitset fpu-preempt`
on QEMU 11.1.2. The same commands for `smp-stress timers futex udev-set`
passed on QEMU 8.2.2. With four CPUs online, a scheduler that ran user threads
only on CPU 0 failed the CPU observation. Starting the barrier workers
one at a time and waiting for each to exit failed the watchdog.
`AXIOM_CPUS=1 tools/test-serial.sh --release boot sched threads` passed in
24.2 seconds on QEMU 11.1.2 and 24.1 seconds on QEMU 8.2.2.
Each four-CPU boot of `smp-stress timers futex udev-set` passed ten
consecutive repeats per QEMU version and build profile, for 160 boots.
Every stress boot recorded all four CPUs.

The hosted QEMU jobs still need a run of this change. The KVM follow-up
has not started.

## M44 step 1. Performance smoke harness

Complete. `tools/bench-performance.sh` boots release Axiom and pinned Alpine
Linux under TCG with one and four CPUs. Both guests emit four fixed values
in a versioned serial stream. The runner saves serial logs, image and firmware
hashes, QEMU settings and paired summaries under `target/performance/`.

- `tests/integration/performance/` owns the parser, nearest-rank statistics,
  paired gate decisions, smoke runner and replay. `tools/ci.sh checks` runs
  the host tests.
- `tests/compatibility/linux/alpine.py` shares the pinned ISO and boot file
  extraction with the Linux reference runner. The smoke runner uses the
  existing fixture cache, BusyBox fixture and process-group helper. Its
  Python code uses the standard library.
- The stream has frames for workload boundaries, scalar counters and clock
  calibration replies, so all nine workloads fit.
- The launcher uses the Python runner's process identity so interrupts and
  timeouts reap QEMU. Startup and runtime errors exit 4. Live smoke and
  replay check the CPU count, reject panic and oops diagnostics, and require
  the expected shutdown output after the terminal frame.

Verification

- `python3.10 -B -m unittest discover -s tests/integration/performance` and
  the same command with Python 3.15 passed 27 tests each. Both interpreters
  passed the 21 tests in `tests/compatibility/linux`. Six deliberate errors
  failed their targeted tests in isolated copies.
- `AXIOM_NET_PORT=50301 /bin/bash tools/bench-performance.sh --smoke` passed
  all four boots on QEMU 11.1.2. `--replay` of that run
  reproduced all four summaries. `--gate` exited 3 on macOS with one sentence. The same command with Python 3.9
  exited 4 with the version requirement.
- `reference.py run probe target/linux-probes/write-exit-build` booted
  Alpine under QEMU. `reference.py compare probe` matched the checked-in
  frames.
- `/bin/bash tools/ci.sh checks` passed.

The workload probes, timing budgets and KVM qualification remain unstarted.

## M41 step 6. Four-CPU delegated teardown and remote mapping tests

Complete. Added the `delegate-smp` four-CPU QEMU case completing the delegated
process control test suite with no production kernel behavior change and no new
dependencies.

Changed files

- `kernel/src/tests/delegate_smp.rs` adds seven four-CPU checks covering both
  test rows. Three checks run a delegated child with three ring-3 threads on
  CPUs 1, 2, and 3 writing a shared counter across `exit`, an unhandled
  `InvalidInstruction` fault, and `process_end` while a test hook keeps the
  third thread from stopping; the peer on CPU 0 verifies its channel stays open
  until the held thread stops, then sees closure, clears the counter, and
  confirms it stays 0 through settlement. Event sequence stamps also verify that
  CPU 3 drops its scheduler claim on the last worker thread before the child's
  channel endpoint loses its rights. Four checks run a ring-3 loader on CPU 2
  unmapping and protecting (`RW` to `R` and `RW` to `RX`) pages of a child
  running on CPU 1 while test hooks record the confirmation root, requester-side
  ticket polls, page permissions at request time, and transition sequence order
  across CPU 1's confirmation answer, frame release, execute grant, and syscall
  return. For the read-only protect check, the child writes the page in ring 3
  before protection, the test checks that write permission is cleared at request
  time and after confirmation, and a post-confirmation ring-3 store faults on
  that page with a protection write fault. Ending the child from CPU 3 during a
  held unmap or protect lets teardown settle while CPU 2 keeps polling its
  ticket until CPU 1 confirms, after which the loader returns `NotFound`.
- `kernel/Cargo.toml`, `kernel/src/tests/mod.rs`, `kernel/src/tests/proxy.rs`,
  `kernel/src/tests/hooks.rs`, `kernel/src/scheduler/mod.rs`,
  `kernel/src/scheduler/switch.rs`, `kernel/src/ipc/mod.rs`,
  `kernel/src/objects/address_space.rs`, `kernel/src/syscall/mod.rs`,
  `kernel/src/arch/x86_64/paging/roots.rs`,
  `kernel/src/arch/x86_64/testing/programs.rs`,
  `kernel/src/arch/x86_64/testing.rs`, and
  `kernel/src/arch/x86_64/cpu_start.rs` wire `test-delegate-smp`, its embedded
  ring-3 fixtures (`DelegateCounter`, `DelegateTouch`), and its test-only hooks.
- `tools/test-serial.sh` registers `delegate-smp` in `x86_session_table` with a
  fixed four-CPU topology and checks all seven passed lines and exit status 33.
- `README.md`, `docs/DEVELOPMENT.md`, and
  `docs/adr/0063-delegated-process-control.md` document the case and mark step
  6 built.

Limitations

- ARM64 user-mode delegated process control remains unstarted.
- Real-hardware x86-64 verification of `delegate-smp` has not run.

Verification

- `AXIOM_NET_PORT=50281 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 /bin/bash tools/test-serial.sh delegate-smp`
  passed on QEMU 11.1.2 (4 CPUs, 7 checks, exit status 33, 8 s).
- `AXIOM_NET_PORT=50281 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 /bin/bash tools/test-serial.sh --release delegate-smp`
  passed on QEMU 11.1.2 (4 CPUs, 7 checks, exit status 33, 11 s).
- Twenty consecutive debug runs of `delegate-smp` on QEMU 11.1.2 with 4 CPUs
  all passed (20/20, exit status 33, 5 to 6 s each).
- Debug `delegate-smp` on QEMU 8.2.2 in the `axiom-qemu822` container passed
  (4 CPUs, 7 checks, exit status 33, 18 s).
- `AXIOM_NET_PORT=50281 AXIOM_CPUS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 /bin/bash tools/test-serial.sh delegate-spawn delegate-negative delegate-end mem-objects fault-wait`
  passed all five 1-CPU neighbour cases on QEMU 11.1.2 (exit status 33 each).
- Six wrong-kernel mutations each failed `delegate-smp` with exit status 35 at
  their targeted assertions and were reverted: withdrawing channel rights when
  threads are marked, confirming the caller's root instead of the target's,
  skipping confirmation on `protect`, releasing an unmapped object's frame
  before confirmation, publishing a confirmation ticket before flushing
  translations, and withdrawing channel rights on the last thread's stop before
  CPU 3 drops its scheduler claim. The last two passed the earlier snapshot-only
  test and fail the sequence-ordered checks.
- `tools/ci.sh checks` passed (layout, formatting, shellcheck, metadata,
  cargo-deny, workspace and all kernel test feature Clippy builds including
  `lint-all-cases`, user program Clippy, ARM64 Clippy, all host tests, release
  image build, vector-use check, program checks, and third-party notices).

## M43 step 13. Linux canary gap report

Complete. Published the gap report for the first static Linux canary,
accepted ADR 0064 on this evidence, populated the measured Axiom column in the
Linux behavior matrix, and corrected stale facts in the public roadmap,
README test table, and development guide.

The single-thread canary found no mechanism that has been shown to
require changing a frozen interface. The proposed paths for
multi-threaded guests, `fork`, `execve`, signals, file mappings,
`epoll`, and cancellation use new calls or explicit opt-ins that
preserve existing requests, refusals, and output. The threaded and
paging cases must test those paths before the freeze assessment is
complete. Two pre-freeze choices are recorded in the report:
distinguishing caller vs guest `PageUnavailable` on
`fault_memory_read`/`fault_memory_write` when paging arrives (or
keeping service scratch resident), and whether `HandleInfo.label`
should stay `0` for `AddressSpace` handles.

Changed files

- `docs/reports/linux-canary.md` splits the gaps into three tables (10
  closed, 11 open, 12 foreseen), details exact additive forms and
  preserved ABI 1.26 results for each proposed mechanism (including
  futex wait/exit cleanup, `fork`/`vfork`/`madvise`/`mremap`, signal
  restart, `ptrace`, `exit_group` during copies, pager truncation,
  `CLONE_FILES`, and `epoll` edges), separates `getuid` and `write`
  TCG-only costs, lists unverified areas, and closes with a testable
  pre-freeze checklist for the second canary.
- `docs/adr/0064-forwarding-linux-system-calls.md` records what is
  built (separating host-tested steps, the six QEMU cases, and the four
  Linux frame comparisons), the six concrete changes driven by
  evidence, separated `getuid` and 12-byte `write` TCG counts, initial
  probe binary sizes, the qualified freeze assessment, marks all 13
  order-of-work steps built, and is accepted.
- `tests/compatibility/linux/behavior.md` fills in the Axiom column for
  all 18 measured BusyBox calls, distinguishing applet output/exit
  matches from owned-probe syscall checks, updates the unknown-syscall
  row to cite `linux-io`, and links the gap report.
- `docs/roadmap.md`, `README.md`, and `docs/DEVELOPMENT.md` correct
  facts that contradicted the current code: ABI 1.26, built `syscall`
  forwarding and `fault_stop`, `system/process/process-builder`, the
  Linux canary, missing `tickets-stop` and `tickets-stop-smp` rows,
  `linux-batch` four-boot FIFO handling, and three freestanding probes
  in `tools/ci.sh linux-reference`.

Decisions and limits

- No code, ABI, or dependency changed. ADR 0064 is accepted.
- Physical x86-64 hardware, KVM latency and native Linux comparisons,
  ARM64 user mode, multi-thread guests, live `x32` and `int 0x80` guest
  refusal probes, and hosted CI remain unverified.
- The second Linux canary has not started.

Verification

- `/bin/bash tools/check-layout.sh` passed (`layout: ok`).
- `git diff --check` passed with zero whitespace errors.
- Relative markdown link and anchor validation passed across all seven
  created and modified public markdown files.

## M43 step 12. Worker-local Linux forwarding

Complete. The worker receives, dispatches and answers ordinary reports
locally. One lifecycle orders reports, stop requests and end. The leader
owns deadlines, native stop requests, stop replies and settlement. Both
threads perform native operations after releasing the lifecycle lock.
An exit staged before the answer can be confirmed when settlement arrives
before the answer result.

The leader sends earlier worker notices before advancing a control event.
It honors release after sending the caller's `Held` reply. Setup failure
replies `BeforeHandoff` to queued stop requests. The single-call trace and
the batch counters include both `CHANNEL_SEND` and `CHANNEL_CALL`.

Changed files

- `system/linux/core/` and `system/linux/server/` replace the report
  exchanges with one shared lifecycle, preserve staged exit, and isolate
  malformed commands and caller delivery failures.
- `tests/kernel/linux-launcher/`, `tests/kernel/linux-server/`, `kernel/`
  and `tools/` expand `linux-stop` to 16 scenarios and add four
  `linux-batch` boots with separate timing and counting. The stop and
  batch cases check resource and wait-registration baselines.
- The forwarding and stop-control ADRs document the order of stop, answer
  and end. The architecture, design, invariants, development guide and
  README describe the ownership and checks. No dependency was added.

On release QEMU 11.1.2 TCG, an empty `getuid` took four syscall entries,
two wake requests and zero worker-to-leader messages in both samples.
With one vCPU the boot kernel thread added a switch and root load, for
three of each. With four vCPUs the boot kernel and peer idle threads
brought the count to four of each. The median for the 12-byte forwarded
write fell from 96,975 to 23,083 executed instructions across 25 samples
per build.

The four simultaneous guests ran in independent services and completed
20,480 checked calls with zero worker-to-leader messages on both CPU
counts. With four vCPUs their per-guest medians were 54.1 to 56.8 million
virtual TSC ticks per 256-call batch. With one vCPU the medians were
75.5 to 75.6 million ticks. KVM timings and per-CPU queue delay remain
unmeasured.

Verification

- With `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 AXIOM_NET_PORT=50241`,
  `/bin/bash tools/ci.sh checks` passed layout, formatting, ShellCheck,
  dependency policy, Clippy, host tests, release image, instruction
  checks and notices.
- With the same environment and `AXIOM_CPUS=1` and `4`,
  `/bin/bash tools/test-serial.sh linux-probe linux-applets linux-startup linux-io linux-stop linux-batch`
  passed in debug and with `--release` on QEMU 11.1.2. The six cases also
  passed in debug on QEMU 8.2.2 for both CPU counts. The one-vCPU batch
  was rerun with a Docker serial bridge. All 54 accepted boots exited 33.
- `cargo test -p linux-core` passed 40 model and library tests and three
  allocation tests. Five wrong changes failed their expected assertions
  for exit staging, deferred stop, malformed input, the four-entry guard
  and batch shape. `git diff --check` passed.

Verification after ordering stop notices

- With the same Cargo settings and port, `tools/ci.sh checks` passed.
  `cargo test -p linux-core` passed 41 unit tests and three allocation tests.
- On QEMU 11.1.2, `/bin/bash tools/test-serial.sh linux-stop linux-batch`
  passed in debug and with `--release` on one and four vCPUs. Five additional
  four-vCPU debug runs of `linux-stop` passed all 16 scenarios. All 25 matrix
  and repeat boots exited 33. The ordinary forwarding trace recorded four
  entries and zero messages in all four configurations.
- Bypassing the notice guard failed the new host regression. Omitting the
  setup rejection failed `stop-setup-error` in QEMU with exit 35.

## M43 step 12. Linux service stop controls and forwarding count

Stop controls and count complete. The Linux service requests a marked stop through its
worker for one guest thread. The leader acknowledges each caller and
releases the event after all callers release or cancel. A terminal
outcome fails pending requests and revokes held requests. The leader
retains administrative control and verifies settlement before teardown.

Changed files

- `system/linux/core/` and `system/linux/server/` drive stop requests,
  cancellations and revocations across the existing worker and leader.
  Each request has its own bounded reply channel. The worker verifies
  the guest labels before issuing a stop.
- `tests/kernel/linux-launcher/`, `tests/kernel/linux-server/`,
  `kernel/` and `tools/` add the `linux-stop` QEMU case and a forwarding
  trace. Each order checks resource and wait-registration counts. The
  four-CPU spinner verifies a stop confirmed by a peer.
- The architecture, design, invariants, development guide, README and
  stop-control ADR describe the transport and the test. No dependency
  was added.

On QEMU 11.1.2 with one vCPU, two release `getuid` samples each took
25 syscall entries, seven wake requests and six worker–leader messages.
They used 10 thread switches and seven address-space switches each.
An earlier run recorded two extra switches of each kind after a timer
preempted the leader. That version used three exchanges with the leader
for each forwarded call. The four-entry figure described the proposed
worker-local path.

Verification

- With `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`,
  `/bin/bash tools/ci.sh checks` passed layout, formatting, ShellCheck,
  dependency policy, Clippy, host tests, release image, instruction
  checks and notices.
- With `AXIOM_NET_PORT=50241` and `AXIOM_CPUS=1` and `4`,
  `/bin/bash tools/test-serial.sh linux-probe linux-applets linux-startup linux-io linux-stop`
  passed in debug and with `--release` on QEMU 11.1.2. The debug command
  also passed on QEMU 8.2.2 for both CPU counts. After fixing a fixture
  CPU-placement race, `linux-stop` passed again in each configuration.
  All accepted runs exited 33.
- Four isolated wrong changes failed their expected assertions. They
  omitted a joining caller, dispatched a marked syscall early, omitted
  revocation or omitted fault-answer trace entries. Each boot exited 35.
- `cargo test -p linux-core` passed 37 unit tests and three allocation
  tests. `git diff --check` passed.

The trace counts two calls per boot under TCG. It records scheduler wake
requests and actual root loads. KVM latency remains unmeasured. The shorter path and the runs with several guests were pending when
this part closed.

## M42 step 6. Foreign stop ordering coverage

Complete. The four-CPU fault-stop case now covers requests before page
wait registration and before parking, port closure and process end with
a pending request, scheduler slot reuse, migration after sampling the
CPU claim, and return from a real `syscall` and a single-step debug trap.
The one-CPU case also checks refusal of a native thread label and an ABI
1.0 caller.

- `kernel/src/tests/tickets_stop.rs` and the x86-64 test fixtures exercise
  these orders. Test hooks in the page fault, object wait, reaper, and
  timer paths place each event. `tools/test-serial.sh` expects 11 checks
  with four CPUs.
- `kernel/src/arch/x86_64/entry.rs` rechecks the debug return frame and
  interrupt state after a requested stop. The timer can confirm kernel
  entry if the nudge fails. `kernel/cpu-state/src/entry.rs` aligns the
  confirmation record to 128 bytes like other per-CPU records. No new
  dependency was added.

The reciprocal stop from the two caller CPUs was omitted because a
native caller keeps its CPU claim through the confirmation wait.

Verification

- `AXIOM_NET_PORT=50201 /bin/bash tools/test-serial.sh [--release] CASE`
  passed for `tickets-stop` and `tickets-stop-smp` on QEMU 11.1.2, with
  one and four CPUs respectively. Each boot exited 33.
- `AXIOM_CPUS=4 AXIOM_NET_PORT=50201 /bin/bash tools/test-serial.sh tickets-stop`
  passed ten consecutive runs. Eight deliberately broken kernels failed
  their targeted checks.
- `AXIOM_CPUS=1 AXIOM_NET_PORT=50201 /bin/bash tools/test-serial.sh CASE`
  passed for `tickets`, `exceptions` (all ten boots), and `linux-probe`.
- `cargo test -p cpu-state` passed 37 tests. `/bin/bash tools/ci.sh checks`
  passed.

## M42 step 6. Foreign thread stop requests

Complete. ABI 1.26 adds syscall 118 and the native `fault_stop` wrapper. A receiver can request a new report from a live
foreign thread of its port. A successful call means the thread made a
new report or will do so before its next user instruction.

Changed files

- `protocols/kernel-abi/` and `runtime/native/` add the call and version.
- `kernel/src/syscall/`, `objects/`, and `scheduler/` check the original
  receiver, publish and consume the request, and wake an interrupted
  page fault waiting for a mapping change.
- `kernel/cpu-state/`, `kernel/src/arch/`, and `synchronization/`
  confirm kernel entry on one claiming peer. The final return looks for
  the request after restoring I/O port permissions.
- `kernel/src/tests/` and `tools/test-serial.sh` add `tickets-stop` and
  `tickets-stop-smp`. The four-CPU case places the foreign program and
  separate callers on specific CPUs. No new dependency was added.

The existing x86-64 page-fault path reports an absent page directly
when there is no mapping change to wait for. That fault report can satisfy
a stop request. An unclaimed thread uses its next kernel turn to report.
The Linux service's use of the call and real-hardware verification remain
unstarted.

Verification

- `/bin/bash tools/ci.sh checks` passed. The narrower `cargo test -p abi`,
  `cargo test -p cpu-state` and `cargo test -p fault-port` runs passed
  108, 37 and 55 tests.
- `AXIOM_NET_PORT=50201 /bin/bash tools/test-serial.sh tickets-stop`
  passed in debug with `AXIOM_CPUS=1` and `4`. Both boots exited 33.
  The same case passed with four CPUs on QEMU 8.2.2. On QEMU 11.1.2,
  twenty consecutive runs with four CPUs each exited 33.
- `/bin/bash tools/test-serial.sh --release tickets-stop`,
  `/bin/bash tools/test-serial.sh --release tickets-stop-smp`, and
  `/bin/bash tools/test-serial.sh --release linux-probe` passed with
  one, four and one CPU, respectively, on QEMU 11.1.2.
- Debug `tickets`, `tickets-negative`, `linux-probe`, `linux-applets`
  and `threads` passed with both `AXIOM_CPUS=1` and `AXIOM_CPUS=4`.
  `smp` passed on four CPUs and `smp-ipc` passed its one- and four-CPU
  boots. These used `AXIOM_NET_PORT=50201 /bin/bash tools/test-serial.sh CASE`.
- `/bin/bash tools/test-serial.sh exceptions` passed all ten boots on
  one CPU. With four CPUs, the first boot exited 35 at the early
  syscall NMI assertion on this branch and on base `f357ab4`.
  `delegate-end` passed on one CPU. With four CPUs the branch failed
  its early exit-settlement assertion. Four base runs exited 35 at
  different assertions about waking map or reserve waiters. Both cases
  still need work before they run with four CPUs.
- Eight wrong kernels failed their targeted checks in an isolated
  source copy. In release on QEMU 11.1.2 with one CPU and single-threaded
  TCG at `-icount shift=0,sleep=off`, the largest measured first and
  second object-lock bodies took 1,121 and 102 instructions. The final
  request look took 25 instructions. A four-CPU run measured 73 virtual
  instruction units around the peer nudge.
- `cargo fmt --all --check`, `/bin/bash tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh tests/compatibility/linux/*.sh`,
  and `git diff --check` passed.

## Free handle slot count

Complete. `HandleTable` now stores the count of `Slot::Free` entries in a
private `free` field instead of scanning the slot vector on every
`free_slots` and `has_free_slot` call. Every slot mutation passes through
one private helper, `set_slot`, which adjusts `free` only on transitions
into or out of `Slot::Free` and leaves retired slots uncounted. Public
signatures, behavior, and dependencies are unchanged.

Changed files

- `kernel/handle-table/src/lib.rs` adds the `free` field, routes every slot
  write (`insert`, `reserve`, `fill_reserved`, `cancel_reserved`, `close`,
  and `close_all`) through `set_slot`, updates `free_slots` and
  `has_free_slot` to read `free`, and adds a deterministic pseudo-random
  host test that compares `free_slots` and `has_free_slot` against a full
  scan after every operation, including delegation and slot retirement
  through `close` and `close_all`.

Decisions and limits

- `HandleTable::insert` and `HandleTable::reserve` still scan linearly from
  slot 0 to locate vacant slots. Those search paths were left unchanged.
- On QEMU 11.1.2 with one x86-64 vCPU, release, single-threaded TCG and
  `-icount shift=0,sleep=off`, the `linux-probe` 12-byte forwarded `write`
  dropped from 105,137 to 91,273 instructions on the first guest run and
  from 106,177 to 92,313 instructions across all 20 steady-state runs,
  saving 13,864 instructions per write. Both `free_slots` symbols were
  inlined in the release kernel.

Verification

- `tools/check-layout.sh`, `cargo fmt --all --check`, and
  `cargo test -p handle-table` (29 host tests) passed.
- Twelve single-transition mutations (constructors, `reserve`,
  `fill_reserved`, `cancel_reserved`, `insert`, `close` to free and to
  retired, `close_all` to free and to retired, and both `set_slot` count
  branches) each failed the pseudo-random host test.
- `cargo clippy --workspace --all-targets -- -D warnings` and the same
  check with `kernel/lint-all-cases` and all kernel test features passed.
- With `AXIOM_NET_PORT=50221`, `/bin/bash tools/test-serial.sh` passed
  `handles`, `limits`, `last-close`, `msg-call`, `smp-files` (1 and 4
  vCPUs), and `linux-io` in debug, and the same cases plus `linux-probe`
  with `--release` on QEMU 11.1.2.
- `git diff --check` passed.

## Linux I/O probe coverage

Complete. The I/O probe now checks fixed guard reservation, replacement
and release. It measures path and descriptor handling, complete stat
writes, directory cursor advancement after a partial fault, short
transfers, and split mapping protection.

The expected Linux frames were recorded on x86-64 QEMU. Record
comparisons use fixture properties and sort directory entries before
emitting them. The Axiom comparison records one additional line for an
oversized `writev` aggregate with an invalid first address range.
Axiom returns `EINVAL` after checking the aggregate first. Linux returns
`EFAULT` for the invalid range.

`/bin/bash tools/ci.sh checks` and `/bin/bash tools/ci.sh linux-reference`
passed. With `AXIOM_NET_PORT=50161` and `AXIOM_CPUS` set to 1 and 4,
`/bin/bash tools/test-serial.sh linux-io` passed in debug and with
`--release` on QEMU 11.1.2. All four boots exited 33. Ten mutations each
failed at their intended measurement.

## M43 Linux compatibility, step 11

Complete. The owned I/O probe compares named file, transfer and memory checks
with x86-64 Linux. Each of its four cases runs in a fresh guest.
The kernel checks resources and wait registrations after settlement.

Changed files

- `tests/compatibility/linux/` adds the I/O probe, its recipe, Linux
  reference frames and the two output lines affected by Axiom's
  protection policy. It captures signal information from the Linux
  fault probe.
- `tests/kernel/linux-server/`, `kernel/` and `tools/` run the
  `linux-io` suite through the existing fixture service and attach
  the probe and recipe on a private read-only disk.
- The startup probe checks entry `rdx`, distinct stack string and
  random-byte ranges, and clearing the FS base. Axiom verifies
  that the two live PIE placements are 4 MiB apart. The startup
  reference frames were recorded again on Linux.
- The fixture fetch retries transient failures within 90 seconds.
  Hosted jobs keep the fixture cache and disks under `RUNNER_TEMP`.
  CI keeps the applets in its required QEMU checks.
- The README, development guide, behavior matrix and forwarding
  ADR document the comparisons. No dependency or kernel ABI changed.

Decisions and limits

- Axiom checks complete mapping coverage before calling native
  protection. Linux can protect a prefix before returning `ENOMEM`
  for a hole. The Axiom difference list covers the resulting
  return and byte values. The Linux frame file records Linux as run.
- Linux terminates the unmapped-store probe with `SIGSEGV` and
  `SEGV_MAPERR`. Axiom reports a terminal memory fault for a write
  without a mapping. Both record address `0x18000000`. The Axiom
  profile ends the guest without Linux signal delivery.

Verification

- `/bin/bash tools/ci.sh checks` passed the workspace and kernel-feature
  lints, host tests, release image checks and notices.
- `/bin/bash tools/ci.sh linux-reference` passed 21 harness tests and all
  four Linux reference comparisons. The pinned Linux leg runs Alpine
  3.23.8 on x86-64 QEMU.
- With `AXIOM_NET_PORT=50161` and `AXIOM_CPUS` set to 1 and 4,
  `/bin/bash tools/test-serial.sh CASE` passed for `linux-io`,
  `linux-startup`, `linux-probe`, `linux-applets` and `tickets` on
  QEMU 11.1.2 and 8.2.2. The same cases passed with `--release` on
  QEMU 11.1.2. All 30 boots exited 33.
- Four I/O mutations changed descriptor order, short-read reporting,
  protection errors or the terminal address. Each triggered its named
  comparison failure. Reusing the same startup bias also failed.
- `git diff --check origin/main` passed.

The stop and cost cases are unstarted.

## M43 Linux compatibility, steps 9 and 10

Complete. Four pinned BusyBox cases and two runs of an owned startup
PIE match their Linux reference frames. The kernel checks resource and
wait registration counts after every guest.

Changed files

- `tests/compatibility/linux/` adds the startup probe, recipe and
  Linux frame vector. The probe reports entry stack, auxiliary vector,
  FS base and raw exit properties. The applet and write-exit vectors
  are unchanged.
- `tests/kernel/linux-launcher/` selects the executable, recipe and
  load bias. `tests/kernel/linux-server/` adds the comparison entry
  point and shares the fixture tree, VM ledger setup and frame writer
  with the owned probe test.
- `system/linux/server/` offers the port after worker readiness,
  reports an expired run deadline as a timeout and waits for
  settlement after a successful process end request. The launcher
  tests loss of the acceptance reader through a write-only duplicate.
  The probe's VM case exercises reservation, mapping into a
  reservation and unmapping.
- `kernel/Cargo.toml` and `kernel/src/` add the two test cases and
  constrain their foreign-process authority to the named test programs.
- `tools/` and `.github/workflows/ci.yml` build the test programs,
  attach read-only data disks, compare serial frames and remove the
  private fixture before CI saves caches. The forwarding ADR,
  behavior matrix, guides, invariants and READMEs describe the cases.
  No new dependency or kernel ABI was added.

Decisions and limits

- The startup cases use PIE biases 0x400000 and 0x800000. Linux
  chooses its own addresses. The probe compares properties of
  addresses and entropy at the point of observation.
- The four Axiom applet runs made 10, 23, 12 and 6 guest syscalls,
  in recipe order. The Linux counts are 10, 21, 12 and 6. Axiom's
  profile omits the vDSO, so `ls` tries `clock_gettime` and
  `gettimeofday`. Both return `ENOSYS` and the frames match.
- On QEMU 11.1.2 with one x86-64 vCPU, release, single-threaded TCG
  and `-icount shift=0,sleep=off`, one echo run took 1,600,952
  instructions from the foreign thread-start trap to the service
  observing settlement. Its six-byte write took 104,878 instructions
  from the trap to the resumed instruction.
- BusyBox stays in private local or job scratch. CI still fetches on
  a cache miss. Shared Rust caches and uploaded artifacts exclude
  the binary and disk. The probe and startup comparisons execute
  independently of that fetch.

Verification

- `/bin/bash tools/ci.sh checks` passed layout, formatting,
  ShellCheck, Cargo metadata and policy, workspace and per-case
  Clippy, host tests, release image, instruction checks and notices.
- `AXIOM_NET_PORT=50161 /bin/bash tools/test-serial.sh linux-probe linux-applets linux-startup tickets`
  and the same command with `--release` passed on QEMU 11.1.2.
  All boots exited 33. The legacy Linux probe ran 35 checks.
  `linux-applets` also passed on QEMU 8.2.2 on one vCPU.
- The standalone frame comparator matched the extracted serial
  streams for `probe`, `applets` and `startup`.
  `/bin/bash tools/ci.sh linux-reference` passed all 20 Python tests
  and matched the exact Linux frames for all three suites.
- Fourteen wrong changes in a source copy triggered their intended
  failures. A simulated fixture outage failed `linux-applets` before
  boot and `linux-probe` still passed. The copy was removed.
- The six-byte write probe replay reproduced 103,195 instructions on
  the earlier service. The three highest instruction counts were in
  the IPC free-handle-slot scan, user page-table lookup and wait
  resumption. The source copy was removed.
- `git diff --check` passed.

The Linux I/O and VM probe step is unstarted.

## M43 Linux compatibility, steps 7 and 8

Complete for the owned probe. A ring-3 launcher checks the Linux ELF
and plans the initial stack before creating the guest. The service
validates the handoff, answers the start report and runs the source-built
probe. The probe checks that a write from unmapped memory returns
`EFAULT`, then emits its line and exits with code 37.

Changed files

- `system/linux/server/` adds the handoff, lifecycle control, fault-port
  worker, ticket copies and native VM adapter. `tests/kernel/linux-server/`
  owns the probe binary and fixture. The probe uses the core dispatcher and
  records initial ELF, stack and guard mappings in the VM ledger.
- `tests/kernel/linux-launcher/` adds the program-file reader, start
  planner integration, mapping and handoff. It uses the shared recipe
  for the executable path, arguments and environment. The kernel test
  checks outcomes and resources after both native programs settle.
- `kernel/Cargo.toml`, `kernel/src/process/mod.rs` and
  `kernel/src/tests/` wire the test feature and grant foreign creation
  authority only to the named test programs.
- The workspace manifests, `tools/build-image.sh`, `tools/programs.sh`,
  `tools/qemu-env.sh` and `tools/test-serial.sh` build the programs and
  mount a source-built probe on a read-only FAT32 volume. The runner
  compares the serial frames with the Linux reference. The new crates
  use existing workspace dependencies.
- The architecture, design, invariants, development guide and README
  record the case and the implementation limits.

Decisions and limits

- Control owns the process handle and settlement. A native worker handles
  the fault port, guest copies and VM operations while the guest is
  stopped. The service associates the address-space handle with the guest
  through the private launcher channel because only the process handle
  exposes a process label.
- The service builds its read-only tree from the same recipe and captures
  both output streams. The BusyBox comparison is unstarted. Native stop
  requests need `fault_stop`. An administrative deadline ends the guest
  during handoff or an in-flight operation. Control receives a pending
  worker result before settling the run. Setup or transport errors take
  the same cleanup path as successful runs.
- Control keeps the sole receiver handle open through worker join. An
  unexpected worker return is reported as worker loss. Malformed offers are drained and
  each transferred process with settlement rights is ended and observed.
  The kernel checks that control waits for worker return. It compares
  frame, thread, heap, object and handle counts after a warmup and 20
  more runs inside one live service and launcher.
- Before these cleanup changes, a release run on QEMU 11.1.2 with one
  x86-64 CPU and TCG with `-icount shift=0,sleep=off` counted 248,469 instructions
  from the native thread-start trap to guest entry. A six-byte write
  took 103,195 instructions from the Linux trap to the resumed
  instruction. The counts include Axiom's kernel and native service.
  The release test service was 153,488 bytes and 38 load pages. The
  launcher was 73,136 bytes and 18 load pages.

Initial verification

- `tools/ci.sh checks` passed format, layout, ShellCheck, Cargo metadata
  and dependency checks, workspace and per-case Clippy, program and
  ARM64 Clippy, host tests and release-image checks.
- `AXIOM_NET_PORT=50161 /bin/bash tools/test-serial.sh linux-probe tickets tickets-negative delegate-spawn spawn`
  passed on QEMU 11.1.2. The same command with `--release` passed.
  `linux-probe` also passed in debug on QEMU 8.2.2. Every case ran on
  one CPU. The reference harness passed all 20 Python tests.
- Eleven deliberate failures in a temporary copy caused their expected
  QEMU assertions to fail. The copy was removed. `git diff --check`
  passed.

Cleanup and deadline verification

- `/bin/bash tools/ci.sh checks` passed, including per-case Clippy,
  host tests and release-image checks.
- `AXIOM_NET_PORT=50121 /bin/bash tools/test-serial.sh linux-probe tickets tickets-negative delegate-spawn`
  passed on QEMU 11.1.2 in debug and with `--release`. The debug
  `linux-probe` also passed on QEMU 8.2.2. Both emulators ran the probe's
  34 checks on one vCPU and matched its reference frames.
- Twenty-four deliberate faults in a temporary source copy triggered
  their expected QEMU assertions. These included dropped process handles
  during rejection, premature receiver closure and worker detachment.
  `git diff --check` passed.

## M39 several CPUs, step 6c

Complete. The x86-64 scheduler runs user threads on all started CPUs. Secondary CPUs switch to private
kernel-root idle stacks when they have nothing ready. The boot CPU also
runs the kernel thread and advances the global clock. A switch saves user
registers and leaves the old stack before releasing its claim.

- `kernel/src/scheduler/` and `kernel/src/arch/x86_64/cpu_start.rs` join
  secondary CPUs to the shared scheduler and idle mask. Existing local
  ticks preempt and charge each CPU's own user thread.
- The guest cases under `kernel/src/tests/` check four-CPU startup and
  execution, register preservation across migration, nudges, cross-CPU
  calls, a migrating unmap, file turns and reboot, ticket order, and port
  withdrawal during a real root switch. The cases use the existing ABI.
- `tools/test-serial.sh` adds dedicated multicore boots and keeps one CPU
  as the default for cases without a fixed topology. `tools/run-qemu.sh`
  defaults to four x86-64 CPUs. The architecture, development guide,
  design, invariants, and scheduling record describe the change.

Checks

- `tools/ci.sh checks` passed workspace and all-feature Clippy, ARM64
  Clippy, the host workspace tests including 36 cpu-state tests, layout,
  formatting, ShellCheck, and the release image and notice checks.
  The final IPC idle handshake also passed targeted workspace Clippy.
- With `AXIOM_NET_PORT=50181` on QEMU 11.1.2, the one-CPU regression
  command passed 14 cases over 36 boots. It used `sched spawn threads
  futex waitset timers fpu-preempt tickets exceptions delegate-end
  last-close stop smp-holds cpu-start`. The startup case keeps its fixed
  topologies. Its scheduler preemption check is in `sched`.
- `tools/test-serial.sh --release smp smp-ipc smp-unmap` passed 12
  boots. On QEMU 8.2.2, `tools/test-serial.sh smp smp-ipc` with
  `AXIOM_TEST_TIMEOUT=240` passed three boots. The standard interactive
  launcher reported four CPUs, ran `hello`, and rebooted.
- The six new multicore boots each passed ten consecutive debug runs.
  The earlier series exposed a race in the test placement, which now
  changes under the scheduler lock. The final IPC handshake also
  passed in release and on QEMU 8.2.2. All twelve wrong-kernel variants
  failed as expected, including both IPC nudge omissions after the
  tests began holding the CPUs past their last empty idle look.
- `tools/test-serial.sh cpu-start-late cpu-start-no-frame` passed four
  debug boots. The two `serial-input` boots also passed.

The earlier single-CPU cases still exercise the synthetic idle-edge,
thread-creation, console, and marked file-turn combinations. The broader
four-CPU suite, timing measurements, and CI budget are unstarted.

## M43 Linux compatibility, step 4

Complete. Extended `system/linux/core` (`linux-core`) with the `FileProvider`
boundary and in-memory read-only `FixtureTree`, byte-path resolution with
rooted `..`, open-file descriptions with access mode, byte offset and directory
cursor, bounded descriptor and open-file limits with `FD_CLOEXEC`, the null
device, a single `ByteSink` output adapter with `OutputStream` selection and
`CaptureSinks`, the 8,192-byte all-or-nothing `GuestMemory` copy trait, x86-64
Linux wire records (`stat`, `linux_dirent64`, `iovec`) with zeroed padding, and
x86-64 Linux system-call decoding and synchronous dispatch for the first guest
profile. Extracted the bounded version-1 fixture recipe parser into its own
`no_std` workspace crate `tests/compatibility/linux/recipe` (`linux-recipe`) so
the host replay and future canary share it while core receives a built tree.
`decode_syscall` normalizes the syscall selector to the low 32 bits of `rax`
before x32 bit-30 classification and table dispatch and rejects `int 0x80`,
x32 numbers, and unassigned numbers with `ENOSYS`. Both `GuestCopyError` and
`CallOutcome` distinguish guest access refusal (`EFAULT`), confirmed target end
(`TargetEnded`), and unconfirmed or broken ledger/copy state
(`Abort(AbortReason)`).

Changed files

- `system/linux/core/src/errno.rs` expands `Errno` with the Linux x86-64 error
  numbers returned by file and I/O calls.
- `system/linux/core/src/lifecycle.rs` and
  `docs/adr/0064-forwarding-linux-system-calls.md` document the Axiom
  worker-loss contract (process-wide fault/panic termination under ADR 0059,
  voluntary loss outside shared locks, ending hanging native calls via
  `process_end`, control-thread ownership of surviving state) and clarify raw
  `writev` range checks.
- `system/linux/core/src/memory.rs` adds `MemoryLedger::bounds` so
  `arch_prctl(ARCH_SET_FS)` and raw I/O range checks use the ledger's guest
  address limit without duplicating bounds state.
- `system/linux/core/src/guest_memory.rs` defines `GuestMemory` (1 to 8,192
  bytes, all or nothing), `GuestCopyError`, page-boundary partial copy helpers,
  and page-by-page guest C-string reading up to `PATH_MAX`.
- `system/linux/core/src/records.rs` defines explicit-layout x86-64 `LinuxStat`
  (144 bytes), `LinuxDirent64` (8-byte aligned), `LinuxIovec` (16 bytes), and
  Linux ABI constants with zeroed padding.
- `tests/compatibility/linux/recipe/` (`Cargo.toml`, `src/lib.rs`,
  `src/tests.rs`) and workspace `Cargo.toml` own and test the bounded version-1
  fixture recipe parser against `applets.recipe` and `probe.recipe`.
- `system/linux/core/src/files.rs` implements `FileProvider`, `FixtureTree`
  (`new`, `add(TreeEntry)`, `set_cwd`), `resolve_path`, single-description
  `FdTable` with separate open-file limit, `OutputStream`, `ByteSink`,
  `BoundedSink`, and `CaptureSinks`.
- `system/linux/core/src/calls.rs`, `system/linux/core/src/calls/tests.rs`, and
  `system/linux/core/src/lib.rs` implement syscall decoding, `GuestState`,
  `CallContext`, `dispatch_syscall`, BusyBox applet and `write-exit` replays
  reading the shared recipes and expected frames from
  `tests/compatibility/linux/`, per-call error precedence, trait-contract and
  table-limit tests, partial transfers with immediate cursor updates before
  terminal fallback errors, and a fixed-seed randomized differential test
  against an independent I/O and dirent64 oracle.
- `tests/compatibility/linux/behavior.md`, `docs/ARCHITECTURE.md`, and
  `docs/status.md` record narrow profile policies, crate ownership, and
  verification.

Decisions and limits

- No external dependency was added (`linux-recipe` has no dependencies;
  `linux-core` depends on workspace crates `abi` and `elf-check`, with
  `linux-recipe` as a dev-dependency).
- `GuestState` owns one reusable 8,192-byte heap scratch buffer so 1,024-entry
  `writev` descriptor snapshots finish in at most two guest copies and
  `getdents64` builds one bounded batch without a second allocation.
- `read`, `write`, and `writev` validate raw user ranges arithmetically after
  fd and mode checks before capping or early returns; `open` validates
  `O_CREAT|O_DIRECTORY`, `O_PATH`, and access mode 3 (`EINVAL`) before copying
  the pathname and rejects empty paths (`ENOENT`) before checking descriptor
  capacity; `getdents64` uses a signed 32-bit record budget and advances the
  cursor after each copied record; `sendfile` checks `count > SSIZE_MAX`
  (`EINVAL`) after `in_fd` validation and before checking `out_fd`.
- Narrow policies documented in `tests/compatibility/linux/behavior.md`:
  `open` refuses `O_PATH` and access mode 3 with `EINVAL`; `sendfile` refuses
  non-null explicit offsets, `O_APPEND` output, and non-regular inputs with
  `EINVAL`; `mmap` treats unreadable descriptors as `EBADF` and readable
  fixture descriptors as `ENODEV`; `ioctl` returns `ENOTTY` for valid non-TTY
  descriptors without writing to guest memory.
- `dispatch_syscall` enforces the `FileProvider::read_at`,
  `FileProvider::dir_entry`, and `ByteSink::write` contracts, returning `EIO`
  (or the already committed prefix) if an adapter exceeds the offered slice or
  supplies an invalid directory entry name.
- Native server integration and Axiom QEMU runs remain outside this step.

Verification

- `tools/check-layout.sh`, `cargo fmt --all --check`, `git diff --check`, and
  `cargo deny check` passed.
- `cargo clippy -p linux-core -p linux-recipe --all-targets -- -D warnings`,
  `cargo clippy -p linux-core -p linux-recipe --target x86_64-unknown-none -- -D warnings`,
  and `RUSTDOCFLAGS="-D warnings" cargo doc -p linux-core -p linux-recipe --no-deps`
  passed with zero warnings.
- `cargo test -p linux-core -p linux-recipe` passed 36 unit tests and 3
  allocation tests in `linux-core` plus 2 unit tests in `linux-recipe` in
  0.05 s on arm64 macOS.
- `cargo miri test -p linux-recipe` (2 tests),
  `cargo miri test -p linux-core --test commit_alloc` (3 tests),
  `cargo miri test -p linux-core start::tests` (4 tests), and
  `cargo miri test -p linux-core --lib calls::tests` (8 tests) all passed with
  zero errors.
- Thirteen targeted wrong-code mutations covering raw user-range checks,
  `writev` zero-length vector range checks, `open` flag and empty-path
  precedence, `O_PATH`, 32-bit syscall selector masking, signed `getdents64`
  count, `sendfile` `SSIZE_MAX` order, per-record `getdents64` cursor commit
  before terminal fallback errors, `O_CLOEXEC`, `..` inode identity, dirent
  alignment padding, and `ByteSink` over-reporting each failed the expected
  tests in temporary copies under `target/tmp`, which were then deleted.

The next step, native server integration, remains unstarted on this branch.

## M39 several CPUs, step 6b follow-up

Complete. An access confirmation defers its diagnostic when the receiver is
contended before the first UART byte. After output starts, the bounded writer
finishes the line using the receiver lock. The confirmation loop uses its
existing retry on a later tick.

- `kernel/src/arch/x86_64/serial.rs` and `kernel/src/console/mod.rs` return
  receiver contention to the caller. UART fixtures live in
  `kernel/src/arch/x86_64/serial/testing.rs`.
- `kernel/src/tests/serial_input.rs` and the scheduler test hooks check the
  idle-mask wake, publication before notification, both stages of diagnostic
  output, stale wait-set bits, and error preservation through a kernel
  breakpoint. `tools/test-serial.sh` checks the resulting output.
- The architecture interface and invariant A5 describe the source-lock
  precondition for a returning kernel breakpoint.

Checks

- `cargo clippy --workspace --all-targets -- -D warnings` passed for the
  default build, 88 QEMU test features individually, and their combined
  build with `kernel/lint-all-cases`. Formatting, layout, ShellCheck, and
  the whitespace check passed.
- With `AXIOM_NET_PORT=50141` on QEMU 11.1.2,
  `tools/test-serial.sh serial-input udev-negative breakpoint smp-unmap`
  passed 4 cases over 12 boots. `tools/test-serial.sh --release serial-input`
  passed both boots.
- Three debug runs of `tools/test-serial.sh serial-input` with QEMU 8.2.2
  and `AXIOM_TEST_TIMEOUT=240` passed six boots, including all three panic
  exits.
- Six wrong kernels failed as expected. The restored copy passed both
  `serial-input` boots and produced an identical initramfs.

## M39 several CPUs, step 6a

Blocked on ext4 guest coverage. The x86-64 kernel changes and their FAT32
and console checks passed. The kernel mounts FAT32 at `/disk`, and the
serial runner has no ext4 case. The ext4 host writer and its crash tests passed.

- `kernel/src/console/`, `kernel/src/arch/x86_64/cpu_start*`, the reaper,
  and service diagnostics use a bounded ring for kernel lines. The console
  owner drains records between whole writes. The shell waits for its own
  output. The panic owner drains pending records without a lock.
- `kernel/src/scheduler/`, `kernel/src/objects/`, `kernel/src/ipc/`,
  `kernel/src/arch/x86_64/paging/`, and `kernel/src/devices/registry.rs`
  advance eligible reaper and reset work during kernel waits. Device
  withdrawal polls for confirmation between rounds. An explicit last
  device close still confirms its own port withdrawal.
- `kernel/src/syscall/fs.rs`, `kernel/src/filesystem/turn.rs`, and
  `system/filesystem/{fat32,vfs}/` keep the file turn through disk handovers
  during growth. The old size stays visible until publication. A mark or
  ordinary error cancels the detached chain in cleanup turns. An active
  chain keeps the volume unclean through other syncs.
- `kernel/src/tests/`, the FAT32 host tests, and `tools/test-serial.sh`
  cover the ring, panic output, a shell wait beside process exit, reset
  progress during a disk wait, and FAT32 staging and cancellation. ADR 0062,
  the invariants, architecture, design, and README describe these changes.
  The syscall ABI and dependencies stay the same.

Verification

- `tools/ci.sh checks` passed with the shared test lock and
  `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`. It checked workspace
  Clippy and every test feature, including the combined feature set. ARM64
  Clippy passed for the ordinary kernel and the three test configurations.
  The host suite passed, including 36 FAT32 tests, 29 VFS tests, and 269
  ext4 unit tests alongside the ext4 integration tests.
- With `AXIOM_NET_PORT=50121` on QEMU 11.1.2, the debug run
  `tools/test-serial.sh boot shell services panic smp-files smp-lock smp-unmap
  udev-negative udev-reset fs fat-write cpu-start smp-holds` passed
  13 cases over 46 boots. `tools/test-serial.sh --release smp-files
  udev-negative` passed both cases.
- On QEMU 8.2.2 with a 240-second deadline, `tools/test-serial.sh smp-files
  udev-reset` passed both cases. A separate attempt at `udev-negative` on
  that version reached the serial-burst fixture and timed out.
- A release probe grew a 512 KiB FAT32 file with 512-byte clusters on QEMU
  11.1.2. It compared the previous single turn with the longest of 1,026
  staged turns. With the host 94.87% idle before the run, the three samples
  fell from 163–193 million TSC ticks to 0.56–0.99 million.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and `git diff --check`
  passed.

Known limits

FAT32 cannot return clusters if the device refuses the cleanup writes.
It leaves the disk unclean for offline checking. A seek-past-end write
can zero nearly 4 GiB in one disk turn under FAT32's file size limit. A
panic that halts a UART writer can leave partial bytes from the record it
was sending. Secondary CPU user scheduling has not started.

### Fix round 1

The fixes are complete on the tree joined with the serial receiver and
interface 1.25. FAT32 completes a deferred sync when the last staged growth
ends and no ordinary write is left to sync. The filesystem owns the resize
loop. A truncate that changes the file marks the open description written.
The console truncates overlong diagnostics at a UTF-8 boundary, counts a
rejected device report once, and reports pending losses on panic. ADR 0062
lists the remaining single-turn disk bounds.

- `tools/ci.sh checks` passed, including workspace and ARM64 Clippy and the
  host suite with 39 FAT32, 29 VFS, and 269 ext4 unit tests.
- On QEMU 11.1.2 with `AXIOM_NET_PORT=50121`,
  `tools/test-serial.sh boot shell services panic smp-files smp-lock smp-unmap
  udev-negative udev-reset fs fat-write cpu-start smp-holds serial-input tickets`
  passed 15 cases over 49 boots. `tools/test-serial.sh --release smp-files
  udev-negative` passed both cases.
- On QEMU 8.2.2, `smp-files`, `udev-reset`, and `serial-input` passed.
  `udev-negative` passed after the wrapper relayed the Mac FIFO through
  Docker stdin. With the original wrapper, the burst stayed in the Mac FIFO
  and the guest wait timed out.
- All 11 wrong-change trials failed their intended checks. The ext4 guest
  leg remains blocked. The ext4 host tests passed.

## M43 Linux compatibility, steps 5 and 6

Complete. The Linux ELF policy checks static x86-64 executables and static
PIEs at a supplied bias. It validates the in-memory program header table and
the file ranges and write destinations of REL, RELA and RELR relocations.
The initial stack planner supplies the entry, aligned stack pointer, payload,
and stack and guard ranges. Native and Linux segments use the same mapper.

Changed files

- `system/process/elf-check/src/` shares ELF envelope and load-range
  validation with the native policy and checks Linux-specific headers and
  relocation metadata. The tests build their own ELF files.
- `system/linux/core/src/` adds the stack planner and tests for the exact
  initial bytes, stack placement and input limits. `system/linux/core/Cargo.toml`
  and `Cargo.lock` add the workspace dependency on `elf-check` for checked
  load facts. No external dependency was added.
- `system/process/process-builder/src/` shares zeroed backing allocation,
  writable alias initialization, alias removal and the final segment map.
  Host tests inject failure at each mapper step.
- `docs/ARCHITECTURE.md`, `docs/DESIGN.md`, `docs/invariants.md`, and the
  Linux system call forwarding design describe the two policies and the
  launcher's ownership of an unpublished process.

Decisions and limits

- The initial payload cap is 128 KiB including pointers and padding. The
  stack layout also reserves the 128-byte red zone below the entry pointer.
- The guest applies its own relocations. RELRO enforcement and the foreign
  launcher that applies the start plan remain pending.

Verification

- `cargo fmt --all --check`, `tools/check-layout.sh`, `git diff --check` and
  `cargo deny check` passed.
- `cargo test -p elf-check -p process-builder -p linux-core --quiet` passed
  91 tests. The two focused stack tests passed with
  `cargo miri test -p linux-core start::tests`. Twenty-five temporary
  mutations each failed the selected test.
- `cargo clippy -p elf-check -p process-builder -p linux-core --all-targets -- -D warnings`
  and the same command with `--target x86_64-unknown-none` in place of
  `--all-targets` passed. Clippy for `user-delegate-spawn` passed with
  `--all-targets`, the program target settings in `tools/programs.sh`, and
  `-- -D warnings`.
- `RUSTDOCFLAGS="-D warnings" cargo doc -p elf-check -p process-builder -p linux-core --no-deps`
  and `RUSTDOCFLAGS="-D warnings" cargo doc -p process-builder --target x86_64-unknown-none --no-deps`
  passed.
- `AXIOM_NET_PORT=50101 /bin/bash tools/test-serial.sh delegate-spawn spawn`
  and `AXIOM_NET_PORT=50101 /bin/bash tools/test-serial.sh --release delegate-spawn`
  passed on QEMU 11.1.2. These cases exercise the native start paths.

The Linux policy now refuses load segments with no read, write or execute
permissions and requires 8-byte alignment for the program header table.
It checks TLS templates independently of load-bias alignment. Stack tests
cover empty vectors, odd word counts and NUL in all three string inputs.
The merged host checks passed 103 tests. Focused Miri runs passed 9 ELF
and 4 stack tests. Four temporary mutations each failed the selected test.

The foreign launcher and worker remain unstarted.

## M43 Linux compatibility, steps 2 and 3

Complete. Added the host-tested `no_std` crate `system/linux/core` (`linux-core`)
with the single-thread guest lifecycle model and the guest virtual-memory ledger,
both operating under one synchronous control/worker path. Inside the service, a
control thread owns `GuestLifecycle`, the guest process handle, and all
surviving effects (stop replies, revocations, `EndProcess`, resource release,
and final outcome reporting) while a worker thread runs only port and ticket
operations; before acceptance, the launcher keeps an `ADMIN | READ` handle and
drops it once the service accepts ownership. `GuestLifecycle` handles open
pre-handoff creation (deferring `EndProcess` until a guest is confirmed to exist
and finalizing immediately if none was created), `LauncherLost` (finalizing at
once while keeping any earlier cause when the handoff channel closes with no
handle, relying on last-handle and fault-port teardown and service settlement),
bounded stop holds, caller joining and cancellation, empty pending-hold
drainage, marked-report holding, next-hold chaining, serialized administrative
ends, staged exit confirmation (preserving an in-flight `EndThread` exit byte
across `WorkerLost` so native reason 1 code 0 still confirms it), target-ended
and abort teardown, port closure, and terminal settlement without holding native
handles or allocating heap memory. `MemoryLedger` drives `brk`, `mmap`,
`munmap`, and `mprotect` synchronously through `VmExecutor`, recording only
confirmed native effects without allocating after native success and closing
with `TargetEnded` (confirmed end) or `LedgerBroken` (drift or unknown liveness,
causing handler abort and an idempotent `EndProcess`). It enforces W+X refusal,
read promotion, `mmap` validation order, one-page fixed `PROT_NONE` guards,
exact split preflight, retained backing accounting, deferred monotone four-level
page-table accounting charged on first access, and shared partial unmap handling
for `munmap` and shrinking `brk`.

Changed files

- `system/linux/core/Cargo.toml`, `system/linux/core/src/lib.rs`, and
  `system/linux/core/src/errno.rs` define the workspace crate, `no_std` and
  untrusted-input lints, and shared Linux error numbers.
- `system/linux/core/src/lifecycle.rs` and `system/linux/core/src/lifecycle/tests.rs`
  implement `GuestLifecycle`, ABI fault-report decoding, bounded caller sets,
  named lifecycle tests, and fixed-seed randomized tests against an independent
  native-port fixture with fixture-side expected outcomes and control-before-worker
  batch ordering checks.
- `system/linux/core/src/memory.rs`, `system/linux/core/src/memory/types.rs`,
  `system/linux/core/src/memory/page_tables.rs`, `system/linux/core/src/memory/tests.rs`,
  and `system/linux/core/tests/commit_alloc.rs` implement `MemoryLedger`, typed
  addresses, spans, permissions, deferred monotone page-table accounting, named
  VM tests, counting-allocator post-ack commit checks, and fixed-seed
  differential checks against an independent page-array oracle comparing native
  requests and bidirectional backing identities.
- `Cargo.toml`, `Cargo.lock`, `docs/ARCHITECTURE.md`, and
  `docs/adr/0064-forwarding-linux-system-calls.md` register the crate, document
  its ownership, and specify pre-handoff `ADMIN | READ` launcher retention,
  `LauncherLost` teardown safety, and in-service control-thread effect delivery.

Decisions

- No external dependency was added (`linux-core` depends only on `abi`).
- Every `Effects` batch places all control-thread effects before at most one
  worker-thread effect (`RequestStop`, `DispatchEvent`, or `Answer`) so accepted
  replies and revocations survive worker loss.
- `MemoryLedger` pre-reserves all vector capacity before invoking `VmExecutor`
  and commits via in-place `drain` and `insert` with zero post-ack allocations.
- Page-table frames are charged when access is first granted (accessible maps or
  accessible `mprotect`) and stay charged until teardown, matching kernel
  `prepare_user_range`.
- `VmExecError` and `VmOutcome` separate `TargetEnded` (confirmed end, passive
  settlement) from `LedgerBroken` (drift or unknown liveness, handler abort that
  emits an idempotent `EndProcess`), with unexpected `AxiomError` values mapping
  to `LedgerBroken`.

Verification

- `tools/check-layout.sh`, `cargo fmt --all --check`,
  `cargo metadata --format-version 1 --no-deps`, `cargo deny check`, and
  `git diff --check` passed.
- `cargo clippy -p linux-core --all-targets -- -D warnings`,
  `cargo clippy -p linux-core --target x86_64-unknown-none -- -D warnings`, and
  `RUSTDOCFLAGS="-D warnings" cargo doc -p linux-core --no-deps` passed with
  zero warnings.
- `cargo test -p linux-core` passed all 27 host tests (24 unit tests plus 3
  counting-allocator integration tests) in 0.05 s on arm64 macOS.
- `cargo miri test -p linux-core` passed all 27 tests in 21 s wall time (with
  reduced randomized counts under `cfg(miri)`).
- 5 targeted wrong-code mutations covering post-ack commit allocation,
  `LauncherLost` settlement and first-cause retention, held-reply emission, and
  control-before-worker batch order each caused the expected tests to fail in
  temporary copies that were then deleted.
- Syscall dispatch, fixture files, initial stack planning, native server
  integration, multi-thread guest routing, file-backed mappings, and QEMU runs
  remain unverified and out of scope for this step.

The next step, syscall dispatch and fixture files in `system/linux/core`,
remains unstarted.

## M39 several CPUs, step 6b

Complete. One IRQ-safe COM1 receiver lock serializes ownership, the delivery
count and wait-set bit, UART receive registers, and saved errors across CPUs.
The return drain and interrupt handler publish console bytes through the
same producer. Return wakes the kernel executor and one idle scheduler CPU
after publishing bytes and releasing the receiver. Transmit polling preserves
line errors during live diagnostics. Panic output uses raw UART polling.

Changed files

- `kernel/src/arch/`, `kernel/src/synchronization/`, and
  `kernel/src/objects/device.rs` coordinate the receiver, the source lock
  and its rank check, and the handoff in the object hold. COM1 uses the
  existing ticket lock and mediated port ABI.
- `kernel/src/console/` publishes through the serialized producer.
  `kernel/src/scheduler/idle.rs` adds a test gate at the halt.
- `kernel/Cargo.toml`, `kernel/src/tests/`, the x86-64 test hooks, and
  `tools/test-serial.sh` exercise claim, close, and transmit polling on a
  secondary idle stack, the boot CPU's COM1 handler, and reader wakeup.
- The README, architecture, design, invariants, and ADRs 0060 and 0062
  describe the source lock, errors, panic reporting, and input delivery.

Checks

- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh`, and `git diff --check` passed.
- `cargo clippy --workspace --all-targets -- -D warnings` passed for the
  default build, all 88 QEMU test features individually, and all of them
  together with `kernel/lint-all-cases`. The ARM64 kernel passed
  `cargo clippy -p kernel --target aarch64-unknown-none-softfloat -- -D warnings`
  in the default, `qemu-test`, `test-breakpoint`, and `test-panic` builds.
- `cargo test -p cpu-state` passed 36 tests. The standalone transmitter
  policy built with `rustc --edition 2024 --test -D warnings` and passed
  both tests.
- On QEMU 11.1.2 with `AXIOM_NET_PORT=50141`,
  `tools/test-serial.sh serial-input apic shell input userland udev-restart
  udev-negative disk fat-write persist editor service ping smp-lock
  cpu-data exceptions cpu-start smp-unmap panic` passed 19 cases over 67
  boots. `tools/test-serial.sh serial-input breakpoint smp-lock` passed
  after the final fixture refinement. `tools/test-serial.sh --release
  serial-input udev-negative` passed 2 cases over 3 boots.
- On Ubuntu 24.04 QEMU 8.2.2 with `AXIOM_TEST_TIMEOUT=240`,
  `tools/test-serial.sh serial-input panic breakpoint` passed the standalone
  panic and breakpoint cases. The runner timed out on the three-CPU boot
  of `serial-input`. The guest log contained its panic report. A retry of
  `tools/test-serial.sh serial-input` passed both boots.
- `tools/test-serial.sh serial-input` rejected seven deliberately broken
  kernels. The tests caught a lost signal, reordered bytes, errors missing
  from a byte and leaking to a different owner, a handler entering mid-pulse,
  a reader left asleep, and panic waiting for the receiver lock. Both
  restored boots passed and the restored initramfs matched the clean build.

Limits and next step

The boot CPU still runs all user threads. The secondary idle stacks exercise
the receiver operations, with line errors injected in QEMU. Real UART
hardware, KVM, and hosted CI remain unverified. Secondary user scheduling
has not started in this branch.

## M42 exceptions, step 5b

Complete. On x86-64, foreign processes can now enter the kernel through the
`syscall` instruction in addition to `int 0x80`. Each CPU has its own 32-byte
entry stub in `IA32_LSTAR` and its own cache-line-aligned stack block updated
beside `TSS.RSP0` on every switch. The stub saves the untrusted user `rsp` and
switches to the running thread's kernel stack before pushing any word, builds
the common 22-word `Frame` without `swapgs` or `gs`-relative memory access, and
returns through the single `iretq` of E5. `IA32_FMASK` clears `TF`, `IF`, `DF`,
`IOPL`, `NT`, `RF`, and `AC` before the first instruction of the stub. Foreign
threads report `EVENT_SYSCALL` with detail `SYSCALL_INSTRUCTION` (0); native
threads receive an invalid-instruction fault (class 3, vector 6) naming the
two-byte `0f 05` opcode (`rcx - 2`, without prefix bytes) with `rcx` and `r11`
left as the CPU changed them.
Secondary CPU bring-up compares `IA32_STAR`, `IA32_FMASK`, and `EFER` across
CPUs while keeping per-CPU `IA32_LSTAR`. ABI version stays 1.24.

Changed files

- `kernel/src/arch/x86_64/entry.rs`, `gdt.rs`, `user.rs`, `mod.rs`, and
  `cpu_start.rs` implement the eight per-CPU `syscall` stubs, per-CPU
  `SYSCALL_STACKS` updated in `set_kernel_entry_stack`, `IA32_STAR`/`IA32_FMASK`/
  `IA32_LSTAR`/`EFER.SCE` setup in `entry::set_registers`,
  `user::syscall_instruction` (foreign forwarding and native `#UD` reporting),
  `entry-stack` counters, and `IA32_STAR`/`IA32_FMASK` equality checks across
  CPUs. `kernel/src/scheduler/mod.rs` exposes `current_kernel_stack` for
  `test-tickets` and `test-tickets-negative` release builds.
- `kernel/src/arch/x86_64/testing.rs`, `testing/exceptions.rs`,
  `cpu_start/testing.rs`, `kernel/src/tests/tickets.rs`, `tickets_negative.rs`,
  `exceptions.rs`, `tests/kernel/threadtest/src/bin/foreign_service.rs`, and
  `tools/test-serial.sh` extend `tickets`, `tickets-negative`, `exceptions`,
  `cpu-start`, and `cpu-start-late` to cover 100 `syscall` calls, two
  alternating foreign threads with `entry-stack` verification, the full trap
  matrix with ring-3 `TF`/`NT`/`AC`/`DF` and last-bytes checks, an NMI before
  the `syscall` stub switches stacks, per-CPU `IA32_LSTAR` checks across all 8
  CPUs, and a controlled `syscall` probe with an unmapped stack pointer on
  CPU 1.
- ADRs 0044, 0050, and 0062, `docs/invariants.md`, `docs/ARCHITECTURE.md`,
  `docs/DESIGN.md`, `docs/DEVELOPMENT.md`, and `README.md` record the `syscall`
  entry, emulator limits, and measurements.

Decisions and limits

- No new dependency was added and ABI version stays 1.24 (`SYSCALL_INSTRUCTION`
  was already defined in ABI 1.24 and native `syscall` still reports `#UD`).
- When `CPUID` leaf `0x8000_0001` EDX bit 11 is absent, `entry::set_registers`
  leaves `EFER.SCE` cleared and skips the `syscall` MSRs so `syscall` remains
  `#UD` without faulting on boot.
- Native `syscall` subtracts the 2-byte `0f 05` opcode length from `rcx` so the
  fault names the `0f 05` bytes without reading user memory (for a prefixed
  instruction such as `48 0f 05`, it names `0f 05` rather than the prefix).
- Measured on x86-64 QEMU 11.1.2 on the 16,384-byte kernel stack: foreign
  `syscall` used at most 5,064 bytes in debug with debug info (`DEBUG=2`,
  `tickets`) and 1,832 bytes in release (`tickets-negative`; 1,768 bytes in
  `tickets`); native `syscall` `#UD` used at most 5,352 bytes in debug
  (`DEBUG=2`, `tickets-negative`) and 1,928 bytes in release (`tickets-negative`).
  Under `-icount shift=0,sleep=off` (release, 99 round trips), one forwarded
  call makes 4 kernel entries, 2 thread switches, and 2 address-space switches,
  taking 14,902 guest instructions for `int 0x80` and 14,913 for `syscall`.
- Limits: secondary CPUs do not schedule user threads yet, so secondary-CPU
  `syscall` execution is verified by a controlled kernel probe on CPU 1 rather
  than ring-3 user threads. Real Intel and AMD hardware, KVM, SMAP, hardware
  NMIs during the first stub instructions, and QEMU 11.1.2's unconditional `DF`
  clearing on `syscall` (even without bit 10 in `IA32_FMASK`) remain outside
  emulation; `exceptions` reads `IA32_FMASK` directly. Ticketed memory copies
  (step 5c) and `fault_stop` (step 6) are not started.

Verification

- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh`, and `git diff --check` passed.
- Workspace Clippy (`cargo clippy --workspace --all-targets -- -D warnings`),
  all kernel test features together with `kernel/lint-all-cases`, individual
  feature Clippy for changed cases, the program Clippy step of `tools/ci.sh`,
  and ARM64 kernel Clippy (default, `qemu-test`, `test-breakpoint`,
  `test-panic`) passed.
- `cargo test -p abi -p fault-port -p cpu-state -p user-runtime` passed 192 host
  tests (103 ABI, 55 fault-port, and 34 cpu-state; `user-runtime` built with
  0 host tests).
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel` passed.
- On x86-64 QEMU 11.1.2 (arm64 macOS, bash 3.2.57) with `AXIOM_NET_PORT=50021`:
  debug `tools/test-serial.sh` passed on the first run (`tickets` 7 s,
  `tickets-negative` 8 s, `exceptions` 47 s, `cpu-start` 72 s, `cpu-start-late`
  15 s, `delegate-spawn` 7 s, plus the earlier 19-case regression sweep
  covering `user-negative`, `fpu-preempt`, `threads`, `abi-version`,
  `delegate-end`, `stop`, `shell`, `smp-files`, `smp-holds`, `smp-ipc`,
  `smp-lock`, `smp-unmap`, `cpu-start-no-frame`, and `cpu-data`); release
  `tools/test-serial.sh --release` passed `tickets` (7 s), `tickets-negative`
  (7 s), `exceptions` (39 s), `stop` (8 s), `cpu-start` (62 s), and
  `cpu-start-late` (17 s).
- On QEMU 8.2.2 in an Ubuntu 24.04 container: `tickets` (11 s) and
  `tickets-negative` (12 s) passed cleanly; all 10 boots of `exceptions` passed
  via `-serial stdio` (VirtioFS host FIFOs do not cross the container boundary).
- Deliberate wrong-kernel mutations in deleted scratch copies under
  `target/tmp` were each rejected by their targeted cases.
- Next step: M42 step 6 (`fault_stop`), not started.

## M39 several CPUs, step 5b

Complete. An x86-64 removal pass keeps its range marked and its frames owned
until the CPUs that have or are loading the target root confirm. If another CPU
changed entries in a multi-group pass and the caller has the target root loaded,
the caller reloads CR3 before asking peers. Device register withdrawal confirms
before reset, including a changed prefix when a driver ends mid-pass. Direct
port grants and withdrawal wait for the CPUs that can use the driver's root. A
switch closes the previous bitmap, and the return to user mode restores the
current ranges from the scheduler copy. An explicit `close` of the last device
handle closes the local port bitmap in the object hold and waits for peer
confirmation outside the lock; dropped messages and driver teardown leave any
pending confirmation to the kernel thread before reset.

Changed files

- `kernel/cpu-state/` skips ticket writes for empty peer scans and refuses
  ticket exhaustion. `kernel/src/synchronization/` answers confirmations from
  ticket-lock waits, including with interrupts disabled.
- `kernel/src/arch/x86_64/` sends and answers requests through the root table,
  nudge vector, and timer, reloads local CR3 when another CPU removed a group,
  retries pending diagnostics without blocking on the console lock, manages the
  TSS port bitmap on switches, answers, and returns to user mode, and rearms
  serial receive interrupts.
- `kernel/src/memory/`, `kernel/src/scheduler/`, `kernel/src/devices/registry.rs`,
  `kernel/src/objects/` (`address_space.rs`, `device.rs`, `ports.rs`, `mod.rs`),
  and `kernel/src/syscall/` (`device.rs`, `handles.rs`) batch page removals
  into one confirmation per pass, publish and renew port ranges, confirm
  register and port withdrawal before reset, confirm port withdrawal on the
  last device `close`, and preserve grants to the driver's other devices.
- `kernel/src/tests/` and `tools/test-serial.sh` exercise eight-CPU page
  confirmation and post-migration local reload (`smp-unmap-8`), lock and
  interrupt-state debug guards (`smp-lock-13` and `smp-lock-14`), port and
  register confirmation through real roots and TSS bitmaps on idle secondary
  CPUs, immediate revocation on last `close`, resource baseline checks for
  ended-driver register withdrawal, and the UART rearm pulse.
- ADR 0060, ADR 0062, `docs/invariants.md`, `docs/ARCHITECTURE.md`,
  `docs/DESIGN.md`, `docs/DEVELOPMENT.md`, and `README.md` describe the
  confirmation, close, and return-to-user behavior. No new dependency was
  added; the work uses the existing `cpu-state` crate.

Checks

- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  and `git diff --check` passed.
- `cargo clippy --workspace --all-targets -- -D warnings` passed normally,
  with `kernel/test-smp-unmap`, with `kernel/test-udev-negative`, and with
  `kernel/lint-all-cases` and every kernel test feature together.
- `cargo clippy -p kernel --target aarch64-unknown-none-softfloat -- -D warnings`
  passed normally and with `qemu-test`, `test-breakpoint`, and `test-panic`.
- `cargo test -p cpu-state` passed 36 host tests.
- With `AXIOM_NET_PORT=49881` on x86-64 QEMU 11.1.2 (ARM64 macOS, Bash 3.2),
  `tools/test-serial.sh smp-unmap smp-lock udev-negative udev-restart udev-reset mem-negative fault-wait tickets exceptions`
  passed 9 cases over 38 boots.
- With the same port, `tools/test-serial.sh --release smp-unmap udev-negative`
  passed 2 cases over 9 boots.
- Inside the Ubuntu 24.04 QEMU 8.2.2 container (`AXIOM_TEST_TIMEOUT=240`),
  `tools/test-serial.sh udev-negative smp-unmap` passed 2 cases over 9 boots.
- Earlier release measurements for step 5b recorded a longest wait of 5.46 ms
  and longest hold of 1.79 ms in the eight-CPU probe (911,063 and 59,018
  instructions in single-threaded TCG), and 40 paired switch samples measured
  median changes of -0.02% with no grants, +0.01% with a port-holding driver
  parked, and -0.28% with two ready ring-3 proxies and no grants.

Known limitations and next step

The boot CPU still runs all user threads, and idle secondary stacks exercise
the root and bitmap checks. Live ring-3 execution and I/O on secondary CPUs,
full hosted CI, KVM, and real hardware remain unverified. M39 step 6 (user
scheduling on secondary CPUs) is not started.

## M42 exceptions, step 5c

Complete for foreign x86-64 threads. ABI 1.25 adds `fault_memory_read`
(116) and `fault_memory_write` (117). A receiver can copy 1 to 8,192 bytes
through a live ticket. Each round checks both address spaces and the ticket
before it transfers any bytes. A refused copy stores no bytes. A native
ticket returns `Unsupported`.

Changed files

- `protocols/kernel-abi/` defines the two calls and the copy bound.
  `runtime/native/` exposes safe wrappers that take slices.
- `kernel/src/syscall/` checks both ranges under `OBJECTS`. The round waits
  at both address spaces and at the stopped thread. `kernel/src/objects/`
  owns the staging buffer and the stopped-thread wake event.
- `kernel/src/tests/`, the thread test programs, and `tools/test-serial.sh`
  check the ABI, refusal order, overlapping aliases, mapping changes, and
  ticket invalidation. The ring-3 service reads a child's write buffer and
  writes back a result the child checks.
- The README, architecture, design, development guide, roadmap, invariants,
  and ADRs 0044, 0045, 0050 and 0063 describe the interface.

Decisions and limits

- One 8 KiB kernel buffer under `OBJECTS` stages the source before any store.
  Neither the stack nor an allocation supplies the staging bytes. An unaligned
  transfer can touch three pages in each space. A running thread may see part
  of a successful copy or write to the same memory while it runs.
- Each wake starts a new round. The caller's handle, the ticket, and both
  mappings are checked again. A copy retains no pages across a wait.
- No dependency was added. The `syscall` entry, `fault_stop`, production
  paging, and ARM64 user mode are outside this change.

Verification

- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and `git diff --check` passed.
- `cargo test -p abi -p user-runtime -p kernel -p user-threadtest` passed
  108 host tests. Workspace Clippy passed with warnings denied for the default
  build and `kernel/lint-all-cases` with every case. The programs step of
  `tools/ci.sh`, the ARM64 loader, and all four ARM64 kernel Clippy builds passed.
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel` passed.
- With `AXIOM_NET_PORT=50061`, `tools/test-serial.sh tickets tickets-negative
  exceptions user-negative mem-negative mem-objects msg msg-negative delegate-end
  abi-version limits smp-unmap` passed 12 cases on QEMU 11.1.2. The same runner
  passed `--release tickets tickets-negative`. A later debug and release run
  of `tickets-negative` passed with the cancelled-write check.
- QEMU 8.2.2 passed `tickets` and `tickets-negative` with the `int1`
  compatibility check from `main`.
- A follow-up checks changing mappings before page requests or refusals.
  The page wait records its address space, so a refusal elsewhere wakes the
  copy to retry. Twenty-two debug cases covering the page-wait paths passed.
  Three deliberate faults were rejected by the added tests.
- QEMU instruction counting measured at most 5,941 instructions per release
  hold and 82,052 per debug hold without debug info for an unaligned 8 KiB copy.
  The stack used at most 2,032 bytes in release and 7,368 in debug without
  debug info.

## M43 Linux compatibility, step 1

Complete. The Linux reference harness fetches the pinned amd64 BusyBox fixture
without Docker, runs four applet cases and one owned Rust probe in chroots, and
compares their stdout, stderr and exit codes. Ubuntu 24.04 x86-64 runs directly.
On macOS, the harness boots a pinned Alpine x86-64 kernel in QEMU TCG.

Changed files

- `tests/compatibility/linux/` contains the OCI lock and fetcher, versioned
  recipes and frame vectors, native and QEMU runners, frame comparator,
  behavior matrix, original probe and harness tests.
- `tools/ci.sh` and `.github/workflows/ci.yml` add the independent
  `linux-reference` target and four-minute job. The development, architecture
  and Linux system-call design documents describe the host check and the
  recipe and frame formats.

Decisions

- The host harness uses Python's standard library for HTTPS, archives, chroot
  setup and byte comparison. Bash remains the CI entry point. The fixture
  and QEMU ISO stay in a private cache under `target/`.
- The first probe uses the pinned Rust compiler and the preexisting
  `x86_64-unknown-none` target. It needs no libc or additional target.
  The pinned musl target archive measured 41,054,420 bytes compressed,
  237,019,648 bytes as a tar stream and 4.74 seconds to download.
  The change adds no Rust or Python packages.

Verification

- `python3 -B -m unittest discover -s tests/compatibility/linux -p 'test_*.py'`
  passed all 13 tests. Seventeen deliberate changes in scratch copies failed
  their targeted tests, including required frame errors, OCI validation and
  recipe path handling.
- `/bin/bash tools/ci.sh linux-reference` passed the probe and four applet
  comparisons on arm64 macOS using bash 3.2 and QEMU 11.1.2 TCG, in 31.90 s
  on the final run. The same target passed in 3.35 s in the Ubuntu 24.04
  amd64 OrbStack container with the pinned Rust compiler. The container
  uses an ARM host kernel and supplies a harness check. The QEMU run uses
  an x86-64 kernel.
- `cargo fmt --all --check`, `rustfmt --edition 2024 --check
  tests/compatibility/linux/probes/write_exit.rs`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh
  tests/compatibility/linux/build-probe.sh`,
  `tests/compatibility/linux/build-probe.sh lint`, and `git diff --check`
  passed. The missing-QEMU test returned 5 and reported an incomplete
  comparison.

The follow-up review round gave each case a fresh tree, unified guarded
fixture opens, and added process-group cleanup and bounded transport retries.
`/bin/bash tools/ci.sh linux-reference` passed all 20 tests and all five case
comparisons on macOS QEMU in 32.55 s. Direct SIGINT and SIGTERM checks removed
the child and scratch tree on macOS QEMU and on Ubuntu through sudo. Seven
deliberate changes failed their targeted tests. Layout, formatting, ShellCheck,
probe Clippy and diff whitespace passed again.

Limits. Hosted CI for the follow-up and the Axiom comparison remain unverified.
The reference runner reports terminating signals as failed cases. The fault
probes will supply signal details and exercise the fault frame.
The lifecycle model is a separate step.

## M42 exceptions, step 5a

Complete. ABI 1.24 adds foreign processes on x86-64. An authorized caller
creates a foreign process by passing an open fault port with `WRITE` to
`process_create`. The foreign process has an empty handle table, the wide
address range `[0x10000, 0x3fff_ffff_f000)`, and no entry library. Every new
foreign thread reports a start event before entering ring 3, every `int 0x80`
delivers a system call report instead of reaching native dispatch, and
`fault_answer` action 3 ends a stopped foreign thread. Ending the last live
foreign thread ends the process with reason 1 and code 0 in the same hold.
Closing the port or ending the serving process ends each foreign child with
reason 5, and the serving process settles only after all of its foreign
children settle.

Changed files

- `protocols/kernel-abi/` bumps the ABI version to 1.24 and adds the foreign
  report events (`EVENT_SYSCALL`, `EVENT_START`, `EVENT_STOPPED`), report
  flags (`PROCESS_FOREIGN`, `SATISFIES_REQUEST`), and system call detail
  constants (`SYSCALL_INSTRUCTION`, `SYSCALL_INT80`). `runtime/native/` adds
  `FaultAction::EndThread`, `thread_start_foreign`, and owning conversions on
  `AddressSpace`.
- `kernel/src/objects/`, `kernel/src/process/`, `kernel/src/syscall/`,
  `kernel/src/scheduler/`, and `kernel/src/arch/x86_64/` add foreign process
  creation and fixed-list authorization, wide foreign limits, empty handle
  tables, lock-free thread foreign marks checked before reading any syscall
  number, foreign start delivery before the single `iretq`, `int 0x80`
  forwarding, answer action 3, legacy `wait` mapping for reason 5, and
  serving-process settlement waiting off the reaper queue until the last
  foreign child settles. `kernel/src/console/shell.rs` handles reason 5.
- `tests/kernel/threadtest/` adds `user-foreign-service` and
  `user-foreign-launcher`. `kernel/src/tests/`, `kernel/src/arch/x86_64/testing.rs`,
  `kernel/Cargo.toml`, `tools/build-image.sh`, and `tools/test-serial.sh` add
  the `tickets` and `tickets-negative` QEMU cases and update the `abi-version`
  version patterns.
- The README, architecture, design, development guide, roadmap, invariants,
  and ADRs 0044, 0045, 0046, 0050, 0061, and 0063 describe foreign processes
  in ABI 1.24.

Decisions

- No new dependency was added. `kernel/fault-port/` already implemented
  foreign process state transitions and required no changes.
- Each foreign thread carries an immutable `is_foreign` mark in its thread
  record and a lock-free atomic flag per scheduler slot. The `int 0x80` path
  checks the slot flag before reading any syscall number, and `thread_start`
  checks the thread record even after the owning process has gone.
- Foreign processes use an empty handle table without allocating the native
  256-slot table, and `process_install` and `fault_bind` refuse foreign
  targets with `Unsupported` in the documented refusal order.
- A serving process keeps a count of unsettled foreign children. When its
  address space teardown finishes with a nonzero count, it stays off the
  reaper queue until the last foreign child settles and re-enqueues it.
- The `syscall` entry stays disabled (`#UD`), ticketed memory copies (calls
  116 and 117) and `fault_stop` (call 118) remain unstarted, and no
  production program has foreign creation permission yet.

Verification

- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and `git diff --check`
  passed.
- `cargo clippy --workspace --all-targets -- -D warnings`, workspace Clippy
  with `kernel/lint-all-cases` and every kernel test feature together, the
  program Clippy step of `tools/ci.sh`, and ARM64 kernel Clippy (default,
  `qemu-test`, `test-breakpoint`, and `test-panic`) passed.
- `cargo test -p abi -p user-runtime -p fault-port -p object-arena -p mapping-table -p handle-table`
  passed 230 host tests (103 ABI, 55 fault-port, 28 handle-table, 28
  mapping-table, and 16 object-arena; `user-runtime` built with 0 host tests).
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel` passed.
- With `AXIOM_NET_PORT=49981` on x86-64 QEMU 11.1.2 (arm64 macOS, bash
  3.2.57), `tools/test-serial.sh` passed in debug on the first run for all 9
  cases at `85d64cd` (I/O-port merge `ad192dc` plus fixes in `85d64cd`:
  `tickets`, `tickets-negative`, `exceptions`, `delegate-end`,
  `delegate-negative`, `threads-negative`, `last-close`, `abi-version`, and
  `udev-negative`; `tickets` 5 s, `tickets-negative` 5 s), following the
  21-case debug run at `ae2a067` before the ABI 1.23 merge.
- With the same port at `85d64cd`,
  `tools/test-serial.sh --release tickets tickets-negative` passed both
  release cases on the first run (`tickets` 7 s, `tickets-negative` 8 s),
  following the 5-case release run at `ae2a067`.
- On the follow-up based on `ea978fe` (which merged `85d64cd` with process
  builder `0cf78c7` and QEMU 8.2.2 `int1` handling), `tickets` and
  `tickets-negative` passed in debug (`6 s`, `5 s`) and release (`8 s`, `7 s`)
  on QEMU 11.1.2, and `tickets-negative` passed in debug (`29 s`) on
  QEMU 8.2.2 in an Ubuntu 24.04 container.
- Wrong-kernel mutations in temporary scratch copies (17 at `ae2a067`, 14 at
  `85d64cd`, and 6 on the `ea978fe` follow-up, including one reaching the
  256-step drain bound and one on QEMU 8.2.2) each failed `tickets` or
  `tickets-negative` at runtime.
- Deepest measured foreign-path kernel stack with debug info at `85d64cd` was
  11,080 bytes (`fault_answer`) of 16,384 bytes (3,024 bytes in release);
  `Process` was 448 bytes and `Saved` was 248 bytes at `85d64cd`.
- Steps 5b (`syscall` entry), 5c (calls 116 and 117), and 6 (`fault_stop`),
  hosted CI, real hardware, KVM, multi-CPU user execution, and ARM64 user
  mode remain unverified.

The next step, the per-CPU `syscall` entry (step 5b), remains unstarted.

## M41 delegated process control, step 5

Complete for programs with a start record. The process builder loads a checked
ELF image, prepares a stopped child, installs its grants, and starts it. The
release image launches programs through `spawn`.

- The builder checks grant owners and roles, maps the stack and record, and
  creates the named first thread before installing. It writes handle values
  directly into the record as each batch commits, then unmaps the writable
  view. The kernel reports its own table limits. Teardown closes earlier
  moves if a later batch fails.
- The ABI crate shares the record encoder with the kernel loader. The
  builder keeps records of up to 384 bytes on the stack and maps larger
  ones read-only. No dependency or ABI version changed.
- The ring-3 fixture checks caller resources before exit, target names and
  permissions, and failures before and after a committed batch.

Checks on arm64 macOS with QEMU 11.1.2

- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and `git diff --check` passed.
- `cargo test -p abi -p process-builder -p kernel -p user-delegate-spawn`
  passed 106 host tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed by default
  and with `kernel/lint-all-cases` and every kernel test feature. The
  `x86_64-axiom-user` programs step in `tools/ci.sh` passed.
- `tools/build-image.sh --release` built the release image.
- With port 49921, `tools/test-serial.sh` passed
  `delegate-spawn delegate-end delegate-negative spawn elf userland threads
  abi-version` in debug. `tools/test-serial.sh --release` passed
  `delegate-spawn spawn`. The separate timed debug boot and the release
  `delegate-spawn` boot passed all 16 checks, taking 4.73 s and
  4.65 s of QEMU wall time, respectively.

Limits. Archived ABI 1.0 programs use `spawn`. Delegated creation requires
a start record and supplies two entry arguments. This case uses one CPU.

Next. Delegated process control tests with several CPUs have not started.

## M40 device access, step 6

Complete. ABI 1.23 adds `device_ports` and `port_read`. A running PCI driver
can open up to eight checked I/O ranges on x86-64. Each CPU has a TSS bitmap.
The switch updates it for the next process, and device teardown closes that
device's ranges. A process can take the serial receiver through one interrupt
handle and return it by closing the handle or ending. The kernel keeps serial
output and line settings.

### Changed files

- `kernel/src/arch/x86_64/`, `kernel/src/objects/ports.rs`, and the scheduler
  manage the TSS bitmap, serial interrupt count, readiness bits, and handoff.
- `kernel/src/devices/registry.rs`, `kernel/src/objects/`, and
  `kernel/src/syscall/` check the running assignment and its saved BAR survey,
  manage grant and interrupt rights, and close ranges and receiver ownership.
- `protocols/kernel-abi/` and `runtime/native/` define and expose calls 92 and
  96, mediated port kind 33, and the serial row's result.
- The kernel test fixtures, `tests/kernel/devicetest/`, and
  `tools/test-serial.sh` exercise real I/O instructions, refused grants,
  restart with an open range, a 300-byte serial burst, and the console handoff.
- ADRs 0044, 0060, 0061, and 0062, the invariants, the architecture and design
  guides, the development guide, and README document the interfaces and limits.

### Decisions and limits

- The descriptor limit includes the bitmap's closing byte. The kernel disables
  the map through its base. IOPL stays zero. Existing PCI survey checks and
  the assignment's I/O decoding decision both apply to the requested BAR.
- Without applicable port grants the switch takes no object lock for ports.
  The process owns its grant list. The scheduler uses hints to skip the lookup.
  Only test images collect switch-in counts.
- Only test images hand out the serial grant. Secondary CPUs keep their
  bitmaps disabled until user scheduling and range confirmations are built.
  ARM64 has no user device dispatch. Clock and keyboard rows and
  `port_write` are unstarted. No dependency was added.

### Checks

- `cargo test -p abi -p user-runtime -p pci` passed. ABI and PCI each ran
  100 host tests.
- Workspace Clippy passed with warnings denied for normal builds and with
  `kernel/lint-all-cases` and all kernel test features. The program Clippy
  step from `tools/ci.sh`, the ARM64 loader, and all four ARM64 kernel
  configurations passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  and `git diff --check` passed. `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel` passed.
- With `AXIOM_NET_PORT=49961`, `tools/test-serial.sh` passed every `udev-*`
  case and `device-reset`, `shell`, `input`, `userland`, `services`, `cpu-data`,
  `cpu-start`, `cpu-start-late`, `cpu-start-no-frame`, `exceptions`, `apic`,
  `user-negative`, `smp-lock`, `sched`, `stop`, `last-close`, `spawn`,
  `abi-version`, `delegate-negative`, `fpu-preempt`, and `smp-ipc`.
  One debug `udev-driver` run hit the 60-second QEMU watchdog after the
  50-driver check. A separate run passed with the same watchdog.
- `tools/test-serial.sh --release` passed `udev-negative`, `udev-restart`,
  `udev-stop`, `udev-driver`, `shell`, `stop`, `abi-version`, and
  `delegate-negative`, `udev-blk`, `udev-set`, and `cpu-start`.
- The initial `udev-negative` ran 326 checks and covered both ports and serial input in
  one boot, in debug and release. All QEMU measurements are from QEMU 11.1.2
  on arm64 macOS.

- Eleven deliberate failures in a scratch copy were rejected. The final
  debug and release runs of `udev-negative` and `udev-restart` passed.
- Paired release runs measured a median change of -0.27% for port-free
  switches with no driver and +0.26% with a driver parked. The middle half
  of paired differences spanned zero on both workloads.

Hosted CI and physical hardware were outside these checks. Scheduling
drivers on secondary CPUs is unstarted.

### Port and serial follow-up

Complete. The live bitmap closes only the stopped device's ports, even when
two devices use separate bits in one bitmap byte. A serial claim drops stale
errors on an empty receiver and keeps the status it reads for a waiting byte.
ADR 0062 records the port switch change for step 5b and the four serial
conditions for step 6, before secondary CPUs schedule threads.

- The existing `udev-negative` boot now runs 341 checks. The test uses the
  emulated UART for the bytes and interrupts and injects the line-status error
  bits. The test checks both ordinary and emergency output. The existing
  `udev-restart` boot checks that reboot disables a live port bitmap.
- `cargo test -p abi -p user-runtime -p pci` and the two standalone UART
  transmitter tests passed. Workspace Clippy passed with and without
  `kernel/lint-all-cases` and all kernel test features. ARM64 kernel Clippy
  passed in its normal, `qemu-test`, `test-breakpoint`, and `test-panic`
  configurations. The two changed QEMU test features also passed separately.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  and `git diff --check` passed. `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel` passed.
- With `AXIOM_NET_PORT=49961`, `tools/test-serial.sh udev-negative udev-restart udev-stop udev-driver udev-reset shell input apic sched stop cpu-start`
  passed 11 cases over 23 boots. `tools/test-serial.sh --release udev-negative udev-restart udev-stop shell`
  passed four cases over four boots. The two strengthened cases passed
  another focused run in both profiles. The runs used QEMU 11.1.2.
- Fifteen deliberate kernel faults were rejected in a scratch copy. QEMU
  8.2.2 hardware error generation remains unverified. No ABI version or
  call number changed in this follow-up.

## M42 exceptions, step 3

Complete. ABI 1.22 adds native x86-64 fault ports, thread and
process bindings, reports, and ticketed answers. A handler can replace saved
registers, resume a thread, or pass its report outward. An unhandled fault ends
the process and appears in `process_exit_info`.

Changed files

- `protocols/kernel-abi/` defines calls 112 to 115, object kind 22, the wire
  records, and ABI 1.22. `runtime/native/` exposes the four calls.
- `kernel/src/objects/`, `kernel/src/process/`, and `kernel/src/syscall/`
  integrate the fault-port state rules with handles, process teardown, checked
  user copies, and both wait APIs. `kernel/object-arena/` adds lookup by live
  slot for tickets. `kernel/src/memory/heap.rs` reserves boxed storage before
  the thread and fault records are constructed.
- `kernel/src/arch/` and `kernel/src/scheduler/` save and restore the native
  frame and both segment bases, and park the stopped thread on its stack.
- `kernel/src/tests/`, `tests/kernel/threadtest/`, and the image and serial
  tools exercise recovery, refusals, wait-set events, reaper rotation, and
  closure in ring 3. The limits case checks allocation failure for each of a
  thread's two records. The device case checks refusal of fault buffers in
  register memory.
- The README, architecture, design, development guide, roadmap, invariants,
  and affected ADRs describe the native fault-port interface and reaper turns.

Decisions

- A separate 248-byte record on the kernel heap is reserved with the thread
  and freed with its kernel stack slot. The system's 32 thread slots bound
  this memory. The kernel allocates the fault and thread records in separate
  construction frames. It uses the existing fault-port workspace crate.
- Ending a receiver's process invalidates its ports immediately. The reaper
  rotates across closed wait sets, closed fault ports, stopped threads, and
  ended processes, keeping its cursor across ticks. A partially drained port
  moves to the tail of its queue. A process waits before closing handles and
  before settling until its queued wait sets finish closing. The reaper makes
  a closed port ready for its closed condition after moving all reports away.
  A port move, pass, or unbind needs no turn from the stopped thread.
- Fault ports can serve native threads and processes on x86-64. Per-address-space
  ranges, foreign execution, copying through tickets, and stop requests are
  unstarted. Fault reports expose general registers and segment bases. Vector
  registers remain in the thread's save area across a stop.

Verification

- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and `git diff --check`
  passed.
- `cargo clippy --workspace --all-targets -- -D warnings`, workspace Clippy
  with `kernel/lint-all-cases` and every kernel test feature together, the
  program Clippy step of `tools/ci.sh`, and ARM64 kernel Clippy (default,
  `qemu-test`, `test-breakpoint`, and `test-panic`) passed.
- `cargo test -p abi -p user-runtime -p fault-port -p object-arena -p mapping-table -p handle-table`
  passed 229 host tests (103 ABI, 55 fault-port, 28 handle-table, 27
  mapping-table, and 16 object-arena; `user-runtime` built with 0 host tests).
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel` passed.
- With `AXIOM_NET_PORT=49901` on x86-64 QEMU 11.1.2, `tools/test-serial.sh`
  passed in debug on the first run for all 20 cases (`exceptions`,
  `user-negative`, `fault-wait`, `fpu-preempt`, `threads`, `threads-negative`,
  `delegate-end`, `delegate-negative`, `stop`, `last-close`, `abi-version`,
  `waitset`, `msg`, `msg-call`, `msg-negative`, `spawn`, `limits`,
  `smp-holds`, `smp-unmap`, and `shell`). The tenth `exceptions` boot runs
  the 15-group negative fixture using the same image as the first nine boots.
- With the same port, `tools/test-serial.sh --release exceptions delegate-negative delegate-end stop`
  passed all 4 release cases on the first run.
- Six wrong-kernel mutations in a scratch copy (fixed reaper queue order,
  non-advancing cursor, partially drained port kept at head, process settling
  with a queued wait set, receiver move via `process_install`, and receiver
  copy via legacy `send`) each failed the tenth `exceptions` boot.
- After the merge with the wide address spaces, `exceptions`, `fault-wait`,
  `mem-negative`, and `delegate-end` passed again in debug.
- Hardware, ARM64 execution, and the hosted CI run remain unverified.

The next step, per-address-space user ranges, remains unstarted.

## M39 several CPUs, step 5a follow-up

Complete. The xAPIC sender checks that delivery is complete after writing the ICR.
Reboot retries between timer shots, leaving a shot for the last accepted stop NMI.
The serial test watchdog reports CPU time and elapsed time when it stops QEMU.

Changed files

- `kernel/src/arch/x86_64/` checks ICR completion, keeps the final acknowledgment
  shot, and exercises startup abandonment and delayed stops in the existing boots.
- `tools/test-serial.sh` samples process CPU and elapsed time before sending SIGTERM.
- ADR 0062 and invariants I5 and D12 describe NMI delivery and published device state.

Checks

- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  and `git diff --check` passed.
- `cargo clippy --workspace --all-targets -- -D warnings` passed both normally
  and with `kernel/lint-all-cases` and all test features.
- With `AXIOM_NET_PORT=49881`, `tools/test-serial.sh cpu-start cpu-start-late cpu-start-no-frame cpu-data panic apic udev-restart smp-lock` passed 8 cases over 36 boots.
- With the same port, `tools/test-serial.sh --release cpu-start cpu-start-late` passed 2 cases over 16 boots.
- The watchdog probes passed with Bash 3.2 on macOS and Bash 5.2 on Ubuntu 24.04.
  They exercised normal exit, exit during sampling, busy and idle timeouts, escalation,
  and unavailable process statistics.

No QEMU boots were added to the suite. The QEMU checks ran on macOS. Hosted CI, Ubuntu
QEMU, and real hardware were outside this run.

## M42 exceptions, step 4

Complete. The x86-64 test kernel can create an address space from `0x10000` to
`0x3fff_ffff_f000`, exclusive. Native creation still uses the 1 GiB
window. An address space can own 515 private page tables, including its
root. Map and protect return `OutOfMemory` before a change that needs
more. The ABI version does not change.

Changed files

- `kernel/src/objects/address_space.rs` and `kernel/src/process/mod.rs`
  choose and retain the limits at creation. The range table finds gaps
  by record. Unmap, and the pass of protect that takes access away, skip
  reservations and mappings without access.
- `kernel/src/memory/mod.rs` and `kernel/src/arch/x86_64/paging.rs`
  enforce the live root's bounds and page-table charge. Teardown checks
  the roots that CPUs have and are loading, unlists the space, and frees
  the private tree in bounded holds.
- `kernel/src/syscall/`, `kernel/src/scheduler/mod.rs`, and the x86-64
  vector adapter check buffer, word, and thread-pointer addresses against
  the space that owns them.
- `kernel/mapping-table/`, `kernel/src/tests/`, and
  `tools/test-serial.sh` check wide reservations, isolation, quota
  refusals, high execution, and resource recovery.
- ADRs 0044, 0045, 0050, 0062, and 0063, the architecture, design,
  invariants, development guide, and README describe the bounds and charge.

Decisions

- No new dependency or interface was added. Only test kernels create
  wide spaces. A mapping's private tables stay charged until teardown.
- Each teardown hold frees up to 32 private tables and visits at most
  2,048 parent slots. Teardown frees the root last.
- Foreign process creation, fault dispatch, and memory copies through
  tickets are unstarted. Multiple CPUs using these wider ranges and
  ARM64 user spaces remain unverified.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57

- `cargo test -p mapping-table -p abi` passed 28 mapping-table tests and
  100 ABI tests.
- Workspace Clippy passed with default features and with
  `kernel/lint-all-cases` and every kernel test feature together. The
  program and ARM64 kernel Clippy commands from `tools/ci.sh` passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `git diff --check` passed.
- `tools/build-image.sh --release` and `tools/check-vector-use.sh
  target/x86_64-unknown-none/release/kernel` passed.
- On the final code, `tools/test-serial.sh` passed in debug for
  `mem-negative`, `memory`, `delegate-end`, `user-copy`, `user-negative`,
  `smp-unmap`, `smp-holds`, `shm`, `futex`, `threads`, `thread-program`,
  `fpu-preempt`, `limits`, and `stop`. In release, `mem-negative`,
  `delegate-end`, and `threads` passed. Before the last changes,
  `delegate-negative`, `fault-wait`, `exceptions`, `spawn`, and
  `threads-negative` passed in debug too.
- One early debug boot of `mem-negative` reached the 60-second limit before
  its last part. More than 50 later boots passed in under 25 seconds.
  The cause is not known.
- Tests rejected 30 deliberate changes to limits, checks, quota, and
  teardown. The longest release hold in the 515-table teardown fixture
  was 171,960 guest instructions. The debug stack peaked at 11,848 bytes
  with debug info. The development guide lists measurements by operation.

## CI QEMU job sharding

Complete. The debug and release QEMU CI runs each split into three parallel matrix parts,
while `QEMU tests` and `QEMU tests (release)` stay as the required gate jobs. Every x86-64
and ARM64 case still runs once per profile in each CI run.

### Changed files

- `tools/test-serial.sh` adds `--shard N/M`, which runs every `M`-th case of the full
  list starting at the `N`-th in table order, works with `--release` and `--arch`, refuses
  invalid `N`/`M` values or named cases, and reports `PASS: shard N/M (K of T case(s))`.
  Without `--shard`, behavior and output are unchanged.
- `tools/ci.sh` accepts an optional `N/M` argument on `qemu` and `qemu-release` and
  forwards `--shard N/M` to the x86-64 and ARM64 test runs. Without an argument, both
  targets run every case as before.
- `.github/workflows/ci.yml` splits debug and release QEMU runs into three-part matrix
  jobs (`fail-fast: false`, 30-minute limit, per-part serial-log artifact names, one shared
  Rust cache key per profile saved only by part 1) and keeps `QEMU tests` and
  `QEMU tests (release)` with `if: always()`, failing unless the parts result is `success`.
- `docs/DEVELOPMENT.md`, `README.md`, and `CONTRIBUTING.md` document `--shard N/M`,
  `tools/ci.sh qemu [N/M]`, `tools/ci.sh qemu-release [N/M]`, and the three-part CI layout.

### Decisions

- `tools/ci.sh qemu N/M` and `qemu-release N/M` pass `--shard N/M` to both the x86-64 and
  ARM64 invocations of `tools/test-serial.sh`, so each of the three ARM64 cases runs on one
  of the three shards and empty shards (`N` past the case count) exit cleanly with 0 cases.
- Within each profile, all three matrix parts share a `Swatinem/rust-cache` `shared-key`
  (`qemu` or `qemu-release`) and set `save-if: ${{ matrix.shard == 1 }}`.
- No dependency was added.

### Checks

- `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, `/bin/bash -n tools/test-serial.sh tools/ci.sh`
  (GNU bash 3.2.57 on macOS), `tools/check-layout.sh`, `git diff --check`, and YAML parsing
  of `.github/workflows/ci.yml` passed.
- A host check script under `/bin/bash` 3.2 verified that shards cover the full x86-64
  (89 cases) and ARM64 (3 cases) lists with each case once for `M = 1, 2, 3, 5` and `M`
  larger than the list (`M = 95` on x86-64, `M = 5` on ARM64), verified argument forwarding
  in `tools/ci.sh`, and verified 23 invalid-argument refusals (exit status 2).
- With `AXIOM_NET_PORT=49981` and `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`,
  `tools/test-serial.sh --shard 1/46` passed 2 of 89 cases (`boot`, `fs`) on QEMU 11.1.2
  on macOS and ended with `PASS: shard 1/46 (2 of 89 case(s))`.

### Known limitations

- Hosted GitHub Actions execution of `.github/workflows/ci.yml` and `actionlint` were not
  run locally (`actionlint` is not installed on this machine).

## M41 delegated process control, step 4b

Complete. ABI 1.21 adds `process_install` as call 109. A caller with `WRITE`
can move or copy up to eight handles into a created process in one batch.
The call returns the target's handle values in input order. A move removes
the source handle from its wait sets and wakes siblings that wait on it.
Native channels can carry a process handle after the first start and an
address-space handle with `TRANSFER`. Legacy `send` and `spawn` refuse both
kinds.

Changed files

- `kernel/src/syscall/{process,mod,messages,message_call}.rs` adds the call
  and shares transfer source checks and move accounting with native IPC.
  `kernel/src/process/mod.rs` and `kernel/src/objects/mod.rs` remember a
  successful first start. `kernel/src/objects/reaper.rs` documents how a
  close walks the existing links when a teardown discards process handles.
- `protocols/kernel-abi/` defines the number and version. `runtime/native/`
  adds the owning wrapper for moves and copies. The architecture and ABI
  comments describe interrupts at a contained fault and the thread-pointer
  check at start.
- `kernel/src/tests/`, `tests/kernel/threadtest/`, and `tools/test-serial.sh`
  cover failure precedence, capacity, first start, waiters, a queued handle
  to the reader's own process, and queues discarded with and without teardown.
  A guest installs a channel reader and its child echoes a queued byte.
- ADRs 0044, 0046, 0061, 0062, and 0063, the architecture, design, development
  guide, invariants, roadmap, and README describe the calls and their limits.

Decisions

- The first start and the install commit use the same object lock. The
  install checks state and room before modifying either table. A process
  that has never started cannot travel, even after it ends.
- A moved reader keeps its queue if the move keeps `READ`. Dropping a queue
  in teardown links processes whose last handles were in it. Ordinary
  queue discard adds no link.
- No dependency was added.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57

- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and `git diff --check`
  passed.
- `cargo test -p kernel -p abi -p user-runtime -p handle-table -p wait-set`
  passed all 150 host tests. Workspace Clippy passed with warnings denied,
  both by default and with `kernel/lint-all-cases` and every kernel test
  feature.
- With `AXIOM_NET_PORT=49921`, debug `tools/test-serial.sh` passed
  `delegate-negative`, `delegate-end`, `msg`, `msg-call`, `msg-negative`,
  `waitset`, `last-close`, `stop`, `spawn`, and `abi-version`.
  Release passed `delegate-negative`, `delegate-end`, and `msg-call`.
  These three cases run 160, 175, and 152 checks, respectively.
- With full tables and 1,984 wait set entry visits, the longest release
  install hold measured 287,291 instructions under QEMU instruction
  counting. The longest elapsed sample was 1.422 ms. The ten samples after
  the first install of each boot took 0.326 to 0.429 ms.
- Compared with the merge head before these checks were added, the three
  affected QEMU boots took 3.69 seconds longer in debug and 0.15 seconds
  less in release locally.

Limits. A process can keep itself or another process alive through a handle
after start. Teardown breaks the links when a process ends. Jobs, revocation
guards, foreign process control, and multi-CPU testing of these calls remain
future work. Hosted CI has not run these changes.

Next. The process builder library is not started.

## M39 several CPUs, step 5a

Complete. The x86-64 kernel starts up to seven secondary CPUs and compares their CPU
settings and APIC version before accepting them. The secondaries idle on guarded stacks.
The boot CPU runs all scheduled threads and advances the clock. Reboot keeps the disk
turn through reset and shuts down assigned devices without taking the PCI lock.

### Changed files

- `kernel/acpi-tables/`, `kernel/src/memory/`, and `kernel/src/process/usermode.rs`
  select MADT processors, reserve startup frames, and provide guarded idle stacks.
- `kernel/src/arch/x86_64/` starts and stops peers, writes each CPU's defined CR0 and
  CR4, checks APIC versions before enabling local entries, and sends nudges.
- `kernel/src/devices/`, `kernel/src/objects/`, and `system/device-manager/pci/`
  publish device state and reset deadlines, check register mappings against that state,
  publish before FLR, and read back bus-master shutdown.
- `kernel/src/scheduler/`, the kernel test fixtures, and `tools/test-serial.sh`
  initialize idle slots and exercise startup, reboot, and panic with fixed CPU topologies.
- ADR 0062, the architecture and design guides, and the invariants describe the stop
  policy, lock-free device looks, and which CPU runs threads.

### Decisions

- Panic waits up to about 100 ms. Reboot retries failed NMI sends over up to 100 shots
  of the same timer and reports each unacknowledged CPU once after about a second.
  It halts before device shutdown only if a needed NMI could never be sent.
- Reboot leaves a function alone from before the FLR write until the reset permits
  configuration access again. Other assigned functions have bus mastering cleared
  with command read-back and a retry if needed.
- Global pages stay disabled. A CPU entering with LA57 enabled fails explicitly.
- A startup that reports a difference has already switched to the permanent root.
  A startup that is given up keeps all five startup frames reserved until reboot.
- No dependency was added.

### Checks

- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  and `git diff --check` passed.
- `cargo clippy --workspace --all-targets -- -D warnings` passed both normally
  and with `kernel/lint-all-cases` plus all kernel test features. The programs
  passed the target-specific Clippy command in `tools/ci.sh`. ARM64 Clippy passed
  for the UEFI loader and for the kernel with no feature, `qemu-test`,
  `test-breakpoint`, and `test-panic`.
- `cargo test -p pci -p acpi-tables -p cpu-state` passed 174 host tests.
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel` passed.
- With `AXIOM_NET_PORT=49881`, `tools/test-serial.sh cpu-start cpu-start-late cpu-start-no-frame cpu-data apic apic-pit boot panic double-fault exceptions smp-lock smp-holds smp-files delegate-end udev-reset udev-restart udev-stop udev-set udev-driver persist shell stop udev-negative` passed 23 cases over
  60 boots.
- With the same port, `tools/test-serial.sh --release cpu-start cpu-start-late cpu-start-no-frame cpu-data udev-restart boot` passed 6 cases over
  23 boots.
- `tools/test-serial.sh cpu-start cpu-start-late cpu-start-no-frame` passed
  17 boots on the same port with 24 busy loops on 12 logical cores. The three startup
  cases took 117 s in debug, 119 s in release, and 567 s
  under load on QEMU 11.1.2 on macOS. The six added boots accounted for about
  50.4 s in debug and 43.9 s in release, measured between serial-log writes.

Hosted CI, real hardware, and ARM64 QEMU were outside these runs. Confirmation and
user-thread scheduling on secondary CPUs have not started.

## M41 delegated process control, step 4a

Complete. ABI 1.20 adds `process_create`, `process_end`, `process_exit_info`,
and a target and name for `thread_create`. Creation returns a process handle
and a separate address-space handle. A creator can map code and a stack,
then create and start a thread. `spawn` and direct creation share one
limit of 32 unsettled processes. A running process can outlive its handles
if its creator asks for it. Handle installation and transfer of process
and address-space handles are unstarted.

Changed files

- `kernel/src/process/` shares process and thread initialization with
  `spawn`, stores names, and counts processes from publication through
  settlement. `kernel/src/objects/` prepares private address spaces and
  tears down processes, including ones that never started. A settled
  process keeps its name, label, and exit record.
- `kernel/src/syscall/{process,threads,mod}.rs` dispatches the calls.
  Creating or starting a thread checks the handle, record, and target
  and takes effect in one hold. `kernel/src/arch/x86_64/user.rs` checks
  entry addresses against the thread's stored limits and encodes fault
  details. The shell reports an administrative end.
- `protocols/kernel-abi/` defines the call numbers and little-endian
  records. `runtime/native/` exposes process creation and control, targeted
  thread creation, and mapping through the returned address space.
- `kernel/src/tests/`, `tests/kernel/threadtest/`, and the image and serial
  tools check a delegated runtime launch, validation and limits, and
  teardown. The existing `threads-negative` check now expects
  `InvalidHandle` for a stale process. The `abi-version` case expects
  version 1.20.
- ADRs 0044, 0050, 0059, and 0063 and the architecture, design, development
  guide, invariants, roadmap, and README describe ABI 1.20.

Decisions

- A direct creation prepares its page tables and process state privately.
  The second hold validates the output again before publishing both
  handles. The unpublished page tables and the reaper use the same
  address-space destruction path. Both holds wait for a changing
  output before checking context and capacity.
- Contained user faults record their reason and write the console line
  with interrupts enabled. The x86-64 handler masks interrupts before
  stopping or returning.
- The reaper returns the process place at settlement. Freeing the root in
  an earlier step does not return that place.
- A kernel launch uses its file name when it fits the process-name rules.
  Other file names leave the process name empty.
- No dependency was added. No system service sets the outlive flag.

Known limitations

- A flagged running process can keep its place after its last handle closes.
  It can run until it ends or the machine restarts. It still needs one of the
  32 process places and one of the 32 thread slots.
- A caller can take the remaining process places and make `spawn` return
  `OutOfMemory` for other programs. Mapping sparsely in 31 targets can
  consume more page tables than the 1,024-frame reserve. An in-flight
  creation waiting to publish uses a root before it takes a process place.
- `process_install` and transfer of process and address-space handles
  are unstarted. User-mode builders and fault ports are unstarted here.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57

- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  and `git diff --check` passed.
- `cargo test -p abi -p user-runtime` passed with 100 ABI tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed with
  default features and with `kernel/lint-all-cases`, `kernel/qemu-test`,
  and every kernel test feature. The program Clippy command from
  `tools/ci.sh` passed for `x86_64-axiom-user`.
- `tools/build-image.sh --release` and `tools/check-vector-use.sh
  target/x86_64-unknown-none/release/kernel` passed. `tools/check-programs.sh`
  passed for the shipped programs and `user-threadtest`.
- `tools/test-serial.sh CASE` passed for `delegate-negative`, `delegate-end`,
  `threads`, `threads-negative`, `fault-wait`, `mem-negative`, `exceptions`,
  `fpu-preempt`, `smp-unmap`, `smp-holds`, `smp-files`, `stop`, `spawn`,
  `process`, `limits`, `last-close`, `abi-version`, `thread-program`, and
  `user-negative`.
- `tools/test-serial.sh --release CASE` passed for `delegate-negative`,
  `delegate-end`, `exceptions`, `stop`, and `spawn`. Both sets ran with
  `AXIOM_NET_PORT=49861` and `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`.
- `delegate-negative` runs 90 checks. `delegate-end` runs 167 checks.
  Both cases check resource counts after the new refusals and teardown
  paths.
- The process record measures 312 bytes. In debug with debug info, the
  syscall stack probes measured up to 8,936 bytes for `process_create`,
  4,312 for `process_end`, 7,832 for `process_exit_info`, 10,424 for
  `thread_create`, 8,608 for `thread_start`, and 12,680 for `spawn`.
  The development guide includes the measurements without debug info.
- The delegated cases rejected ten scratch kernels that changed rights,
  validation order, slot capacity checks, or the timing of settlement.

## A full FAT32 volume stays clean after a refused write

Complete. A FAT32 change clears the clean flag of the volume before it looks for space. A write that a full volume
refused left the flag cleared, and the last close did not set it again. After a loss of power, the volume would then
have been mounted read-only, although nothing in it had changed.

Changed files:

- `kernel/src/filesystem/mod.rs` has the rule in one place: a failed call that has cleared the flag syncs the volume in
  the same disk turn. `kernel/src/syscall/fs.rs` loses its own syncs after refused changes.
- `system/filesystem/fat32/` says whether the volume is marked unclean. Three failures now count as a failed write, after
  which the volume is never marked clean: a failed read while `sync` sets the flag, a new directory whose cluster
  cannot be given back, and a new directory whose parent was cut off by its own cluster on a damaged volume. The
  last one returns `Corrupted` instead of `NotFound`.
- `kernel/src/tests/fat_write.rs` checks a refused write. `tools/test-serial.sh` and the README have the new count.
- The invariant V14, ADR 0062, and the comments of the reaper and the disk turn are more exact.

Decisions:

- A refused call syncs only if it has cleared the flag itself, and never on a volume with a failed write. So a refused
  call for a file in memory costs no disk request.
- No dependency, system call, or interface version changed.

Checks, on QEMU 11.1.2 and arm64 macOS:

- `tools/test-serial.sh fat-write` failed at the new check without the fix and passed all 85 checks with it.
- `cargo test -p fat32` passed 34 tests. The three for the failures above failed without the change.
- On the final code, `fat-write`, `smp-files`, `persist`, `edit`, `last-close`, and `delegate-end` passed in debug, and
  `fat-write` in release. `fs` in debug and `smp-files` in release passed before the last changes in `fat32`.
- Clippy for the workspace, plain and with all test features, `cargo fmt --all --check`, `tools/check-layout.sh`, and
  `shellcheck tools/*.sh` passed.

Limits: `/disk` mounts only FAT32, so no case covers the same calls on ext4.

## M41 delegated process control, step 3

Complete. A process marks its address space when it ends. Once its threads have stopped, the
reaper releases the page tables and mappings before the process settles. A handle or unfinished
change can keep the empty address space object alive. The ABI stays at 1.19.

- Each hold that uses an address space to change or query its mappings checks that it is live.
  An ended target returns `NotFound` after the earlier argument checks. The empty object keeps its
  address limits for those checks.
- A change takes one reference to the target when it marks the range. It finishes if only its own
  caller ends. If the target ends, the next hold gives up the change. The reaper releases the
  references left in the table. The changer releases any mapping reference it already took out.
- A call waiting for a changing range registers at the target. The hold that ends the target
  wakes those threads. An absent page of a call buffer still belongs to the caller.
- The reaper detaches the mappings and root under `OBJECTS`. It frees page tables in the existing
  batches and releases mapped objects outside that hold. The last reference to the shell carries
  no page tables or frames.
- A test kernel hands out handles to other address spaces. A handle to the empty object can
  still supply its limits during argument checking. The checked mapping lookup refuses it.
  No dependency was added.

Changed files

- `kernel/src/objects/address_space.rs` owns the end mark, the detached memory, and the reference
  of a change. `objects/mod.rs` gates access to a live space, `objects/reaper.rs` detaches its memory,
  and `process/mod.rs` marks it and wakes its waiters. `objects/device.rs` stops on a broken
  withdrawal invariant while the driver has live threads. `objects/page_fault.rs` names the
  rule that prevents a fault round from looking up an ended space.
- `kernel/src/syscall/memory.rs`, `user_memory.rs`, and `atomic.rs` name the address space where a
  round waits. Map inputs and query outputs still use the caller's buffers.
- `kernel/src/tests/delegate_end.rs` and `hooks.rs` check another address space before and after
  teardown, error ordering, waits with present and absent outputs, closed and retained handles,
  root reuse, and both owners of the mapping references during an unmap. They also pause a
  protect as it gives access and before it updates the marked range. `stop.rs`, `stop_calls.rs`,
  and `fault_wait.rs` exercise the existing cases with the new lifetime. `tests/processes.rs`
  documents when a paused map gives up. `tools/test-serial.sh` checks all 146 results of
  `delegate-end`.
- ADRs 0045, 0062, and 0063, the invariants, architecture, design, development guide, and README
  describe the implemented lifetime and when the remaining process-control work applies.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57

The broader run used the final kernel code before the last test-only helper
argument change in `delegate-end`. The case and the all-case Clippy check
were repeated after that change.

- `cargo test -p object-arena -p mapping-table -p cpu-state` passed all 75 host tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed. It also passed with
  `--features` listing `kernel/lint-all-cases` and every kernel case. The program Clippy command from
  `tools/ci.sh` passed for `x86_64-axiom-user`.
- `cargo clippy -p kernel --target aarch64-unknown-none-softfloat -- -D warnings` passed, also with
  each of `--features qemu-test`, `--features test-breakpoint`, and `--features test-panic`. Cargo
  reported the same 19 unused manifest dependencies as the base revision on ARM64.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, and
  `git diff --check` passed.
- At the first implementation, before the withdrawal correction, `tools/build-image.sh --release`,
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel`, and
  `tools/check-programs.sh` with the release program list from `tools/ci.sh` passed.
- With `AXIOM_NET_PORT=49841`, `tools/test-serial.sh CASE` passed for `delegate-end`, `last-close`,
  `stop`, `threads`, `shm`, `mem-negative`, `mem-objects`, `futex`, `user-copy`, `smp-unmap`,
  `smp-holds`, `fault-wait`, `udev-negative`, `udev-stop`, `udev-set`, `boot`, `mem-program`,
  `shm-negative`, `msg-call`, `msg-negative`, `waitset`, `timers`, `thread-program`, `tls`,
  `threads-negative`, `udev-blk`, `udev-reset`, `udev-restart`, `services`, and `limits`.
- With the same port, `tools/test-serial.sh --release CASE` passed for `delegate-end`, `stop`,
  and `udev-negative`.
- `delegate-end` runs 83 more checks than before the address-space change, including 24 added
  with the withdrawal correction. It still boots once. `stop` still runs 137 checks and
  `fault-wait` still runs 31. The changes in those two expectations follow the new target end
  rule. The late-reply test in `stop` now sends from a live peer and checks the same reply cleanup.

Costs and limits

- The largest measured `OBJECTS` hold was 464,850 guest instructions in release. It prepared
  514 page tables for a full-window protect over 256 mappings. The combined hold took
  0.97 ms at the median of 16 release samples, with a range of 0.97 to 1.33 ms.
  Applying the protect took at most 54,907 instructions per hold. The end hold with
  15 created threads and all 32 waiter bits set took 6,909. The longest object hold
  while reaping that process took 7,931.
- In a debug build with debug info, the `spawn` watermark including the probe was 13,032 of
  16,384 bytes, 64 bytes above the base revision using the same probe. That leaves 2,680 bytes
  if 672 are reserved for a timer interrupt.
- One local comparison timed the `delegate-end` QEMU process before the address-space change
  and after its first implementation. Debug took
  5.39 and 4.65 seconds. Release took 3.73 and 6.23 seconds. Both builds still boot once.
  A warm comparison across the last 24 checks measured 6.29 and 5.59 seconds in
  debug, and 3.42 and 3.68 seconds in release. Hosted CI time has not been measured.
- Only one CPU runs. The kernel flushes translations for the target root on that CPU.
  Requests and acknowledgments on other CPUs, production grants of foreign address spaces,
  and process creation and installation calls remain future work. No hardware runs or
  full hosted suites were performed here.

- After the merge with the turns for files and the first driver outside the kernel, Clippy with all test features
  and the debug cases `delegate-end`, `stop`, `smp-files`, `fault-wait`, `spawn`, `udev-driver`, and `smp-unmap`
  passed again.

Next: process creation and control calls from ADR 0063. Not started.

## M39 several CPUs, step 4

Complete for one CPU. The kernel mounts only FAT32, so no case covers ext4. The interface is 1.19
after the addition of device entries to wait sets.

File descriptions and the mounted file system have turns in arrival order. The kernel
hands each turn directly to the next waiter. A marked thread passes on a turn it receives
while unwinding. The last release of a file or directory can still wait for the disk turn.
The kernel thread waits in the same queue for reaper and shell work.

Changed files:

- `kernel/src/filesystem/` and `kernel/src/devices/block.rs` give the namespace and the
  bound disk one turn and remove the `FS` and `BLOCK` locks and their ranks.
- `kernel/src/objects/`, `kernel/src/scheduler/`, and `kernel/object-arena/` keep file
  ownership and reservations, poll the disk owner in the kernel thread's wait, and park
  marked closers until handover. Boot pins the root before taking the kernel lock.
- `kernel/src/syscall/fs.rs`, `user_memory.rs`, and `process.rs` serialize file positions and
  program reads, reserve slots for a creating or truncating open, and return file turns
  before a read waits for a page. The shell keeps the disk turn through reset.
- `kernel/src/tests/smp_files.rs` and `tools/test-serial.sh` add the turn case. Its user threads
  and the reaper wait in one queue. The case also checks shared file positions, full tables,
  marks, missing pages, and the FAT32 image after reset.
- `kernel/src/tests/fat_write.rs` checks the clean flag after three changes fail on a full
  volume. `system/filesystem/vfs/src/lib.rs` lets seeks ask for the file size only when needed.

Decisions:

- Each scheduler slot has room for one waiting ticket. The disk owner is atomic so the kernel
  thread can check it without the kernel lock. A kernel thread waiting for the disk runs user
  threads while another thread owns it.
- A namespace change, standalone truncate, and the undoing of a changing open each sync in
  the same turn. Writes and successful changing opens keep their deferred sync.
- A creating or truncating open reserves both slots before disk work. A read-only open keeps
  its previous error order for path and capacity failures.
- No dependency was added.

Costs before the merge with interrupt entries in wait sets, in instructions and bytes on QEMU 11.1.2.
The probes used RAM files and measured
512-byte reads and writes.

| Call | Release instructions before | After | Release stack bytes before | After |
| --- | ---: | ---: | ---: | ---: |
| Read | 3,793 | 4,675 | 2,656 | 2,848 |
| Write | 2,979 | 3,863 | 2,624 | 2,608 |
| Open existing | 3,995 | 4,400 | 2,048 | 2,096 |
| Last close | 1,657 | 1,963 | 1,856 | 2,032 |

The longest observed hold that managed the turn queue took 718 release instructions.
In the creating open, the longest kernel-lock hold rose from 1,348 to 4,214 release
instructions and from 23,122 to 44,009 in debug. The largest stack measured among the
file calls was 6,200 bytes in debug. The sample spawn used 11,512 of 16,384 bytes in debug.

Checks before the merge with interrupt entries in wait sets:

- `cargo test -p object-arena` passed 15 tests. `cargo clippy --workspace --all-targets -- -D warnings`
  passed, as did the same command with `kernel/test-smp-files` alone and with
  `kernel/lint-all-cases` and every test feature together. The programs passed Clippy
  on their own target with the settings from `tools/ci.sh`. The ARM64 loader and
  the ARM64 kernel passed Clippy. The kernel also passed with `qemu-test`,
  `test-breakpoint`, and `test-panic` separately.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `git diff --check`, `tools/build-image.sh --release`, `tools/check-vector-use.sh`,
  and `tools/check-programs.sh` passed.
- `AXIOM_NET_PORT=49821 tools/test-serial.sh CASE` passed in debug for `smp-files`,
  `smp-holds`, `smp-ipc`, `smp-lock`, `fs`, `fs-negative`, `fat`, `fat-write`,
  `persist`, `edit`, `block`, `spawn`, `stop`, `last-close`, `delegate-end`,
  `userland`, `shell`, `threads`, `limits`, `device-reset`, `udev-blk`,
  `udev-restart`, `boot`, and `msg-call`. The same command with `--release` passed
  for `smp-files`, `fat-write`, `persist`, `stop`, and `boot`.
- The new case has 18 checks. The final debug run took 30 seconds and the release run
  took 18 seconds. The host found the disk clean and the written file present after reset.
- Eleven wrong kernels failed the targeted checks. The two that lost progress ended at
  the harness limit.
- Not run: the full QEMU suites on macOS, hardware, and a second CPU. Hosted CI runs every case.

After the merge, refused namespace changes, creating opens, and truncates try to sync before
handing over the disk. Set-relative and current-relative seeks use only the file turn.
The FAT32 case now has 84 checks. The file-turn case now has 25.

Checks on the merged code:

- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, and
  `git diff --cached --check` passed.
- `cargo test -p object-arena -p vfs -p wait-set -p abi -p user-runtime` passed 162 host tests.
  The user runtime has no host tests of its own.
- `cargo clippy --workspace --all-targets -- -D warnings` passed. It also passed with
  `kernel/test-smp-files` alone and with all test features together under `kernel/lint-all-cases`.
  The program Clippy step from `tools/ci.sh` passed. Clippy for the ARM64 kernel passed with
  its default features and with each of `qemu-test`, `test-breakpoint`, and `test-panic` separately.
- `AXIOM_NET_PORT=49821 tools/test-serial.sh CASE` passed in debug for `smp-files`, `smp-holds`,
  `smp-ipc`, `udev-set`, `waitset`, `fs`, `fat-write`, `persist`, `last-close`, `stop`,
  `delegate-end`, and `boot`. The same runner with `--release` passed for `smp-files`, `fat-write`,
  and `udev-set`. On QEMU 11.1.2, the runner took 27 seconds for `smp-files` in debug and 9 seconds
  in release, including the image build and the host disk checks.
- Ten deliberate regressions built and booted. Nine failed at the affected checks. The marked
  cleanup regression failed at the 60-second QEMU limit after the FIFO checks.

Step 5a of ADR 0062 is not started.
- After the later merge with the first driver outside the kernel, Clippy with all test features and the debug cases
  `udev-driver` and `smp-files` passed again.

## M40 device access, step 7

Complete. A program outside the kernel drives a VirtIO disk. It has the device, its interrupt, and the channel of
one client, and no other handle. The kernel's driver and the program use the same libraries. The program uses ABI 1.19 and
the existing system calls.

Step 6, the ports of assigned devices, is open. This driver needs no port, so it came first.

The driver is `disk-driver`, and only the test case `udev-driver` packs it. `/disk` stays with the driver of the kernel.
Without an IOMMU, a driver is still trusted with the whole machine, and only test images hand out devices.

Changed files:

- `drivers/virtio/core/` writes the MSI-X vector of a queue and reads it back. `drivers/storage/virtio-blk/` has the wait
  inside a request as the trait `Wait`. `drivers/network/virtio-net/` asks for no vector.
- `system/device-manager/pci/` has the trait `ConfigRead`, for a caller that can only read configuration space. Its new
  file `virtio.rs` has the walk through the VirtIO capabilities, which was in `kernel/src/devices/virtio.rs`.
- `kernel/src/devices/block.rs`, `virtio.rs`, `registry.rs`, `reset.rs`, and `arch/x86_64/pci_config.rs` use both and
  behave as before.
- `tests/kernel/disk-driver/`, `disk-client/`, and `disk-protocol/` are new: the driver, its client, and what they say to
  each other. `tests/kernel/devicetest/` sets the vector through the library.
- `kernel/src/tests/devices/driver.rs` and `driver/measure.rs` are the new case. `tests/hooks.rs` counts the calls of a
  program for it, with one line in `syscall/mod.rs` that no other build has. `arch/x86_64/testing.rs` reads the time
  stamp counter.
- `tools/mkfatdisk` prints one file of a volume with `--read`. `tools/test-serial.sh`, `build-image.sh`, `programs.sh`,
  and `kernel/Cargo.toml` have the case. `tools/ci.sh miri` runs `disk-protocol` too.
- `runtime/native/` lets a program ask whether a deadline has passed, and lets a service refuse a channel that cannot
  carry its handles.
- ADR 0060, the invariants D2, D3, D4, D13, and D14, the architecture, the design, the development guide, and the README
  describe the change.

Decisions:

- The driver copies data twice, between the pinned pages, a buffer of its own, and the memory that it shares with its
  client. A client can change the shared memory at any time, and the pinned pages stay with the device until its reset.
- The driver makes the channel that clients connect to, and sends its end to whoever has started it. A `spawn` grant
  cannot carry the reader of a new channel.
- The driver ends after a wrong completion, after a passed time limit, and when its device or its client is gone. It
  tries nothing again. Its exit status says why, and the kernel resets the disk.
- Before each request the driver asks for its interrupt with a deadline of 0. That fails if the device is gone, so the
  driver does not touch registers that are no longer there.
- `virtio-core` no longer has the trait `Deadline` and the type `Capability`. `Wait` and `pci` replace them.
- No outside dependency was added. The three new crates are part of the workspace.

The case `udev-driver` has 46 checks, including HELLO capacity and an interrupt beyond the
deadline with the used ring empty. The case `udev-blk` has 67 checks.

Measurement of the final driver, 1,000 reads of each kind in release on QEMU 11.1.2.
Times are in microseconds.

| Read | Least | Median | Most |
| --- | --- | --- | --- |
| 512 bytes in the kernel | 13.9 | 18.9 | 97.9 |
| 32 KiB in the kernel | 75.9 | 81.9 | 275.9 |
| 512 bytes through the driver | 193.9 | 207.9 | 1609.5 |
| 32 KiB through the driver | 301.9 | 317.9 | 641.8 |

Both jobs through the driver recorded 1,002 client calls and 6,000 driver calls, with 1,000
interrupts per job. The 512-byte job recorded 1,002 client switches and 2,000 driver switches.
The 32 KiB job recorded 1,001 client switches and 2,000 driver switches. The counters cover
dispatch through receipt of the timing report.

A read with one blocking interrupt wait uses `channel_call` in the client. The driver's calls
are `object_wait`, `channel_receive`, `interrupt_wait` with a zero deadline, `clock_read` for
the deadline, the blocking `interrupt_wait`, and `channel_send`. A completion already in
the ring can skip the wait. A hint without a completion can add calls. ADR 0060 records the
other measured jobs and what they cover.

Checks before the merge on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p pci -p virtio-core -p virtio-blk -p virtio-net -p disk-protocol -p mkfatdisk` passed, with 98, 6, 15,
  11, 7, and 8 tests.
- `cargo miri test -p virtio-core` and `cargo miri test -p virtio-blk` passed.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all kernel test
  features together. It passed for the kernel with each of `test-udev-driver` and `test-udev-blk` alone, for the programs
  on their own target, and for the ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, ShellCheck, `cargo metadata --locked`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and `tools/check-programs.sh`
  passed, the last one also for the driver and its client.
- These cases passed in debug: `udev-driver`, `udev-blk`, `udev-reset`, `udev-stop`, `udev-restart`, `udev-negative`,
  `device-reset`, `boot`, `block`, `fat`, `fat-write`, `disk`, `persist`, `net`, and `netd`.
- `udev-driver`, `udev-blk`, and `boot` passed in release.
- After these debug runs only the client and a host test changed, and `udev-driver` ran again.
- `udev-driver` takes 24 to 28 s, and up to 61 s on a busy host.
- `cargo deny check`, `tools/notices.sh`, the other cases, Miri for the other crates, and the ext4 checks were not run
  here. Hosted CI runs them on Ubuntu 24.04.

Checks on the resolved merge with the same tools:

- `cargo fmt --all --check`, `rustfmt --edition 2024 --check runtime/native/tests/sync.rs`,
  `tools/check-layout.sh`, `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `cargo metadata --locked --offline --format-version 1` passed. So did `git diff --check`,
  `git diff --cached --check`, and `git diff --check 0f5f596`.
- `cargo clippy --workspace --all-targets -- -D warnings` passed with the default features and
  with `--features` listing `kernel/lint-all-cases` and all kernel test features. The programs'
  Clippy step from `tools/ci.sh` passed for `x86_64-axiom-user`. `cargo clippy -p kernel
  --target aarch64-unknown-none-softfloat -- -D warnings` passed with the default features
  and separately with each of `qemu-test`, `test-breakpoint`, and `test-panic`. Cargo reported
  unused dependency warnings for the ARM64 kernel manifest.
- Separate debug runs of `tools/test-serial.sh` passed for `udev-driver` (44 checks and the
  host file comparisons), `udev-set` (112), `udev-blk` (67), `block` (46), and `boot`.
  Each boot exited QEMU with status 33. Release tests ran before the merge.

Checks after the merge with `main` and the last corrections, on the same arm64 Mac:

- `cargo test -p pci -p virtio-core -p virtio-blk -p virtio-net -p disk-protocol -p user-runtime`
  passed. The five crates with host tests passed 99, 6, 16, 11, and 8 tests, respectively.
- `cargo miri test -p virtio-core` passed 6 tests and `cargo miri test -p disk-protocol` passed
  8 tests in 8.39 seconds of wall time. CI now includes the latter. The final `virtio-blk` Miri
  run is left to hosted CI.
- Clippy passed with `cargo clippy --workspace --all-targets -- -D warnings`, and with
  `--features` listing `kernel/lint-all-cases` and all kernel test features. The programs'
  Clippy step from `tools/ci.sh` passed. The ARM64 kernel Clippy command above passed for
  each of the same four feature selections. Cargo reported existing ARM64 manifest warnings.
- `cargo fmt --all --check`, `rustfmt --edition 2024 --check runtime/native/tests/sync.rs`,
  `tools/check-layout.sh`, `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`,
  `cargo metadata --locked --offline --format-version 1`, and `git diff --check` passed.
- Separate debug runs of `tools/test-serial.sh` passed for `udev-driver` three times,
  `udev-blk`, `udev-set`, `block`, `net`, and `boot`. `tools/test-serial.sh --release
  udev-driver` passed. The runner checked 46 driver assertions and both file comparisons
  in each driver run. All these QEMU boots exited with status 33.

Limits:

- A device that is stopped between the question of the driver and its last access to a register ends the driver by a page
  fault. Its client gets `OutcomeUnknown` in place of a reply.
- The driver serves one client and one request at a time, and a new client needs a new driver.
- Nothing starts a driver again after a fault. The test case does it.
- The times are those of an emulator in software on another architecture. They say little about hardware.
- Nothing was run on hardware.

Next: the ports of assigned devices, not started.

## M37 waits and clocks, step 9

Complete. A program can watch an assigned device and the interrupts of that device in a wait set, beside its channels,
processes, threads, and timers. So a driver outside the kernel can wait for its clients and for its hardware with
one call. The ABI version is 1.19. No call and no record is new.

- An event of an interrupt has the count of its messages. It comes again in each wait until the driver
  acknowledges the count with `interrupt_wait` and the deadline 0. After the end of the use the event has the count 0.
- A device has an event when it is neither preparing nor stopping, which is the condition settled of `object_wait`.
  At the end of a use this comes after the last pin of its memory is gone. A stuck device has the event too, and
  keeps that memory.
- The handler takes no lock for this. After the count it sets one bit for its source, in an array outside every
  object. A set knows the sources of its interrupts, and the scheduler looks at their bits when it chooses a thread, and
  in the last step of a switch.
- A round of `wait_set_wait` takes the bits first and looks at the counts after that, so a message is an event
  wherever it comes. The round also wakes the other threads of the set, because it can still fail.
- A round asks once for the state of the device of an entry, and the event has the count of that look.
- An interrupt has one entry at most, and an entry and a waiting thread exclude each other.
- A driver that sees the count 0 removes the entry or closes the interrupt. Else every wait returns at once.
- A source leaves the set in the hold that ends the use of the device, so the next driver that gets it does not
  reach the old entry.

Changed files:

- `kernel/src/arch/x86_64/interrupt_signals.rs` is new and has the bits. `message_interrupts.rs` sets and clears them.
- `kernel/src/objects/interrupt_entries.rs` is new. It keeps the sources of the sets, and takes a message from its bit
  to the entry. `wait_set.rs`, `device.rs`, `conditions.rs`, and `mod.rs` use it.
- `kernel/src/scheduler/mod.rs` has the bits as a condition of a wait on a set. `kernel/src/syscall/wait_set.rs`
  accepts both objects and fills in the count, and `syscall/device.rs` lets the deadline 0 acknowledge beside an entry.
- `kernel/wait-set/` passes the value of a look on to its event. `protocols/kernel-abi/` has version 1.19, and `runtime/native/`
  has `Event::deliveries`.
- `kernel/src/tests/devices/sets.rs`, `set_ends.rs`, and `set_rows.rs` are the new case `udev-set`, with
  `tests/kernel/devicetest/src/set.rs` as its program. `smp_ipc.rs` has one more check. `hooks.rs`, `set_client.rs`,
  the other tests of devices, `kernel/Cargo.toml`, `tools/build-image.sh`, and `tools/test-serial.sh` follow.
- ADRs 0060, 0061, and 0062, the invariants, the architecture, the design, the development guide, and the README
  describe the change.

Decisions:

- The value of an event is 0 once the device is not running, because its source can already count for another driver.
- A set also watches the sources of paused entries. A message for one costs its threads a round that finds
  nothing. The handler masks the source at the second message, so this ends. In exchange a pause changes no mask.
- A round moves all entries behind the bits to the ready list, at most 190, one for each vector. This does not count
  against its 128 looks.
- An interrupt whose device has ended can still be added, and is reported at once.
- Each look at an interrupt or a device takes the lock of the device list by itself. In release the largest round has
  about 260,000 instructions by calculation, from a measurement with ten interrupts. That is 0.4 ms in emulation, so
  the round is not split. ADR 0062 has the numbers.
- The bits take 32 bytes, and the last interrupt object of each source 1 KiB. A wait set has 128 bytes besides its
  entries, in place of 96.
- No dependency was added.

Changed expectations:

- `abi-version`: the kernel names itself 1.19, and the later version that it refuses is 1.20.
- `udev-negative`: one check expected that a wait set refuses a device, and one that it refuses an interrupt. Both now
  expect an entry. The number of its checks did not change.
- `smp-ipc`: 22 checks in place of 21.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p wait-set` passed 96 and 22 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all
  kernel test features together. It passed for the kernel with each `test-udev-` feature, `test-smp-ipc`,
  `test-waitset`, `test-timers`, and `test-device-reset` alone, for the programs on their own target, and for
  the ARM64 kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed. The release kernel has 1,071,352 bytes.
- These cases passed in debug: `udev-set` (112 checks), `udev-blk` (67 checks), `udev-stop` (92 checks),
  `udev-negative` (256 checks), `udev-reset`, `waitset`, `timers`, `smp-ipc` (22 checks), `smp-holds`,
  `abi-version`, `netd`, and `services`.
- `udev-set` and `waitset` passed in release.
- The instructions of a round were counted in a scratch copy with a probe, in release.
- `cargo deny check`, `tools/notices.sh`, the other cases, Miri, and the ext4 checks were not run here. Hosted CI runs
  them on Ubuntu 24.04.

Limits:

- One CPU runs. The order of the count, the bit, and the look is written for several, and no test has two.
- The test kernel sends most messages itself, at the points where they have to come. The program gets the
  interrupts of the disk itself.
- No case has more than two interrupts in one set. The measurement had ten.
- On several CPUs a round can wait for a step of a reset, which holds the lock of the device list. Step 5a of ADR 0062
  has to look at that.
- The serial input has no interrupt object yet.
- Nothing was run on hardware.

Next: the first driver outside the kernel, step 7 of ADR 0060. Not started.

## M39 several CPUs, step 3b

Complete, for one CPU. A thread that has to stop adds nothing in a later hold of its call, and an ended process gets
no thread. Two readers of the console can no longer get the same byte, and the serial port is no longer written
under the kernel lock. No system call changed, and no second CPU starts.

- Every hold that adds a handle, an object, a thread, a mapping, or a message for its caller first looks whether that
  thread has to stop. If so, the call undoes what it has done. A program never sees this refusal. The parts of a new
  child that no other thread can reach are the exception. They go back if the hold that makes the child refuses.
- No thread is created or started in a process that has ended.
- An endpoint in a message that nobody receives counts as queued until the reference of that message is
  dropped. Until now it counted only until its message left the queue. In between, another CPU could have put
  an endpoint with a full queue into it, and the release would have needed more than its 63 places.
- `write` to the console copies its bytes under the kernel lock, and prints them after it. The output of one thread
  keeps its order, and the bytes of one `write` stay together. The writes of two threads can come in either order.
  An empty `write` does not wait for the console.
- Whoever takes bytes from the console input holds a lock of its own. The number of processes with a claim is
  under that lock, and the kernel's shell looks at it for each byte. A `read` whose byte went to another reader
  waits again.
- An `open` that has created or truncated a file and then gets no handle now syncs the volume. It left it
  marked as not clean before.

Changed files:

- `kernel/src/console/input.rs` is new and has the input ring, the lock of its consumer, and the claims. `console/mod.rs`,
  `console/shell.rs`, and `synchronization/order.rs` follow.
- `kernel/src/syscall/mod.rs` looks for the mark in `with_own_handles`. `process/mod.rs` looks for it when it creates
  a process, and at the state of the process when it creates or starts a thread.
- `kernel/src/objects/mod.rs` ends the count of a queued endpoint in `release_in`. `ipc/mod.rs`, `ipc/calls.rs`,
  `syscall/ipc.rs`, and `syscall/messages.rs` no longer do it when they detach a queue. `objects/reaper.rs` gives the claim back.
- `kernel/src/syscall/console.rs` prints after the hold and waits again. `syscall/fs.rs` closes a file that got no handle
  as any other. `syscall/message_call.rs` takes the call back also in a marked thread.
- `kernel/src/tests/smp_holds.rs` is the new case `smp-holds`. `tests/mod.rs`, `hooks.rs`, `input.rs`, `sched.rs`,
  `spawn.rs`, `stop.rs`, `delegate_end.rs`, `threads_beside.rs`, `devices/stop.rs`, `kernel/Cargo.toml`, and `tools/test-serial.sh` follow.
- ADR 0062, the invariants, the architecture, the development guide, and the README describe the change.

Decisions:

- The look for the mark is in one function for all holds that are no rounds, and not in each call. A call may not
  use that function to clean up, because a thread that has to stop does not get in.
- A mark is enough for the caller's own process, because the hold that ends a process marks its threads.
- A reply that a send discards was never in a queue, so its release changes no count. ADR 0062 said otherwise.
- A process claims the input when one of its threads waits for it, as before. A program that finds bytes without
  waiting has no claim.
- One expected value of an older case changed, in `udev-stop`. A process that ends between the call of `device_start`
  and its hold does not become the driver any more. So the device is not turned on, and stays ready for another process
  with a handle. Before, it was turned on and reset at once.
- With several CPUs, the kernel thread can wait up to 3.7 s for the console while other CPUs write. ADR 0062 names
  two ways to end that. One of them is chosen before other CPUs run threads (step 6).
- No dependency was added.

Costs in release, in instructions of the emulator inside the call, median of 25, before and after:

| Call | Before | After |
| --- | --- | --- |
| `duplicate` | 437 | 456 |
| `thread_self` | 441 | 460 |
| `thread_create` | 1,152 | 1,187 |
| `memory_create`, one page | 1,821 | 1,872 |
| `open` of a file | 4,339 | 4,431 |
| `write` to the console, 1 and 64 bytes | 1,777, 2,849 | 1,806, 2,815 |
| `read` from the console, 8 bytes | 1,790 | 1,818 |
| `channel_send`, 64 bytes | 2,838 | 2,889 |
| `channel_receive`, 64 bytes | 5,526 | 5,492 |
| `close` of a reader with 32 unread handles, 8 of them channel ends | 29,843 | 29,968 |

So one look for the mark costs about 19 instructions. The kernel's shell no longer walks all 1,024 objects at each of its
turns.

The part of `write` for the console is a function of its own, so a `write` to a file does not carry its buffer of 1 KiB.
The deepest `write` to a file on the FAT32 volume takes 6,920 bytes of the kernel stack in debug (7,000 before),
and 3,088 in release (3,424 before). A `write` to the console takes up to 3,848 in release (2,648 before), because the
buffer now stays until the bytes are printed.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57. They ran before the merge with step 5 of the device access
and before the last changes, which the second list covers:

- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all
  kernel test features together, and with `kernel/test-smp-holds` alone. It passed for the programs on their own
  target, and for the ARM64 kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed. The release kernel has 1,015,208 bytes.
- These cases passed in debug: `smp-holds` (then 24 checks), `smp-ipc`, `smp-lock`, `smp-unmap`, `cpu-data`, `exceptions`,
  `stop`, `delegate-end`, `last-close`, `threads`, `threads-negative`, `thread-program`, `process`, `spawn`, `services`,
  `service`, `ipc`, `msg`, `msg-call`, `msg-negative`, `shm`, `shm-negative`, `waitset`, `timers`, `futex`, `limits`,
  `handles`, `sched`, `input`, `shell`, `userland`, `user-copy`, `fault-wait`, `mem-objects`, `mem-negative`,
  `mem-program`, `memory`, `fs`, `fs-negative`, `fat`, `fat-write`, `persist`, `edit`, `block`, `udev-stop`, `udev-blk`,
  `udev-reset`, `udev-restart`, `udev-negative`, `device-reset`, `net`, `netd`, `abi-version`, `apic`, and `boot`.
- `smp-holds`, `smp-ipc`, `stop`, `last-close`, `msg`, `shell`, `threads`, and `udev-stop` passed in release.
- No library crate changed, so no host tests were run. `cargo deny check`, `tools/notices.sh`, the other cases, Miri,
  the ext4 checks, and QEMU 8.2.2 were not run here. Hosted CI runs them on Ubuntu 24.04.

After the merge, `smp-holds`, `udev-stop`, `udev-negative`, and `stop` passed in debug, and Clippy with all cases. Then
the console part of `write` moved, an empty `write` stopped taking the lock, and `smp-holds` got three more checks. After that:

- `smp-holds` (27 checks), `msg-call`, `stop`, `ipc`, `fs`, `fat-write`, `sched`, `spawn`, `input`, and `boot` passed in
  debug, and `smp-holds` in release.
- `cargo clippy --workspace --all-targets -- -D warnings` passed again, also with all cases and with
  `kernel/test-smp-holds` alone. So did `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, and
  `git diff --check`.
- The release image was not built again, so the size above is from before the merge.

Limits:

- One CPU runs, so hooks do what another one would do. That the lock of the input keeps two consumers apart shows only in
  the code. No case has two CPUs that print.
- A hook marks a thread before ten kinds of hold. The other calls use the same two functions, and no check has them.
- `open` still looks for free slots before its disk work and does not reserve them. Another CPU could take them, and
  the volume would be changed although the call fails. The turns of the file system come with step 4.
- All measurements are from QEMU's software emulation. Nothing was run on hardware.

Next: step 4 of ADR 0062, turns for files and the file system. Not started.

## M40 device access, step 5

Complete. The driver of a device can give memory to it. `device_pin` pins whole pages of a memory object and
returns one address for each page, which the driver writes into its device. The memory stays with the device as
long as the device could still write to it. An unmap, a protect, a close of the handle, and the end of the driver
change nothing about that. The kernel releases the memory after a confirmed reset and its fence. The ABI version is
1.18.

Until now a request that was under way when a driver ended could write into memory that already had a new owner.
That can no longer happen with memory from `device_pin`. A device that does not confirm its reset keeps its
memory, also without a handle. The next assignment takes the memory over, and a confirmed reset frees it.

**Without an IOMMU, a driver is still trusted with the whole machine.** Nothing stops it from giving its device
another address. Only test images hand out devices.

Changed files:

- `protocols/kernel-abi/` has the number 93, `PinRequest`, both kinds of access, the limit of 512 pages, and version
  1.18. `runtime/native/src/devices.rs` has the function.
- `kernel/src/devices/pins.rs` is new and has the pins of one device. `registry.rs` keeps them in the entry of the
  device, checks a new one, and gives them back after the reset. `information.rs` shows their bytes, and `reset.rs`
  records the release of the last one in test kernels.
- `kernel/src/objects/device.rs` takes a reference for each pin, and the kernel thread drops them.
  `memory_object.rs` shows the pages of an object.
- `kernel/src/syscall/device.rs` has the call, and `mod.rs` its number.
- `kernel/src/tests/devices/pins.rs` and `pin_rows.rs` are new. The first has what the cases share, and the second is
  a part of `udev-negative`. `interrupts.rs`, `reset.rs`, `stop.rs`, `negative.rs`, `mod.rs`, `memory/pages.rs`,
  `tests/kernel/devicetest`, and `tools/test-serial.sh` follow.
- ADRs 0060 and 0062, the invariants with the new D14, the architecture, the design, the development guide, and the
  README describe the change.

Decisions:

- Each pin has one reference to its memory object, in one of 32 places of the registry entry. So a pin needs no heap
  memory, and a stuck device keeps its pins without a handle.
- A pin of one page keeps the whole object.
- A page counts once for each pin that has it, in the limit of 4,096 pages and in `DeviceInfo`.
- A pin of more than 512 pages is `InvalidArgument`, and a limit of the device is `OutOfMemory`.
- Each reference goes in a hold of its own. The kernel thread goes on with the next one until the tick count has changed. The
  vectors come back after the last one.
- The record of a memory object does not show pins. Only the device shows them.
- No dependency was added.

Changed expectations:

- `udev-reset`: 85 checks in place of 78, with 26 assignments in place of 23 and 7 stuck devices in place of 5.
- `udev-stop`: 92 checks in place of 82, with 37 assignments in place of 34.
- `udev-blk`: 67 checks in place of 60. `devicetest` gets its addresses from `device_pin` and no longer from the test
  kernel. The runner limits the speed of the second disk, so a read stays under way.
- Every case now fails if the kernel log says that the release of a reference failed. No case needs an exception.
- `abi-version`: still 23 checks. The kernel names itself 1.18, and the later version that it refuses is 1.19.
- `udev-negative`: 256 checks in place of 212, with 55 assignments in place of 45. The number 93 left its list of
  numbers without a call, because it is `device_pin` now. The number 97 left it too, because it is `clock_read`,
  and 107 is new there.

Costs in instructions of the emulator, for one hold of the kernel lock:

| Work | Release | Debug |
| --- | --- | --- |
| `device_pin` with 1 page | 4,600 | 71,000 |
| `device_pin` with 512 pages | 16,600 | 377,000 |
| Release of one pin | Below 1,500 | 17,000 |

The new call uses up to 1,936 bytes of the kernel stack of its thread in release and 6,312 in debug, of 16 KiB.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p pci -p virtio-core` and `cargo test -p user-runtime` passed, with 96 tests in `abi`, 92 in
  `pci`, and 6 in `virtio-core`.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all kernel test
  features together. It passed for the kernel with each of `test-udev-reset`, `test-udev-stop`, `test-udev-blk`,
  `test-udev-negative`, `test-udev-restart`, and `test-device-reset` alone, for the programs on their own target, for
  the ARM64 loader, and for the ARM64 kernel with none and with each of `qemu-test`, `test-breakpoint`, and `test-panic`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and `tools/check-programs.sh`
  passed.
- These cases passed in debug: `udev-reset`, `udev-stop`, `udev-blk`, `udev-negative`, `udev-restart`, `device-reset`,
  `mem-objects`, `mem-negative`, `memory`, `smp-unmap`, `last-close`, `delegate-end`, `limits`, `abi-version`, `stop`,
  `handles`, `process`, and `boot`.
- `udev-reset`, `udev-stop`, `udev-blk`, `udev-negative`, and `mem-objects` passed in release.
- After the last changes, which are only in tests, in the runner, and in documents, these ran again: Clippy with all
  cases and with each of `test-udev-reset`, `test-udev-stop`, `test-udev-blk`, and `test-udev-negative` alone,
  formatting, layout, and ShellCheck. So did `udev-reset`, `udev-stop`, `udev-blk`, `udev-negative`, `mem-objects`,
  `spawn`, `msg-negative`, `waitset`, `limits`, and `framebuffer-boot` in debug, and `udev-reset` and `udev-negative`
  in release.
- `cargo deny check`, `tools/notices.sh`, the other cases, Miri, and the ext4 checks were not run here. Hosted CI runs
  them on Ubuntu 24.04.

Limits:

- An address that a driver did not get from `device_pin` is not protected, because no IOMMU is in use.
- There is no call that releases a pin. A driver that needs other memory has to stop its device first.
- QEMU keeps no write of a device back until the reset. With bus mastering off, the read that is under way does not
  reach memory in any case. So the cases show the order of the reset, the fence, and the release, and not that the hardware
  needs it. In a kernel that left bus mastering on and freed the frames early, the read did overwrite the memory of the
  next owner, and `udev-blk` failed.
- The test of a disk that serves a client, and the 50 rounds of ADR 0060, come with the first driver.
- Nothing was run on hardware.

Next: the ports of assigned devices, not started.

## M39 several CPUs, step 3a

Complete, for one CPU. The kernel no longer relies on user memory and page tables that hold still while it
works on them, and it knows which CPU can still use an address space. No system call changed. No second CPU
starts, and nothing asks another CPU to drop a translation yet.

- The kernel copies the memory of a program with one instruction for each byte: a string instruction for
  whole words, and atomic loads and stores for the bytes at the ends. It never looks at the original again. No
  Rust reference covers memory that a program can write, also not in a test kernel.
- Every page-table entry changes in one atomic operation. A bit that the page walker of a CPU sets
  meanwhile stays.
- A CPU publishes the page tables that it is about to load and those that it has. The kernel looks at
  both for every CPU before it frees the tables of an address space. Tables that are still used are a panic.
- A page fault can come from a translation that is older than the page tables. The handler compares the record
  of the mapping with the entry. If both allow the access, it drops the old translation, and the program goes
  on. If the page tables are damaged, the kernel panics. A fault with any reason that is not only the access,
  such as a reserved bit in an entry, ends the program without this comparison.
- A new page of the kernel is refused below an entry that is no table, or not one that the kernel writes. No entry in
  use changes for it.
- Two holds of a lock could take longer than 1 ms in release, and are split. An object of 512 MiB
  goes back in 32 holds of 0.3 ms in place of one of 9.8 ms. The page tables of a full address space go back in 17 holds
  of about 0.1 ms in place of one of up to 1.8 ms.

Changed files:

- `kernel/src/arch/x86_64/paging/` is new. `entries.rs` has the page tables, `user_bytes.rs` the copies,
  `roots.rs` the load of a root, and `testing.rs` the entries that only the test case writes. `paging.rs` uses
  them in place of `OffsetPageTable` of the `x86_64` crate. `arch/x86_64/mod.rs` and `scheduler/switch.rs`
  pass the index of the CPU to the load of a root.
- `kernel/cpu-state/src/access.rs` can say whether one CPU has published a root, with a host test.
- `kernel/src/arch/x86_64/interrupts.rs` reads the raw error code of a page fault.
- `kernel/src/objects/page_fault.rs` is new and decides what a page fault means. `address_space.rs`, `mod.rs`,
  and `process/mod.rs` follow.
- `kernel/src/memory/mod.rs` frees page tables in several holds, and `pages.rs` frees the frames of an object so.
- `kernel/src/tests/smp_unmap.rs` is the new case `smp-unmap`. `hooks.rs`, `mod.rs`, `proxy.rs`, `stop.rs`,
  `user_copy.rs`, `futex/mod.rs`, `arch/x86_64/testing.rs`, `kernel/Cargo.toml`, and `tools/test-serial.sh` follow.
- ADRs 0045, 0059, and 0062, the invariants, the architecture, the design, the development guide, and the README
  describe the change.

Decisions:

- The roots stay in the table of `cpu-state` and are not in the block of a CPU, because other CPUs read them.
- A mapping without permissions has no entry in the page tables. So the panic for a missing entry is only for a
  mapping that allows some access.
- The page tables for a whole range are still made in one hold, which takes 0.7 to 1 ms for the largest range. That is
  below the limit. A split would first need a promise of their frames.
- `device_start` stays one hold of two locks. With a table of 2,048 entries it took 1.3 ms in the median here.
  It has to be split, or shown to be short, before a second CPU runs. ADR 0062 has this in its order of work.
- Whole words are copied with `rep movsq`. Intel lets another CPU see its stores out of order or twice, so the kernel
  promises no order inside a copy. Nothing depends on one.
- In a debug kernel some holds take 1 to 5 ms. The limit of 1 ms is for release.
- No dependency was added, and no expected value of an older case changed.

Costs in release, in instructions of the emulator, before and after:

| Operation | Before | After |
| --- | --- | --- |
| System call | 166 | 180 |
| Copy from a program, 8 bytes, 4 KiB, 8 KiB | 248, 759, 1,452 | 256, 767, 1,472 |
| Copy to a program, 8 bytes, 4 KiB, 8 KiB | 287, 798, 1,534 | 278, 789, 1,518 |
| Map, protect, unmap 512 pages | 50,889, 53,524, 48,799 | 50,848, 56,089, 48,236 |
| Yield with a switch | 1,205 | 1,143 |

In time these showed no difference: 1 µs for a copy of 4 KiB, 2 µs for 8 KiB, 30 µs for 512 pages, 1 µs for a
system call, and 14.5 µs for a yield with a switch. In debug a copy of 4 KiB takes 7,638 instructions in place
of 6,553. The deepest kernel stack, that of `spawn`, did not change. Other paths that copy or change a mapping
are up to about 330 bytes deeper in debug. [ADR 0062](adr/0062-several-cpus.md#the-longest-holds) has the longest
holds and the method.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p cpu-state` passed 34 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all
  kernel test features together, and with `kernel/test-smp-unmap` alone. It passed for the kernel with each of
  `test-user-copy`, `test-futex`, `test-stop`, `test-fault-wait`, `test-memory`, `test-bad-root`,
  `test-threads`, `test-udev-negative`, and `test-mem-negative` alone, for the programs on their own target,
  and for the ARM64 kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed. The release kernel has 1,017,632 bytes.
- These cases passed in debug: `smp-unmap` (33 checks and six panics), `user-copy`, `fault-wait`, `futex`,
  `threads`, `mem-objects`, `mem-negative`, `memory`, `bad-root`, `process`, `stop`, `delegate-end`,
  `last-close`, `waitset`, `smp-ipc`, `cpu-data`, `sched`, `udev-stop`, `udev-negative`, `exceptions`,
  `limits`, `spawn`, `shm`, `msg`, `udev-blk`, `boot`, and `timers`.
- `smp-unmap`, `user-copy`, `spawn`, `fault-wait`, `stop`, `threads`, and `boot` passed in release.
- `smp-unmap` also passed in debug with QEMU 8.2.2 of Ubuntu 24.04 in a container, all seven boots.
- After these runs only documents changed. `cargo deny check`, `tools/notices.sh`, the other cases, Miri, and
  the ext4 checks were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- One CPU runs, so hooks do what another one would do. No torn access and no missing fence can show here. The
  models in `cpu-state` cover the fences.
- No check holds that an entry is filled or taken in one operation, or that the bytes at the ends of a copy are read
  once. A plain load and store there would pass.
- QEMU drops the old translation at a page fault, as Intel's CPUs do. A case counts that the handler drops it too, but
  does not show that it has to.
- All measurements are from QEMU's software emulation. Nothing was run on hardware.
- A register write that turns on the memory of a device takes up to 2 ms in QEMU under a lock.
- Another CPU can see the stores of one copy out of order or twice. No check shows this.

Next: step 3b of ADR 0062, marks and ended processes in holds that add something. Not started.

## M40 device access, step 4

Complete. The driver of a device can wait for its interrupts. `interrupt_create` makes an object for one
entry of the device's MSI-X table, and `interrupt_wait` acknowledges the messages that the driver has seen
and returns the count once there are more. The scheduler checks the count itself, so a message between the
check and the wait is not lost. The interrupt handler masks an entry at the second message that nobody has
acknowledged. So a device or a driver that misbehaves stops only its own source. The ABI version is 1.17.

`device_start` now also turns on MSI-X, with every entry masked, and bus mastering. The end of the use turns
both off in its first hold and wakes the thread that waits. The vectors of the device come back after its
reset, once the CPU has no message of them left to take. A device that is stuck keeps them.

**Without an IOMMU, a driver is now trusted with the whole machine.** Its device can read and write all
memory and raise any interrupt. The boot log says `no IOMMU in use, drivers are trusted with all memory`.
Only test images hand out devices.

Changed files:

- `protocols/kernel-abi/` has the numbers 94 and 95, the kind 32, the limit of 8 interrupts, and version
  1.17. `runtime/native/src/devices.rs` has both functions.
- `system/device-manager/pci/` turns MSI-X and bus mastering on and off, and writes the message of one entry.
  The function puts back what a device does not take. It writes no word of a message before the device has
  kept the mask. `src/tests/start.rs` is new.
- `kernel/src/arch/x86_64/message_interrupts.rs` has the owner, the count, the acknowledgment, and the mask of
  each vector, and gives vectors back. `interrupts.rs`, `local_apic.rs`, and `testing.rs` follow.
- `kernel/src/devices/assigned_interrupts.rs` is new. It has the entries and vectors of one device.
  `registry.rs`, `message_interrupts.rs`, and `reset.rs` use it, and `reset.rs` has seven new hooks.
- `kernel/src/objects/device.rs` makes the interrupt objects and ends their waits. `scheduler/mod.rs` has the
  count as a condition of a wait, and `synchronization/` has the rank of the new lock and checks that
  interrupts are off when it is asked for and released. `tests/smp_lock.rs` has three more boots.
- `kernel/src/syscall/device.rs` has the calls. The other files there name the new kind.
- `kernel/src/tests/devices/interrupts.rs` is the new case `udev-blk`, and `interrupt_rows.rs` is a new part of
  `udev-negative`. `tests/kernel/devicetest` reads a sector with interrupts. The other tests of devices,
  `tools/build-image.sh`, and `tools/test-serial.sh` follow.
- ADRs 0048, 0055, 0060, and 0062, the invariants, the architecture, the design, the development guide, and
  the README describe the change.

Decisions:

- The first assignment of a device maps its MSI-X table for good. ADR 0060 has no failure row for a lack of
  room in `device_start`, and `device_assign` has one. If the object or its handle finds no room, the mapping
  stays, once for each function, and the next assignment takes it. A table that is not in device memory makes
  the device `Unsupported`, and only a lack of room is `OutOfMemory`.
- A handler takes one lock, that of the source. Everyone else takes it with interrupts off and nothing after
  it.
- The handler wakes one idle CPU and looks for no thread, as ADR 0062 says.
- If `interrupt_create` fails after it has taken a new vector, the vector counts as never used.
- A device whose reset is over waits for its vectors in the state that it had, so nobody can assign it
  meanwhile.
- `wait_set_add` returns `Unsupported` for an interrupt, and `object_wait` returns `WrongKind`.
- The test program uses the workspace crate `virtio-core`. No external dependency was added.

Changed expectations:

- The boot log line about the IOMMU has its second half.
- `abi-version`: the kernel names itself 1.17, and the later version that it refuses is 1.18.
- `udev-stop`: bus mastering is on after `device_start`, and the test no longer turns it on. It still has 82
  checks.
- `udev-negative`: 212 checks in place of 167, and 45 assignments in place of 37. A program of version 1.0
  finds none of nine calls, and the numbers 94 and 95 left the list of unknown ones.
- `device-reset`: the MSI-X table is mapped by the first assignment and no longer by the first message. It
  still has 37 checks.
- `smp-lock`: twelve boots in place of nine.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p pci` passed 95 and 92 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all
  kernel test features together. It passed with each of `test-udev-blk`, `test-udev-negative`,
  `test-udev-stop`, `test-udev-reset`, `test-udev-restart`, `test-device-reset`, `test-apic`,
  `test-smp-ipc`, and `test-msg-call` alone, for the programs on their own target, and for the ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `cargo deny check`, `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `boot`, `udev-blk`, `udev-negative`, `udev-stop`, `udev-restart`,
  `udev-reset`, `device-reset`, `apic`, `apic-pit`, `apic-no-acpi`, `block`, `net`, `netd`, `exceptions`,
  `smp-ipc`, `cpu-data`, `smp-lock`, `stop`, `last-close`, `limits`, `waitset`, `abi-version`, `msg`,
  `msg-call`, `msg-negative`, `ipc`, `timers`, and `threads`.
- `udev-blk`, `udev-stop`, `udev-negative`, `apic`, `netd`, and `stop` passed in release.
- After most of the debug runs, a second wake at the close of an interrupt was removed, because `close`
  already wakes the calls of its process. Then the `udev-` cases, `device-reset`, and `last-close` ran again.
- After the start record of every program and the last changes to the registers and exceptions came in, the
  host tests, Clippy with all cases, formatting, layout, and ShellCheck ran again. So did `udev-blk`,
  `udev-negative`, `udev-stop`, `udev-restart`, `udev-reset`, `device-reset`, `abi-version`, `spawn`, and
  `exceptions` in debug, and `udev-blk` and `udev-negative` in release.
- After the last corrections, which are the look at the mask before a message, the results of a table that
  cannot be mapped, and the checks of the new lock, these ran again: the host tests, Clippy with all cases and
  with `test-udev-blk`, `test-udev-negative`, `test-smp-lock`, `test-apic`, and `test-device-reset` alone,
  formatting, layout, and ShellCheck. So did `udev-blk` (60 checks), `udev-negative` (212 checks),
  `udev-stop`, `device-reset`, `smp-lock`, and `apic` in debug, and `udev-blk`, `udev-negative`, and `smp-lock` in release.
- `tools/notices.sh` did not run, because `cargo-about` is not installed here. The other cases, Miri, and the
  ext4 checks were not run either. Hosted CI runs them on Ubuntu 24.04.

Limits:

- A driver still cannot give memory to its device by a call, and nothing keeps a page while a request is
  under way. The tests tell the device an address themselves and wait for each request before they end.
- An interrupt cannot be in a wait set yet, so a thread waits for one interrupt at a time.
- The test kernel sends the late messages itself. QEMU shows no message that is late by its own, and none on
  its way when the mask is written.
- One CPU runs. The lock of a source and the order of the wake are written for several, and no test has two.
- The case uses the device 12 times in a row. The 50 rounds of ADR 0060 come with its first driver.
- Nothing was run on hardware.

Next: pinned memory for assigned devices, not started.

## M41 delegated process control, step 1b

Complete. A new program finds its handles and its arguments in the start record, at the top of its stack.
Its address is in `rsi`, and every other general register is 0. The kernel writes the record for `spawn`,
for the two services, for the shell, and for the programs that a test kernel starts. The runtime checks the
whole record before any code of the program runs, and gives handles and arguments through the same functions
as before. It ends the program with 101 if the record breaks a rule. The ABI version is 1.16.

A program of version 1.0 starts as before, with its handles and its arguments in registers. The version in
the note decides, and no program gets both forms. No system call changed or was added.

Changed files:

- `kernel/src/process/start.rs` is new and has both forms. `mod.rs` writes the start once each handle has
  its number, and `usermode.rs` leaves room for it at the top of the stack.
- `protocols/kernel-abi/` has version 1.16 and describes both forms.
- `runtime/native/src/lib.rs` reads the record. `thread_local.rs` no longer lets a program go on whose thread
  pointer is refused, because only a program that says 1.0 got there.
- `tests/kernel/threadtest/src/bin/start.rs` and `tests/kernel/archived/start-1.0` are new programs that
  report what they find, one for this version and one built from the sources of 0.7.0. `Cargo.toml` and
  `build.rs` of `threadtest`, and the list of digests and the README of `archived`, follow.
- `kernel/src/tests/spawn_start.rs` is new and part of `spawn`. `spawn.rs`, `abi_version.rs`, `mod.rs`,
  `hooks.rs`, `memory/mod.rs`, `kernel/Cargo.toml`, `tools/build-image.sh`, and `tools/test-serial.sh`
  follow. The test hooks that take frames and objects away are now also in the image of `spawn`.
- ADRs 0044 and 0063, the invariants, the architecture, the design, the development guide, and the README
  describe the change.

Decisions:

- All argument bytes of `spawn` are one argument. No bytes are no argument, as ADR 0063 says.
- The runtime offers the grants by place and the first argument. The roles 1 to 3 and further arguments have
  no function yet, because no creator writes them.
- The small programs inside a test kernel have no note and get their registers from the case, as before.
- A program that is built for this version and marked as 1.0 does not start. It would find no record, and a
  1.0 program cannot set its thread pointer.
- No dependency was added.

Changed expectations:

- `abi-version`: 23 checks in place of 21. The kernel names itself 1.16, and the later version that it
  refuses is 1.17. The checks of a 1.0 note and of no note now use the archived program, because the present
  `hello` cannot start in the old form. Two new checks give each program the form of the other.
- `spawn`: 127 checks in place of 45, and `hello` prints its line 27 times in place of 24.

Measurements of the kernel stack of 16,384 bytes in debug, without the frames of the probe:

| Build | `spawn` before | `spawn` now | Timer interrupt | Left now |
| --- | --- | --- | --- | --- |
| Without debug info, as in the table of the development guide | 11,480 | 11,512 | 488 | 4,384 |
| With debug info, as in an ordinary build and in CI | 12,552 | 12,728 | 672 | 2,984 |

The deepest place is the check of the ELF file, and with debug info now the length of the start record.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi` passed 95 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all
  kernel test features together. It passed for the kernel with each of `test-spawn`, `test-abi-version`,
  `test-shm-negative`, `test-mem-program`, `test-mem-negative`, and `test-udev-negative` alone, for the
  programs on their own target, and for the ARM64 kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed. The release kernel has 964,592 bytes.
- These cases passed in debug: `spawn`, `abi-version`, `shm-negative`, `shm`, `tls`, `thread-program`,
  `userland`, `shell`, `service`, `services`, `ping`, `elf`, `elf-malformed`, `threads`, `stop`,
  `delegate-end`, `last-close`, `limits`, `exceptions`, `mem-program`, `boot`, `process`, `fault-wait`,
  `user-copy`, `mem-negative`, `udev-negative`, `udev-stop`, `futex`, `waitset`, and `timers`.
- `spawn`, `abi-version`, `tls`, `services`, `userland`, and `stop` passed in release.
- After these runs `spawn` got ten more checks and its hooks changed. Then Clippy, `cargo test -p abi`, the
  checks of format, layout, and scripts, `spawn`, `abi-version`, `shm-negative`, and `userland` in debug, and
  `spawn` in release passed again. `cargo deny check`, `tools/notices.sh`, the other cases, Miri, and the ext4
  checks were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- The runtime cannot ask whether anything is mapped at the address of the record. A wrong address inside the
  range of a program can end it with a page fault instead of 101.
- Only the kernel writes a record so far, and nothing maps an entry library yet.
- ARM64 has no user mode, so its column in ADR 0063 has not run. Nothing was run on hardware.

Next: step 3 of ADR 0063, changes in another address space. Not started.

## M40 device access, step 3

Complete. The driver of a device can map its registers. `device_memory` returns a memory object for whole
pages of one memory BAR, and `address_space_map` maps it like any other object. The mapping is uncached and
never executable. Nobody else can have it, the page with the MSI-X table is refused, and no system call
reads or writes a register for a program. `device_start` now lets the device answer to its BARs. The ABI
version is 1.15.

A device answers with all of its memory BARs at once. So `device_assign` refuses a function with a memory
BAR that has no address, was not measured, or overlaps another function. If that is so for its ports, they
stay off.

When the use of a device ends, the kernel thread takes its registers away before the reset begins. It
takes at most 512 pages in each turn, and first lets another thread finish a change of the range. A thread
that still uses a register faults, which ends its program. The range stays reserved, so nothing new
appears there. This needs no memory, so it also works when none is left.

Bus mastering stays off, so a device cannot reach memory yet. Only test images hand out devices.

Changed files:

- `protocols/kernel-abi/` has the number 91, the kind and the cache mode of registers, and version 1.15.
  `runtime/native/src/devices.rs` has the function.
- `system/device-manager/pci/` decides what a function may answer to, turns that on, reads it back, and
  undoes it if the function does not take it. It refuses pages above the addresses of the CPU.
- `kernel/mapping-table/` lists the ranges with their marks.
- `kernel/src/objects/memory_object.rs` is new. A memory object has either pages of its own or registers of
  a device. `address_space.rs` checks the device before a map and a protect, and has the withdrawal.
  `device.rs` makes the object and runs the withdrawal, and `mod.rs` follows.
- `kernel/src/devices/registry.rs` checks the pages for the driver and keeps the state of the withdrawal.
  `reset.rs` has new hooks for the tests.
- `kernel/src/arch/x86_64/paging.rs` and `memory/` map registers and tell them from frames.
- `kernel/src/syscall/` has the call. The check of a buffer, and the calls for a word, refuse a register.
- `kernel/src/tests/devices/registers.rs` is new and part of `udev-negative`. `tests/kernel/devicetest` writes
  and reads a register. The other tests of devices, their helpers, and `tools/test-serial.sh` follow.
- `Cargo.lock` gives two packages of this workspace the version that they already have.
- ADRs 0045, 0060, and 0061, the invariants, the architecture, the design, the development guide, and the
  README describe the change.

Decisions:

- A withdrawn range is reserved, not free. ADR 0060 did not say what becomes of it. The program can unmap
  the range and use its addresses again.
- A register object names the address space of the driver and the device object, and keeps neither of them.
  So a handle or a mapping holds up no end.
- A private `atomic_wake` looks at no mapping, as before, so it returns 0 for a register. Every other call
  for a word refuses one.
- A BAR above the physical addresses of the CPU is `Unsupported`, like one that does not start on a page. A
  CPU that does not name its limit counts as one with 36 bits.
- One bit of the device covers all of its memory BARs, and it comes on before the driver asks for a page. So
  the check of these BARs is part of `device_assign`. A function beside one with unknown ranges is refused
  too, because an overlap cannot be ruled out. It got no page before either.
- A protect looks at the devices of all its ranges in one hold of `PCI`, so a program cannot choose how
  often this lock is taken.
- The device answers to its addresses until the reset begins, because its registers can still be mapped.
- No dependency was added.

Changed expectations:

- `abi-version`: the kernel names itself 1.15, and the later version that it refuses is 1.16.
- `udev-stop`: a started device answers to its addresses. The disk with an I/O BAR also answers to ports,
  until its reset. A teardown has the end of the withdrawal as a sixth event. It still has 82 checks.
- `udev-negative`: 167 checks in place of 74, and 37 assignments in place of 15. A program of version 1.0
  finds none of seven calls, and the number 91 left the list of unknown ones.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p pci -p mapping-table` passed 95, 86, and 27 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases` and all
  kernel test features together. It passed for the kernel with each of `test-udev-negative`,
  `test-udev-stop`, `test-udev-restart`, `test-udev-reset`, `test-device-reset`, `test-mem-negative`,
  `test-mem-objects`, `test-threads`, `test-msg`, and `test-memory` alone, for the programs on their own
  target, and for the ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `cargo deny check`, `tools/notices.sh`, `tools/build-image.sh --release`, `tools/check-vector-use.sh` on
  the release kernel, and `tools/check-programs.sh` passed. The release kernel has 1,048,704 bytes.
- These cases passed in debug: `udev-negative`, `udev-stop`, `udev-restart`, `udev-reset`, `device-reset`,
  `mem-objects`, `mem-negative`, `mem-program`, `futex`, `user-copy`, `user-negative`, `stop`,
  `delegate-end`, `last-close`, `limits`, `abi-version`, `memory`, `threads`, `msg`, `ipc`, `shm-negative`,
  and `fault-wait`.
- `udev-negative`, `udev-stop`, `udev-restart`, `device-reset`, `user-copy`, and `stop` passed in release.
- After these runs the check of the memory BARs, the look at the devices in a protect, the limit of the CPU,
  and the tests changed. Then the host tests, Clippy, the format and layout checks, and `shellcheck` passed
  again. `udev-negative`, `udev-stop`, `udev-restart`, `udev-reset`, `device-reset`, and `mem-objects` passed
  again in debug, and `udev-negative` and `udev-stop` in release. The rest was not repeated.
- The other cases, Miri, and the ext4 checks were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- The test disks have registers of 4 pages. A test hook makes each group one page. A range of more than 512
  pages was not mapped.
- No test device has a BAR without an address, a BAR above the physical addresses of the CPU, or a page that
  it shares with another device. The host tests of `pci` cover all three. For the second one, a hook also
  takes all addresses from the CPU, and the call refuses. That `device_assign` passes the ranges of the other
  functions to its check was only read.
- `device_assign` compares the BARs of a device only with those of other functions. A BAR that lies over RAM
  or an interrupt controller does not refuse the device. `device_memory` refuses its pages.
- The kernel's own mapping of physical memory is cached and can cover the same registers. The kernel does
  not use it for them, but a CPU can read ahead through it. Registers outside of the ranges that the firmware
  marks as uncached are therefore not safe on real hardware, until the kernel has its own mapping of physical
  memory without device ranges.
- A withdrawn range takes one of the 256 places of the address space until the program unmaps it.
- QEMU does not show what a cached mapping of a register would do. The case reads the page-table entries.
- One CPU runs. A withdrawal on several CPUs has to wait until each of them has forgotten the range. While it
  waits for the change of a thread on another CPU, the kernel thread would also look again in every turn and
  not halt.
- A driver cannot get interrupts, give memory to its device, or use ports yet.
- Nothing was run on hardware.

Next: interrupts of assigned devices, not started.

## M42 exceptions and foreign execution, step 2

Complete. On x86-64 every entry from a program, whether a system call, a fault, or an interrupt, now saves
all general registers in one frame at the top of the thread's kernel stack. One piece of code returns to
programs, also for a thread that has not run yet. The last thing there is the look at the mark of the
thread. Before this, only system calls and the timer did both.

If the CPU refuses such a return, only the process ends, and its record has the address at which the thread
would have gone on. A return to interrupted kernel code is a different instruction, and a fault there still
stops the kernel. So does an exception at the return to a program that is not about its frame, such as a
debug trap. Every entry loads its flags with a constant, because a program can leave AC and DF set.

A program can now use the breakpoint instruction. That is a debug fault, and `wait` still shows 13 for it. A
debug trap and a machine check share a third emergency stack on each CPU. An NMI, a double fault, and a
machine check report by name also when they interrupt a program, and none of them has a way back to it. The
kernel now turns machine checks on itself, if the CPU has them. It turns `sysenter`,
`syscall`, local descriptors, and hardware breakpoints off, and no longer relies on the firmware. No
system call changed, and the ABI version stays 1.14.

Changed files:

- `kernel/src/arch/x86_64/entry.rs` is new. It has the frame, the code of every entry, both returns, the
  first code of a new thread, and the registers that decide how a program can enter the kernel.
- `kernel/src/arch/x86_64/interrupts.rs` and `user.rs` have the handlers, which take the frame, and the end
  of a process after a refused return. `gdt.rs` has the third stack. `protection.rs` turns machine
  checks on. `mod.rs` and `arch/mod.rs` follow.
- `kernel/src/scheduler/mod.rs` leaves the look at the mark of a new thread to the common return.
- `kernel/src/tests/exceptions.rs` and `arch/x86_64/testing/exceptions.rs` are the new case `exceptions`.
  `testing/programs.rs` has its programs. `testing.rs`, `local_apic.rs`, `tests/mod.rs`, and both files of
  `cpu-data` follow.
- `kernel/src/process/mod.rs` checks in a debug build that a page fault that may wait runs with interrupts
  on.
- `protocols/kernel-abi/src/lib.rs` says at `ExitStatus::Faulted` that a breakpoint has 13.
- `kernel/src/main.rs`, `kernel/Cargo.toml`, and `tools/check-layout.sh` no longer have the unstable
  interrupt ABI of the compiler, which nothing uses now. `tools/test-serial.sh` has the case.
- ADR 0050, ADR 0054, ADR 0062, the invariants, the architecture, the development guide, and the README
  describe the change.

Decisions:

- Entries from the kernel use the same frame and the same code until the return. One form is easier to check
  than two, and costs a few instructions in an interrupt of the kernel.
- The return looks at the mark after every interrupt, not only after a tick. One CPU does not need this yet.
- The kernel also turns `syscall` off, which ADR 0050 took for granted.
- Only #GP, #NP, and #SS at the return to a program end its process. A page fault there stays fatal. It says
  nothing about the frame, but that the kernel has lost its own stack or descriptors. A debug trap there is
  fatal too, because its handler is on an emergency stack, where no thread may stop.
- The way out on an emergency stack asks for the ring in every build and panics if it is 3. So a later
  handler cannot switch threads there by mistake.
- The breakpoint keeps its two names in the shells, `general protection` in `sh` and `Breakpoint` in the
  kernel shell. `sh` only sees the 13, and the kernel shell would lose what it knows.
- The look of a debug build at each frame checks its place, the selectors, and the flags that a program
  cannot change. It does not look at the place of a frame that stays on an emergency stack. It accepts an
  address that is not canonical, because the CPU refuses it.
- No dependency was added.

Measurements under emulation, where the time stamp counter counted instructions (`-icount shift=0`), with
the least of seven runs. One routine measured both trees:

| Path | Release before | Release now | Debug before | Debug now |
| --- | --- | --- | --- | --- |
| Timer interrupt in the kernel | 93 | 100 | 1,210 | 1,232 |
| System call with a number that does not exist | 186 | 194 | 4,970 | 5,696 |
| `yield`, with a turn of the kernel thread: two switches and a system call | 2,019 | 2,016 | 57,252 | 58,007 |

- An interrupt has 7 more: two words of the frame for the vector and the error, one for the flags, one jump
  to the common return, two that ask for the ring there, and one that takes the two words off again.
- The code of a system call has 9 more: the same without the two for the ring, two that turn interrupts on,
  one that passes the frame to the common return, and one jump there. The measured difference is 8.
- The code of a switch did not change. A debug build also checks each frame of a program at its entry and at
  the return.
- The release kernel has 949,768 bytes and had 1,031,896 when built the same way. The 448 external vectors
  of the two tables no longer have a copy each of the code that saves registers. Its zeroed memory grew by
  160 KiB, which is the third emergency stack for 8 CPUs.

Changed expectations: `cpu-data` expects 24 emergency stacks instead of 16, because each of the 8 CPUs has a
third one. It also expects that machine checks are on, after its hook has turned them off. A breakpoint of a
program is now named `Breakpoint` in the report of the kernel shell.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together, and for the kernel with seven test features alone. Clippy passed for
  the programs on their own target and for the ARM64 kernel in its four forms.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `cargo deny check`, `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel,
  and `tools/check-programs.sh` passed.
- These cases passed in debug: `exceptions` (32 checks in the first of nine boots), `user-negative`,
  `cpu-data`, `smp-ipc`, `smp-lock`, `sched`, `fpu-preempt`, `threads`, `threads-negative`, `stop`,
  `delegate-end`, `process`, `userland`, `shell`, `tls`, `abi-version`, `breakpoint`, `panic`, `page-fault`,
  `double-fault`, `bad-root`, `framebuffer-panic`, `heap-oom`, `fault-wait`, `apic`, `apic-pit`,
  `apic-no-reference`, `apic-no-acpi`, `timer`, `boot`, `user`, and `spawn`.
- `exceptions`, `user-negative`, `sched`, `fpu-preempt`, `stop`, `cpu-data`, and `boot` passed in release.
- `exceptions` also passed with QEMU 8.2.2 and its firmware in an Ubuntu 24.04 container, with the debug
  image and the release image from macOS. That version takes `int1` for an invalid instruction, and raises a
  page fault instead of #GP after a return to an address that is not canonical. The case accepts exactly
  these two records beside those of newer versions.
- `cargo test -p abi` passed. No other library with host tests changed. `tools/notices.sh`, Miri, the
  ARM64 cases, and the other QEMU cases were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- QEMU does not show some of this: `sysenter` on an Intel CPU, a saved address that is not canonical, SMAP,
  and a trap after `mov ss`. ADR 0050 has the list for real machines.
- An NMI in the first instructions of a system call is raised by `int 2` in the test, not by hardware.
- The NMI, the machine check, and the double fault of a running program come from a gate that the test has
  changed. The CPU stores the same frame, but no hardware event has been seen.
- No case has a page fault at the return to a program.
- The check that a waiting page fault runs with interrupts on is only in debug builds.
- The two shells name a breakpoint of a program differently, as described above.
- The case has no fault for an alignment check, a missing FPU, or an SSE exception. Emulation does not raise
  all of them, and their code is the same as for the others.
- There are no fault ports yet, so every fault still ends its process.

Next: step 3 of ADR 0050, the fault ports for threads and processes. Not started.

## M39 several CPUs, step 2

Complete. The kernel still uses one CPU, but its data, its switch, and its idle steps are now right for
several. A CPU finds its data by the index in its task register. It claims the thread that it runs, and
drops the claim in the last step of the switch away from it, on the next stack. Until then nobody else can
take the thread or free its stack. That step also sees a wake, a mark, or a byte that came during the
switch.

An idle CPU sets a bit, looks for work once more, and only then halts. Whoever has work for it stores the
work first and then takes the bit. The kernel thread follows the same steps in each of its waits. Its wake
flag belongs to the idle step of the executor alone. A thread reads a copy of its mark without a lock on
the way to user mode.

The kernel now sets `CR0.WP` and the memory types of the PAT itself. For the PAT it follows the short
sequence of Intel's manual: the register, all translations with the global ones, and then the caches. The
handlers of a double fault and of an NMI have a stack each, for each of 8 CPUs. No system call changed, and
the ABI version stays 1.14.

Changed files:

- `kernel/cpu-state/` is a new crate without `unsafe`: the claims, the idle mask with its steps, and the
  roots and counters with which CPUs later confirm that they have dropped old translations. Its host
  tests also run three models in every order of their steps.
- `kernel/src/scheduler/` has `cpu.rs` (the data of a CPU), `switch.rs` (the choice, the switch, and the
  last step), and `idle.rs` (idle steps, wakes, and the waits of the kernel thread). `mod.rs` and `task.rs`
  use them.
- `kernel/src/arch/x86_64/gdt.rs` has a TSS and two emergency stacks for each CPU, and the index.
  `protection.rs` is new and sets write protection and the PAT. `interrupts.rs`, `local_apic.rs`,
  `user.rs`, `mod.rs`, and `arch/mod.rs` follow.
- `kernel/src/synchronization/` keeps the locks of each CPU. `kernel/src/objects/`, `process/`, and
  `syscall/` tell the kernel thread about its work, wait with the new steps, and ask the scheduler for the
  running process.
- `kernel/src/tests/cpu_data.rs`, `smp_ipc.rs`, and `arch/x86_64/testing/cpu_data.rs` are the new cases
  `cpu-data` and `smp-ipc`. `smp_lock.rs` and `job_program.rs` use the new functions. `console/mod.rs`
  leaves the interrupts as they were when a test puts in a byte.
- `Cargo.toml`, `Cargo.lock`, `kernel/Cargo.toml`, `tools/check-layout.sh`, and `tools/test-serial.sh` have
  the crate and the cases.
- ADR 0062, the invariants, the architecture, the design, the development guide, and the README describe
  the change.

Decisions:

- The roots, the counters, the open port ranges, and the count of ticks are not in the data of a CPU yet,
  because nothing reads them. They come with the step that does.
- The idle stacks of the other CPUs do not exist yet either. The step that starts these CPUs has to map
  them before the kernel half of the page tables is fixed.
- A nudge of another CPU is a panic until other CPUs run.
- Only the handlers of devices wake an idle CPU. A tick of the boot CPU ends the halt of that CPU, which
  then looks for threads whose time has come.
- A device whose reset begins is work for the kernel thread too. ADR 0062 now says so.
- The kernel thread always looks for work before it sets its idle bit, also after a switch. When its turn
  comes, it turns interrupts on and lets the reaper run, so it cannot use the look of the switch. An idle
  CPU that keeps interrupts off can.
- No look with interrupts off takes the kernel lock. Several CPUs could hold it one after the other for
  longer than a tick, and the APIC keeps only one tick meanwhile. So the kernel thread looks for the end of a
  process between two waits. ADR 0062 has the numbers. Its step 3a still has to measure the longest hold of
  `PCI`, which a look also takes.
- A mark of a thread that has stopped wakes nobody. A device that ends without a reset still tells the
  kernel thread, which costs it one look and does no harm.
- No dependency was added.

Measurements under emulation, where the time stamp counter counted instructions (`-icount shift=0`), with
the least of seven runs:

| Path | Release before | Release now | Debug before | Debug now |
| --- | --- | --- | --- | --- |
| Timer interrupt in the kernel | 72 | 84 | 806 | 1,155 |
| System call with a number that does not exist | 168 | 184 | 6,238 | 5,049 |
| `yield`, with a turn of the kernel thread: two switches and a system call | 1,613 | 1,673 | 40,852 | 51,904 |

- The index of the CPU takes about 10 instructions each time. A switch also holds the scheduler lock a
  second time and looks at the claims. A round over the slots without a remainder saves about 100
  instructions of a `yield` in release. The debug build saves a lock in each system call. Emulation
  says nothing about the time of `str` or of a locked instruction on hardware.
- The release kernel has 1,030,128 bytes and had 1,029,736 when built the same way. Its zeroed memory grew
  from 51 KiB to 351 KiB, almost all of it for 16 emergency stacks of 20 KiB.
- A double fault used 1,992 bytes of its stack in debug and 1,064 in release, with the report on the serial
  port and on the screen. An NMI used 1,872 and 992.

Changed expectations: none. The harness sends the step of a boot to `cpu-data` as it does to `smp-lock`,
so its driver `lock` is now called `step`.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p cpu-state` passed 33 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together, and for the kernel with each test feature alone. Clippy passed for
  the programs on their own target and for the ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `cargo deny check`, `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel,
  and `tools/check-programs.sh` passed.
- These cases passed in debug: `cpu-data`, `smp-ipc` (21 checks), `smp-lock`, `sched`, `fpu-preempt`,
  `threads`, `threads-negative`, `futex`, `stop`, `delegate-end`, `last-close`, `waitset`, `timers`,
  `udev-stop`, `udev-reset`, `udev-restart`, `udev-negative`, `device-reset`, `limits`, `shell`, `userland`,
  `process`, `user-copy`, `spawn`, `edit`, `input`, `mem-program`, `thread-program`, `tls`, `netd`,
  `breakpoint`, `panic`, `page-fault`, `double-fault`, `user-negative`, `bad-root`, `fault-wait`, `boot`,
  `apic`, `apic-pit`, `apic-no-reference`, `apic-no-acpi`, `timer`, `heap-oom`, `framebuffer-panic`, and
  `framebuffer-boot`.
- `cpu-data`, `smp-ipc`, `sched`, `fpu-preempt`, `stop`, `threads`, `boot`, and `double-fault` passed in
  release.
- After the last changes to this step, these ran again and passed: in debug `cpu-data`, `smp-ipc`, `sched`,
  `stop`, `timer`, `udev-stop`, `boot`, `shell`, `last-close`, `delegate-end`, `waitset`, `timers`,
  `threads`, `udev-reset`, `userland`, `smp-lock`, `double-fault`, `spawn`, and `fault-wait`, and in release
  `cpu-data`, `smp-ipc`, and `sched`.
- `tools/notices.sh` did not run, because `cargo-about` is not installed here. The other cases were not run
  here either. Hosted CI runs both on Ubuntu 24.04.

Limits:

- One CPU runs. A hook does what another CPU would do, and a CPU that never runs only counts its nudges.
  The models check the rules and only the order of memory on x86-64.
- The kernel does not use the roots and counters of the new crate. Only its tests do.
- The boot CPU never nudges itself for the kernel thread, so `smp-ipc` counts the calls that would do it on
  another CPU. The three calls for the reset of a device are not among them.
- The case `cpu-data` raises an NMI with an instruction, not with a signal from hardware.
- Nothing was run on hardware. No CPU without a PAT was tried. QEMU does not show whether caches kept a line
  with an old memory type, so no case can check the order in which the PAT is changed.
- Step 3a of ADR 0062 is not started.

## 0.8.0 release

Published on 31 December 2026 from tag `v0.8.0` with the image, its checksums, and the
third-party notices. The workspace version is 0.8.0. The release contains shared memory and the
program heap, threads with vector state, the new channels, waits, wait sets with timers, and clocks,
the x86-64 interrupt controllers, the first steps of device access and of the work on several CPUs, and
the ext4 library. The [release notes](releases/v0.8.0.md) describe it. Wait sets
cannot watch interrupts or assigned PCI devices yet. That needs kernel objects for interrupts, so it
comes in a later release. No external
dependency was added since 0.7.0.

Checks on arm64 macOS with QEMU 11.1.2:

- The interactive smoke test in the release image passed: files, name lookup, ping, HTTP and HTTPS
  downloads from public sites, a refused and a timed-out connection, exit, and reboot. The shell prints
  the version 0.8.0, and as many objects are live after it as before.
- The release boot archive has 1,016,640 bytes and the SHA-256
  `70133693130d5f49e29d36a10474f5a69f2fe022ede002bd4ae16262347d871c`.
- Every change before the release commit passed CI in its pull request. CI runs the full check set, the
  ext4 checks, Miri, and all QEMU cases in debug and release on Ubuntu 24.04. The full QEMU suites were
  not run on macOS for this release.

The release workflow repeats the full check set and the release cases when the tag is pushed. Opening the
image with `-serial stdio` and a QEMU window, as the notes describe, was not tried.

## M37 waits and clocks, step 8

Complete. `netd` and `wcd` each wait with one wait set for as long as they run. `netd` has the network
device, its connect endpoint, its clients, and its connections in the set. A client with a request in
progress, a connection without room for more data, and a device that has failed are paused, and armed
again where that state ends. `wcd` has its connect endpoint and its clients in the set, and no longer
rotates them itself. A client that always has a request ready no longer hides the clients behind it
in `netd`. No call and no record changed, and the ABI version stays 1.13.

The runtime no longer offers `wait_any`. The kernel keeps the call for programs of version 1.0, with
its tests.

Changed files:

- `system/networking/netd/src/watched.rs` is new. It has a handle together with its entry, which arms
  and pauses itself. `main.rs` there has the loop, and `connections.rs` changes the entry of a
  connection with its state.
- `system/utilities/wcd/src/main.rs` has the set of `wcd`.
- `runtime/native/src/lib.rs` lost `wait_any`. `deadline.rs` there has `Deadline::at_tick`, for a
  service that keeps its times in ticks.
- `tests/kernel/threadtest/src/floats.rs` looks for its message with `object_wait`.
- `kernel/src/tests/held_service.rs` is new and stops a service after each round of its calls.
  `hooks.rs` and `service_ipc.rs` there have what it needs, and `netd.rs`, `tcp.rs`, `dns.rs`, and
  `services.rs` have the new checks. `ipc.rs` and `shm.rs` follow the set. `netclient.rs` offers its
  streams to `netd` too. `kernel/Cargo.toml` gives `netd` and `services` the hooks.
  `tools/test-serial.sh` has the new numbers of checks and objects.
- ADR 0061, the invariant N3, the architecture, the development guide, and the README follow the change.

Decisions:

- `netd` takes all events that are ready with one wait and then does the work that depends on time. So a
  turn handles at most 16 frames, one message of each client and each connection, and one new client.
- The frames come first in a turn, wherever the set lists the device. The last ACK of a connection frees
  the place that an `OPEN` of the same turn needs. In the order of the set the `OPEN` came first and got
  `Busy`, and `tcp` failed in some runs. A device that fails in a turn gives no more frames in it.
- An event is matched by its entry number and not by the place of the client. An earlier event of the
  same wait can end a client or a connection and give its place to a new one, and then the late event
  finds nobody. An event of an entry that was paused in the same turn is ignored too. A RST pauses a
  connection while its CLOSE waits for room, and a message read then would be lost.
- `netd` has one deadline for each wait and no timers in the set. DHCP, ARP, DNS, TCP, and the pings keep
  their own times already, and timers would be a second copy of them.
- `wcd` takes one event from each wait. It has no other work between two requests, and one event is never
  out of date.
- The limits stay: 4 clients and 2 connections in `netd`, and 7 clients in `wcd`. If a client or a
  connection gets no entry, only that one is refused.
- No dependency was added.

Measurements:

- `netd` has 1,517 lines without comments and blank lines, and had 1,470. `wcd` has 230, and had 261.
- A turn of `netd` makes one call for the time and one wait, for all sources that are ready together.
  Before, each source took two calls for the time and one wait with up to eight handles. A change of
  an entry costs one more call: two for each ping, lookup, or open that is not answered at once.
- A request to `wcd` takes one wait, as before.

Changed expectations:

- Each service holds one handle more, for its set. So the cases `netd` and `services` wait for 4 handles
  instead of 3, and `tcp` for 4 in `netd` and 3 in `wcd`. The check "netd returns to its original handle
  count" compares with 4. `ipc` waits for 3 handles in `wcd` instead of 2.
- The set is also one object more for each service. So `shell`, `userland`, and `service` count 14 live
  objects instead of 13, and `ping` 25 instead of 23.
- A check of `services` has a new text: a client that always has a request ready gets at most two answers
  before the others have theirs. Its limit was two before too.
- `shm` waits until `wcd` sleeps in its set, and no longer until it sleeps in a wait for a message.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test` passed for `abi`, `net-stack`, `net-protocol`, `word-count`, and `program-heap`.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together. Clippy passed for the programs on their own target.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `netd`, `services`, `tcp`, `dns`, `ipc`, `shm`, `http`, `https` with both
  boots, `route`, `ping`, `tls`, `clock`, `net`, `shell`, `userland`, `service`, and `fpu-preempt`. The last
  seven ran before the frames came first in a turn, and the others after that. `tcp` passed in eight debug
  runs in a row with the final code. `netd`, `services`, and `tcp` passed in release.
- 28 changes were tried in a copy, one at a time, and a case failed for 27 of them. The one that passes is
  one event for each wait in `netd`. It is not right: the set can then return a client before a frame that
  is there already, and no test decides that order for it.
- The full QEMU suites were not run here.

Limits:

- `netd` still tries each tick to deliver data that found no room, and does not wait for room with its set.
- A client that closes a connection whose send buffer is full is noticed only when the buffer has room
  again or the connection ends, as before.
- A client that gets no entry would be accepted first and then find its channel closed. That cannot happen
  while the set has a place for each handle that the service can have.
- No test shows that a device that fails to send gives no more frames in the same turn, because no fault
  of the test driver stops only the sends.
- One CPU ran.

The next step, interrupts and devices in wait sets, has not started.

## M40 device access, step 2b

Complete. A program can start a device, read its configuration space, and stop it. The process that
starts a device is its driver, and only the driver can use the device. The use ends with
`device_stop`, with the last handle to the device, or with the driver, whichever comes first. The
kernel then resets the device before anyone else gets it. ABI version 1.14 has the three new calls,
and they are provisional.

The first step of an end is one hold. From then on nobody can use the device, and its bus mastering
is off. The kernel thread does the rest in short steps: the reset, one more read of configuration
space as a fence, and the release. A device that does not confirm the reset is stuck. Neither a call
nor the end of a process waits for this. `device_wait` does.

`reboot` turns bus mastering off in every assigned device before the machine resets. A device that has
not answered since the start of its reset is left alone. That reset has turned bus mastering off before.

Decoding and bus mastering stay off after `device_start`, because a driver cannot map registers, pin
memory, or get interrupts yet. No program of an ordinary boot has a handle to the devices root.

Changed files:

- `protocols/kernel-abi/` has the calls 87, 88, and 90, the constant `CONFIG_SIZE`, and the version.
  `runtime/native/src/devices.rs` has thin wrappers for the calls.
- `system/device-manager/pci/` has `ConfigField`, which is a checked offset and width, the step that
  turns off only bus mastering, and a reset that can run again and says when its device needs silence.
- `kernel/src/devices/registry.rs` has the running and the stopping stage and the one function that
  begins every end. `reset.rs` has the fence and the hooks of the tests.
- `kernel/src/objects/device.rs` has the start, the stop, and the read. `reaper.rs` stops the devices
  of an ended process, and `kernel/src/syscall/` has the calls.
- `kernel/src/console/shell.rs` quiets the devices before `reboot`. `kernel/src/arch/` has a hook for
  the case that looks at them.
- `kernel/src/tests/devices/` has the new cases `udev-stop` and `udev-restart`, more rows in
  `udev-negative`, and `disk.rs` with what the cases share. `tests/kernel/devicetest/` is a new
  program that uses all six calls. `Cargo.toml`, `kernel/Cargo.toml`, `tools/programs.sh`,
  `tools/build-image.sh`, and `tools/test-serial.sh` have both.
- ADR 0060, ADR 0063, the invariants, the architecture, the development guide, and the README describe
  the change. The design says nothing that changes with it.

Decisions:

- The first step turns off bus mastering and leaves decoding on until the reset. A register that a
  driver has mapped then still answers while its mapping is taken away in a later step of the work.
- The devices of an ended process are stopped before its channel ends are withdrawn, one in each step.
- A stop while the first reset runs lets that reset finish, and the device ends with it. A device that
  is ready ends at once, because nothing has used it.
- `reboot` also quiets a device that is stuck, and one whose first reset has not begun, because the
  firmware can have left its bus mastering on. From the start of a reset to the first answer it does
  not touch the device, not even with a read. It leaves the kernel's own devices alone, as ADR 0060
  says. A panic halts the machine and does not touch a device.
- `device_start` writes nothing to the device yet, so it cannot return `Unavailable`.
- The boot log line stays `no IOMMU in use` until a driver's device can do DMA.
- No dependency was added.

Measurements under emulation, in one run of `udev-stop` each:

- This step took the release kernel from 1,021,384 to 1,026,808 bytes. With the other changes that were
  merged since, it has 1,029,736.
- In debug, `device_start` took 2,888 bytes of kernel stack, `device_stop` 2,792, and
  `device_config_read` 3,608. In release they took 808, 808, and 976.
- The longest holds of `OBJECTS` that begin an end took 0.87 ms in debug and 0.64 ms in release, with
  the interrupts that came meanwhile. The longest step of a reset, which holds only `PCI`, took
  1.4 ms and 1.0 ms. The means are below 0.15 ms.

Changed expectations:

- `abi-version` reads version 1.14 in the refusals of the loader.
- `udev-negative` expects 74 checks and 15 assignments (51 and 6 before). A program of version 1.0 now
  finds none of six calls, and the numbers 87, 88, and 90 are no longer unknown to others.
- The test of `abi` that reads the call numbers expects 65 of them.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi` passed 95 tests, and `cargo test -p pci` 79. The runtime has no host test for its
  wrappers. `devicetest` runs them.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together, and for the kernel with each feature of a device case alone.
  Clippy passed for the programs on their own target and for the ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- `udev-stop` (82 checks), `udev-restart`, `udev-negative`, `udev-reset`, `device-reset`, `stop`,
  `delegate-end`, `last-close`, `limits`, `waitset`, `timers`, `threads`, `process`, `sched`, `spawn`,
  `boot`, `shell`, `userland`, `abi-version`, `panic`, `page-fault`, `double-fault`, and
  `framebuffer-panic` passed in debug. `udev-stop`, `udev-restart`, `udev-negative`, `udev-reset`,
  `stop`, and `boot` passed in release.
- The other cases were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- A driver can only read configuration space. The test kernel turns decoding and bus mastering on by
  itself, so that the cases find a device that could write to memory.
- The teardown has no registers to withdraw and no pins or vectors to give back yet.
- Nothing was run on hardware. QEMU's disk always confirms its reset, so a hook stands in for a device
  that fails. No case has DMA under way during a stop.
- `udev-stop` calls the function that `reboot` uses for a device before and in its first reset.
  `udev-restart` restarts the machine only with a running and a stuck device.
- A wait set cannot have a device yet.

## M37 waits and clocks, step 7

Complete. A wait set can have timers. A program adds an entry with the condition 16, a deadline, and a
period, and no handle. Such an entry is due once, or first at the deadline and then after each period.
The event has the number of times the timer was due since the last one, so a program that was late gets
one event, and the times stay on their grid. `wait_set_add`, `wait_set_change`, and `wait_set_remove`
take timers with the records that they already had. No call is new. The ABI version is 1.13.

A set keeps its timers in a heap by deadline, and a thread that waits parks until the first one at the
latest. An add or a change that makes the first deadline earlier wakes the threads of the set. There is
no list of all timers, and the timer interrupt does no work for them.

Changed files:

- `kernel/wait-set/src/timer.rs` is new and has the heap and the arithmetic of the times. `set.rs`,
  `scan.rs`, and `watchers.rs` there have the second form of an entry, still without `unsafe` code.
  `src/tests/timers.rs` compares them with a plain list in random orders.
- `kernel/src/syscall/wait_set.rs` decodes the two forms, reads the clock once in each round, and
  chooses how long a thread parks. `kernel/src/objects/wait_set.rs` has the new size in its comments.
- `protocols/kernel-abi/` has the constant `TIMER` and the version. `runtime/native/` has the types
  `Timer` and `TimerEntry`, `WaitSet::add_timer`, `change_timer`, and `remove_timer`, and
  `Event::times_due`.
- `kernel/src/tests/timers/` and `tests/kernel/threadtest/src/timers.rs` are new. The program
  `wait-sets` does their jobs. `kernel/src/tests/set_client.rs` is new too and has the calls that
  `waitset` and `timers` share. `kernel/src/scheduler/`, `kernel/src/objects/reaper.rs`, and `hooks.rs`,
  `deadlines.rs`, `processes.rs`, and `proxy.rs` in the tests offer their hooks to the new case.
- `kernel/Cargo.toml`, `tools/build-image.sh`, and `tools/test-serial.sh` have the case.
- ADR 0061, the invariants with W2 to W4, the architecture, the design, the development guide, and the
  README follow the change.

Decisions:

- The heap is a second array in the set, with two bytes for each entry. `wait_set_create` takes it with
  the slots, so no add fails for want of memory. A slot still has 64 bytes, because an entry has either
  the fields of an object or those of a timer.
- A thread is woken only if the first deadline of the set becomes earlier. ADR 0061 has the reason why
  no other change can leave a thread asleep past a timer.
- One round has one time for the timers and for the deadline of the call. A timer that is due at the
  deadline is reported, and the call does not time out.
- A timer that was due once is paused after its report, as if its deadline were all ones. A change
  starts it again.
- A record that mixes the two forms, such as a timer with a handle or with a flag, returns
  `InvalidArgument`.
- No dependency was added.

Measurements:

- The release kernel has 1,021,384 bytes. It had 1,018,336 before.
- A slot of a set has 64 bytes, and its place in the heap 2. A set has another 96 bytes (72 before).
  Twelve sets with all 8,192 entries took 541,824 bytes of the heap (525,232 before). Beside the
  largest load of `limits`, 971,200 bytes stay free.
- In debug, `wait_set_wait` took 5,808 bytes of kernel stack (5,792 before), `wait_set_change` 4,736 and
  `wait_set_create` 4,584 (4,664 and 4,408 before), and `wait_set_add` 4,664 as before.
- The longest hold has 128 looks and 64 reports. It moves timers through the heap 128 times at most, for
  example 64 that are due and then get their next time. In three runs of `timers` in release under emulation the longest round took 0.9 ms,
  and the longest step of 64 entries at the end of a set 0.13 ms. In debug they took 5.7 ms and 0.22 ms.

Changed expectations:

- `abi-version` reads version 1.13 in the refusals of the loader.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p wait-set -p object-arena` passed 130 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together. Clippy passed for the programs on their own target and for the
  ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `timers`, `waitset`, `futex`, `clock`, `sched`, `stop`, `delegate-end`,
  `limits`, `netd`, `services`, `abi-version`, `threads`, and `last-close`. `timers` and `waitset`
  passed in release.
- 51 mistakes, each made alone in a copy, all failed `timers`. 6 of them stopped it until its time limit
  instead of failing a check.
- The full suites are left to the hosted CI.

Limits:

- A timer is as exact as the tick of 10 ms. A period below that makes a timer due at each tick.
- Interrupts and devices cannot be in a set yet. `netd` and `wcd` do not use sets yet.
- A second reading of the clock within one round would not fail a check, because the test clock stands
  still in a round. That there is only one comes from reading the code.
- One CPU ran.

The next step, `netd` and `wcd` with wait sets, has not started.

## M37 waits and clocks, step 6

Complete. A thread can wait for many objects at once with a wait set. `wait_set_create`,
`wait_set_add`, `wait_set_change`, `wait_set_remove`, and `wait_set_wait` have the numbers 102 to 106,
and the object kind is 24. Channels, processes, threads, and the network device can be in a set. A
program adds an entry for a handle with the conditions that it wants and a key of its own. A wait
returns up to 64 events, each with the key, the entry number, and the conditions that hold now.

The cost of a wait does not grow with the set, because a wait looks only at entries for which something
has happened. An entry goes with its handle. A closed set gives up its entries in groups of 64, and
`close` returns after the last one. The ABI version is 1.12.

Changed files:

- `kernel/wait-set/` is a new crate. It has the entries of a set, the ready list, and the list of
  entries at each object, without `unsafe` code.
- `kernel/src/objects/wait_set.rs` is new and has the object, the limits, and the end of a set.
  `kernel/src/objects/conditions.rs` is new too. It has the one table of conditions, which was in
  `syscall/object_wait.rs`, and the one call that tells threads and sets about a change.
- `kernel/src/syscall/wait_set.rs` has the five calls. `handles.rs`, `ipc.rs`, `messages.rs`,
  `message_call.rs`, `user_memory.rs`, and `object_wait.rs` there, `kernel/src/ipc/mod.rs`,
  `kernel/src/process/mod.rs`, `kernel/src/objects/`, and `kernel/src/scheduler/` follow.
- `protocols/kernel-abi/` has the numbers, the two records, and the limits. `runtime/native/` has the
  type `WaitSet` with `Interest`, `WaitEntry`, and `Event`.
- `kernel/src/tests/waitset/` and the program `tests/kernel/threadtest/src/bin/sets.rs` are new.
  `tools/build-image.sh` packs the program, `tools/test-serial.sh` has the case, and
  `tools/check-layout.sh` knows the crate.
- ADR 0046, ADR 0060, ADR 0061, the invariants with W2 to W4, the architecture, the design, the
  development guide, and the README follow the change.

Decisions:

- The closed sets form a list that is linked through them, in the order in which they were closed. The
  hold that drops the last handle puts the set at its end, and the thread that closes it takes the sets
  apart up to its own. So sets that are closed later do not hold up a `close`. If the thread has to
  stop, the reaper goes on before it takes the thread, so a thread that ends has nothing to hand over.
- A device in an entry returns `Unsupported`, and `object_wait` stays the wait for it. The condition
  timer, a deadline, and a period return `InvalidArgument`.
- The runtime keeps the set and the handle of an entry in its `WaitEntry`. So a program cannot change an
  entry with another handle by mistake, or use it with another set.
- `wait_any` is unchanged, and the services still use it.
- The set of waiting threads in an object has 32 bits instead of 64, one for each thread that can exist.
  That made room for the list of entries, and an object still has at most 96 bytes.
- No external dependency was added. The kernel uses the new crate `wait-set` of this repository.

Measurements:

- The release kernel has 1,021,744 bytes. It had 988,000 before.
- A slot of a set has 64 bytes, and a set another 72. Twelve sets with all 8,192 entries took 525,232
  bytes of the heap. The table of the objects takes 96 KiB instead of 104, because the smaller set of
  waiting threads made an entry 8 bytes smaller. The heap in use after boot fell to 1,200,512 bytes in
  the test kernel. The record of a process has 272 bytes instead of 264.
- One message costs the same number of looks in a set with 8, 64, and 900 entries.
- In debug, `wait_set_wait` took 5,792 bytes of kernel stack, and the other four calls 4,664 at most.
  `channel_call` took 8,616 bytes, which is 112 more than before.
- In release under emulation, the longest measured holds were 0.7 ms for a round of a wait, 0.2 ms for a
  signal, 0.2 ms for a step of 64 entries, and 0.1 ms for the first hold of an end.

Changed expectations:

- `abi-version` reads version 1.12 in the refusals of the loader.
- `udev-negative` has 51 checks (50 before). The new one is a wait set that refuses a device and the
  devices root.
- `futex` tries the first free call number, which is now 107.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p wait-set -p object-arena` passed 120 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together. Clippy passed for the programs on their own target and for the
  ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `waitset`, `msg`, `msg-negative`, `msg-call`, `shm`, `shm-negative`,
  `stop`, `delegate-end`, `last-close`, `limits`, `threads`, `threads-negative`, `thread-program`,
  `futex`, `services`, `netd`, `net`, `shell`, `udev-reset`, `udev-negative`, `user-copy`, and
  `abi-version`. `waitset`, `stop`, and `delegate-end` passed in release.
- `waitset` failed once in a late run, because its program expected a message from a client that was
  done and whose sender was gone. The program now takes such a client out of its set. The case then passed in
  seven debug runs and one release run.
- 84 mistakes, each made alone in a copy, all failed a check. 83 of them failed `waitset`. One, a signal
  that reaches a closed set, failed only the host tests.
- The order of the closed sets and the checks that came with it have 19 mistakes of their own. All failed
  `waitset`.
- The full suites are left to the hosted CI.

Limits:

- Timers, interrupts, and devices cannot be in a set yet. `netd` and `wcd` do not use sets yet.
- Without jobs, four programs can take the 8,192 entries that all programs have together.
- The limit of 128 entries for one object follows from the limit of 32 address spaces. An ended process
  keeps its own until its sets are taken apart.
- That no wake is lost on several CPUs comes from reading the code. One CPU ran.

The next step, timers in wait sets, has not started.

## M42 exceptions and foreign execution, step 1

Complete. The new library `kernel/fault-port/` holds the rules for stopped threads of ADR 0050: the
states of a thread, the order at a fault port, the way outward, and the count of tickets. Nothing
calls it yet, so no program sees a difference, and the interface version stays 1.11.

The library knows threads, processes, and ports only as numbers, and the kernel finds the records. Each
operation says what the kernel has to do in the same hold, for example that a thread now waits at a
port, or that its process ends.

Changed files:

- `kernel/fault-port/` is the library with its host tests.
- `Cargo.toml`, `Cargo.lock`, `tools/check-layout.sh`, and the source layout in the architecture have the
  new directory.
- ADR 0050 and the architecture say that the library exists and that nothing calls it.

Decisions:

- A ticket is a count with the place of its thread in the low bits. So the thread of a ticket is found
  without a search. The kernel says how many bits a place has. With 10 bits, enough for 1,024 objects,
  2^54 - 1 deliveries are possible until the system restarts. Tickets still rise, and none is used twice.
- A process has a list of its threads that stand at a port, in the order in which they came. So the next
  thread to move is found among the threads of one process, and not in the whole line of a port.
- An operation that ends a process takes it and its threads off all lists itself. Ending a process again
  changes nothing.
- A port is open if nobody has closed it and the process of its receiver has not ended. Every operation
  asks this itself, and the kernel answers for the process. So a port counts as closed from the hold that
  ends its service, also before the reaper has marked it.
- The kernel's own state of a thread decides what `thread_start` refuses. The library only takes a
  created thread to running.
- A call that the table of states calls impossible panics, as a broken rule of the kernel does in the
  other libraries. A ticket from a program goes through a look first, which never panics for its value.
- A native thread uses the levels that the kernel names, however many there are. A foreign one has only
  the port that its process was created on. More levels need no other form. When the binding of a job
  ends and its threads move later, `look` and `receive` will need the binding too.
- No dependency was added.

Checks:

- `cargo test -p fault-port` passed 55 tests. One has the table of states of ADR 0050 row by row. One
  compares 32 random runs of about 1,000 operations each with a model that has no links.
- 57 mistakes were put into the library one at a time, and each made at least one test fail.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, and Clippy for the library on
  `x86_64-unknown-none` and `aarch64-unknown-none-softfloat`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/check-layout.sh`, and
  `git diff --check` passed.
- No image was built and no QEMU case ran, because the kernel does not use the library.

Limits:

- The library trusts the kernel to call it under one lock, to name the ports of a thread, and to say when
  the process of a receiver has ended. Host tests cannot show that the kernel does.
- The library has 40 bytes in the record of a thread, with the ticket. With the registers, and a report
  that leaves out the ticket and the two labels, the record has 248 of its 256 bytes.
- The library does not hear of a native thread that ends by itself. The kernel answers for it.

Step 2, the entries and returns of the x86-64 kernel, has not started.

## M42 exceptions and foreign execution, design

Complete. ADR 0050 now has all that is needed to build fault handlers in user space and processes whose
system calls go to a service. Only documents changed. None of the calls exists yet, and the interface
version stays 1.11.

A thread that faults will stop, and a handler will receive a report with a ticket. The first valid
answer to the ticket decides. If nobody answers with a resume, the fault goes to the next handler
outward, and at the end the process ends. A foreign process uses the same way for its system calls, and
nothing that it does reaches the native interface.

Changed files:

- `docs/adr/0050-exceptions-and-foreign-execution.md` has its decisions from before, and now also the
  calls and records to the byte, the order of the checks, the states of a stopped thread, the locks, the
  rules for the x86-64 entry, the limits, the tests, and the order of work.
- ADRs 0044, 0045, 0047, 0059, and 0061 to 0063 name what it changes or settles. Each place that
  describes present behavior says when the change comes.
- The architecture and the design name the record and say that it is not built.
- The index of the records and the roadmap named the record before and are still right. The invariants did
  not change, because they describe the code. The record lists those that change.

Decisions:

- A `syscall` entry of its own for each CPU finds the kernel stack. The kernel uses neither `swapgs` nor
  data relative to `gs`, so `gs` belongs to the program.
- `fault_stop` waits only until one CPU has confirmed that it entered the kernel. It does not sleep until
  the report is there. A mark in the next report shows which one satisfies the request.
- When a handler passes a fault on, or its port closes, the kernel moves the sleeping thread to the next
  port. The thread does not run for that.
- A service has settled only after every foreign process on its ports has settled. So a new instance never
  meets a running program of the old one.
- The holder of a ticket can read and write the memory of the stopped foreign process by address. This is
  the one exception to the rule of ADR 0063.
- `ADMIN` on a process becomes control over its code, because its holder can bind a fault port there.
- The range of a foreign process starts at 0x10000 and ends one page below the end of the lower half.
- Until jobs exist, only programs that the kernel starts from a fixed list can create foreign processes.
- Later work decides on one call that answers and receives, on a port for each foreign thread, and on the
  vector registers of a stopped thread. All three can be added.
- No dependency was added.

Changed text of the first version of the record:

- The wait of `fault_stop` is short, as above. It ended with the thread or the port before.
- A register value is refused only after the ticket was found valid.
- The reason for a separate stack for debug traps was wrong. No program can cause such a trap inside the
  kernel. The stack stays as a guard.

Checks:

- Every link and anchor in the changed documents leads to its target, and every row of a table has as
  many cells as its head. `git diff --check` passed.
- Nothing was built or run, because no code changed.

Limits:

- The rules for the entry come from Intel's manual and from reading the kernel. No test shows them yet.
  AMD's manual was not read again.
- The emulator does not show all of them. The record has a list for real machines and for KVM.
- Nothing was measured. The cost of a forwarded system call is counted from the design.

The first step, the library for the states of a stopped thread, has not started.

## M41 delegated process control, step 2

Complete. A process gives back its handles and its memory as soon as its last thread has stopped, also
if a handle to it exists. `wait` and `object_wait` return after that. Before, they returned when the
last thread had stopped, and the handles and the memory stayed until the last handle to the process
was closed. What stays now is the record with the exit. It goes with the last handle, when every
process that this one dropped is gone too. No call was added.

The end has one order. One hold takes the rights of the process from all its channel ends and wakes
nobody. Then each step tells those who watch one end and closes its handle. Then the other handles
close one after another, and then the address space goes. The ended processes get one step each in
turn. The claim to the console goes with the last console handle that can read.

Between two steps other processes run, and one of them can close a copy of an end that has just lost
its reader. The queue of an end goes only with the one handle that has `READ`, so such a close leaves
the queue to the step of its owner. `close` of the last handle to a process waits also for processes
in that queue.

Changed files:

- `kernel/src/objects/reaper.rs` keeps for each process how far its end is, and gives the processes
  their steps. `kernel/src/objects/mod.rs`, `kernel/src/ipc/mod.rs`, and `kernel/src/process/mod.rs`
  have the parts that a step needs, and one definition of settled. `ipc::finish_loss` tells the
  watchers of an end and takes its queue. The teardown and every other close of an end use it.
- `kernel/src/syscall/process.rs` waits for that. `kernel/handle-table/` loses a function that nothing
  uses any more.
- `kernel/src/tests/delegate_end.rs` and `stop_ends.rs` are new. `processes.rs` there has the helpers
  that they share with `last_close.rs`. `stop.rs`, `limits.rs`, `threads.rs`, `sched.rs`,
  `user_copy.rs`, `job_program.rs`, `hooks.rs`, `proxy.rs`, `fpu_preempt.rs`, and `process.rs` follow
  the new order.
- `kernel/src/console/shell.rs` has two comments that follow it.
- `tests/kernel/archived/family-1.0` is a program of ABI version 1.0, with its source beside it.
  `tools/build-image.sh` packs it for `delegate-end`, and `tools/test-serial.sh` has the case.
- `protocols/kernel-abi/` and `runtime/native/` say in their documentation when a process has settled.
- ADR 0044, ADR 0059, ADR 0060, ADR 0061, ADR 0062, ADR 0063, the invariants, the architecture, the
  design, the development guide, and the README follow the change.

Decisions:

- The ABI version stays 1.11. No call, record, number, or error has changed. Settled now means what
  ADR 0061 already said, and `wait` gives the same result later. ADR 0063 names two changes for
  programs of version 1.0, which has no minor version that could rise. If a program keeps the handle
  to an ended child, the children of that child end with it, and the peers of its old channels see
  `PeerClosed`. Both happened only with the close of the handle before.
- The place in the walk is in the process and not in one shared cursor, so two processes that end
  together do not disturb each other. The record of a process has 264 bytes instead of 248.
- No step is skipped for a process that never ran. Its channel peers see its end in the same way.
- A process whose last handle was in a queue that a teardown discards is linked to the ended process,
  as one from its handle table is. No program can send such a handle yet.
- `family-1.0` was built from the sources of version 0.7.0, because no release has a program that
  closes a running child. The same command gives the bytes of the released `hello-1.0`.
- No dependency was added.

Measurements:

- The release kernel has 988,000 bytes. It had 988,712 before.
- The deepest measured step of the reaper took 5,208 bytes of kernel stack in debug, as before.

Changed expectations:

- `stop` has 137 checks (121 before). The new case `delegate-end` has 63.
- `limits` closes the 200 channel ends of an ended program one after another. After the first two steps
  of the reaper all of them are closed for their peers, and nobody has been woken yet.
- `threads` takes a kernel handle to each thread before the end of the process, because the handle
  table is gone when `wait` returns.
- `sched` checks that the claim to the console holds while the stopped thread has not been cleaned up,
  and is gone with the end. Before, it went with `wait`.
- `user-copy`, `shm-negative`, and the programs of `mem-program`, `thread-program`, `tls`, and `futex`
  looked at the table of an ended process, or closed its handle to end a channel. They no longer do.
- `fpu-preempt` read what its programs had counted after their end, when their memory was gone. It now
  waits until they have stopped, without a turn of the reaper, and reads all counts first. It still
  checks that each program found its selectors loaded and then cleared in all 50 rounds, and that the
  programs were switched in directly after each other.
- `process` took a handle to the thread of its second program after the wait for the first one. The
  second one could have ended by then. It now takes the handle before.
- A proxy that ends during a call reports how it ended. The test looks for that before it reads the
  memory of the proxy.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p handle-table -p object-arena -p abi` passed 134 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together. Clippy passed for the kernel with each of 11 test features
  alone, for the programs on their own target, and for the ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `delegate-end`, `last-close`, `stop`, `process`, `spawn`, `threads`,
  `threads-negative`, `limits`, `fault-wait`, `msg`, `msg-call`, `shm`, `shm-negative`, `services`,
  `netd`, `shell`, `fat-write`, `udev-reset`, `abi-version`, `sched`, `user-copy`, `mem-program`,
  `thread-program`, `tls`, and `futex`. `delegate-end`, `stop`, and `last-close` passed in release.
- After the correction of the queues and of the late reads, these passed again in debug:
  `delegate-end`, `stop`, `last-close`, `limits`, `threads`, `threads-negative`, `msg`, `msg-call`,
  `process`, and `spawn`, and `fpu-preempt` for the first time. `delegate-end`, `stop`, `process`, and
  `fpu-preempt` passed in release. The size of the kernel and the stack of the reaper were measured
  before that.
- 38 mistakes, each made alone in a copy, all failed a case. Among them are a process that settles
  before its memory is gone, a list that is worked off in order, a cursor that two processes share, a
  first hold that wakes, a record that is freed while another process waits for it, and a queue that
  goes with a handle that cannot read.
- The full suites are left to the hosted CI.

Limits:

- At most 32 address spaces still exist. An ended process no longer counts, also if handles to it are
  open.
- The first hold of an end still looks at up to 256 handles, and settling wakes all who wait for the
  process in one hold.
- A change of a mapping that has begun is still finished when its process ends. The address space
  goes with the process, because nothing else can name it yet.
- No program can build a process from parts, end one with a call, or let one outlive its handles.

The next step, address spaces that other processes can name, has not started.

## M37 waits and clocks, step 4

Complete. A process can hold 256 handles instead of 16, and the kernel has 1,024 objects instead of
128. At most 128 files and directories together are open under `/disk`. An `open` of one more returns
`OutOfMemory` before it creates or truncates anything. No call was added.

The handle table of a process is on the kernel heap and takes 3 KiB. If the heap has no room for it, the
creation of the process returns `OutOfMemory` and leaves nothing. The table of the objects is on the
heap too. It takes 104 KiB and nothing in the image. The end of a process keeps its order. It walks the
table itself instead of an array on the kernel stack.

Changed files:

- `kernel/handle-table/` and `kernel/object-arena/` keep their slots in one allocation that is made
  once. `handle-table` has a walk that goes on from a slot.
- `kernel/src/objects/mod.rs` has the two limits and makes the object table at boot.
  `kernel/src/process/mod.rs` makes the table of a process first. The record of a thread has its own
  allocation, which `kernel/src/objects/wait.rs` and `kernel/src/syscall/` follow.
  `kernel/src/memory/mod.rs` says what the limit of 32 address spaces counts.
- `kernel/src/objects/reaper.rs` keeps the place of its walk instead of a list of channel ends.
- `kernel/src/ipc/mod.rs` checks at compile time that its counts fit the new limits.
- `system/filesystem/vfs/`, `system/filesystem/fat32/`, and `kernel/src/filesystem/mod.rs` have the
  limit under `/disk`.
- `kernel/src/tests/limits.rs` is new. `fat_write.rs`, `mem_negative.rs`, `mem_program.rs`, and
  `hooks.rs` there, `tests/kernel/`, and `tools/test-serial.sh` have the checks of the new limits.
- `runtime/native/` names the new limits in its documentation.
- ADR 0044, ADR 0046, ADR 0048, ADR 0059, ADR 0061, the invariants, the architecture, the development
  guide, and the README follow the change.

Decisions:

- The ABI version stays 1.11. No call, record, number, or error has changed, and no interface states
  the old limits. A higher version would only refuse programs that still work.
- The volume at `/disk` counts its own open nodes, and the mount point compares that count with the
  limit. A second counter could differ from it. Every kind of volume has to give the count, so the
  limit also holds for the next one that is mounted there.
- The record of a thread moved out of the object table, because it set the size of every entry. An
  entry has 104 bytes instead of 184.
- No dependency was added.

Measurements:

- The release kernel has 988,712 bytes. It had 1,008,840 before.
- With 992 ends of new channels, all with full queues, 2,689,376 bytes of the 4 MiB heap are in use.
  The files of the RAM root are 1,060,864 of them. With as many ends of old channels it is 2,435,424
  bytes. After boot it is 1,208,704.
- The deepest measured call is `spawn` with 11,528 bytes of kernel stack in debug. The development
  guide has the other calls.

Changed expectations:

- `fat-write` has 82 checks (67 before) and `mem-negative` 170 (165). The new case `limits` has 41.
- One program cannot fill the object table any more. `mem-negative` uses several programs, and
  `mem-program` takes most of the objects before `memtest` takes the rest.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p vfs -p handle-table -p object-arena -p fat32` passed 104 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together. Clippy passed for the kernel with each of 25 test features
  alone, for the programs on their own target, for the UEFI loader, and for the ARM64 kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `limits`, `fat-write`, `mem-negative`, `mem-program`, `mem-objects`,
  `shm`, `shm-negative`, `ipc`, `msg`, `msg-negative`, `msg-call`, `stop`, `last-close`, `fault-wait`,
  `threads`, `threads-negative`, `thread-program`, `tls`, `futex`, `services`, `netd`, `shell`,
  `spawn`, `process`, `handles`, `sched`, `fs`, `fs-negative`, `fat`, `user-copy`, `udev-reset`, and
  `udev-negative`. `fat-write`, `stop`, `mem-negative`, and `limits` passed in release.
- After the last fixes, which also have eight of the checks in `limits`, the host tests, Clippy for the
  workspace, for all cases together, and for `limits` alone, the format, and the layout passed again. So
  did `limits`, `stop`, `last-close`, and `threads-negative` in debug, and `limits` in release.
- 20 mistakes, each made alone in a copy, all failed a case. Among them are a limit for files
  alone, a check after the file was created, an object that a refusal leaves behind, and an end that
  withdraws the rights of only some channel ends in its first hold.
- The full suites are left to the hosted CI.

Limits:

- The end of a process still withdraws all rights of its channel ends in one hold, now for up to 256
  handles, and wakes the threads that wait at them. The walk alone takes 0.18 ms for a full table in
  debug on QEMU, and 2.5 microseconds in release.
- Each turn of the kernel thread asks once whether a program has claimed the console input
  (`process::console_input_claimed`), unless the kernel shell waits for a program. That looks at all
  1,024 entries of the object table in a hold, also when most are empty, where it was 128 before. One
  look takes 210 microseconds in debug on QEMU, and 4.8 in release. A count of the processes with a
  claim would need no walk.
- At most 32 address spaces exist, and programs can reach that with most objects still free. An ended
  process counts while a handle to it is open, because its address space goes only after its last handle.
- The searches for a free object look at up to 1,024 entries in a hold.
- The heap has no part set aside for one kind of object. Programs that use the budgets for messages,
  RAM files, and page lists at once can fill it. Then calls return `OutOfMemory`.
- The case for ext4 does not exist yet, because the kernel does not mount that file system.

Step 6, the wait sets, has not started. It also needs the end of a process in several holds.

## M61 ext4 writes and journal, step 6

Complete. A test now changes damaged ext4 volumes, a random test mixes all
operations of the writer, and the number of disks that `e2fsck` checks is fixed.
The writer refuses six kinds of damage that it did not see before. All steps of
ADR 0058 are built. No filesystem service exists yet, so no program can use the
writer.

The new fuzz test damages 5,000 volumes and makes 32 changes on each. Its device
checks each write when it arrives. In the default run 3,849 volumes opened, 950
of them were frozen by damage, and 60,199 of 110,268 changes succeeded. Runs with
2,870,000 volumes and 21 other seeds end without a failed case. The random test
makes 40 sequences of 60 calls. Every cut of them gave 22,339 disks, and 320
recoveries were cut again, which gave 18,495 more.

Faults that were found, each fixed and with a test of its own:

- A damaged bitmap could call a block free that the same operation had read as
  metadata: a tree node, a directory block, or an attribute block. The block then
  became a block of a file as well. `write` returned success, and the bytes or
  the tree were lost.
- A file whose tree was damaged could free a block of attributes that belongs to
  another shortened file, and read it as metadata in the same operation.
- A damaged bitmap could also offer the old last block of a file that grows,
  while the operation still needed its bytes.
- Bytes that a damaged bitmap brought to a block of metadata left the old content
  in the cache. The next mount showed other files than the running one.
- A file whose own tree named one of its nodes as data could overwrite or free
  that node.
- Two groups with the same bitmap or parts of one table were accepted. A change
  of one group then damaged the other. Such a volume is refused now.
- A volume that was left with the flag for recovery but without the state bit for
  a clean volume was recovered, but could not be opened again after an unmount. It
  is refused now, before the first write.

Changed files:

- `system/filesystem/ext4/src/cache.rs` notes the blocks that an operation reads,
  and `src/writer/allocate.rs` refuses to hand one of them out.
- `system/filesystem/ext4/src/writer/` has the other checks in `edit.rs`,
  `free.rs`, `write.rs`, and `names.rs`, and `src/journal/verify.rs` those of a
  mount.
- `system/filesystem/ext4/tests/write_fuzz.rs` and `tests/write_fuzz/` are new,
  and `tests/support/rng.rs` has the random numbers of both fuzz tests.
- `src/writer/tests/random_names.rs` mixes all operations. `costs.rs` there and
  `tests/memory.rs` are new. They pin what calls cost and what a mounted volume
  takes from the heap. The second one makes every call and allows no allocation
  after the mount.
- `src/writer/tests/tools.rs` has the number of disks of each trace. It also
  gives four of the random sequences to `e2fsck`. `mistakes.rs` runs its
  scenarios on four threads.
- `src/writer/tests/allocation.rs` and `src/journal/tests.rs` have a test for
  each fault, and for the choice of a group.
- `Cargo.toml` builds `ext4` and `crc` with `opt-level` 3 for tests.
- ADR 0058 has the new rules, the costs, and what a change of a damaged volume may
  do. The architecture, development, and invariant documents follow. Invariants
  V25 and V29 are stricter.
- No dependency was added.

Decisions:

- One check where blocks are handed out covers every operation. It needs no more
  visits, and 4 KiB of memory for each mount.
- A damaged bitmap can still give away metadata that the operation did not read,
  such as another block of names of the same directory. To find that, each change
  would have to read the whole directory. ADR 0058 says so.
- No check depends on the speed of the host. The fuzz test prints its time.
- The target for the library tests is 60 seconds on the CI runner. ADR 0058 had
  30. They took 49 seconds there before this change, spread evenly over the
  cases, and no case was dropped.
- `e2fsck` gets 16,268 disks. A run with fewer fails. The target stays at 2
  minutes.
- A volume takes 1,398 KiB from the heap with blocks of 4 KiB, all of it at the
  mount. A sync after one new file writes 7 blocks and flushes twice.

Times on the CI runner: 45 seconds for 268 library tests, 6 seconds for the fuzz
test, and 104 seconds for the check with all 16,268 disks. One more library test
came after that run.

Checks on arm64 macOS with the pinned Rust toolchain:

- `cargo test -p ext4 -p mkext4` passed 362 tests, 269 of them in the library of
  `ext4`.
- `cargo clippy -p ext4 -p mkext4 --all-targets -- -D warnings`,
  `cargo clippy -p ext4 -- -D warnings`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo deny check` passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`, and
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh` passed.
- `tools/ci.sh ext4` passed with Docker and e2fsprogs 1.47.0.
- Each new check was removed or weakened once, and a test failed each time.

Known limits: no disk went through a Linux mount, and no real drive lost power.
Power cuts with blocks of 2 KiB and volumes with more than 2^32 blocks are not tested. A
damaged inode bitmap that calls a used inode free lets a new file take its record.
The filesystem service that uses the writer is the next milestone and not started.

## M41 delegated process control, step 1a

Complete. The `abi` crate now has a `no_std`, allocation-free writer and parser for the start
record of ADR 0063, with typed names for item kinds and handle roles and host tests. No kernel
path, runtime path, or program calls it yet, and the ABI version does not change.

`encoded_len` computes the exact block length from a handle count and an argument slice, so a
creator can reserve space before handle values are known. `write` encodes handles and arguments
into a caller-supplied buffer, fails if any write does not fit or leaves bytes behind, and zeroes
the header prefix on any error so no stale or half-valid record can pass parsing. `block_length`
validates a 16-byte header prefix so a runtime can learn the block length before slicing the full
record. `StartRecord::parse` reads every multi-byte field from bytes without requiring alignment,
checks every rule of the record including exact block length before returning a value, ignores
bytes past the declared length, and accepts unknown item kinds and unknown handle roles.

Changed files:

- `protocols/kernel-abi/src/start.rs` is new and holds the constants, `Kind`, `Role`,
  `HandleEntry`, `StartError`, `block_length`, `StartRecord` (`parse`, `kinds`, `handles`, `find`,
  `arguments`), `encoded_len`, `write`, and 14 host tests.
- `protocols/kernel-abi/src/lib.rs` exports `pub mod start;`.
- `docs/adr/0063-delegated-process-control.md` marks the start record writer and parser built
  without callers in its part table.

Decisions:

- A handle value of 0 is refused by both parser and writer, because 0 is never a valid handle and
  absent handles are omitted. Handles stay 64 bits on the wire (`u64`), with `HandleEntry::as_handle`
  returning `Option<Handle>` for 32-bit handles.
- Roles 1 to 3 refuse any non-zero argument, and role 16 refuses places above 3. Unknown roles
  accept any argument and may repeat.
- A non-zero reserved word in the header is refused, and duplicate item kinds are refused for
  unknown kinds as well as known ones.
- Unknown item kinds require a count of at least 1 and a valid aligned non-overlapping range, and
  may have byte length 0. The next item, if there is one, starts at a strictly higher offset.
- The declared block length must equal the end of the last item, or 16 when there are no items.
  The parser ignores bytes past the declared length and does not reject non-zero bytes in
  alignment gaps between items. In the writer, header, item directory, and handle entries are all
  multiples of 8 bytes (checked by compile-time assertions) and arguments come last, so there are
  no gap bytes between items.
- No `spawn`-specific wrapper sits in `abi`. `encoded_len` takes a handle count. In the next step
  `spawn` will pass `&[]` for empty argument bytes and `&[args]` for others.
- No dependency and no `unsafe` code were added.

Checks on arm64 macOS:

- `cargo test -p abi` passed 89 tests (14 new tests in `start`, covering a hand-written byte
  fixture, a 4-grant `MAX_ARGS` record, exact block length in both directions, a case for each
  refusal including non-adjacent duplicate kinds and roles, second-entry zero handles, second-string
  unterminated arguments, and 0-item lengths below 16, a valid block cut at every length, every
  field changed, unknown kinds and roles, zero bytes in arguments, empty and absent arguments, 32
  and 33 items, 64 KiB and 64 KiB plus 8 bytes, offsets and counts near `u32::MAX`, unaligned
  input, writer error invalidation, and a 25,000-round fixed-seed mutation loop checked against an
  independent reference oracle).
- `cargo clippy --workspace --all-targets -- -D warnings` passed.
- `cargo clippy --lib --target runtime/targets/x86_64-axiom-user.json -Zjson-target-spec -Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem -p abi -- -D warnings`
  passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`, and `git diff --check` passed.
- 25 wrong changes (12 initial plus 13 covering non-adjacent duplicates, second-entry checks,
  exact length, and writer failures) were tried one at a time in scratch copies of
  `protocols/kernel-abi/src/`, and the `start` host tests caught every one.
- No kernel image, user program, QEMU case, or Miri run was executed because nothing outside `abi`
  changed.

Limits:

- Nothing in the kernel or runtime writes or parses a start record yet.
- `StartRecord::find` scans the handles item linearly, which can hold up to 4,094 entries within
  the 64 KiB limit.

The next step, writing the start record from `spawn` and the kernel's own starts and parsing it in
the runtime, has not started.

## M37 waits and clocks, step 5

Complete. `object_wait(handle, conditions, deadline)` waits for conditions of one object and returns
those that hold. A channel can be readable, writable, or closed. A process, a thread, and a device
can be settled. The call has the provisional number 101 in ABI version 1.11. It replaces
`channel_wait`, which is gone. No later call gets its number 73. A test in `protocols/kernel-abi`
reads every constant beside the calls. It fails if a number is used twice, if this one comes back, or
if it cannot read a number.

The kernel checks the conditions and registers the thread in one hold of the object lock, so no
change between the check and the park is lost. A condition that holds wins over a deadline that has
passed. The call takes nothing, so a message, an exit, and a state still have to be read with their
own calls.

Changed files:

- `protocols/kernel-abi/` has the number, version 1.11, and the new `conditions.rs`. `WaitEntry` and
  its conditions are gone.
- `kernel/src/syscall/object_wait.rs` is new and has the call. `ipc.rs` there no longer has
  `channel_wait`. `mod.rs`, `device.rs`, `messages.rs`, and `process.rs` there follow it.
- `kernel/src/process/mod.rs` and `kernel/src/objects/device.rs` say when a process and a device have
  settled, each in one function. `kernel/src/ipc/mod.rs` says whether the other end has a reader.
- `kernel/src/scheduler/mod.rs` and `kernel/src/objects/wait.rs` give a wait for a process a deadline.
- `runtime/native/` has `object_wait` in the new `objects.rs`. `wait_service` uses it.
  `tests/kernel/threadtest/` has a job that checks what it returns.
- `kernel/src/tests/` moves every check of `channel_wait` and has new ones in `msg.rs`,
  `msg_negative.rs`, `threads.rs`, `threads_beside.rs`, `stop.rs`, `futex/`, and `devices/`.
  `tools/test-serial.sh` has the new counts and versions.
- ADR 0044, ADR 0046, ADR 0052, ADR 0059, ADR 0061, the invariants, the architecture, the design, the
  development guide, and the README follow it.

Decisions:

- The condition settled of a device is built now, because the device object already has its state and
  its waiting threads. Interrupts, and devices and interrupts in wait sets, come later.
- An object kind without any condition returns `WrongKind`. A kind that has conditions, but not all
  of those asked for, returns `Unsupported`, also beside one that holds. ADR 0061 now says it in these
  words.
- `Conditions::EACH` lists the conditions. The kernel has its rights and its registrations in arrays
  of that length, so a new condition does not build until the kernel has a right for it.
- No dependency was added.

Changed expectations:

- `object_wait` on an old channel for closed returns `Unsupported` also without `WRITE`.
  `channel_wait` returned `AccessDenied` there. The order of the failures in ADR 0061 asks for it.
- `msg` has 101 checks (82 before), `msg-negative` 134 (107), `shm-negative` 52 (60), `stop` 121
  (115), `threads` 159 (129), `udev-reset` 78 (68), `udev-negative` 50 (46), and `futex` 283 (282).
  `shm-negative` has lost the checks of the array that `channel_wait` read. `abi-version` expects 1.11
  as the version of the kernel, and 1.12 as the later one that is refused.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi` passed 78 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together. Clippy passed for the kernel with each of these features
  alone, for the programs on their own target, and for the ARM64 kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `msg`, `msg-negative`, `msg-call`, `shm`, `shm-negative`, `stop`,
  `threads`, `user-copy`, `futex`, `udev-reset`, `udev-negative`, `last-close`, `abi-version`,
  `thread-program`, `services`, `netd`, and `shell`. `msg`, `stop`, and `threads` passed in release.
- 41 mistakes in the kernel and one in the runtime, each made alone in a copy, all failed a case.
  Among them are a lost signal for each condition, a check and a registration in two holds, five
  pairs of results in the wrong order, and a missing right for each condition. A new call with the
  number of `channel_wait` or with that of another call failed the test in `abi`, however the number
  was written.
- The full suites are left to the hosted CI.

Limits:

- Nothing cancels a wait for room on one channel with a message on another one. `channel_wait` could
  do that with two entries. No program in the tree used it, and wait sets will do it.
- `wait_any` is unchanged, and the network device has no condition here.
- The call was not run on several CPUs or on hardware.

Step 4, which raises the limits of handles and objects, came after this step, which does not need it.
Step 6, the wait sets, needs both and has not started.

## M37 waits and clocks, step 3

Complete. The runtime has `Mutex`, `Condvar`, and `Once` on private atomic words.
An uncontended mutex makes no syscall. The heap and thread results use the mutex.
The shared address-space handle uses the one-time cell.

Dropping a join handle detaches the worker and releases its reference to the result.
The last owner destroys an unused result in place. Spawn, join, and handle drop
collect stopped entries separately. They close the handle and free the range if
the closure returned and the worker released its reference to the result.

### Changed files

- `runtime/native/src/sync.rs` implements the locks. `heap.rs`, `memory.rs`, `thread.rs`,
  and `lib.rs` use and expose them. `threads.rs` drops its yield-based wait.
- `runtime/native/src/thread.rs` gives each thread a list entry and a completion flag.
  The list keeps no closure result. `runtime/native/Cargo.toml` and `Cargo.lock` remove
  the runtime's `spin` dependency.
- `runtime/native/tests/sync.rs` checks guard traits, publication order, and notifications
  during unlock. `tools/ci.sh` formats the host fixture and runs it through Clippy and Miri.
- `tests/kernel/threadtest/`, `kernel/src/tests/futex/`, `job_program.rs`, and
  `thread_program.rs` exercise the locks and detached resources. The atomic syscall counter
  and short deadline clock hook are test-only. `tools/test-serial.sh` checks the new total.
- ADR 0059, ADR 0061, G7, G8, the architecture, the design, the development guide, and the
  README describe the runtime behavior.

### Decisions

- A finite condition wait reports a timeout after reacquiring its mutex. Other wait errors,
  including a page the kernel cannot supply, end the program. A private wake passes only an
  address. A waiter checks the state again before entering.
- Calling `Once::call_once` from the same cell's initializer blocks. Calling `get` while
  initialization runs returns no value.
- Detaching needs no allocation. The runtime links the entry before releasing the result
  reference. Polls have zero deadlines, and the heap and detached list locks are never
  held together.
- The `futex` case expects 282 checks. The `thread-program` case keeps 21. Three raw workers
  close their startup handles so that the test can reach 16 live threads while some
  runtime workers are detached. The job collects its detached workers before returning.

### Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57

- The lock steps of `tools/ci.sh checks` and `tools/ci.sh miri` each passed ten host tests.
  The Miri test execution took about two seconds.
- `cargo clippy --workspace --all-targets -- -D warnings` passed. It also passed with
  `kernel/lint-all-cases` and every kernel test feature. The program Clippy command
  from `tools/ci.sh checks` passed for `x86_64-axiom-user`.
- `cargo fmt --all --check`, `rustfmt --edition 2024 --check runtime/native/tests/sync.rs`,
  `tools/check-layout.sh`, `shellcheck tools/*.sh`, and `git diff --check` passed.
- With `AXIOM_NET_PORT=48801`, debug `tools/test-serial.sh` passed `futex`,
  `thread-program`, `tls`, and `mem-program`. Release passed `futex` and
  `thread-program`. Eight nested results used 288 bytes of stack per level
  in the release-built user program.
- Ten isolated behavior changes failed their QEMU cases. A compile check caught a
  join handle that lacked `Sync`. Nine isolated changes failed the host checks.
  The corrected tests passed with forced heap contention and with a wider handle table.
  The restored QEMU case passed all 282 checks.
- Earlier checks for this step also passed the release image and program artifact
  checks, `cargo deny check`, third-party notices, and the named shell and network cases.

### Limits

- Without a later spawn, join, or handle drop, a stopped detached thread keeps its range
  and handle until process exit. A worker that exits before releasing its result keeps
  its range even when the runtime has collected the handle.
- The condition sequence can wrap between snapshot and wait. A gap of exactly 2^32
  notifications can hide the change from the waiter.
- The runtime races ran in single-CPU QEMU. The full suites remain for hosted CI.

The next step, raising the object and handle limits, has not started.

## M41 delegated process control, design

Complete. ADR 0063 decides how one program builds, starts, watches, and ends another one. Only
documents changed. None of the calls exists yet, and the interface version stays 1.10.

A program will create a stopped process, map memory into it, install handles, create its first
thread, and start it. The kernel reads no file for it. The end of a process will become visible when
its handles and its memory are gone.

Changed files:

- `docs/adr/0063-delegated-process-control.md` is new and accepted. It has the calls, the rights, the
  start record, the order at the end of a process, the limits, the tests, and the order of work.
- ADRs 0034, 0035, 0044 to 0046, 0048 to 0053, and 0059 to 0062 name what it changes or settles. Each
  place that describes present behavior says that the change is not built yet.
- The index of the records, the architecture, the design, and the roadmap name the record.
- The invariants did not change, because they describe the code. The record lists those that each part
  will change.

Decisions:

- A process and its address space are two objects. A process ends with its last handle, as a child of
  `spawn` does. A flag at its creation lets it outlive its handles. Until jobs exist, nothing can end
  such a process without a handle, so no service of the system uses the flag before.
- An ended process gives back its handles and memory while somebody still has a handle to it. After
  that it counts as settled, and `wait` returns. ADR 0061 had settled first.
- `close` of the last handle still returns only when the process is gone, with every process that it
  dropped. This includes processes whose last handle was in a queue that its teardown discards.
- A change of a mapping is given up when the process of its address space has ended.
- Handles are installed and threads are created from outside only before the start.
- One start record replaces the provisional `StartData` for all programs after version 1.0.
- Step 4 of ADR 0061 brings only the larger tables and the limit under `/disk`. The end of a process
  in several holds is built once, with this work.
- No dependency was added.

Changed expectations for programs of version 1.0, once this is built:

- If a child has ended, its own children end too. Today they run until the parent closes the handle to
  the child.
- The peer of an old channel sees `PeerClosed` when the program at the other end has ended. Today it
  sees it when the parent of that program closes its handle.

Checks:

- Every link and anchor in the changed documents leads to its target, and every row of a table has as
  many cells as its head. `git diff --check` passed.
- Nothing was built or run, because no code changed.

Limits:

- Three points come from reading the code and the records, and no test shows them yet: that a change
  can be given up without a loss, that a process can settle after its teardown, and that the bound of
  63 references holds with process handles in queues.
- Until jobs exist, one program can take all 32 places for processes.

The first step, the writer and the parser of the start record, has not started.

## M37 waits and clocks, step 2

Complete. A thread can sleep until another thread changes a word in memory and wakes it. The two
threads can be in one program, or in two that share a memory object. ABI version 1.10 has the two
new calls, `atomic_wait` and `atomic_wake`, and they are provisional.

The kernel compares the word and registers the thread in one hold of the object lock. So a wake that
follows a store finds the thread, or the thread finds the store. A wake chooses its threads itself
and returns their number. A chosen thread returns 1, whatever happens before it runs. A chosen thread
that has to stop passes the wake on. The end of the mapping ends the wait.

Changed files:

- `protocols/kernel-abi/` has the calls 99 and 100, version 1.10, and the new `atomic.rs` with the
  flag, the count for all, and the two results.
- `kernel/src/syscall/atomic.rs` is new and has both calls. `memory.rs`, `mod.rs`, and
  `user_memory.rs` there let it look at a mapping and load the word.
- `kernel/src/objects/word.rs` is new. It has the key of a wait, its record, the wake, and the end of
  the waits in a range. `wait.rs`, `mod.rs`, and `address_space.rs` there keep the record in the
  thread, and a set of waiting threads in each address space and each memory object.
- `kernel/src/process/mod.rs` leaves these threads asleep when a handle goes.
  `kernel/src/scheduler/` has the new reason to park and tells which threads have a mark.
  `kernel/src/memory/mod.rs` and `kernel/src/arch/x86_64/paging.rs` load a word in one atomic access.
- `runtime/native/` has `atomic_wait` and `atomic_wake` in the new `atomic.rs`.
- `kernel/src/tests/futex/` is new and has the case `futex`. `deadlines.rs`, `hooks.rs`, `mod.rs`,
  and `msg_call.rs` there know the new wait. `tests/kernel/threadtest` has three new jobs.
- `kernel/Cargo.toml`, `tools/build-image.sh`, and `tools/test-serial.sh` have the case.
- ADR 0044, ADR 0059, ADR 0061, the invariants, the architecture, the design, the development
  guide, and the README follow it.

Decisions:

- A page that comes only with the deadline still counts. The call then returns 0 for another value,
  and `TimedOut` for the same one. The other calls return `TimedOut` in both cases.
- A wake searches for the longest wait once for each thread that it takes. A sorted list of all of
  them took 13 KiB of the 16 KiB kernel stack in debug. Now the call takes 4,920 bytes.
- A wake through the object looks at the mapping and not at the page, so it works while the page is
  absent. A private wake looks at neither.
- The sets are walked, and nothing is allocated. There are at most 32 threads.
- No dependency was added.

Changed expectations:

- The tests of `abi` expect version 1.10. `abi-version` expects 1.10 as the version of the kernel in
  its log lines, and 1.11 as the later one that is refused. No other case has a new number.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test --workspace --exclude kernel` passed 1,062 tests, 75 of them in `abi`.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with `kernel/lint-all-cases`
  and all kernel test features together, and with each of these features alone: `futex`, `msg`, `msg-call`,
  `threads`, `threads-negative`, `stop`, `user-copy`, `udev-reset`, `udev-negative`, `mem-program`,
  and `tls`. Clippy passed for the programs on their own target, and for the ARM64 kernel with and
  without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`, `git diff --check`,
  `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the release kernel, and
  `tools/check-programs.sh` passed.
- These cases passed in debug: `futex`, `abi-version`, `mem-objects`, `mem-negative`, `mem-program`,
  `shm`, `shm-negative`, `user-copy`, `threads`, `threads-negative`, `msg-call`, `stop`, `udev-reset`,
  `clock`, `sched`, `msg`, `msg-negative`, `last-close`, `fault-wait`, `thread-program`, `tls`,
  `udev-negative`, `smp-lock`, `device-reset`, `process`, `spawn`, and `boot`.
- `futex`, `threads`, `shm`, and `msg-call` passed in release.
- 67 wrong changes were tried one at a time, and `futex` failed for each. Among them are a load in an
  earlier hold than the registration, a park that ignores the wake, a wake that is remembered, one
  key for both forms, a count of threads that were only woken, a wake for a thread that has to stop,
  one that is not passed on, waits that stay after an unmap, a wake for every thread of the process,
  a wake that needs the page, a look at only a part of the word, and a wake that is passed on to
  everyone.
- The other cases were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- No program can map device memory yet, so nothing refuses a word there, and no check shows it.
- The case shows on one CPU that no wake is lost. For several it follows from the lock, and has not
  run.
- The record of a wait makes each entry of the object table 40 bytes larger, 184 in all. Of the stack depths in
  the development guide, only `spawn` and the two new calls were measured with it.
- The runtime has no `Mutex`, `Condvar`, or `Once`, and its heap lock still yields until it is free.
- Nothing was run on hardware.

The next step, the locks of the runtime and detached threads, has not started.

## M39 several CPUs, step 1

Complete. Every kernel lock is a ticket lock with a rank, and a debug kernel checks the lock
order. The kernel still uses one CPU, and no program sees a difference. The interface version stays 1.9.

CPUs will get a ticket lock in the order in which they asked for it. All locks wait with one
function, which later steps extend. The checker knows the locks that this CPU holds. It
panics with the names of the locks for a lock out of order, for one that is held at a
park, a switch, or the return to user mode, and for one that is asked for in an interrupt
handler. A release kernel holds none of it.

Changed files:

- `kernel/src/synchronization/` is new and is built for x86-64 only. `mod.rs` has the lock,
  `order.rs` the names and ranks, `checked.rs` the checker, and `unchecked.rs` the same interface
  with no size and no code for release builds.
- Every file with a lock uses it: `kernel/src/memory/`, `scheduler/`, `objects/`,
  `filesystem/`, `process/`, `devices/`, `console/`, and `tests/`.
- `kernel/src/arch/x86_64/interrupts.rs` tells the checker when a handler starts and when it has
  acknowledged its interrupt. `local_apic.rs` and `testing.rs` let the new case enter each handler.
- `kernel/src/tests/hooks.rs` and `kernel/src/devices/reset.rs` ask whether this CPU holds the
  object lock, and no longer whether anyone does.
- `kernel/src/tests/smp_lock.rs` is new and has the case `smp-lock`. `tools/test-serial.sh` boots
  it nine times.
- `clippy.toml`, `Cargo.toml`, and `kernel/src/main.rs` refuse the lock types of `spin` in the rest of
  the kernel. `tools/check-layout.sh` allows the new module.
- ADR 0062 is new and accepted. The invariants, the architecture, the design, the
  development guide, and the README follow it.

Decisions:

- The kernel uses the features `ticket_mutex` and `use_ticket_mutex` of `spin` 0.12.3 in place of
  `spin_mutex`. The first one does not build without the second or `spin_mutex`. With the
  second one the other locks of the crate are ticket locks too. No dependency was added, and
  `Cargo.lock` did not change. Programs keep `spin_mutex`.
- A lock is made with a name from one list, and a name without a rank does not compile.
- A held lock cannot be sent to another thread or CPU, so the CPU that took it releases it.
- The code of the timer after its acknowledgement is not part of the handler, because it runs only
  if the tick interrupted ring 3. So a tick can still take the scheduler lock there.
- `hooks::arm` freed the action that it replaced while it held its own lock, against the order. It
  now frees it afterward. No other code broke the order.

Changed expectations:

- Two checks of test kernels, that no pages are freed and no reset step runs under the object lock,
  run in debug builds only. Before, they also ran in release test kernels. Only the checker knows
  which CPU holds a lock.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test --workspace --exclude kernel` passed 1,017 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with each of the 63 kernel test
  features alone, and with `kernel/lint-all-cases` and all of them together. The last one and the
  kernel with each feature alone also passed with `--release`. Clippy passed for the ARM64 kernel
  without a feature and with `qemu-test`, `test-breakpoint`, and `test-panic`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `git diff --check`, `cargo deny check`, `tools/build-image.sh --release`, and
  `tools/check-vector-use.sh` on the release kernel passed.
- The release kernel has no message and no symbol of the checker. The same search finds 5 messages and
  215 symbols in the debug kernel.
- These cases passed in debug: `smp-lock`, `boot`, `breakpoint`, `panic`, `page-fault`, `double-fault`,
  `bad-root`, `heap-oom`, `framebuffer-panic`, `framebuffer-boot`, `memory`, `apic`, `timer`, `input`,
  `clock`, `sched`, `process`, `spawn`, `threads`, `threads-negative`, `stop`, `last-close`,
  `fault-wait`, `mem-objects`, `mem-negative`, `msg`, `msg-negative`, `msg-call`, `shm`,
  `shm-negative`, `user-copy`, `block`, `device-reset`, `udev-reset`, `udev-negative`, `fs`, `fat`,
  `fat-write`, `net`, `netd`, `ipc`, `service`, `services`, `edit`, `userland`, and `shell`.
- `fat-write` ran into its limit of 60 seconds once, on a busy host. Its checks had all passed by then. Two
  later runs passed in 22 and 26 seconds, and three of the kernel before the change in 21 to 32.
- `smp-lock`, `sched`, `threads`, `msg-call`, `netd`, `user-copy`, `stop`, and `udev-reset` passed in
  release.
- 28 wrong changes were tried one at a time, among them a missing check at each point, two locks of
  one rank allowed, each handler without its mark or with one that ends too early, a lock kept over a switch, a CPU that may ask again for its own lock, a panic
  report that takes the console lock, a checker in the release kernel, a name without a rank, and plain
  locks of `spin`. Each made a check fail. At first Clippy let the name `spin::Mutex` pass, because it is
  an alias, so `clippy.toml` now names it too.
- Release images of before and after booted in turns, 16 times each, on a busy host. The time is
  from the boot line to the last line of the case.

  | Case | Median before | Median after | Fastest before and after |
  | --- | --- | --- | --- |
  | `sched` | 0.885 s | 0.884 s | 0.867 s, 0.761 s |
  | `msg-call` | 0.546 s | 0.552 s | 0.542 s, 0.541 s |
  | `fs` | 0.117 s | 0.117 s | 0.114 s, 0.116 s |
  | `fat-write`, first boot | 1.329 s | 1.305 s | 1.231 s, 1.206 s |

  The differences are smaller than those between two runs of one image. `sched` also counts in
  ticks: its kernel task was polled 21 times in 10 ticks in 15 of 16 runs before and in all 16 after,
  and its sleeper ran twice in 20 ticks in every run.
- The other cases were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- The checker sees only the code that runs in a debug build. It does not read the source.
- The lock of an interrupt source and that of the input consumer do not exist yet, so the
  checker has no rank for them. Whoever adds the first lock that a handler takes has to allow it there.
- `smp-lock` proves what one CPU can show. The order in which several CPUs get a lock, and a
  CPU that answers requests while it waits, follow with the steps that build them.
- One CPU never waits for a lock, so the measurements say nothing about waiting.
- Nothing was run on hardware.

The next step, the data of each CPU, has not started.

## M61 ext4 writes and journal, step 5

Complete. The writer in the `ext4` crate changes names. It creates files,
directories, and symbolic links, adds hard links, and removes and renames all of
them. Each of these changes is one operation, so it is whole after a power cut or
it did not happen. The writer is public now. No filesystem service exists yet, so
no program can use it.

A caller first scans the directory. A scan answers whether a name exists,
whether a directory is empty, or whether one directory lies below another. It
takes bounded calls, and 64 scans can be open at a time. The change takes its
names from the scans. A scan ends when its answer can be wrong, and a change that
uses it fails with `Stale` then. A directory with a hash index takes a new name
only after `drop_index`. That call removes the index in one operation, and no
entry moves.

The tests cut the power at every write and flush of 17 runs of names, which gave
27,127 different disks. They cover every kind of rename, names of 1 and 255
bytes, a directory that grows and becomes empty again, a full disk, and a
directory that loses its index. 374 of the recoveries were cut again, which gave
29,154 more disks. Each request of three mixes of names also fails once, in three
ways, which gave 6,050 disks. In a random test, 1,920 calls on four volumes gave
21,276 disks. The model predicts the result of each call there.

- `system/filesystem/ext4/src/writer/` has three new files. `scan.rs` has the
  scans, `entries.rs` changes blocks of directories and drops an index, and
  `names.rs` has the calls.
- `src/directory.rs` checks a whole block for the reader and the writer, and
  finds room for a name. `src/lib.rs` exports the writer.
- `src/checksum.rs` uses larger tables for CRC32C.
- `src/mistake.rs` names 82 mistakes. The 14 new ones are a wrong type or
  checksum of an entry, an index whose flag stays, wrong link counts, a wrong
  parent, an old name that stays, a replaced file that nobody releases, a move
  below itself, a link target that is late or has old bytes behind it, and scans
  that live too long.
- `src/writer/tests/names.rs`, `directories.rs`, `random_names.rs`, `scans.rs`,
  `refusals.rs`, and `bounds.rs` are new. `walk.rs` also checks the index of a
  directory.
- `tools/mkext4/fixtures/crash.pl` and `tools.rs` accept that `e2fsck` rebuilds a
  large directory without an index, and only if the disk has one.
- ADR 0058 and the architecture, design, development, and invariant documents
  describe the change. Invariants V31 and V32 are new, and V24 and V26 changed.
- No dependency was added.

Decisions:

- Dropping an index makes at most 335 metadata visits. ADR 0058 had 256. The
  largest index that the writer drops needs 334.
- A scan or a read that finds damage fails, but does not freeze the volume. Only
  a change that finds it does.
- A name that is missing in an indexed directory gives an answer of its own, so a
  caller knows that `drop_index` comes first.
- A directory with a default access list takes links and renamed files, but no
  new ones.
- A new file does not get the flags of its directory.
- Checksums use the mode of the `crc` crate that takes 16 bytes at a time. It
  needs 16 KiB of tables. The library tests take 91 seconds of processor time
  with it, and 158 without.
- The dearest change of a name in the tests changes 26 blocks and makes 95
  visits. The limits are 48 and 192.

Checks on arm64 macOS with the pinned Rust toolchain:

- `cargo test -p ext4 -p mkext4` passed 342 tests, 253 of them in the library of
  `ext4`. These take 17 seconds with four threads.
- `cargo clippy -p ext4 -p mkext4 --all-targets -- -D warnings`,
  `cargo clippy -p ext4 -- -D warnings`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo deny check` passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `perl -c tools/mkext4/fixtures/crash.pl` passed.
- `tools/ci.sh ext4` passed with Docker and e2fsprogs 1.47.0. `e2fsck` or
  `debugfs` got 15,082 disks of the crash tests.
- Each of 75 checks of the new code was removed or weakened once. A test failed
  for 74 of them. The last one only refuses earlier what a later check refuses
  too.

Known limits: a new name in an indexed directory needs `drop_index`, and another
system then searches the directory slowly until `e2fsck` runs. An index with more
than 32 blocks below its root stays, and its directory takes no new names. A
directory never gets shorter. No file can be created in a directory with a
default access list. No disk went through a Linux mount, and no real drive lost
power. The next step, longer random runs, fuzzing of writes, and measurements, is
not started.

## M37 waits and clocks, step 1

Complete. A program can read two clocks in nanoseconds: the time since boot and the date.
The four provisional calls that wait take a deadline, which is a time of the first clock.
A call that is repeated with the same deadline ends when the first one would have. ABI
version 1.9 has the two new calls, and they are provisional.

The timer tick stays the only source of time, so `ticks` and the new clock are one counter in
two units. The date is that clock plus one offset, which the kernel computes once at boot.
The kernel still counts deadlines in ticks. It rounds each one up once, when the call enters.

Changed files:

- `protocols/kernel-abi/` has the calls 97 and 98, version 1.9, and the new `clock.rs`: the
  numbers of the clocks, the record `ClockInfo`, the rounding of a deadline, the deadline of
  a duration, and the range of the offset, each with host tests.
- `kernel/src/syscall/clock.rs` is new and has both calls. `mod.rs`, `ipc.rs`,
  `message_call.rs`, `threads.rs`, and `device.rs` there take deadlines.
- `kernel/src/devices/wall_clock.rs` keeps the offset, and `kernel/src/scheduler/clock.rs`
  gives the count in nanoseconds. `kernel/src/devices/mod.rs` logs why there is no date.
- `runtime/native/` has the type `Deadline`, in the new `deadline.rs`, and every wrapper of the
  four calls takes one. `net`, `host`, `ping`, `fetch`, `nc`, `wc`, and `memtest` use it.
- `kernel/src/tests/deadlines.rs` is new and has the checks that each of the four calls
  passes. `clock.rs`, `msg.rs`, `msg_call.rs`, `threads.rs`, `threads_negative.rs`,
  `stop_calls.rs`, `shm.rs`, `user_copy.rs`, `service_ipc.rs`, and `devices/` there use
  deadlines or have new checks. `tools/test-serial.sh` has the new numbers of checks.
- ADR 0061 is new and accepted. ADR 0044, ADR 0046, ADR 0059, ADR 0060, the invariants, the
  architecture, the design, the development guide, and the README follow it.

Decisions:

- `channel_call` with a deadline that has passed, 0 included, returns `TimedOut` and has no
  effect. A bad request, a full queue, a closed peer, and missing memory are reported first.
  Before, 0 was `InvalidArgument`.
- `sleep`, `wait_any`, and the times in service messages stay ticks from now.
- A date whose offset is outside 0 to 2^63 - 1 nanoseconds is no date. `time` returned such
  dates before.
- `Deadline::after` adds one step of the clock, so a wait lasts at least as long as asked. A time
  that does not fit never passes.
- The rounding and the range are functions of the `abi` crate, so its ordinary tests cover
  them.
- No dependency was added.

Changed expectations:

- The tests of `abi` expect version 1.9. `abi-version` expects 1.9 as the version of the
  kernel in its log lines, and 1.10 as the later one that is refused.
- `msg-call` expected `InvalidArgument` for a timeout of 0. It now expects `TimedOut` and no
  effect.
- `shm` gives `channel_wait` the last finite deadline and expects the tick that it rounds up to.
  With ticks from now the sum was the highest tick.
- `clock` has 23 checks instead of 11, and 19 instead of 7 without RDRAND. `msg` has 82 instead of
  72, `msg-call` 149 instead of 139, `threads` 129 instead of 121, `user-copy` 187 instead of
  185, and `udev-reset` 68 instead of 61, with one more assignment in the log.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test --workspace --exclude kernel` passed 1,017 tests, 74 of them in `abi`.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with
  `kernel/lint-all-cases` and all kernel test features together, and with the feature of each
  changed case alone. Clippy passed for the programs on their own target, and for the ARM64
  kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `git diff --check`, `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the
  release kernel, and `tools/check-programs.sh` passed.
- `clock`, `abi-version`, `msg`, `msg-negative`, `msg-call`, `threads`, `threads-negative`,
  `stop`, `last-close`, `fault-wait`, `shm`, `shm-negative`, `user-copy`, `udev-reset`,
  `udev-negative`, `device-reset`, `sched`, `services`, `service`, `ipc`, `netd`, `net`, `dns`,
  `http`, `https`, `route`, `tcp`, `mem-program`, `thread-program`, `tls`, `boot`, and `shell`
  passed in debug. `clock`, `msg-call`, `threads`, and `netd` passed in release.
- 48 wrong changes were tried one at a time, among them a second counter, rounding down,
  deadlines in ticks or from now, all ones rounded to a tick, a wake that moves a deadline, and
  an offset that wraps. Each made a check fail.
- The other cases were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- The clocks move in steps of 10 ms, and lost ticks stay lost. The date read at boot is good to
  one second, and nothing corrects it.
- Atomic waits, wait sets, timers, `object_wait`, and the clock object do not exist yet.
- The stack depths in the development guide were not measured again.
- The calls are x86-64 only, because ARM64 has no user mode yet. Nothing was run on hardware.

The next step, atomic waits, has not started.

## M40 device access, step 2a

Complete. A program with a handle to the devices root can list the PCI functions and get
one of them as a device object. The kernel resets the device before it is ready. A device
that does not confirm the reset is stuck and stays out of use until a later try succeeds.
A program cannot start or use its device yet. No program of an ordinary boot has a handle
to the root. ABI version 1.8 has the three new calls, and they are provisional.

The kernel thread does the reset in short steps and never waits in one. After the ends of
processes, each device that is due gets one step. A device that waits for a tick is no
work, so an idle CPU sleeps. The registry has the only copy of the state of a device, and
the function stays with its object until the end of the reset. So a device that failed is
never free for a moment, and the kernel cannot claim it meanwhile.

`close` of the last handle does not wait for a device. A device that is ready is free at
once. A reset under way goes on, and its end removes the object. The device does not become
ready in between.

Changed files:

- `protocols/kernel-abi/` has the kinds 30 and 31, the calls 85, 86, and 89, the record
  `DeviceInfo` with a layout test, and version 1.8. `record.rs` is new and has the code that
  writes and reads records, which was in `memory.rs`.
- `system/device-manager/pci/` also saves the revision and the subsystem of a function.
- `kernel/src/devices/registry.rs` has the device objects as owners, with the state of
  each. `reset.rs` drives the steps for them. `information.rs` is new and makes the record.
- `kernel/src/objects/device.rs` is new and has the object and each change of its state.
  `mod.rs`, `reaper.rs`, and `wait.rs` use it.
- `kernel/src/syscall/device.rs` is new and has the three calls. `kernel/src/process/` lets
  both kinds travel, and `kernel/src/scheduler/` has a wait with a deadline for them.
- `kernel/src/arch/` says whether devices see the caches of the CPU.
- `runtime/native/src/devices.rs` is new and has thin wrappers for the calls.
- `kernel/src/tests/devices/`, `kernel/Cargo.toml`, and `tools/test-serial.sh` add the cases
  `udev-reset` and `udev-negative`, with the two disks of `device-reset`. The second one also
  has two entropy devices. One says that it is one of several functions, and one has no reset.
- ADR 0060, ADR 0047, the invariants, the architecture, the development guide, and the
  README describe the change.

Decisions:

- Several devices can be in their reset beside each other. Each gets one step in a turn, and
  no device has two resets.
- A device number above bit 15 is `NotFound`, because the kernel reads only segment 0.
- A BAR that could not be measured has the length 0 in `DeviceInfo`. A bridge has the
  subsystem 0.
- The numbers 87, 88, and 90 to 96 belong to later calls and answer like unknown ones.
- A stuck device keeps only its entry in the registry, because no memory or interrupt vector
  belongs to a device yet. The bytes in `DeviceInfo` are 0.
- The `objects` command of the kernel shell does not count the new kinds. The kernel's own
  table never has a handle to one.
- No dependency was added.

Changed expectations: the tests of `abi` expect version 1.8 and the two new kinds.
`abi-version` expects 1.8 as the version of the kernel in its log lines, and 1.9 as the
later one that is refused.
`device-reset` reaches the reset through the new interface and has 37 checks instead of 39.
The two that are gone showed how the old interface frees a function, and `udev-reset` checks
the new way. The case now expects that the AHCI controller is refused for its group.
`udev-negative` has the refusal of a function without a reset. No other expected value
changed.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi` passed 65 tests, and `cargo test -p pci` 75. The tests of
  `user-runtime`, `elf-check`, and `mkinitramfs` passed too.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with
  `kernel/lint-all-cases` and all kernel test features together, and with
  `test-udev-reset`, `test-udev-negative`, and `test-device-reset` alone. Clippy passed for
  the programs on their own target, and for the ARM64 kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `git diff --check`, `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the
  release kernel, and `tools/check-programs.sh` passed.
- `udev-reset` (61 checks), `udev-negative` (46 checks), `device-reset`, `abi-version`,
  `handles`, `threads-negative`, `msg-negative`, `boot`, `shell`, and `userland` passed in
  debug. `udev-reset`, `udev-negative`, and `boot` passed in release.
- The other cases were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- Only function-level resets exist. A program cannot start a device, read its configuration
  space, or map its registers.
- Nothing was run on hardware. QEMU's disk always confirms its reset, so a hook stands in
  for a device that fails, and another one for transactions that stay pending.
- The calls are x86-64 only, because ARM64 has no user mode yet.
- A device that never confirms stays out of use until a later try or the next boot.

The next step, starting and stopping a device, has not started.

## M61 ext4 writes and journal, step 4

Complete. The private writer in the `ext4` crate writes files, makes them
longer, and reads them back. It allocates blocks, tree nodes and inodes, also in
groups whose bitmaps were never written. It adds extents to a tree of any depth
up to 5, joins neighbors, splits full nodes, and turns parts of unwritten
extents into written ones. One call writes at most 64 blocks in a row and
returns the number of bytes that it wrote. On a full disk a call commits, and
then empties the log, to get freed blocks back. If that gives none, it fails
with `NoSpace` and changes nothing. An ordinary call leaves the reserved blocks
of the volume free.

New blocks go to the disk whole, before the commit that names them. Old bytes
behind the end of a file become zeros when it grows. If the file became shorter
in the same transaction, a commit comes first. A file of another system can also
have one whole block of old bytes behind its end. That block becomes zeros too,
or the writer frees it. Reads of files fail once an earlier write may be lost.
The writer still has no call for names, so tests put new files into a directory
themselves. No program can use the writer.

The tests cut the power at every write and flush of 9 runs of writes on four
volumes, which gave 35,553 different disks. They cover writes at both ends of a
block, holes, unwritten extents, writes in place, `fdatasync`, a full disk,
groups without bitmaps, old blocks behind the end, and the largest file. 491 of
the recoveries were cut again, which gave 25,871 more disks. Each request of two
mixes with writes also fails once, in three ways, which gave 4,108 disks. In a
random test, 1,440 calls with 798 writes gave 23,983 disks. Another random test
does 1,200 calls at the end of files with full tree nodes, which split nodes 48
times, and compares all bytes there after each call.

- `system/filesystem/ext4/src/writer/` has three new files. `allocate.rs` takes
  blocks and inodes, `insert.rs` finds and adds extents, and `write.rs` has the
  calls and the rules for file data. `space.rs` chooses the group, and `free.rs`
  checks a block before it is taken or written in place.
- The recovery planner also returns the number of reserved blocks and the extra
  size of new inodes. A volume that asks for an extra size that is no multiple
  of 4 is not writable.
- `src/mistake.rs` names 68 mistakes. The 24 new ones are old bytes in a new
  block or behind an old end, data written too early or too late, a sync that
  forgets a change or a flush, a wrong count, flag, key or checksum of an
  allocation, and a full disk that gives up at once.
- `src/writer/tests/writes.rs`, `history.rs`, `allocation.rs` and `limits.rs`
  are new. `history.rs` keeps each version of the bytes of a file, because a
  write in place can survive without the commit after it.
- `tools/ci.sh ext4` gives disks of the new runs to `e2fsck`. The scripts did
  not change.
- ADR 0058 and the architecture, design, development and invariant documents
  describe the change. Invariant V30 is new, and V26, V27 and V29 changed.
- No dependency was added.

Decisions:

- A file has at most 2^32 - 1 blocks. ADR 0058 allowed one more, but `e2fsck`
  refuses such a file.
- `e2fsck` accepts one written block that starts exactly at the end of a file,
  but only while the inode has all extents. Before a write in front of the end
  adds an extent to such a file, the writer frees what lies behind the end,
  because the extents can move to a node.
- The block after the previous extent is taken even if fewer blocks than wanted
  are free there. A write is then shorter, and the caller repeats the call.
- Setting the size that a file already has changes nothing, also no time.
- New tree nodes for an unwritten extent can use the reserved blocks. If no
  block at all is left and the nodes are full, a write into such an extent fails
  with `NoSpace`.
- `sync` flushes data that was written in place, also when there is nothing to
  commit.
- The dearest write of the tests changes 21 blocks and makes 73 metadata visits.
  The limits are 48 and 192. One allocation makes up to 15 visits, and ADR 0058
  had 6.

Checks on arm64 macOS with the pinned Rust toolchain:

- `cargo test -p ext4 -p mkext4` passed 298 tests, 209 of them in the library of
  `ext4`. These take 23 seconds with four threads.
- `cargo clippy -p ext4 -p mkext4 --all-targets -- -D warnings`,
  `cargo clippy -p ext4 -- -D warnings`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo deny check` passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `perl -c tools/mkext4/fixtures/crash.pl` passed.
- `tools/ci.sh ext4` passed with Docker and e2fsprogs 1.47.0. `e2fsck` or
  `debugfs` got 12,765 disks of the crash tests.
- Each of 39 checks of the new code was removed once. A test failed for 35 of
  them. The other four change no guarantee, because an earlier or
  later check refuses the same volume.
- Ten faults in later corrections were put back one at a time. A test failed
  for nine. The tenth only costs visits.

Known limits: if all nodes on the way to a block are full at depth 5, a write
into a hole or an unwritten extent there fails with `NoSpace`, also if it needs
no new entry. `e2fsck` complains about a group without a block bitmap that holds
tables of another group. `mke2fs` makes no such group, so only the crash tests
cover it. New inodes have a test, but no call of the writer makes one yet. No
disk went through a Linux mount, and no real drive lost power. The next step,
names and directories, is not started.

## M40 device access, step 1

Complete. The kernel keeps a registry of all PCI functions, and each function has one
owner. The kernel can reset a device that it does not own and tell from the device
whether the reset happened. No program can get a device yet, and there is no new
system call. ADR 0060 describes the whole design and says which parts exist.

The boot reads the settings of each function and measures its BARs once, before any
driver uses one. Decoding is off for these few accesses. The picture on the screen
stays, because the display reads its own memory. Interrupts are masked meanwhile, so no
write to the screen is lost. The block and network drivers claim their functions, and a
second claim fails. A reset owns its function until it ends. The function behind the boot
screen belongs to the kernel.

Changed files:

- `system/device-manager/pci/` measures BARs, takes a survey of a function, checks groups,
  pages, and ports, and has the steps of a reset. The scan says when it was cut. The
  function `bar`, which probed a BAR at any time, is gone.
- `kernel/acpi-tables/` gives the memory ranges of MCFG and the port blocks of the FADT,
  and can look for a table among all entries of the root table.
- `kernel/src/devices/registry.rs` and `reset.rs` are new. `mod.rs`, `block.rs`, `net.rs`,
  `virtio.rs`, and `message_interrupts.rs` take functions and ranges from the registry.
- `kernel/src/arch/` reports the ranges of the firmware tables and gives configuration
  access a neutral name. `kernel/src/memory/mod.rs` reports the range of the screen.
- `tools/check-layout.sh` loses the exception for `PciConfig`.
- `kernel/src/tests/device_reset.rs` and `tools/test-serial.sh` add the case
  `device-reset`, with two disks behind root ports. The other cases keep their machine.
- ADR 0060 is new. ADR 0047, the invariants, the architecture, the development guide, and
  the README describe the change.

Decisions:

- The registry has room for 128 functions instead of 32. The boot log says if there are
  more.
- The boot log says `devices: no IOMMU in use`. It says nothing about trusted drivers
  before there are any.
- A BAR that cannot be measured, on any function, refuses the pages and ports of all other
  functions. A host bridge with a used BAR counts as such, because turning it off could
  stop the machine. So does a BAR whose address is no multiple of its size, and a function
  with an Enhanced Allocation capability.
- If a function keeps a decoding bit, only its registers of that kind are unknown, and only
  those with an address. A bridge that keeps one has no known register at all.
- A 64-bit BAR is as large as the lowest address bit that the device takes. Devices can
  have fixed bits above those that they decode.
- A machine whose MCFG or FADT cannot be used boots as before. The checks then refuse all
  pages or all ports. More than one of either table counts as one that cannot be used. A
  machine without an MCFG is ordinary, and one without an FADT gives out no ports.
- RAM, firmware memory, and the screen are never given out. Another reserved range refuses
  a page only if it does not contain the whole BAR, because some firmware reserves the
  whole window of the bus.
- The boot log names the first function whose ranges are not known, with the reason, and
  says if MCFG or the FADT cannot be used.
- The waits of a reset end after 103 ticks. A tick that runs 1% fast then leaves the device
  a full second.
- If no measured BAR holds the boot screen, the kernel keeps every display function.
- No dependency was added.

Changed expectations: `boot` also looks for the line about the IOMMU. The `pci` tests use
the new interface and keep their expected values, except for the names of two errors. A
64-bit BAR in the last slot is `NoUpperHalf` instead of `BadIndex`. A BAR whose address is no
multiple of its size is refused when it is measured, and not when the MSI-X table is looked
for.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p pci` passed 74 tests, and `cargo test -p acpi-tables` 37.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with
  `kernel/lint-all-cases` and all kernel test features together, and with
  `test-device-reset`, `test-apic`, `test-block`, `test-memory`, and `test-panic` alone.
  ARM64 Clippy passed for the kernel with and without `qemu-test`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `git diff --check`, `tools/build-image.sh --release`, and `tools/check-vector-use.sh` on
  the release kernel passed.
- With ports from 48701 up, `device-reset` (39 checks), `boot`, `shell`, `userland`,
  `block`, `net`, `apic`, `memory`, and `framebuffer-boot` passed in debug, and
  `device-reset` and `boot` in release. The ARM64 `boot` case passed.
- The other cases were not run here. Hosted CI runs them on Ubuntu 24.04.

Limits:

- Only function-level resets exist, and only a test case starts one.
- Nothing was run on hardware. QEMU's disk always confirms its reset, so a hook stands in
  for a device that fails.
- The registry is x86-64 only, because ARM64 does not use PCI yet.
- No case boots with more than 128 functions, or with an MCFG or FADT that cannot be used.
  Host tests cover the parsers and the checks, but not the code in the kernel between them.
- A BAR that the firmware itself uses while the system runs is not found, if the memory map
  reserves a range around it.
- The size of a resizable BAR is not saved. After a reset that changes it, the kernel keeps
  the old length. A later step can measure again after the reset.
- Firmware that works from system management mode can find the decoding of a device off
  while the boot measures its BARs.

The next step, objects and calls for devices, has not started.

## M36 threads and vector state, step 5

Complete. This step completes the milestone. Every program of the image and every Rust
test program is built for `x86_64-axiom-user`, a target of its own with SSE and SSE2. The
kernel stays soft-float, and its release binary has the same bytes as before. No system
call was added or changed, and the ABI version stays 1.7.

Changed files:

- `runtime/targets/x86_64-axiom-user.json` is the target file. `.cargo/config.toml` has
  the compiler flags for it.
- `tools/programs.sh` is new. It has the list of programs, the target, and the cargo
  settings. `tools/build-image.sh`, `tools/qemu-env.sh`, and the new Clippy step in
  `tools/ci.sh` use it.
- `tools/check-programs.sh` is new. It refuses a program with AES, carry-less multiply,
  SHA, or AVX instructions, and one that names the checkout, the cargo home, or the
  toolchain of the build machine. `tools/ci.sh checks` runs it on all programs, and
  prints the SHA-256 of the boot archive.
- `tools/rustc-stable-metadata.sh` accepts a target file. `tools/check-layout.sh` allows
  `runtime/targets`.
- `tools/mkinitramfs/` packs only programs with the present ABI version. `--archived NAME`
  allows a program without a note, or with version 1.0, by name.
- `tests/kernel/archived/` has the `hello` of release 0.7.0, its checksum, and its origin.
- `tests/kernel/threadtest/` and the kernel cases `abi-version`, `thread-program`, and
  `tls` have the new checks.
- The manifests of the programs have a new comment only. The invariants, architecture,
  design, development guide, contributing guide, README, and ADRs 0014, 0029, and 0059
  describe the change.

Decisions:

- Cargo builds `core` and `alloc` for the target from the `rust-src` component, so a
  build in a new folder takes about 10 seconds of compiler time more.
- The red zone is on for programs. An interrupt from ring 3 changes to a kernel stack, so
  nothing writes below the stack pointer of a program.
- Rust assumes round to nearest. Therefore only an assembly function computes with another
  rounding mode, and it puts the old one back before it returns. Rust code that divides
  beside it, in the same four threads, has to round to nearest every time.
- `--archived` also refuses a program that has the present version, so an entry that is no
  longer needed does not stay.
- No dependency was added.

Changed expectations: `abi-version` has 21 checks instead of 18, and `hello from user mode`
appears five times instead of three, because `hello` and the archived `hello` run side by
side. `thread-program` has 21 checks instead of 20, for a frame that is larger than the
guard page. `tls` has 17 checks instead of 15, for the rounding of Rust code and for two
programs with different sums in their registers. Every other expected value is the same.

The archive of the 21 programs grows from 1,011,024 to 1,014,000 bytes. `fetch` shrinks
from 409,832 to 397,360 bytes and from 100 to 97 pages, of 120. `sync` grows most in
proportion, from 14,152 to 18,392 bytes, because its segments take one more page.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p mkinitramfs -p elf-check` passed 69 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with
  `kernel/lint-all-cases` and all kernel test features together, and the new Clippy step
  for all programs.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `cargo deny check`, `tools/notices.sh`, `git diff --check`, `tools/check-vector-use.sh` on
  the release kernel, and `tools/check-programs.sh` on the 21 programs passed.
- These cases passed in debug: `tls`, `thread-program`, `threads`, `fpu-preempt`,
  `mem-program`, `abi-version`, `elf`, `services`, `userland`, `shell`, `netd`, `http`,
  `https`, and `route`. In release, `tls`, `thread-program`, `userland`, `shell`, and
  `https` passed.
- Two folders on this machine gave the same archive. The 21 programs built in an Ubuntu
  24.04 container (amd64) have the same bytes as those built here. Hosted CI on Ubuntu
  24.04 built the same archive, with the SHA-256 that starts with `bcbf1d9e`.

Not run here: the full `tools/ci.sh` targets and the other cases, which hosted CI runs, KVM,
and physical hardware.

Known limitations: the format of the target file is not stable, so a toolchain update has
to check it. The compiler does not check that Rust code leaves the rounding mode alone. No
test fails if the red zone is turned off, because it only saves instructions. The programs
use no AVX, and there is no such target for ARM64. The next milestone has not started.

## M36 threads and vector state, step 4

Complete. A program can run closures as threads, and each thread has its own copy of
the program's thread-local variables. `user_runtime::thread::spawn` starts a thread and
`JoinHandle::join` returns the value of its closure. No system call was added or
changed, and the ABI version stays 1.7.

Changed files:

- `system/process/elf-check/` accepts one `PT_TLS` segment in a program that is not of
  version 1.0, checks it, and maps nothing for it.
- `runtime/native/thread-block/` is a new crate. It has the layout of the variables
  around a thread pointer as pure functions, for x86-64 and for ARM64.
- `runtime/native/src/thread.rs` has `spawn` and `join`, and `thread_local.rs` makes the
  block of each thread. `lib.rs` prepares that of the first thread before other Rust code
  runs. `memory.rs` keeps the one handle to the address space, which the heap and the
  threads share.
- The `link.ld` of every program reserves the block of the first thread and describes the
  template.
- `tests/kernel/threadtest/` is a new package with four test programs. The kernel cases
  `thread-program` and `tls` drive them, and `kernel/src/tests/job_program.rs` is the part
  that they share with `mem-program`. `tools/build-image.sh` packs the programs only for
  their cases.
- The invariants, architecture, design, development guide, README, and ADRs 0035 and
  0059 describe the change. The entry of step 3 below now names ADR 0048 too.

Decisions:

- `join` frees the range of a thread, because `thread_wait` has returned and the closure
  has returned its value. The range stays if the handle was dropped, or if the thread left
  with `thread_exit` or joined itself. In those cases values on its stack can be in use.
- A start takes the thread first, then its memory, then heap memory for the closure. Each
  failure gives back what came before it.
- The runtime goes on if the kernel refuses the thread pointer and the program has no
  thread-local variables. That is a 1.0 program, which cannot start threads either.
- No dependency was added. The runtime uses `Once` of `spin`, which was a dependency
  already.

The archive of the 21 programs grows from 1,006,592 to 1,011,024 bytes. `hello` grows from
12,808 to 12,824 bytes, and most programs grow by 0 to 64 bytes. `fetch` and `net` grow by
about one page in the file, and `netd` shrinks by about one.

Every existing case keeps its expected values. The `threads` job of `memtest` puts back the
thread pointer of the runtime where it wrote 0 before.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p elf-check -p thread-block -p program-heap` passed 83 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with
  `kernel/lint-all-cases` and all kernel test features together, and with `test-tls`,
  `test-thread-program`, and `test-mem-program` alone. ARM64 Clippy passed for the loader
  and the kernel.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `cargo deny check`, `git diff --check`, and `tools/check-vector-use.sh` on the release
  kernel passed.
- These cases passed in debug: `tls` (15 checks), `thread-program` (20), `threads`,
  `threads-negative`, `spawn`, `process`, `stop`, `last-close`, `mem-program`,
  `abi-version`, `services`, `userland`, `shell`, `netd`, `https`, `elf`,
  `elf-malformed`, `fpu-preempt`, and `fault-wait`. In release, `tls`, `thread-program`,
  `threads`, `spawn`, and `userland` passed.

Not run: the full `tools/ci.sh` targets, the other cases, Ubuntu, and physical hardware.

Known limitations: there is no detach, so the memory of a thread that nobody joins stays
until the program ends. Thread-local variables have no destructors. `spawn` panics if the
heap has no memory for the closure or its value. The pinned compiler lets an `async` block
hold a reference to a thread-local variable across an `await`, which can outlive the
thread, so the runtime's documentation forbids it. Each start and join uses up a little of
the kernel's handle and object generations, so a program can do that about 500,000
times. The programs are still built without vector registers, so the test of the rounding
modes computes in assembly. The next step gives all programs a user target with SSE, and
has not started.

## M36 threads and vector state, step 3

Complete. A program can have several threads. ABI 1.7 adds `thread_self` (79),
`thread_create` (80), `thread_start` (81), `thread_exit` (82), `thread_wait` (83),
and `thread_set_pointer` (84). A program of version 1.0 gets the same
results as before. 32 user threads can exist, and 16 in one process. The limit of
address spaces rises from 16 to 32 with them.

The threads of a process share its memory and its handles. The program supplies the
stack of each thread. A process ends with code 0 when its last thread leaves with
`thread_exit`. `exit` and a fault end all of them. The last handle to a thread that
was only created stops it, and the last handle to a running one does not. The switch
loads the thread pointer, the base of `fs`. The heap of the runtime works with
several threads, and a thread that finds it taken yields.

Changed files:

- `protocols/kernel-abi/` has the numbers, `ThreadStart`, `ThreadExit`, the rights of
  a thread handle, the check of a thread pointer, and version 1.7.
- `kernel/src/syscall/threads.rs` holds the calls, and
  `kernel/src/process/mod.rs` creates, starts, stops, and forgets threads.
- `kernel/src/syscall/user_memory.rs`, `process.rs`, `ipc.rs`, and `console.rs` make a
  call wait for a change of its output range before it waits for its event.
- `kernel/src/objects/` keeps the exit record and the waiters of a thread, and the
  record of a process on the kernel heap.
- `kernel/src/arch/x86_64/vector.rs`, `user.rs`, and `kernel/src/scheduler/` keep and
  load the thread pointer. `kernel/src/process/usermode.rs` has 32 kernel stacks.
- `runtime/native/src/threads.rs` has a typed function for each call, and `heap.rs`
  the lock that yields.
- `kernel/src/tests/` and `tools/test-serial.sh` add the cases `threads` and
  `threads-negative`. A proxy can have several threads. `tests/kernel/memtest/` has a
  job in which four threads share the heap.
- The invariants, architecture, design, development guide, README, and ADRs 0043,
  0044, 0045, 0046, 0048, and 0059 describe the change.

Decisions:

- The record of a process lies on the kernel heap, 416 bytes each. With places for 16
  threads in the table of objects, `spawn` needed 13,832 bytes of kernel stack in
  debug, because each move of any object took the size of the largest one.
- The thread pointer lies in the save area of the slot, which grows from 512 to 528
  bytes.
- `thread_self`, `thread_create`, `thread_exit`, and `thread_set_pointer` are in the
  closed list of ADR 0044 now.
- The kernel stacks take 512 KiB instead of 128, and the save areas 16.5 KiB instead
  of 4. The table of objects is 20 KiB smaller.
- No dependency was added.

Changed expectations: `msg-call` has 139 checks instead of 136, and `mem-program` 22
instead of 20. `spawn` fills all but seven slots before it counts how many children
fit, so the number stays the same with 32 slots. `services`, `last-close`, and `stop`
take slots directly in place of a program for each one. `abi-version` names 1.7 and
1.8. Every other expected value is the same, and the version 1.0 parent still runs.
In `stop`, `last-close`, and `msg-call`, real threads replace the hooks wherever they
reach the same point.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p handle-table -p mapping-table -p object-arena -p program-heap`
  passed 143 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with
  `kernel/lint-all-cases` and all kernel test features together, and for the kernel
  with each of its 57 test features alone. ARM64 Clippy passed for the loader and for
  the kernel, also with `qemu-test`, `test-breakpoint`, and `test-panic`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `git diff --check`, and `tools/check-vector-use.sh` on the release kernel passed.
- With ports from 47701 up, these cases passed in debug: `threads` (121 checks),
  `threads-negative` (61), `stop` (115), `last-close` (22), `fault-wait` (31), `sched`,
  `fpu-preempt`, `spawn` (45), `process`, `user-copy` (185), `ipc`, `services`, `shm`,
  `msg`, `msg-negative`, `msg-call` (139), `mem-program` (22), `mem-objects`,
  `mem-negative`, `abi-version`, `boot`, `userland`, and `fat-write`. In release,
  `threads`, `threads-negative`, `stop`, `last-close`, `sched`, `spawn`, and
  `msg-call` passed, and so did `mem-program`.
- `threads` and `threads-negative` passed six more times in a row on a busy host.
- 45 deliberate mistakes each failed their case and were reverted.
- The deepest measured call is `spawn` with 11,416 bytes of kernel stack in debug,
  against 11,912 before this step. `read` needs 7,336 against 9,792, and
  `channel_call` 9,488 against 8,952. The calls that change the FAT32 volume were
  measured before the two changes came together. DEVELOPMENT.md has all paths.
- In release, a program needs 25 microseconds to create a thread, 34 to start it, 30
  until it has ended and the wait has returned, and 27 to close the handle (medians on
  QEMU, each with the way through the test program). One cycle of `bin/hello` takes
  212, 30, and 58 microseconds for `spawn`, `wait`, and `close`, against 215, 27, and
  57 before. The way from the kernel thread to a program and back takes 13.4
  microseconds, against 12.2 before.

Limits:

- Hosted CI, the ext4 comparison, Miri, and the other QEMU cases have not run for
  these changes. ARM64 was not booted.
- The programs in the image still have one thread each. The runtime has no
  thread-local storage, no closures as threads, and no lock for programs.
- The heap of a program is one lock. A panic in one thread can cut off the panic
  message of another one that ends at the same time.
- QEMU clears the base of `fs` with its selector. So no test fails if the kernel does
  not write a base of 0.
- The next step, `PT_TLS`, the linker scripts, and threads in the runtime, is not
  started.

## M61 ext4 writes and journal, step 3

Complete. The private writer in the `ext4` crate frees blocks, tree nodes,
attribute blocks and inodes. A file that loses its last name, or that becomes
shorter, gets an entry on the disk in the same transaction. Its blocks are then
freed from the end, in steps with fixed limits. A mount finishes every entry
that a power cut left, and is ready only after that. Both forms work, the list
in the inodes and the orphan file. The writer still has no call that removes a
name or sets a size, so tests change the directory or start the shortening. No
program can use the writer.

The tests cut the power at every write and flush of 15 runs on four volumes,
which gave 11,466 different disks. They cover files without a name, files with a
name, and both at once, trees of depth 0 to 3, holes, unwritten extents, and
attribute blocks with one and more users. Files become shorter inside an extent
of several blocks, also over the border of two groups and behind 4 GiB. 160 of
the recoveries were cut again, which gave 18,882 more disks. Each request of a
release, a shortening and a cleanup also fails once, in three ways, which gave
4,555 disks.

A random test plants 96 files with extents of 1 to 70 blocks and trees of depth
0 to 5. 220 extents lie over the border of two groups. Of 240 shortenings to any
byte, 197 end inside an extent, and 73 of them inside one over a border. This
gave 24,870 more disks. One longer run outside the suite, with 2,400 files, gave
644,342 disks, and all were legal.

The model writes new bytes to every freed block that the writer calls usable, so
a block that is used too early shows as damage.

- `system/filesystem/ext4/src/writer/` has six new files. `space.rs` keeps the
  numbers per group and the ranges that wait. `edit.rs` changes one block or
  record. `free.rs` checks and frees blocks, inodes and attribute blocks.
  `tree.rs` cuts the end of an extent tree. `orphans.rs` keeps the entries, and
  `shorten.rs` has the steps. `opening.rs`, `life.rs` and `volume.rs` use them.
- The recovery planner returns the orphan entries instead of refusing them.
  `inode.rs` can read an inode without links if the caller asks for it.
- `src/mistake.rs` names 44 mistakes. The 17 new ones are a block that is used
  too early, a missing checksum or counter, a second entry, an entry that goes
  too early, flags that an unmount clears too early, and a wrong end of the last
  extent in four ways.
- `src/writer/tests/orphans.rs`, `random.rs`, `places.rs` and `damage.rs` are
  new. The other test files learned to plant files with a given tree and to
  count the users of attribute blocks.
- `tools/mkext4/fixtures/crash.pl` gives the new disks to `e2fsck`. With a file
  that waits to be shortened, `debugfs` replays the journal instead. A line of
  output passes only with a cause in the entries on the disk, and with the right
  numbers.
- ADR 0058 and the architecture, design, development and invariant documents
  describe the change. Invariants V27 to V29 are new, and V25 and V26 changed.
- `Cargo.toml` compiles the `ext4` and `crc` crates at level 1 in debug builds.
  Overflow checks and debug assertions stay on. The tests of the library take 14
  seconds with four threads.
- No dependency was added.

Decisions:

- The entries and inodes of all files that wait are checked before the first
  write of a mount, with what the root of each tree shows alone. Damage in
  other nodes, in bitmaps or in attribute blocks appears only during the
  cleanup, and so does a root that names a block of fixed metadata. The finished
  steps stay then, the volume gets the mark for errors, and the mount fails.
- No step writes a block that it also frees. On a damaged volume a file can name
  one block as a tree node and as data.
- `release` takes the time of the call, because a commit block has a time.
- `unmount` reports how many files still wait. Such a volume stays in use, and
  the next mount for writing finishes it.
- `e2fsck` 1.47.0 damages a file with tree nodes outside the inode when it
  finishes its shortening. The same happens on a volume that only `mke2fs` and
  `debugfs` wrote. Mount such a volume with Axiom first.

Checks on arm64 macOS with the pinned Rust toolchain:

- `cargo test -p ext4 -p mkext4` passed 249 tests, 160 of them in the
  library of `ext4`.
- `cargo clippy -p ext4 -p mkext4 --all-targets -- -D warnings`,
  `cargo clippy -p ext4 -- -D warnings`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo deny check` passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `perl -c tools/mkext4/fixtures/crash.pl` passed.
- `tools/ci.sh ext4` passed with Docker and e2fsprogs 1.47.0. `e2fsck` or
  `debugfs` got 9,967 disks of the crash tests.
- Each of 78 checks of the new code was removed or changed once in a copy. A
  test failed for 72 of them. The other six change no guarantee, because an earlier read
  or parser makes the same check.

Known limits: `e2fsck` cannot check its own cleanup of a shortened file, because of the fault
above. A shortening leaves old bytes behind the new end in the last block, and
how Linux grows such a file is not tested. No disk went through a Linux mount,
and no real drive lost power. Hosted CI remains pending. The next step, allocation and writing files, is not
started.

## M35 messages, step 3

Complete. The boot counting and network services use the provisional
native message ABI 1.6. The kernel moves the only connect reader into
each service. Clients get a writer and move a reader in HELLO. Requests
use `channel_call`, and streams use ordinary sends and receives.
Neither service waits on an individual client's reply queue.
`wc` uses the boot counting service and reports `wc: no counting service`
with exit status 1 when it has no connect grant.

- `kernel/src/ipc/` and `kernel/src/process/` create and transfer the
  boot service endpoints. `runtime/native/` handles the capability moves,
  HELLO validation, and typed requests.
- `system/networking/netd/` and `system/utilities/` migrate the services
  and clients. The protocol encodings and versions are unchanged. The
  new HELLO path refuses a channel that cannot carry the largest reply.
- The guest fixtures check refusal, transfer ownership, full queues,
  peer loss, and continued service for other clients. The typed `wc`
  test verifies a kernel-assigned request ID and an unknown outcome
  without a repeat. The `services` case checks 70 conditions, `netd`
  checks 55, and `tcp` checks 37. The 49 `ipc` and 34 `shm` checks still
  pass.
- The README, security policy, design, development notes, architecture,
  invariants, and ADRs 0043 and 0046 describe the current behavior.
  The security policy now names the retained-reader fault only for 0.7.0
  and earlier releases.
  No dependency was added.

Checks on arm64 macOS with QEMU 11.1.2 and Bash 3.2.57:

- `cargo test -p abi -p handle-table -p wire -p word-count -p net-protocol
  -p user-runtime` passed 110 host tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed with its
  default features and with `kernel/lint-all-cases` and every kernel test
  feature. ARM64 Clippy passed for `axiom-loader` and for the default,
  `qemu-test`, `test-breakpoint`, and `test-panic` kernel builds.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `git diff --check` passed.
- With `AXIOM_NET_PORT=47801`, `tools/test-serial.sh` passed
  `services netd ipc`, `shm msg msg-call`, `service net https`, and
  `userland shell abi-version` in debug. The release cases
  `services netd https` passed. The HTTPS check in each profile includes
  a second boot without RDRAND. `netclient` is a test helper compiled with the
  network cases.
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel`
  passed. All six mutation runs failed the intended checks and were
  reverted. Hosted CI covers the remaining cases and full suites.

The merged thread lifecycle stops the service after the kernel queues the
request and before the service can read it. The reaper withdraws the reader,
and the caller receives `OutcomeUnknown`. Three guest tests share a test-only
hook at request commit. The TCP fixture grants `TRANSFER` for its invalid
`OPEN` and closes the refused stream handle once.

- Workspace Clippy passed with `cargo clippy --workspace --all-targets --
  -D warnings` in the default and combined kernel test configurations.
  `cargo fmt --all --check`, `tools/check-layout.sh`, and the Git whitespace
  checks passed.
- With `AXIOM_NET_PORT=47801`, `tools/test-serial.sh` passed
  `services netd ipc`, `shm service`, `stop last-close msg-call`, `spawn`,
  and `tcp` in debug. It passed `--release services netd`. The TCP runner
  also checked the peer's SYN and reset counts.
- Each of the three service-death tests failed its `OutcomeUnknown`
  assertion when the service was allowed to answer. All mutations were
  reverted.

A program that has ended keeps no TCP connection. A stream belongs to the
client whose `OPEN` made it, and `netd` aborts it when that client's control
channel ends. A stream must be a channel for zero handles. Otherwise a program
could leave its control end in the queue of a stream, or two clients could keep
each other. `fetch` now keeps its control channel as long as the stream. The
protocol version stays 2.0. A client built for the old channels cannot reach
the service, because the kernel refuses its `send` on the new connect channel.

- `netd`, `fetch`, and `nc` keep their data and try again when no memory is
  left for a message. Before, `netd` aborted the connection.
- `netd` refuses an `OPEN` whose stream has no reader left before it connects.
- `wcd` reads at most as many bytes as the file has when the count starts.
  `protocols/word-count/src/tally.rs` holds the loop, with host tests for an
  offset that moves back and a file that grows.
- `services` and `netd` test HELLO with a channel one byte below the largest
  reply and exactly at it. `tcp` tests an `OPEN` with a 255-byte channel and
  with one for a handle.
- The `netd` check of a client that does not read waits until the service
  has closed its end, where it waited 20 ticks before. The two checks of a
  kept writer put a request in the queue first. The refusals of small
  channels also check that the channel closes. No expectation was relaxed.
- The `tcp` runner expects 9 connections to the echo port, 8 resets from the
  guest there, 2 bulk transfers, and 4 connections to the port with a closed
  window, for the new checks.

Checks for these changes, on the same host:

- `cargo test -p abi -p handle-table -p wire -p word-count -p net-protocol
  -p user-runtime` passed 116 host tests.
- Workspace Clippy passed with `-D warnings`, with default features and with
  every kernel test feature together. `cargo fmt --all --check`,
  `tools/check-layout.sh`, `shellcheck tools/*.sh`, and `git diff --check`
  passed.
- `tools/test-serial.sh` passed `services netd tcp ipc shm` and `service ping
  net http https` in debug, and `--release services netd tcp`.
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel`
  passed.
- After the rule on zero handles, `tools/test-serial.sh` passed `tcp netd
  services route http https` in debug and `--release tcp netd services`.
  Without that rule the new `tcp` check fails.
- Ten mutations failed the intended checks and were reverted. Nine change the
  services or clients and fail a guest case. One removes the byte bound in
  `tally.rs` and fails two host tests.

A program can still take all client places, both TCP connections, or the
message memory while it runs. `SECURITY.md` says so. A client that sends its
requests with `channel_send` loses its connection and its streams if there is
no memory for a reply. The shipped clients use `channel_call`, whose reply
has its memory reserved.

A parent can still use the old channel calls with a service that supports
them. The kernel's reader move is limited to starting a boot service.
Job quotas, revocation, a live pager, and sibling-thread cases await
their respective mechanisms.

## FAT32 kernel stack use

Complete. Debug kernel stack use dropped on both FAT32 `rename` into a
growing directory and `open` creating a file without adding heap
allocations, dependencies, `unsafe`, or public interface changes.

- `system/filesystem/fat32/src/lib.rs` shrinks `Entry` from 264 bytes to
  24 bytes of fixed metadata (`attr`, `kind`, `first_cluster`, `size`,
  `location`). `Fat32::scan` passes a borrowed `Visited` view holding the
  name and long-name slot slice instead of copying them into each `Entry`.
  `readdir` copies directly into the caller buffer.
- `system/filesystem/fat32/src/write.rs` keeps long-name slot locations in
  a caller-owned `LfnSlots` buffer filled through `find_for_delete` only
  for `remove` and `move_entry`, passing borrowed `Deletable` handles to
  `rename_in_place`, `replace_file`, and `relocate`. `find_slots` fills a
  caller-provided `&mut [u64]` slice bounded to 6 slots (`MAX_NAME` UTF-16
  units plus the short slot) instead of returning a 21-slot `Slots` struct
  by value. `add_entry` takes the already-validated directory cluster from
  its four private callers instead of repeating `directory` and `find`.
  `make_directory` reads the directory again after it has cleared the new
  cluster, because on a damaged volume that cluster can be one that a
  directory above still uses. It then reports `NotFound`, as before.
- `system/filesystem/fat32/src/tests/writes.rs` adds a host test for
  renaming a long-named file into a full directory that must grow, plus the
  `NoSpace` refusal when no free cluster remains. Two more tests cover the
  checks before the first write, the longest name, a free run broken by a
  live entry, and `mkdir` on a volume whose FAT is damaged.
- `kernel/src/tests/fat_write.rs`, `tools/test-serial.sh`, and `README.md`
  add a ring-3 rename into a growing directory to `fat-write` (67 checks).
- No dependency was added.

Debug kernel `sub rsp` sums from `llvm-objdump -d --demangle --no-show-raw-insn`
(`CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`):

- `Fat32::move_entry` dropped from 3,848 to 760 bytes, `add_entry` from
  2,680 to 984 bytes, `create_file` from 1,176 to 200 bytes, `find` from
  600 to 120 bytes, `find_slots` from 920 to 296 bytes, `scan` from 1,560
  to 1,336 bytes, and `directory` from 1,080 to 120 bytes.
- `rename` worst path from `syscall_trampoline` dropped from 13,848 to
  7,728 bytes (6,120 bytes less). Along `add_entry -> find_slots`, the sum
  dropped from 13,000 to 7,576 bytes (5,424 bytes less).
- `open` (create) worst path from `syscall::fs::open` dropped from 12,808
  to 8,800 bytes (4,008 bytes less; 13,144 to 9,136 bytes from
  `syscall_trampoline`). Along `add_entry -> find_slots`, the sum dropped
  from 11,960 to 8,648 bytes (3,312 bytes less).

The sums leave out pushes and return addresses. A probe that is not in the tree
measured the painted stack in the debug `fat-write` case, after the merge with
step 2 of the thread work. `rename` needs 7,960 bytes, against
13,624 with the old FAT32 code, `open` 9,384 against 13,032, and `mkdir` 6,696
against 9,976.

Checks on arm64 macOS with Bash 3.2.57 and QEMU 11.1.2:

- `cargo test -p fat32` passed 32 host tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed with
  default features and with `--features kernel/test-fat-write`.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh`, and `git diff --check` passed.
- With `AXIOM_NET_PORT=48800`, `tools/test-serial.sh fat-write` and
  `tools/test-serial.sh --release fat-write` passed (67 checks, 2 boots).
- Full `tools/ci.sh all`, Ubuntu 24.04 container, and release disassembly
  were left to CI.

Known limitation: `Fat32::scan` still keeps a 524-byte `LongName` buffer
and 160-byte `lfn` array on the stack (1,336 bytes total), and
`kernel::syscall::fs::open` (2,248 bytes) and `vfs::open` (1,304 bytes)
remain the largest frames on the `open` path.

## M36 threads and vector state, step 2

Complete. A thread now stops in one way. The end of a process marks its thread.
The thread leaves its wait, unwinds its system call, and stops at the return to
user mode. A map, a protect, or an unmap that has begun is finished first. Each
process still has one thread, and there are still 8 slots. No call was added,
the kernel ABI stays as it was, and every program gets the results it got before.

`close` of the last handle to a process returns when that process and all that
went with it are gone. A page fault in a range that is changing waits if the
finished change allows the access, and otherwise ends the program at once. A
protect takes the lost access away in the whole range before it gives any.

`channel_call` waits in the same form as every other call. It has one loop until
the request is queued and one for the reply. A thread that has to stop in the
second one gives back the reserved slots, the memory for the reply, and a reply
that nobody read.

Changed files:

- `kernel/src/objects/wait.rs` holds the one loop for every wait. The calls in
  `kernel/src/syscall/` use it.
- `kernel/src/objects/reaper.rs` frees the slots of stopped threads and destroys
  ended processes on the kernel thread, one reference in each step.
- `kernel/src/syscall/user_memory.rs` settles how a wait for a page ended after
  the checks of the next round.
- `kernel/src/syscall/message_call.rs`, `messages.rs`, and
  `kernel/src/ipc/calls.rs` hold the two loops of `channel_call`, and the way in
  which it gives back what it holds.
- `kernel/src/scheduler/` has the mark, the single place where a thread stops,
  and `ThreadSet`. `kernel/src/process/mod.rs` has the one way a process ends,
  the console claim, and the decision about a page fault.
- `kernel/src/objects/mod.rs`, `kernel/src/ipc/`, and `kernel/handle-table/`
  close a handle in one hold and use a smaller release list.
- `kernel/mapping-table/`, `objects/address_space.rs`, and `kernel/src/memory/`
  store the permissions after a change and make a protect in two passes.
- `kernel/src/arch/x86_64/` looks for the mark before each entry to user mode.
- `kernel/src/tests/` and `tools/test-serial.sh` add the cases `stop`,
  `last-close`, and `fault-wait`, and the hooks they need.
- The invariants, architecture, design, development guide, README, and ADRs 0045
  and 0059 describe the new rules.

Decisions:

- A thread that has to stop unwinds. So calls may keep heap memory on the kernel
  stack during a wait.
- The release list holds 63 references instead of 230, and has no lock. ADR 0059
  has the new count for queues of 32 handles. The endpoint and the reply handles
  of a call that ends do not change it, because each is a release of its own.
- The record of a `channel_call` stays in the thread object, where the thread that
  replies finds it. Only the calling thread takes it out, so the destruction of a
  process has no part in it.
- New channels of a process that ended by itself lose their rights when its last
  thread stops. The cleanup at the start of system calls is gone.
- `spawn` inserts the handle before it starts the child. If the kernel's own
  `spawn` finds no room for the handle, it also returns after the child is gone.
- A refused page or a passed deadline ends a call only after the handles and
  buffers were checked again. So a buffer that was unmapped at the deadline is
  `InvalidArgument`, and a closed handle is `InvalidHandle`. A refusal after the
  deadline is `TimedOut`, and a refusal does not end a wait for a mapping change.
  `channel_call` still delivers a reply after its deadline if the pages are there,
  and still reports `OutOfMemory` before `TimedOut`.
- No dependency was added.

Changed expectations: `sched` waits until the slot of the ended reader is free,
because the reaper frees it in the same turn. `msg` gives the kernel thread one
turn before it looks for the loss of a faulted reader, because system calls clean
up no more. All other expectations are the same. The new cases and `user-copy` no
longer depend on how far a program gets in one turn, or on the speed of the host.
`msg-call` keeps its 130 checks and their values, and has 6 more. It and `stop`
move the clock on to a far deadline, so a slow host has room to prepare a check.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p mapping-table -p handle-table -p object-arena` passed 64 tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed, also with
  `kernel/lint-all-cases` and every kernel test feature. ARM64 Clippy passed for
  the loader and for the kernel, also with `qemu-test`, `test-breakpoint`, and
  `test-panic`.
- `cargo fmt --all --check`, `tools/check-layout.sh`, `shellcheck tools/*.sh`,
  `git diff --check`, and `tools/check-vector-use.sh` on the release kernel
  passed.
- With `AXIOM_NET_PORT=47701`, these cases passed in debug: `stop`, `last-close`,
  `fault-wait`, `sched`, `fpu-preempt`, `spawn`, `process`, `user-copy`, `ipc`,
  `services`, `service`, `shm`, `shm-negative`, `msg`, `msg-negative`,
  `mem-objects`, `mem-negative`, `mem-program`, `abi-version`, `boot`, `input`,
  `userland`, `shell`, `https`, `user-negative`, and `handles`. In release,
  `stop`, `last-close`, `fault-wait`, `sched`, `spawn`, `msg`, and `shm` passed.
- After the first corrections, these passed again: the 64 host tests, Clippy with
  all kernel test features and for the ARM64 kernel, format, layout, `shellcheck`,
  and in debug `stop` (81 checks), `last-close` (22), `fault-wait` (31),
  `user-copy` (185), `msg`, `msg-negative`, `spawn`, `input`, and `fat-write`. The
  other cases and the release cases did not run again.
- With `channel_call` in the common form, these passed: 123 host tests of `abi`,
  `handle-table`, `mapping-table`, and `object-arena`; Clippy with default
  features, with all kernel test features, and for the ARM64 loader and kernel;
  format, layout, `shellcheck`, and `git diff --check`. In debug `stop` (115
  checks), `last-close` (22), `fault-wait` (31), `user-copy` (185), `msg` (72),
  `msg-negative` (107), `msg-call` (136), `ipc`, `shm`, `spawn`, `sched`, and
  `services` passed. In release `stop`, `last-close`, `msg-call`, and `user-copy`
  passed. The other cases did not run again.
- 37 deliberate mistakes each failed their case and were reverted, and so did 18
  more for `channel_call`.
- The deepest measured call is a `rename` on the FAT32 volume into a directory
  that has to grow. It needs 13,960 bytes of kernel stack in debug, against 13,848
  before this step, and a timer interrupt adds 472. That leaves 1,952 of 16,384
  bytes. In release it needs 5,664, against 5,296 before. `spawn` needs 11,864 in
  debug, against 13,128 before. `channel_call` needs 8,952 in debug and 3,824 in
  release. A `channel_send` that discards a reply with a changed file needs 9,368
  and 3,696. DEVELOPMENT.md has the other paths.
- In release one cycle of `bin/hello` takes 198, 27, and 59 microseconds for
  `spawn`, `wait`, and `close`, against 185, 25, and 38 before (medians on QEMU).

Limits:

- Hosted CI, the ext4 comparison, Miri, and the other QEMU cases have not run for
  these changes. ARM64 was not booted.
- With one thread in each process, hooks take the place of a second thread. The
  rule for the last handle to a created thread comes with the calls for threads.
- The next step, the calls for threads with 32 slots and the thread pointer, is
  not started.

## M35 messages, step 2

Complete. ABI 1.6 adds `channel_call` as syscall 78 and introduces
`TooManyCalls` (25) and `OutcomeUnknown` (128). A call reserves reply
memory and handle slots before queueing a request. The caller's endpoint
tracks up to 16 outstanding or abandoned IDs. A matching reply goes
to the caller even when its ordinary queue is full. The kernel restores
the caller's ID on delivery. Failures after queueing return
`OutcomeUnknown`. The caller cannot recover moved request handles.

- `protocols/kernel-abi/` defines the layout and codes. `runtime/native/`
  provides the typed call and clears the owners of request handles moved
  on success or an unknown outcome.
- `kernel/src/ipc/`, `kernel/src/syscall/`, `kernel/handle-table/`,
  `kernel/src/process/`, and `kernel/src/objects/` track call IDs, wait
  events, reply reservations, and teardown. Reserved reply memory shares
  the 1 MiB payload allowance. A process releases at most 19 references.
  A simple count gives the conservative bounds of 27 for one process
  and 302 for the depth-first release list. A queue can release 32.
- `kernel/src/tests/` and `tools/test-serial.sh` add the 130-check
  `msg-call` case. The baseline call with 8,192-byte payloads and eight
  reply handles measured 7,656 bytes on the debug stack. The deeper
  path moves a reader and drops a queue containing a written FAT32 file.
  It measured 8,376 bytes initially and 8,552 bytes in the repeated probe.
  The payloads and pending reply ownership use the heap.
- The README, architecture, development, design, invariants, and
  ADRs 0043 and 0046 describe the call. No dependency was added.

Checks on arm64 macOS with Bash 3.2.57 and QEMU 11.1.2:

- `cargo test -p abi -p handle-table -p user-runtime -p fat32 -p edit-core`
  passed 143 host tests.
- `cargo clippy --workspace --all-targets -- -D warnings` passed with
  default features and with every kernel test feature and
  `kernel/lint-all-cases`. ARM64 Clippy passed for `axiom-loader`
  targeting `aarch64-unknown-uefi` and for `kernel` targeting
  `aarch64-unknown-none-softfloat` with default features and separately
  with `qemu-test`, `test-breakpoint`, and `test-panic`.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `git diff --check` passed.
- With `AXIOM_NET_PORT=47801`, `tools/test-serial.sh msg-call msg msg-negative`,
  `tools/test-serial.sh ipc shm user-copy`, and
  `tools/test-serial.sh spawn services abi-version boot` passed.
  `tools/test-serial.sh --release msg-call msg msg-negative` passed.
- `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel`
  passed. All 28 mutation runs failed their guest checks as expected,
  and all mutations were reverted. Hosted CI is pending.

The call now checks the reply pages again after a delivery timeout.
An unfinished output mapping change delays request commit, and a waiting
call needs only the caller's receiving right. The two single-element
allocations use stable Rust.

The follow-up passed the host, Clippy, formatting, layout, ShellCheck,
and release vector checks above. The debug guest batches
`tools/test-serial.sh msg-call msg msg-negative`,
`tools/test-serial.sh ipc shm user-copy`, and
`tools/test-serial.sh spawn abi-version` passed, as did
`tools/test-serial.sh --release msg-call msg msg-negative`.
The call case ran 130 checks in both profiles. Twenty-eight guest
mutations and the compile-time record-size mutation failed as expected.
All mutations were reverted.

Revocation, job limits, live pager cases, and same-process sibling calls
await those mechanisms. The case tests page refusal and unmap through
kernel hooks. It uses 15 abandoned call IDs and one reply waiting for
delivery to test capacity. Sixteen simultaneous waiting deliveries need
more thread slots. Service migration is pending.

## M61 ext4 writes and journal, step 2

Complete. A private writer in the `ext4` crate commits, checkpoints and
recovers. It opens a volume that is clean or that Axiom left behind, replays
the journal, and takes over a clean volume of another system. It changes
modes, owners and times. A change goes to the journal first, and `sync` makes
it durable with two flushes. A failed write or flush freezes the volume until
the next mount, and reads go on. The writer cannot create, write or remove
files, and no program can use it.

The tests cut the power at every write and flush of a mix of 200 calls on
four volumes, with 1 KiB and 4 KiB blocks and with both forms of the orphan
list. At each cut they lose, keep, reorder and tear the writes that no flush
covers. They recover every disk, cut many recoveries again, and compare the
files with a model. The mix checks 2,794 different disks and 1,710 disks with a
planted older journal. 388 recoveries were cut again, which gave 10,205 more
disks. Each request of a recovery also fails once, in 2,544 runs that gave
9,462 disks. A walk with its own parser counts every block, link and free bit.

- `system/filesystem/ext4/src/writer.rs` and `src/writer/` hold the changed
  blocks, the log, the superblock, the opening of a volume, and the changes.
  `src/journal/encode.rs` builds the journal records.
- `src/mistake.rs` names 27 mistakes that only the test build can plant. Each
  one makes a crash test fail.
- `src/writer/tests/` holds the crash device, the model, the walk, the journal
  reader, and the tests. The other system in them is written from the format.
- The files of the recovery planner now return the journal's identity and block
  numbers to the writer. `cache.rs`, `inode.rs`, `superblock.rs` and
  `volume.rs` gained small helpers.
- `tools/mkext4/fixtures/` builds the four volumes with `mke2fs` and
  `debugfs`. They and their file lists add 128,106 bytes. `crash.pl` and
  `tools/ext4-images.sh` give the disks of the crash tests to `e2fsck`.
- The architecture, design, development and invariant documents describe the
  writer. Invariants V21 to V26 are new.
- No dependency was added.

Decisions:

- A commit without changed blocks writes nothing. Axiom's recovery refuses a
  commit block without images, so an empty transaction would make the volume
  unusable for the next mount.
- `sync` without a change sends no flush, because every other write of the
  writer is already flushed.
- A volume with an orphan of either form is refused. All checks and allocations
  of a mount come before its first write. The root directory is checked as it
  will be after the replay.
- One step of a mount reads at most 64 blocks, also of a large orphan file. The
  extent tree of the journal can have at most 60 blocks.
- `e2fsck` stops at a commit block that is torn across sectors and prints that
  its transaction was corrupt. The files are right, because `sync` had not
  returned. The test accepts this line only for that kind of disk.

Checks on arm64 macOS with the pinned Rust toolchain:

- `cargo test -p ext4 -p mkext4` passed 200 tests, 111 of them in the library
  of `ext4`. The simulation takes 13 seconds in a debug build.
- `cargo clippy -p ext4 -p mkext4 --all-targets -- -D warnings`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo deny check` passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `perl -c tools/mkext4/fixtures/crash.pl` passed.
- `tools/ci.sh ext4` passed with Docker and e2fsprogs 1.47.0. `e2fsck` got
  3,014 disks of the crash tests, before and after Axiom's recovery, and the
  files of each one were right.
- Each check of the writer was removed once in a copy. A test failed for 141 of
  147 removals. The other six change no guarantee.

Known limits: `e2fsck` is the only other implementation that read these disks,
and no disk went through a Linux mount. The device of the tests is a model, so
no real drive lost power. Tests with random sequences of calls and with file
data belong to the operations that are not built yet. Hosted CI remains
pending. The next step, freeing blocks and inodes and finishing orphans, is not
started.

## M35 messages, step 1

Complete. ABI 1.5 adds `channel_create`, `channel_send`,
`channel_receive`, and `handle_info` as provisional calls 74 through 77.
New channels have four queue slots per end, up to 8,192 bytes and eight
handles per message, and one reader per end. A move invalidates the
source handle and keeps the same reference. A refused send retains its
handles. A refused receive leaves the message queued and writes nothing.

The kernel records the sender's process label in the message. Losing
the reader drains its queue and wakes peer senders. Losing the last
writer wakes peer receivers. `channel_wait` also reports reader loss.
The old calls and the existing service paths remain available.

Changed files and decisions:

- `protocols/kernel-abi/` defines the records and error codes.
  `runtime/native/` adds typed operations and owning handles whose move
  leaves them empty. The x86-64 entry passes `r9` for the receive header.
- `kernel/src/ipc/`, `objects/`, `process/`, `scheduler/`, and
  `kernel/handle-table/` track channel rights in tables and queues.
  Fault cleanup runs in task context. The release list holds 230
  references outside the debug syscall stack. A full or detached
  queue can release 32 references.
- `kernel/src/syscall/` implements validation, dispatch, and readiness.
  `kernel/src/tests/` and `tools/test-serial.sh` add `msg` and
  `msg-negative`. ADRs 0043 and 0046 describe the new operations.
  No dependency was added.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p handle-table -p user-runtime -p fat32 -p edit-core`
  passed 123 host tests. The runtime has no host unit tests.
- `cargo clippy --workspace --all-targets -- -D warnings` and the same
  command with all kernel test features and `kernel/lint-all-cases` passed.
  `cargo clippy -p axiom-loader --target aarch64-unknown-uefi -- -D warnings`
  and `cargo clippy -p kernel --target aarch64-unknown-none-softfloat -- -D warnings`
  passed. ARM64 kernel Clippy also passed separately with `qemu-test`,
  `test-breakpoint`, and `test-panic`.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh`, and `git diff --check` passed.
- With `AXIOM_NET_PORT=47801`, `tools/test-serial.sh` passed `msg`,
  `msg-negative`, `ipc`, `services`, `service`, `shm`, `shm-negative`,
  `mem-program`, `user-copy`, `spawn`, `userland`, `abi-version`,
  and `boot` in debug. `tools/test-serial.sh --release msg msg-negative
  shm ipc` passed all four. The new cases count 47 positive and 93
  negative checks, including return to the heap and frame baselines.
- All 13 mutations failed the intended guest checks and were reverted.
  Hosted CI has not run for these local changes.

### Follow-up after review

- Fault cleanup runs at syscall entry or on the kernel thread through
  the same function used by the executor and test waits. A resumed
  syscall does no release work for another process.
- `channel_send` separates transfer-record decoding, the send round,
  and queue release. Debug stack watermarks moved from 12,464 to 7,808
  bytes for send and from 6,296 to 6,200 for receive. Create used 6,344
  bytes before and after. The stack stays at 16 KiB.
- `ipc` charges queued payloads at the heap's rounded allocation size.
  The charge follows the payload through receipt or queue discard.
  `channel_create` and `channel_receive` finish output validation before
  committing. The runtime adopts all returned handles before reporting
  an error and preserves raw kind and rights values for newer kernels.
- The message cases now have 72 positive and 107 negative checks.
  They cover the shared payload limit, writer ownership at process and
  queue teardown, absent pages and aliased outputs, and the runtime
  calls in a ring-3 program. No dependency was added.

### Follow-up checks

- `cargo test -p abi -p user-runtime -p user-memtest` passed 57 ABI
  tests. The runtime and executable have no host unit tests.
- Workspace and all-case Clippy passed with warnings denied. ARM64
  loader and kernel Clippy passed, including the kernel's `qemu-test`,
  `test-breakpoint`, and `test-panic` feature configurations.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh`, and `git diff --check` passed.
  `tools/build-image.sh --release` and
  `tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel`
  passed.
- With `AXIOM_NET_PORT=47801`, `tools/test-serial.sh msg msg-negative`,
  `tools/test-serial.sh ipc shm spawn`, and `tools/test-serial.sh
  fpu-preempt sched` passed in debug. `tools/test-serial.sh --release
  msg msg-negative` passed both release cases.
- All 28 follow-up mutations failed their intended checks and were
  reverted. The clean message cases passed again. Hosted CI has not
  run for the follow-up changes.

Limits. The 1 MiB payload allowance is shared. One program can exhaust
it for everyone, with its queued payloads using at most a quarter of
the kernel heap. Job quotas will replace the shared allowance.
The guarded-handle, fault-port, and job-quota rows depend on
those mechanisms. Lent memory follows the move or copy rules and
rejects non-memory objects and execute rights. `channel_call` and the
service migration have not started.

## M61 ext4 writes and journal, step 1

Complete. The private ext4 recovery planner checks the writable feature
profile, inode 8 and its extent tree, the journal header, and Axiom's
ownership mark and commit word. It stops at the first incomplete transaction.
It returns at most 256 checked block images, keeping the last image of each
block and restoring escaped bytes. The planner issues only reads.

An overlay checks the primary superblock, group descriptors, and orphan file
in their state after replay. A torn primary superblock needs a committed copy
with the same identity and geometry. If a flag transaction at start zero
clears the recovery flags, the result calls for a clean mount after repair.
State bit `0x4` requests foreign recovery, even when the ownership mark
matches. The read-only mount keeps its existing checks and error order.

- `system/filesystem/ext4/src/journal.rs` prepares recovery with one fallible
  heap buffer for the superblock read, block reads, and the copy of inode 8.
  The `journal/` submodules hold the format checks, extent walk, scan,
  overlay, and recovery tests. They share the reader's parsers and checksums.
- `tools/ext4-images.sh` and `tools/mkext4/fixtures/` build and check a
  checksum-v3 transaction from `debugfs`. The sparse fixture and its manifest
  add 3,076 bytes. The fixture recipe uses `e2fsck` to replay a copy.
- The architecture, design, development and invariant documents describe the
  private planner. ADR 0056 corrects the evidence for `large_file`.
- [ADR 0058](adr/0058-ext4-writes-journal-and-durability.md) decides the writer: what is
  durable when, the journal, recovery, allocation, and directories. Only its first step,
  reading the journal, is built.
- No registry dependency was added. Journal writes and checkpointing are
  unstarted.

Checks on arm64 macOS with the pinned Rust toolchain:

- `cargo test -p ext4 -p mkext4` passed 136 tests, including 42 journal tests.
  The journal fuzz test flips one bit at a random position on each of 2,048
  trials with a fixed seed.
- `cargo clippy -p ext4 -p mkext4 --all-targets -- -D warnings`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo deny check` passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, and
  `perl -c tools/mkext4/fixtures/journal-time.pl` passed.
- `tools/ci.sh ext4` passed with Docker and e2fsprogs 1.47.0.
  Two runs of `tools/ext4-images.sh make` produced byte-identical fixtures.
- Eight mutations failed their targeted tests and were reverted. They cover
  the mark and each of its two parts, the commit word, tag and commit
  checksums, the journal inode, and reading the orphan file at home.

Another 63 individual mutations each failed a targeted test. The tests
replay the checksum-v3 fixture after adding Axiom's ownership fields and
check that the returned block matches the fixture's file bytes. The deepest
measured read on the 4 KiB orphan-file fixture was 13,104 bytes below the
caller in a debug build and 3,176 bytes in release, on arm64 macOS.

Replay tests use 1 KiB and 4 KiB blocks. The recovery planner requires the
device contents to stay stable while the caller holds the plan. Hosted CI
remains pending.

## M36 threads and vector state, step 1

Complete. Programs on x86-64 may use the x87, SSE, and SSE2 registers. The
kernel saves them when a user thread leaves the CPU and has not finished, and
loads them when one comes. It never leaves this for later. A new program starts in a fixed
state, also in a slot that another program used. AVX, `xgetbv`, and `rdfsbase`
stay invalid instructions in ring 3. The kernel itself uses no vector register.

The boot stops on a CPU without FPU, FXSR, SSE, or SSE2, and names the missing
feature. An x87 or SSE error in a program ends that program as an arithmetic
fault. A pending x87 error stays with the program that caused it.

The programs in the boot archive are still built for the soft-float target, so
none of them uses these registers yet.

Changed files:

- `kernel/src/arch/x86_64/vector.rs` and `vector/features.rs` hold the check of
  the CPU, the control registers, the save area, and the only assembly that
  saves and loads. `arch/x86_64/mod.rs` calls them in place of the code that
  turned x87 and SSE off.
- `kernel/src/scheduler/mod.rs` keeps one save area of 512 bytes for each user
  thread slot and orders the switch as invariant I7 states.
- `protocols/kernel-abi/src/arch/x86_64.rs` defines the provisional record
  `VectorState`, its builder, and its check. No call uses it.
- `kernel/src/tests/fpu_preempt.rs`, `kernel/src/arch/x86_64/testing/`, and
  `tools/test-serial.sh` add the case `fpu-preempt`, which boots on the default
  CPU and on `max`. `kernel/src/tests/sched.rs` replaces the check of the old
  policy.
- `tools/check-vector-use.sh` reads the disassembly of the release kernel, after
  it has checked itself with short listings. `tools/ci.sh checks` runs it.
- The invariants, architecture, design, development guide, README,
  `CONTRIBUTING.md`, and `AGENTS.md` describe the new rule. Comments in
  `.cargo/config.toml` and `system/networking/tls/Cargo.toml` give the current
  reason for the portable cryptography.

Decisions:

- The switch saves and loads at once, instead of on first use. Loading on first
  use would show a program whether another one used the registers.
- Save areas stand beside the scheduler, not on the kernel stacks.
- The selectors `ds`, `es`, `fs`, and `gs` read as 0 after a switch. They are
  not part of the kernel interface.
- `VectorState` hands out no bit of `MXCSR` that the CPU does not support, so a
  state that the kernel handed out is always accepted on the same CPU.
- The kernel ABI stays at 1.4. No call and no record that a program can reach
  has changed, and no shipped program needs the registers.
- [ADR 0059](adr/0059-threads-thread-local-storage-and-vector-state.md) decides
  this and the rest of the work on threads, which is not built.
- No dependency was added.

Changed expectation in `sched`: an SSE program and an x87 program were refused
with #UD and #NM. Now both finish, and AVX, `xgetbv`, and `rdfsbase` are refused
with #UD. No other expectation changed.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi` passed 53 tests. The two host tests in
  `vector/features.rs` passed.
- `cargo clippy --workspace --all-targets -- -D warnings` passed. So did the
  same command with `--features kernel/lint-all-cases,<every kernel test feature>`,
  kernel Clippy with each of the 49 test features alone, and the ARM64 loader
  and kernel Clippy.
- `cargo fmt --all --check`, `tools/check-layout.sh`, and
  `shellcheck tools/*.sh` passed.
- `tools/build-image.sh --release` and then `tools/check-vector-use.sh` on the
  release kernel passed.
- With `AXIOM_NET_PORT=47701`, `tools/test-serial.sh` passed `fpu-preempt`,
  `sched`, `boot`, `userland`, `spawn`, `services`, `mem-program`, `shm`,
  `https`, and `abi-version` in debug. `tools/test-serial.sh --release` passed
  `fpu-preempt`, `sched`, `boot`, and `userland`.
- Wrong changes to the switch, the control registers, the disassembled code,
  and the record were tried and reverted. Each failed a check, except the two
  named under the limits.
- On `qemu64` without SSE2, the boot stopped with the message about SSE2.
- `tools/ci.sh` was not run as a whole. The remaining cases run in CI.

Cost in this emulator, not on hardware: one program that only yields to the
kernel thread took 8.9 microseconds per yield before and 9.7 after in release,
and 53 and 58 in debug. A yield is two switches, with one save and one load.

Known limits:

- Emulation does not raise #XM, accepts reserved bits in `MXCSR`, and does not
  keep the x87 instruction and data pointers. No guest test covers these.
- QEMU's emulated CPUs have no `EFER.FFXSR`, so clearing that bit was never
  exercised.
- Loading a null selector clears the base of `fs` and `gs` in QEMU. A kernel that
  does not write the two bases still passes `fpu-preempt` there.
- Nothing ran under KVM or on hardware. The disassembly check as a whole did not
  run on Linux.

Next: step 2, thread stops and waits. Not started.

## M34 shared memory and IPC readiness

Complete. Memory object handles can travel in old channel messages and at
spawn. Both calls require `DUPLICATE` and `TRANSFER` on the source. A 1.0
caller naming `DUPLICATE` preserves `TRANSFER` if the source holds it. A
current caller names the rights it grants. The receiver can map the same
frames with a lower maximum permission. A message holds its object reference
until it is received or the queue is destroyed. The existing rules for
channel cycles still apply.

The kernel ABI is 1.4. Provisional call 73, `channel_wait`, returns the first
ready entry in a set of up to eight channels. It checks for a message or
room to send and treats a closed peer as ready. It uses a relative deadline.
A client can wait for a cancellation message on a second channel. The
counting service counted 1 MiB through a read-only mapping. Its file request
still works.

Changed files and decisions:

- `protocols/kernel-abi/`, `runtime/native/src/lib.rs`, and
  `kernel/src/syscall/` define and dispatch `channel_wait`. Reader loss as a
  separate condition returns `Unsupported` on old channels.
- `kernel/src/ipc/` wakes every reader or writer of a queue when the
  relevant state changes. The object and process code checks grants and
  manages references. `sh` and `wc` name `TRANSFER` where their handles
  must travel.
- `protocols/word-count/` and `system/utilities/wcd/` add the
  `COUNT_MEMORY` request and leave file counting available.
- `kernel/src/tests/` and `tools/test-serial.sh` exercise the transfer,
  mapping, lifetime, and wait rules. The memory refusal case checks that a
  memory object without `TRANSFER` stays local. The ABI version case checks
  1.4 in its log.
- ADRs 0043 and 0046 record the protocol addition and call number. The
  architecture, design, invariants, development guide, and README
  describe the new behavior. No dependency was added.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test -p abi -p user-runtime -p word-count -p user-sh -p user-wc -p user-wcd`
  passed 41 host tests. The executable crates have no host test targets.
- `cargo clippy --workspace --all-targets -- -D warnings` and the same
  command with `--features kernel/lint-all-cases,<every kernel test feature>`
  passed. ARM64 loader and kernel Clippy passed.
- `cargo fmt --all --check`, `tools/check-layout.sh`, and
  `shellcheck tools/*.sh` passed.
- With `AXIOM_NET_PORT=47801`, `tools/test-serial.sh` passed `shm`,
  `shm-negative`, `ipc`, `services`, `service`, `mem-objects`,
  `mem-negative`, `spawn`, `userland`, and `boot` in debug.
  `tools/test-serial.sh --release shm shm-negative` passed both cases.
- Ten mutations each failed a guest check and were reverted. They
  cover grant authority, rights narrowing, both sides of queued memory
  ownership, registration before readiness, waking both writers, and
  deadline handling.
- The interactive smoke test passed on the release image, together with step 3
  of the memory objects. Full suites run in the pull request's own CI.

Follow-up changes:

- Counting protocol 2.1 adds shared counts. File-only clients still propose
  2.0, and those connections reject operation 3 with `Unsupported`.
  `wcd` rotates through ready clients and keeps one address space handle.
  A temporary mapping is released before the reply. If that unmap fails,
  `wcd` exits so process teardown releases the mapping.
- `shm` now checks that a client can get a reply during a stream of 1 MiB
  requests, that resources return while the service still runs, and that a
  wrong-kind grant or one without `READ` returns `BadRequest`. It also checks
  a wake from the eighth wait entry and reuse of a killed waiter's slot.
- `shm-negative` covers non-transferable object kinds and the readiness
  call's validation order. `user-copy` checks the deadline on an absent
  wait entry page and refuses a non-transferable spawn grant before waiting
  for an absent argument page.
- W^X applies to each mapping. A program executing from a received object
  executes what a process with a writable mapping writes to the same frames.

Follow-up checks:

- Hosted CI passed on `d636f04`, before these fixes. The fixes passed
  42 host tests in `abi` and `word-count`, workspace and all-case Clippy,
  ARM64 loader and kernel Clippy, formatting, layout, and ShellCheck.
- With `AXIOM_NET_PORT=47801`, `tools/test-serial.sh shm shm-negative user-copy`
  and `tools/test-serial.sh spawn ipc services service` passed in debug.
  Both groups passed with `--release` too. The test counts are 34 for
  `shm`, 60 for `shm-negative`, and 165 for `user-copy`.
- All 23 follow-up mutations failed the intended guest check and were
  reverted. The existing `spawn` check caught transfer rights that grew
  when a 1.0 caller omitted `DUPLICATE`.

Limits. Readiness reserves no queue space or message. The counting client
must keep the shared bytes stable until the reply. The service maps at most
1 MiB per request. `netd` still looks at its clients in a fixed order, so a
client that always has a request ready can delay those after it.

The next milestone, new message operations, has not started.

## M33 memory objects, step 3

Complete. This finishes the milestone. A ring-3 program can now change the
permissions of its mappings, run code that it wrote, and use a heap that grows and
shrinks, as [ADR 0045](adr/0045-memory-objects-and-user-copy.md) defines. The kernel
interface version is 1.3. The new call `address_space_protect` has the provisional
number 72. Programs of version 1.0 behave as before.

`address_space_protect` works on a part of a mapping and on several mappings. It
checks the whole range and splits the mappings at its ends before it changes
anything, so a refused call has no effect, and no other call can take the room it
needs. For each group of pages it takes the lost access away, makes the CPU forget
the old translations, and then gives the new access. The bytes stay.

A program that says `extern crate alloc` gets `Box`, `Vec`, and `String`. The heap
takes memory objects from the kernel, of at least 64 KiB while there is enough memory
and only as large as needed when there is not. It gives an object back when
nothing in it is in use, except one small spare. An allocation that the kernel cannot
serve makes `try_reserve` return an error. Other allocations then end the program with
status 101.

Corrections made before the merge:

- When memory is short, the heap asks for exactly the pages that a request needs. It
  asked for one more page than necessary for requests of whole pages.
- A first allocation that fails gives its handle slot back.
- A panic in the message of a panic ends the program at once with status 101. It could
  run in circles until the stack was full.
- The heap never asks for more than `isize::MAX` bytes.
- `fetch` checks the size of the trust anchors file before it stores another part.
- The heap crate states what it needs from its memory, that 64 segments are a limit of
  its own, and what a search costs.
- ADR 0045 says why a protect may work group by group on one CPU, and what several
  CPUs need. The memory and user mode invariants now agree with it.

Changed files:

- `protocols/kernel-abi/` holds the version, the call number, and the two reserved
  cache modes.
- `kernel/mapping-table/`, `kernel/src/objects/`, `kernel/src/syscall/`,
  `kernel/src/memory/`, and `kernel/src/arch/` make the change. The architecture
  interface gains `synchronize_code`.
- `runtime/native/heap/` is a new host-tested crate for the heap.
  `runtime/native/src/heap.rs` connects it to the kernel calls and makes it the
  allocator of a program.
- `system/utilities/edit/` and `system/utilities/fetch/` use the heap instead of
  static buffers. In `system/networking/netd/` only comments changed.
- `tests/kernel/memtest/` is a new program that only the image of the new
  `mem-program` case contains. `kernel/src/tests/` and `tools/` gain that case, and
  `mem-objects` and `mem-negative` cover `protect`.
- The architecture, development, invariant, and README documents describe the new
  rules.

Decisions:

- The heap uses `linked_list_allocator` 0.10.6 inside each object. The kernel already
  uses this crate for its own heap. The new crate only adds and removes objects.
- The heap grows by a quarter of what is in use, so a large heap needs few objects.
  It has at most 64 of them. All programs together share 128 objects. When none is
  left, the heap cannot grow, and its present objects still work.
- `runtime/native` loses `Region`, the static buffer that could be claimed once, and
  `Buffer`, which no program used. The heap replaces both. `Static` stays for `netd`,
  which must not run out of memory while it serves clients.
- `memory_create` refuses every flag, as before. This covers the reserved cache modes.
  The mode is now a property of the object.
- `synchronize_code` is empty on x86-64, because the instruction caches follow every
  write and the return to the program serializes the CPU.
- No registry crate is new to the workspace. `linked_list_allocator` and `spin` 0.12.3
  are now also part of programs that use the heap. `spin` guards the heap of a program.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `cargo test --workspace --exclude kernel` passed 671 tests before the corrections.
  Afterward the tests of `program-heap` (16), `mapping-table` (25), and `abi` (36)
  passed. `tools/ci.sh miri` now covers `program-heap` too, and its command
  for that crate passed.
- Clippy passed with `-D warnings` for the workspace, with `kernel/lint-all-cases` and
  every test feature, for the features of the three `mem-*` cases, and for the loader
  and the kernel on ARM64. `cargo fmt --all --check`, `tools/check-layout.sh`,
  `cargo deny check`, and `shellcheck tools/*.sh` passed.
- `tools/test-serial.sh` passed 26 cases in debug: `mem-program` (20 checks),
  `mem-objects` (121), `mem-negative` (165), `user-copy`, `abi-version`, `boot`,
  `userland`, `spawn`, `services`, `service`, `edit`, `editor`, `heap-oom`, `process`,
  `elf`, `memory`, `http`, `https`, `netd`, `dns`, `tcp`, `net`, `ping`, `route`,
  `clock`, and `shell`.
- `tools/test-serial.sh --release` passed `mem-program`, `mem-objects`, `mem-negative`,
  `abi-version`, `https`, `editor`, and `userland`.
- After the corrections, `mem-program`, `mem-objects`, `mem-negative`, `edit`, `editor`,
  `http`, `https`, `ping`, and `userland` passed again in debug, and the three `mem-*`
  cases in release.
- Seven mutations each failed a test and were reverted: no TLB flush after a protect,
  the maximum not checked, the permission sets not checked, only write with execute
  allowed, the wrong half of a split changed, a heap that never gives memory back, and
  an allocation that ignores its alignment.
- Eight more mutations each failed a test and were reverted. They cover the exact size
  of a segment in three ways, the largest length, empty segments that count in the
  growth, the handle slot, the second panic, and a map that does not wait for a protect.
- Two last mutations failed `mem-objects`: a flush of only the first page of a small
  range, and a protect that does not look at its handle again after a wait.
- The interactive smoke test passed on the release image after the corrections. It used
  the network, `fetch` over HTTPS, and the files, and all kernel objects came back.
- Not run here: the other QEMU cases, ARM64 in QEMU, and the Ubuntu container. CI on
  Ubuntu 24.04 runs every case in debug and release.

Known limits: one process can still use all 128 objects or all memory for objects
until quotas exist. A segment goes back only when nothing in it is in use, so one
small allocation can keep a large one. QEMU's emulation does not show a missing
flush for access that a page gains, so no test covers that flush. On one CPU a program
cannot see either whether the lost access goes before the new access comes. No device memory
exists, so every object has the normal cache mode. A memory object still cannot leave
its process. The next milestone, shared memory, has not started.

## M33 memory objects, step 2

Complete. A ring-3 program can now create memory objects and map, reserve, unmap,
and query ranges in its own address space, as
[ADR 0045](adr/0045-memory-objects-and-user-copy.md) defines.
The kernel interface version is 1.2. The new calls have the provisional numbers
64 to 71. A program of version 1.0 gets `InvalidArgument` for all of them, and
for the new `EXECUTE` and `TRANSFER` rights.

A memory object owns a fixed number of cleared frames. Handles and mappings keep
it alive, and the last of them frees it. Program segments and stacks are now
objects too. An address space keeps up to 256 ranges, each free, reserved, or
mapped. A change checks everything and takes what it needs in one step, so a
refused call has no effect. Large changes work in groups and give up the CPU
between them. If the program is ended meanwhile, its teardown frees everything.
`send` and `spawn` refuse a memory object with `Unsupported`.

This step also corrects the waits of the step before it:

- A file call gives back its reference before it can wait for its output page. A
  program killed during that wait used to leak the open file.
- Copying the grant records of `send` and `spawn` checks the endpoint or the file
  again after each wait. A `spawn` that would wait checks its grants first.
- The first outcome of a page wait stays, and no wake moves a deadline.
- A system call goes on with interrupts enabled after a wait. They stayed masked
  before.
- `wait` reaps the child only in the round that delivers its status. `seek` works in
  one hold of the lock. An empty buffer never waits.

Corrections made before the merge:

- `wait_any` returns `TimedOut` if its deadline has passed when it would check
  again, also if another event woke it and its page is there by then.
- A fixed address that touches a mapping is `AlreadyExists`, also with
  `MAP_IN_RESERVED` and also if part of the range is free. It was `NotFound`.
- A map or an unmap needs heap memory only for the ranges it adds, so the unmap of
  whole ranges cannot fail for lack of it. The table itself refuses a range outside
  its limits.
- A new object that finds no free slot frees its pages after the object lock is
  released.
- The count of usable frames, the walk that hands them out, and the check of a
  freed frame follow one rule, also where the ranges of the firmware overlap. With a
  wrong count, a page table could have taken a promised frame.
- Two changes in one address space no longer make calls wait for the pages between
  them.
- `AddressSpace::map` of the runtime maps only into free ranges. The unsafe
  `map_in_reserved` maps into a reservation that the caller owns.

Changed files:

- `protocols/kernel-abi/` holds the records, permissions, rights, and call numbers.
  `runtime/native/` wraps the calls and offers `Buffer`, a safe piece of memory
  that is unmapped on drop.
- `kernel/mapping-table/` is a new host-tested crate for the ranges of one address
  space. `kernel/src/objects/address_space.rs` makes every change of a mapping.
- `kernel/object-arena/` can say whether several slots are free.
- `kernel/src/memory/` promises, clears, and frees the frames of objects.
  `kernel/src/arch/x86_64/paging.rs` changes page-table entries and has one place
  that makes CPUs forget translations.
- `kernel/src/process/` maps segments and stacks as objects and keeps the version of
  each program. `kernel/src/syscall/` and `kernel/src/scheduler/` hold the new calls
  and the corrected waits.
- `system/filesystem/fat32/` allows 128 open nodes, as many as there are objects.
- `kernel/src/tests/` and `tools/test-serial.sh` gain the `mem-objects` and
  `mem-negative` cases. `tools/check-layout.sh` allows the new crate. The ADRs,
  invariants, architecture, design, development, and README documents describe the
  new rules.

Decisions:

- The kernel refuses a mapping that is both writable and executable now, because
  `map` already takes both permissions. Any program may ask for `EXECUTE` until jobs
  bring a policy.
- `spawn` keeps the order of its errors from version 1.0, which reports a bad image
  before a bad grant. ADR 0045 records this exception.
- The object arena holds 128 objects instead of 64. All memory objects together can
  hold 512 MiB and leave 1,024 frames to the kernel. The allocator uses physical
  memory below 8 GiB and remembers every freed frame there. The old list forgot
  frames beyond 1,024.
- An unmap leaves empty page tables in place until the address space goes.
- No registry dependency was added.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `tools/ci.sh checks` passed, including 495 host tests and third-party notices.
  `tools/ci.sh miri` passed all 29 driver tests.
- `tools/test-serial.sh` and `tools/test-serial.sh --release` each passed all 45
  x86-64 cases. In an earlier debug run `fat-write` and `persist` timed out, on a
  host with little free disk space. The cause is not proven. Both then passed
  three runs in a row and the complete run.
- `tools/test-serial.sh --arch aarch64 boot breakpoint panic` passed all three
  ARM64 cases. The runs used `CARGO_INCREMENTAL=0` and `CARGO_PROFILE_DEV_DEBUG=0`
  to limit disk use.
- `tools/build-image.sh --release` produced the same 901,648-byte boot archive here
  and from a fresh copy of the source at another path, with SHA-256
  `b95da57cdb137544bdbc5091f495e11422afb26263ce55d8a5ad224977a8b3d9`.
- 17 mutations each failed a test and were reverted. They cover the rounds and
  waits of a call, the version check, the TLB flush, frames freed before their
  last mapping goes, uncleared objects, overlapping mappings, and provisional
  calls from an old program.
- Hosted CI on `56ecb41` passed in all four jobs, on Ubuntu 24.04. That was before
  the corrections above.
- The interactive smoke test passed on the release image of the corrected code
  merged with `main`.
- The corrections passed the host tests of the changed crates, Clippy for the
  workspace, for the features of the changed tests, and for ARM64,
  `cargo fmt --all --check`, `tools/check-layout.sh`, and `shellcheck tools/*.sh`.
  `tools/test-serial.sh` passed `user-copy`, `mem-objects`, `mem-negative`,
  `memory`, `abi-version`, `boot`, `heap-oom`, `persist`, and `fat-write` in debug.
  The pull request's CI runs every case on the corrected code in debug and release.
- 21 more mutations each failed a test and were reverted. They cover each of the
  corrections in the kernel, a promise that is not given back, and the published
  values of the interface.
- The expected live object counts of `shell`, `userland`, `service`, and `ping`
  went up, because segments and stacks are now objects.

Known limits: one process can use all 128 objects or all memory for objects until
quotas exist. The last release of an object frees all its frames in one hold of the
memory lock, and no other thread runs meanwhile. The largest object that the 256 MiB
test guest can hold has about 60,000 frames (234 MiB). Its last release took 5.4 ms
in a release build and 70 to 150 ms in a debug build, under QEMU's TCG emulation on a
busy Apple M2 Pro. No object holds more than 131,072 frames (512 MiB), about twice as
many. The kernel has one CPU and one thread per process, so the tests change
mappings between rounds from the kernel. Memory from the physical address 8 GiB on is
not used. No program uses the new calls yet. `protect`, cache modes, a user heap,
and the move of programs to the new calls have not started.

## M33 memory objects, step 1

Complete. Every user program now records the kernel interface version it was
built for, and every system call with a user buffer checks, copies, and takes
effect in one hold of the kernel lock.
This is the part of [ADR 0044](adr/0044-kernel-abi-version-and-entry-library.md)
and [ADR 0045](adr/0045-memory-objects-and-user-copy.md) that must exist
before a mapping can change. There is no memory object, no map call, and no heap
yet.

The kernel interface version is 1.1. A program's version note is read by one
parser in `elf-check`. The image packer refuses a program without a note, and
`spawn` returns `AbiMismatch` (21) for a version the kernel does not serve. The
kernel prints both versions. A program without a note is version 1.0 and still
runs. Provisional calls will start at 64. None exists yet.

A call now works in rounds. Each round checks the handles, buffers, objects, and
resources, and either takes effect or has none. If a page is absent, the call
releases the lock, waits, and starts again. A page that cannot be supplied is
`PageUnavailable` (22). The kernel copies through its own mapping of physical
memory. File calls, `spawn`, and `net_send` do their device work outside
the lock. No production path makes a page absent yet, so only the tests
exercise the wait.

- `protocols/kernel-abi/` holds the version rules, the two error codes, and the
  first provisional number. `runtime/native/` emits the note, and the linker
  scripts of all 21 programs keep it.
- `system/process/elf-check/` parses the note, `tools/mkinitramfs/` refuses
  programs without one, and `kernel/src/process/` checks the version before it
  maps anything. `system/shell/sh/`, `edit-core`, and `fat32` name the new
  errors.
- `kernel/src/syscall/` holds the copy rule in `user_memory.rs`, and every
  call with a buffer uses it. `kernel/src/arch/x86_64/`,
  `kernel/src/memory/`, and `kernel/src/scheduler/` provide absent pages, the
  copy through the physical mapping, and the page wait. The old copy through user
  addresses is gone.
- `kernel/src/tests/` and `tools/test-serial.sh` gain the `abi-version` and
  `user-copy` cases. The invariants, architecture, design, development, and
  README documents describe the new rules.

Decisions:

- The runtime crate emits the version note, and the ABI crate defines it. A
  static in that section of the ABI crate breaks host builds on macOS, and the
  kernel would carry it.
- `.data.rel.ro` moved from `.rodata` to `.data` in the linker scripts. It
  made the read-only segment writable, and the note could not share a page with
  it. The read-only data of those programs is now mapped read-only.
- `mkinitramfs --archived NAME` accepts one named program without a note.
- `rename` checks both path lengths before either buffer. A call with a
  bad first pointer and a too-long second path now returns `InvalidPath`.
- The `EXECUTE` and `TRANSFER` rights wait for the calls that use them.
- `elf-check` now depends on the workspace crate `abi`. No registry dependency
  was added.

Checks on arm64 macOS with QEMU 11.1.2 and bash 3.2.57:

- `tools/ci.sh checks` passed, including 477 host tests and third-party notices.
  `tools/ci.sh miri` passed all 29 driver tests.
- `tools/test-serial.sh` and `tools/test-serial.sh --release` each passed all 43
  x86-64 cases. The 41 older cases passed with unchanged expectations.
  `tools/test-serial.sh --arch aarch64 boot breakpoint panic` passed all three
  ARM64 cases. The runs used `CARGO_INCREMENTAL=0` and
  `CARGO_PROFILE_DEV_DEBUG=0` to limit disk use.
- `tools/build-image.sh --release` produced the same 901,648-byte boot archive
  here and from a fresh copy of the source at another path, with SHA-256
  `19c6ea64bbb4c09882b6a30db2abea9003d466f81446c0e4a39b69d076cd5c03`. The archive
  differs from the last entry because the programs now carry the note, and the
  linker scripts and the runtime changed.
- Before the change, `user-copy` failed at its first check with a kernel page
  fault on a user address. Six mutations each failed a test and were reverted:
  no check after the wait, a copy from the user address, any minor version
  accepted, a missing note accepted, the wait registered after the lock was
  released, and written pages not marked as modified.

Known limits: the kernel has one CPU and one thread per process, so the tests
change mappings between rounds from the kernel instead of from a second
thread. A program that touches an absent page itself still faults. Two calls on
one open file take turns only because device work never gives up the CPU. The
Ubuntu 24.04 check and the interactive smoke test ran together with step 2.

## M38 x86-64 platform, part 3

Complete. The x86-64 kernel binds one message vector for an MSI or MSI-X
source. The binding stays reserved until reboot, including after a failed
setup or device disable. Bound interrupts increment a counter, wake the
executor, and acknowledge the local APIC. VirtIO block and network still
poll for completions.

- `kernel/src/arch/` owns vector binding, message encoding, delivery and
  counting. The PCI configuration adapter can write a single 16-bit field.
- `system/device-manager/pci/` validates the MSI and MSI-X capability list and
  MSI-X BAR ranges. It programs, masks and disables a source.
- `kernel/src/devices/` holds the PCI lock for message setup and maps the MSI-X
  table and pending bits through the existing MMIO window.
- `kernel/src/tests/apic.rs` and `tools/test-serial.sh` check MSI delivery on EDU
  and MSI-X delivery and masking on e1000e. The change adds no dependencies.

Setup disables INTx and bus mastering before reading an endpoint's
capabilities. With a valid list it turns off both message modes before
selecting one. Requesting a missing mode leaves the vector pool intact.
MSI-X masking and disable read Vector Control back to flush the mask write.

Local checks used the pinned Rust toolchain on Apple silicon macOS with
`CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 AXIOM_NET_PORT=47801`.

- `cargo test -p pci` passed all 24 tests. Sixteen separate changes to PCI
  rules or register ordering each caused a host test to fail.
- `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo clippy --workspace --all-targets --features kernel/test-apic -- -D warnings`
  passed.
- `AXIOM_NET_PORT=47801 tools/test-serial.sh apic apic-pit boot block`
  passed in QEMU 11.1.2 debug images. The APIC case also failed with guest
  status 35 when setup skipped the PCI command write and when a refused
  setup took a vector. Both changes were reverted. Earlier debug runs
  caught a wrong MSI vector and an MSI-X entry left masked.
- `cargo fmt --all --check`, `tools/check-layout.sh`, and `git diff --check`
  passed.

The full checks, ext4 fixtures, Miri, and QEMU debug and release suites run
in the pull request's CI. The local runs covered emulation and one vector
per PCI endpoint. The periodic timer also wakes the executor, so the message
wake has no isolated guest test. MSI-X mappings are permanent. Setting up
the same device again consumes more of the MMIO window. Physical hardware,
interrupt remapping, and delivery to multiple CPUs have no evidence from
this step. User-space device access and vector reuse have not started here.

## M60 ext4 reader, part 3

Complete. The full check set runs in the pull request's own CI, because the
build machine had too little free disk for it.

The ext4 reader now has a committed set of volumes from e2fsprogs and a
seeded test that damages volumes in memory. Each rule in the tables of ADR
0056 has a test that breaks only that rule. This was the last step of the
record's plan. No service uses the library yet.

- `system/filesystem/ext4/tests/images/` holds ten volumes and ten
  superblocks from e2fsprogs 1.47.0, with lists that `debugfs` wrote.
  They take 1.1 MB of the allowed 1.5 MiB. `tests/fixtures.rs` compares
  the reader with the lists on every host, without Docker. The README there
  has the command and the hash of each volume.
- `tools/ext4-images.sh make` builds these files. Two builds gave the same
  bytes. The recipe is in `tools/mkext4/fixtures/`, and `tools/ci.sh checks`
  now runs ShellCheck on it.
- `tests/fuzz.rs` with `tests/support/` runs 20,000 volumes with a fixed
  seed, all but the first damaged. Of the damaged ones, 13,692 mounted, 11,948
  got past a directory block, and 10,596 read file data. There was no panic, no read outside the device, and
  no call above its budget.
- `tests/mounted.rs` breaks single rules, repeats every device read with a
  failure, and covers extents of several blocks.
- The reader computes the checksum of a cached block only once for the same
  kind and owner. An attribute position of another mount gives
  `WrongVolume`. `Error` gives its cause as the source. A unit of work that
  costs more than was reserved is a debug assertion.
- `mkext4` uses a rule for the hash of attribute entries that was found from
  the hashes that e2fsprogs stores. `tools/mkext4/fixtures/attribute-hash.md`
  has the observations and the check with other values.
- `tools/ext4-images.sh check` fails if a list names an inode without its
  metadata row, or if a committed volume differs from its hash.
- ADR 0056 has the final fixture numbers, the measured fuzz test, and the
  error for a foreign attribute position. `docs/invariants.md` has the rules
  V16 to V20. The README and the development guide cover the new commands.
  No dependency was added.

Verification on an Apple M2 Pro:

- `tools/ci.sh ext4` exited 0. It checked 18 generated images with e2fsprogs
  1.47.0 and the hashes of the committed volumes.
- All tests of `ext4` and `mkext4` passed, with 20,000 fuzz cases for the
  fixed seed and for each of the seeds 1, 2 and 3.
- `tools/ext4-images.sh make` built all 42 committed files again byte for byte.
- Of 249 deliberate changes to the reader's rules, 239 made a test fail. The
  other ten do not change behavior, judged by reading the code.
- `cargo clippy --locked -p ext4 -p mkext4 --all-targets -- -D warnings`,
  `cargo fmt --all --check`, `tools/check-layout.sh`,
  `shellcheck tools/*.sh tools/mkext4/fixtures/*.sh`, `cargo deny check`, and
  `git diff --check` exited 0.

The QEMU cases and Miri were skipped locally because no kernel or driver code
changed.

Known limits: the reader is not connected to a service, and no test uses a
volume that a Linux kernel wrote. The next step, a file service that uses the
reader, is not started.

## M60 ext4 reader, part 2

Complete. The ext4 library mounts clean volumes and reads files,
directories, symbolic links, and extended attributes. It verifies the root
inode at mount and checks allocation and metadata checksums before reading
content. Attribute iteration preserves namespaces and reports the presence
of access and default access lists.

- `system/filesystem/ext4/` owns the checked geometry, group descriptors,
  inode lookup, extent walks, directory scans, and attribute readers.
  Mounts use 16 metadata cache slots and a spare block. Each call has a
  metadata visit limit. File reads also have a logical block limit.
- `tools/mkext4/` adds the `tree`, `names`, `attributes`, `sparse`,
  and `groups` sets. `tools/ext4-images.sh` checks all six sets at
  1, 2, and 4 KiB block sizes. The command removes a partial image if its
  write or manifest output fails.
- The host checks now cover geometry bounds independently at each size,
  short and wide checksum fields, and debugfs subcommand failures.
  The README, contribution guide, Atlas rules, and design and development
  guides document the new checks and current reader scope. No dependency
  was added.

Local checks on macOS with bash 3.2.57:

- `tools/ci.sh checks` passed, including 501 host tests, the release image
  build, and the notices check. The existing kernel and TLS manifest
  warnings also appear in the previous run.
- `tools/ci.sh ext4` passed with e2fsprogs 1.47.0 in the pinned Ubuntu
  24.04 container. All 18 images matched the expected features and
  contents. The damaged superblock checksum failed the external check.
- `cargo check --locked -p ext4 --target x86_64-unknown-none` and
  `cargo check --locked -p ext4 --target aarch64-unknown-none-softfloat`
  passed.
- The reader matched four volumes made by e2fsprogs, including a directory
  with an interior index level and a volume with a stored checksum seed.
  A sparse in-memory device exercised inode tables, bitmaps, extent
  blocks, attributes, and file data above block 2^32.
- Six reader mutations and 17 additional mutations from the inspection
  and image checks failed as expected. All mutations were restored.

QEMU and Miri were skipped for this host-only change. Hosted CI and
native Linux builds have not run. The full fixture set and fuzzing have
not started.

## M60 ext4 reader, part 1

Complete. The `ext4` library inspects the primary superblock with one 4 KiB
device read. It validates feature flags, the superblock checksum, and geometry,
then reports volume health. The `mkext4` host tool creates sparse `empty`
images with root, `lost+found`, and a 1,024-block internal journal.

- `system/filesystem/ext4/` owns the device trait, inspection errors, checked
  superblock, and checksum routines. Tests cover all 96 feature bits in
  both states, the order of checks, geometry limits, device failure and
  retry, and checksum vectors from e2fsprogs with both seed modes.
- `tools/mkext4/` owns independent image encoders and the expected
  manifest. `tools/ext4-images.sh`, `tools/ci.sh`, and CI compare the
  images with e2fsprogs. The workspace manifest, lockfile, and layout
  check include both crates. The architecture, design, and development
  guides describe the new library and host check.
- Both crates pin `crc` 3.4.0 for CRC32C. It uses the existing lockfile
  version and is licensed under MIT or Apache-2.0. The reader implements
  the legacy group descriptor CRC16 itself.

Local checks on macOS with bash 3.2.57:

- `tools/ci.sh checks` passed, including 470 host tests, the release image
  build, and the notices check.
- `tools/ci.sh ext4` passed with e2fsprogs 1.47.0 in the pinned Ubuntu
  24.04 container. All three block sizes matched the expected features,
  inode metadata, directory entries, and journal contents. `e2fsck -fn`
  rejected the image with a damaged superblock checksum.
- `cargo check --locked -p ext4 --target x86_64-unknown-none` and
  `cargo check --locked -p ext4 --target aarch64-unknown-none-softfloat`
  passed.
- The focused tests failed when the superblock checksum was skipped, an
  unknown incompatible bit was accepted, two checks were swapped, or the
  journal length was changed to 1,023. The e2fsprogs check also rejected
  that journal length. Each mutation was restored.

Hosted CI has not run. QEMU suites were skipped because the kernel did
not change. Mounting, file access, full-image fixtures, and fuzzing have
not started.

## QEMU timeout in the test script

Complete. When a case exceeds its time limit, `tools/test-serial.sh` sends QEMU
SIGTERM and, five seconds later, SIGKILL. On macOS, QEMU 11.1.2 blocked in a
write to its firmware variable file and never handled SIGTERM, so one case held
the run for more than 30 minutes. The guest had printed nothing. The cause of
the blocked write is not known.

A stand-in QEMU that ignores SIGTERM ended after the limit with a failed case,
and the `boot` case still passed with the real one.

## M38 x86-64 platform, part 2

Complete. The x86-64 kernel copies ACPI tables from firmware RAM, permanently masks
the legacy PIC, and routes COM1 through the I/O APIC. It calibrates the local
APIC timer against the ACPI power-management timer or PIT channel 2 and
keeps the nominal 100 Hz tick. [x86-64 interrupt design](adr/0055-x86-64-interrupts-and-acpi.md)

- `kernel/src/boot/`, `kernel/src/arch/x86_64/boot.rs`, and
  `kernel/src/memory/` own the ACPI root handoff, firmware memory
  classification, checked table copies, and protection of firmware RAM
  and the framebuffer from new MMIO mappings.
- `kernel/src/arch/x86_64/` owns both IDTs, controller setup, the bounded
  drain of inherited vectors, serial routing, and timer calibration.
  `kernel/Cargo.toml` and `Cargo.lock` link the existing local ACPI parser.
  The change adds no registry dependencies.
- `kernel/src/tests/` and `tools/test-serial.sh` exercise the memory and
  interrupt paths. `tools/check-layout.sh` admits the exact APIC test
  module declaration and call. `tools/ci.sh` runs the host tests for
  calibration and local APIC register validation.

The COM1 FIFO holds 16 bytes, and the boot drain and receive handler each
read at most 32 bytes.

Targeted QEMU 11.1.2 checks on Apple silicon macOS passed the memory,
boot, memory-fault, and framebuffer cases before the cutover. After the
cutover, `apic`, `apic-pit`, `apic-no-reference`, `apic-no-acpi`,
`sched`, and `input` passed. The takeover drained one in-service and
four pending vectors with one `nop` after `sti`. Ten temporary
regressions each caused the guest to fail and were reverted.

Hosted CI passed checks, Miri, and all 47 x86-64 and three ARM64 debug cases
on Ubuntu 24.04 with QEMU 8.2.2.
[GitHub Actions run](https://github.com/DashBrains/axiom/actions/runs/52661864467)
The release cases run in the pull request's own CI. The interactive smoke test
passed locally on the release image: files, name lookup, ping, HTTP and HTTPS
downloads, refused connections, and exit.

The calibration code has 17 host tests, local APIC register validation has
four, and the UART transmit policy has two. Eighteen deliberate faults in the
calibration code each make a host test fail.

Known limitations: no physical hardware has verified that firmware memory
types make the controller pages uncacheable through the loader's physical
alias. Message interrupts (MSI and MSI-X) are the next step and have not
started.

## Release cases in CI

Complete. `tools/ci.sh qemu-release` runs the x86-64 cases and the three ARM64
cases against release builds. CI runs it as a fourth job next to `checks`,
`miri`, and `qemu`, and the release workflow calls the same target. Before, only
the release workflow and local runs covered the release builds.

`.github/workflows/`, `tools/ci.sh`, and the documents that list the targets
changed. ShellCheck and an unknown-target call of the script passed locally. The
pull request's own CI run is the first run of the new job.

## 0.7.0 release

Published on 30 December 2026 from tag `v0.7.0` with the image, its checksums,
and the third-party notices. The workspace version is 0.7.0. The release contains
the ARM64 boot canary, the boot log and panic on the framebuffer, and the
records for the system manifest, service lifecycle, audit, the boot path,
x86-64 interrupts, and framebuffer output. The ACPI table parser is
in the tree, and no boot code calls it. The [release notes](releases/v0.7.0.md)
describe the release. The entries below name the dependencies that the ARM64
loader adds. The x86-64 system adds none.

Checks on arm64 macOS with QEMU 11.1.2:

- `tools/test-serial.sh --release` passed all 43 x86-64 cases.
- The interactive smoke test in the release image passed: files, name lookup,
  ping, HTTP and HTTPS downloads, refused and timed-out connections, exit, and
  reboot. `tools/run-qemu.sh --arch aarch64 --release` printed the ARM64 banner
  once and ended with Ctrl-A then X.
- The release boot archive has 903,792 bytes and the SHA-256
  `ef7b7a8cc58e8e46a07d40b9c13816db1cc59c577fcd6198fb310ebbbf34064e`.
- Every change in the release passed CI, which runs the full check set, Miri,
  and the debug QEMU cases on Ubuntu 24.04.

The release workflow passed the full check set and the release cases for the
tag. Opening the image with `-serial stdio` and a QEMU window, as the
notes describe, was not tried. The next work is the memory object interface and
the x86-64 interrupt cutover.

## M32 Boot log and panic on the framebuffer

Complete. On x86-64, the kernel shows boot diagnostics on the UEFI
framebuffer through shell startup. It keeps the last four complete text
rows for a panic. Boot text stops when its rows fill. Panic output uses
its own cursor and can interrupt a boot writer without taking its lock.
The recovery shell uses the serial console. [ADR 0057](adr/0057-framebuffer-emergency-output.md)
records the display ownership rule, the mapping's inherited cache
attributes, and the supported formats.

- `kernel/src/arch/` validates the bootloader's optional framebuffer and
  owns volatile access. `kernel/src/boot/` hands it to the console, which
  owns the boot cursor and panic output. Boot, device, loader, and
  shell-service diagnostics share the boot writer. Emergency serial output
  has a fixed byte and poll budget and remembers a stalled transmitter.
  Ordinary serial output waits for a present transmitter. The panic
  handler attempts serial output before drawing its message.
- `drivers/display/boot-text/` owns the bounded renderer and Axiom's ASCII
  font. The display clears the visible area before publishing the writer.
  `tools/debugger/` checks all three color channels when it decodes QEMU
  screen dumps. `tools/test-serial.sh` checks the text in two additional cases.
  There are no new third-party dependencies.

Local checks with the pinned toolchain, QEMU 11.1.2, and macOS bash 3.2.57:

- `tools/ci.sh checks` passed, including 463 workspace host tests, two UART
  polling tests, the release image, and third-party notices. The host tests
  inject a slow transmitter, a stalled transmitter, and recovery. The
  capture failure probe reports one failure when the monitor produces no dump.
- `tools/test-serial.sh` and `tools/test-serial.sh --release` passed all 43
  cases each. `tools/test-serial.sh --arch aarch64 boot breakpoint panic`
  passed all three ARM64 debug cases. The monitor decoded the boot log and
  panic together and confirmed shell-service startup with `-serial none`.
- Each of five temporary regressions failed its check. The regressions
  skipped panic drawing, moved glyphs down one row, ignored the stride,
  forgot an emergency transmit stall, and limited ordinary UART polling.
  All five were reverted before the final checks.
- Earlier runs passed 29 driver tests with `tools/ci.sh miri` and all three
  ARM64 cases with `tools/test-serial.sh --arch aarch64 --release boot breakpoint panic`.
  A separate `tools/test-serial.sh boot` run with `-vga none` passed over
  serial. Two fresh earlier `tools/build-image.sh --release` builds produced
  identical 903,792-byte archives with SHA-256
  `ec4a96d34c822993ab25fc342d1bb19e9c0f3c6a7c9e9b49155861338a83b9ab`.
- After merging the ACPI table parser, layout, formatting, workspace Clippy,
  and the host tests of the display, decoder, and ACPI crates passed. So did
  `tools/test-serial.sh boot panic framebuffer-panic framebuffer-boot`.
- The interactive smoke test passed on the release image with
  `tools/run-qemu.sh --release --internet`. It covered the shell, the disk,
  DNS, HTTP, HTTPS, a refused and a timed-out connection, and `reboot`.

Display ownership transfer is future work. The renderer accepts direct
RGB, BGR, and 8-bit grayscale layouts from 240 × 80 through 4096 × 2160
pixels. The pinned UEFI loader rejects bitmask and blit-only GOP modes
before handing control to the kernel. Real hardware and the release QEMU
cases on Ubuntu 24.04 remain unverified. CI runs the checks, Miri, and the
debug QEMU cases on Ubuntu 24.04. The next milestone, ABI version notes and
user-copy rules, has not started on this branch.

## M38 x86-64 platform, part 1

Complete. The host-tested `acpi-tables` library validates byte slices for
RSDP, XSDT, MADT, FADT, and MCFG. It selects the first readable header for
each signature, routes ISA sources to a controller and pin, and reports a
usable power-management timer port when the FADT describes one. The
[x86-64 interrupt design](adr/0055-x86-64-interrupts-and-acpi.md) defines these rules. The library uses no allocation, unsafe code, or
dependencies.

- `kernel/acpi-tables/` owns the parser and its tests. `Cargo.toml` and
  `Cargo.lock` register the library. `tools/check-layout.sh` admits the
  crate and checks that APIC symbols stay out of common kernel code.
- `README.md` and `docs/ARCHITECTURE.md` describe the crate's location.
  `docs/DESIGN.md` describes the planned boot integration. The accepted
  interrupt design and its entry in `docs/adr/README.md` record the choice.
- The parser validates the 20-byte legacy RSDP before the caller copies
  the extended length. Each later copy must preserve the validated prefix,
  and the full copy must match its declared length.
- Routing checks the inclusive pin limit, 32-bit range ends, and overlapping
  controller ranges. Bus-conforming override flags resolve to active high
  and edge while retaining the override's global interrupt number.
- A timer port outside the allowed range is unusable. An unusable extended
  port permits fallback to a usable legacy port.

Local checks on Apple silicon macOS with bash 3.2.57 and the pinned toolchain:

- `tools/check-layout.sh`, `cargo fmt --all --check`, and
  `cargo clippy -p acpi-tables --all-targets -- -D warnings` passed.
- `cargo metadata` and `cargo deny check` passed.
- `cargo test -p acpi-tables` passed 29 host tests. The tests use the
  byte-identical captures from QEMU 8.2.2 and 11.1.2 and reject each
  proper prefix of each capture. Tests also cover cuts with repaired lengths
  and checksums, and the exact 220-byte FADT extended timer boundary.
- Seventeen mutations each failed a focused `cargo test -p acpi-tables` run.
  The tests caught omissions of both RSDP checksums and each of the four
  table checksums, a zero-length MADT entry, a discarded override or one of
  its fields, and selection of a legacy port over a usable extended port.
  They also caught 2-byte controller alignment, a 220-byte FADT rejected by
  the extended timer check, selection of the first controller regardless of
  the interrupt, overlapping routes, and exclusion of the last pin. The
  parser was restored and the host tests passed again.

CI runs the full gate, including QEMU. No boot code calls the library yet.
Firmware copying and boot integration have not started. The host tests exercise COM1 controller and pin
selection. The interrupt cutover adds and tests the register entry builder.

## M31 ARM64 boot canary

Complete. Axiom's UEFI loader boots the
soft-float ARM64 kernel from a GPT disk on QEMU `virt-8.2`. The loader
validates and relocates the position-independent ELF, exits boot services,
and passes a 16-byte handoff. The kernel initializes its stack and vectors,
prints through PL011, and can report and return from a breakpoint. Its test
images use semihosting under TCG. The ordinary image prints and halts.
ADR 0054 defines the handoff and the temporary exception to the common boot
sequence in ADR 0047.

The loader reports a pre-exit failure before cleanup and restores the
firmware's page attributes before freeing kernel pages. The ARM64 runner
has its own emulator and firmware overrides. The release workflow boots
the canary in its optimized profile.

- `kernel/loader/`, `kernel/loader/core/`, and `kernel/boot-handoff/` own
  the UEFI application, host-tested ELF and firmware-exit policy, and
  shared record. `kernel/src/arch/aarch64/` owns the entry, serial, exception,
  and exit code. The kernel crate root selects the common modules for
  x86-64 and uses the architecture emergency writer for ARM64 panics.
- The host image tool writes the ARM64 EFI system partition. The build and
  QEMU scripts select the architecture, and CI checks both ARM64 targets
  and runs `boot`, `breakpoint`, and `panic` on ARM64.
- The loader pins `uefi` 0.42.0 (MIT or Apache-2.0) for UEFI file, memory,
  and protocol calls. Its new lockfile entries are `uefi-raw` 0.18.0 and
  `uefi-macros` 0.20.0 (MIT or Apache-2.0), for raw firmware calls and the
  entry macro, `uguid` 2.2.1 (MIT or Apache-2.0) for firmware identifiers,
  `ptr_meta` and `ptr_meta_derive` 0.3.2 (MIT) for protocol pointers, and
  `ucs2` 0.3.3 (MPL-2.0) for firmware strings. `deny.toml` names the
  `ucs2` exception. The ESP builder reuses `gpt` 3.1.0 and `fatfs` 0.3.6
  (both MIT).

The ARM64 memory work starts with these x86-64 dependencies outside
`kernel/src/arch/`.

| Area | Cost to support ARM64 |
| --- | --- |
| `kernel/src/main.rs`, `kernel/Cargo.toml`, and `tools/check-layout.sh` | The crate-root gates are local. Dependency selection spans Cargo's mixed workspace resolver. Grouping the x86-64 dependencies under a target condition reproduced its panic, so the ARM64 build still reports unused Cargo manifest dependencies. |
| `kernel/src/boot`, `console`, `memory`, `process`, `scheduler`, `syscall`, `filesystem`, `ipc`, and `objects` | These modules are gated while the common boot sequence requires memory and paging. The large work is the platform implementation for paging, switching contexts, and entering user mode. |
| `kernel/src/devices/` and `kernel/cmos-rtc/` | PCI and VirtIO bind a PC configuration transport. Wall-clock sampling uses CMOS, and the block fixture assumes a separate q35 boot disk. New transports, clock input, and guest fixtures cross those interfaces. |
| `kernel/src/tests/` and `system/shell/sh/` | Wait assertions and shell fault output consume x86-64 vectors. Other tests use x86-64 register names, FP traps, CMOS and RDRAND inputs, or fixtures behind `arch::testing`. The new ABI and ARM64 fixtures own the transition. |
| `protocols/kernel-abi/`, `runtime/native/`, and user manifests | The legacy ABI encodes x86-64 trap and register conventions, address ranges, and faults. The runtime uses SysV entry, `int 0x80`, and `ud2`. ARM64 needs a paired entry ABI and runtime. Cargo already selects all 21 user programs for an explicit ARM64 target. |
| `system/process/elf-check/`, `tools/mkinitramfs/`, and user linker scripts | Kernel program loading and the host packer share x86-64 ELF validation. A second user ABI needs matching validation and linker conventions. |
| Image, QEMU, and release tooling | The ARM64 canary already selects its own ESP, firmware, and emulator. The shared loader and release work must still replace the x86-64 bootloader stage and define how to ship an ARM64 image. |

Local checks on QEMU 11.1.2 and bash 3.2.57:

- `tools/ci.sh checks` passed, including 453 host tests and third-party
  notices. `cargo test -p loader-core -p boot-handoff` passed all 24 tests.
  All 36 ELF and exit-loop mutations caused tests to fail. The earlier
  `tools/ci.sh miri` run passed all 29 driver tests.
- `tools/test-serial.sh` and `tools/test-serial.sh --release` each passed
  all 41 x86-64 cases. `tools/test-serial.sh --arch aarch64 boot breakpoint panic`
  and `tools/test-serial.sh --arch aarch64 --release boot breakpoint panic`
  each passed all three ARM64 cases. The serial runs used
  `CARGO_INCREMENTAL=0` to limit disk use.
- `shasum -a 256 target/initramfs.img` matched the 903,792-byte x86-64
  release archive with SHA-256
  `ec4a96d34c822993ab25fc342d1bb19e9c0f3c6a7c9e9b49155861338a83b9ab`.
- `tools/build-image.sh --arch aarch64 --release` and
  `tools/build-image.sh --target aarch64-unknown-none-softfloat --release`
  produced byte-identical EFI loaders, kernel ELFs, and disks in two
  separate build directories. The PE timestamp and debug directory are
  zero. `tools/build-image.sh --target riscv64gc-unknown-none-elf`
  returned 2 before writing artifacts.
- Returning 33 on panic failed the panic case. Setting the vector base one
  page too high failed the breakpoint case. Both changes were reverted.
  QEMU also exercised the handoff and missing-breakpoint diagnostics,
  failure reporting before cleanup, reset on a loader panic or cleanup
  failure, stale key exhaustion, missing and damaged kernel files, refusal
  at EL2, and the one-time halt diagnostic without semihosting.
- The interactive smoke test of the x86-64 release image passed: files,
  name lookup, ping, HTTP and HTTPS downloads, refused and timed-out
  connections, exit, and reboot. `tools/run-qemu.sh --arch aarch64` printed
  the boot banner once and ended with Ctrl-A then X.

In an Ubuntu 24.04 container with `qemu-system-x86`, `ovmf`,
`qemu-system-arm`, and `qemu-efi-aarch64`:

- `tools/ci.sh checks` and `tools/ci.sh miri` passed. The first run then
  filled the disk, so `tools/ci.sh qemu`, `tools/test-serial.sh --release`,
  and `tools/test-serial.sh --arch aarch64 --release boot breakpoint panic`
  ran again in a second container and passed.
- The x86-64 release archive had the same SHA-256. Two fresh ARM64 release
  builds gave the same loader, kernel, and disk as each other and as macOS.

This canary covers early serial and exception behavior on QEMU. It inherits
the firmware's temporary identity mapping. The firmware with a memory
attribute protocol, real boards, and common ARM64 memory, device, and user
execution paths remain unverified. The notices configuration selects
x86-64 targets. Cargo-about still includes the loader's unconditional
dependencies in its workspace output. The next work, showing the boot
log and panic on the framebuffer, has not started.

## 0.6.0 release

[Axiom 0.6.0](https://github.com/DashBrains/axiom/releases/tag/v0.6.0) is
published. The workspace version is 0.6.0. The release contains
the message format of the network and counting services, the interface for
machine-specific kernel code, the corrected save message of `edit`, and the
records for the new kernel interface. The [release notes](releases/v0.6.0.md)
describe them. The changes add no registry dependency to the system.

Checks on arm64 macOS with QEMU 11.1.2:

- `tools/ci.sh checks` passed.
- `tools/test-serial.sh --release` passed all 41 cases.
- The interactive smoke test in the release image passed: files, name lookup,
  ping, HTTP and HTTPS downloads, refused and timed-out connections, exit, and
  reboot.
- The release boot archive has 903,792 bytes and the SHA-256
  `ec4a96d34c822993ab25fc342d1bb19e9c0f3c6a7c9e9b49155861338a83b9ab`. Only the
  version number changed it. With version 0.5.3 the same tree gives the hash
  that the M30 entry records.

The release workflow repeated the full check set and the release cases when the
tag was pushed, and passed. The next milestone, the ARM64 boot, has not started.

## M29b kernel interface decisions, part 2

Complete. This documentation change accepts six records before any is built.

- [ADR 0048](adr/0048-jobs-and-quotas.md) puts every process in a job, charges
  what the kernel allocates for it, limits memory and CPU time, and defines how
  a job is killed.
- [ADR 0049](adr/0049-revocation-domains.md) defines how a grant and everything
  derived from it is revoked at once, and when no CPU and no device still uses
  it. A service confirms its own part.
- [ADR 0050](adr/0050-exceptions-and-foreign-execution.md) defines fault
  handlers, the execution of programs whose system calls a service answers, the
  final exit record, and the error for an audit log without room.
- [ADR 0051](adr/0051-system-manifest-and-settings.md) defines the build-checked
  system manifest and keeps each service's settings across a system rollback.
- [ADR 0052](adr/0052-service-lifecycle.md) defines component start, limited
  restarts, and how a service confirms it has finished with gone clients.
- [ADR 0053](adr/0053-event-log-and-audit.md) defines one event format, an event
  log that drops and counts floods, and an audit service that refuses a closed
  list of operations without room but never refuses an act that only removes
  authority.

The [design](DESIGN.md) adopts these rules. A holder passes a handle on with the
same guards or more, and what a broker sets up for others survives its restart.
The manifest format replaces the old example. An essential service that fails
for good opens the emergency console. A logout that services do not confirm ends
as "not confirmed". Audit records who got or lost which right and who changed
the system, not file reads or program starts inside a session, and only counts a
program's own withdrawals. Strict audit mode never refuses an act that only
takes authority away or ends a program. The emergency console works while audit
cannot record. Axiom keeps part of the audit store and kernel queue for repairs.
ADRs 0043 to 0050 add the new rules, results, guards, exceptions, and names.

Two parts wait for the work that builds them, with rules fixed now. One is how a
logout gathers proof that every service has finished. The other is recovery from
a full audit store, including how the kernel tells recovery from ordinary work.
ADR 0053 keeps the second open until the audit service is built, before the
kernel interface is frozen.

No code, invariant, or public ABI value changed, and no dependency was added. A
compile check on the pinned toolchain confirmed record sizes and offsets for
x86-64 and `aarch64-apple-darwin`, and nothing else in the records was built or
run. Multi-CPU, device, and ARM64 rules are unverified. `tools/check-layout.sh`
and a check of every link in the documents passed. The next work, the ARM64
boot, has not started.

## M30 kernel architecture interface

Complete. [ADR 0047](adr/0047-kernel-architecture-interface.md) defines
the target-selected kernel boundary. The x86-64 adapter owns loader entry,
the boot memory view, machine registers, and platform operations.
Common code handles boot order, paging policy, syscall validation, and the
end of a user program. Faults have a neutral class, which only the guest
tests read today. The current wait record keeps the existing vector.

The freestanding manifests use Cargo `default-target`. The image builder
uses one selected triple for freestanding builds and artifact paths.
The layout check covers architecture-only identifiers, assembly under any
name, target conditions, and included files, and rejects `forced-target`.
Resolver 3 remains in use. The two kernel dependencies stay unconditional
until ARM64 boot bring-up retests the Cargo gate. No dependency was added.

Checks on arm64 macOS with QEMU 11.1.2:

- `tools/ci.sh checks` and `tools/ci.sh miri` passed.
- `tools/test-serial.sh` and `tools/test-serial.sh --release` each passed all
  41 cases.
- The interactive smoke test in the release image passed: files, name lookup,
  ping, HTTP and HTTPS downloads, refused and timed-out connections, exit, and
  reboot.
- The layout check gave the right answer for 26 scratch changes, on macOS and
  with the `mawk` of Ubuntu 24.04. They include a renamed assembly macro, an
  import across lines, a target condition, a `forced-target` assignment, and
  correct code that uses similar names.
- `cargo check --workspace --all-targets -vv` built host tools for the host
  and freestanding crates for `x86_64-unknown-none`. With an explicit
  `aarch64-apple-darwin` target, Cargo selected that target for `user-hello`,
  and both unconditional dependencies compiled in a separate probe.
- `tools/build-image.sh --release`, with and without
  `--target x86_64-unknown-none`, produced the same 903,792-byte boot archive
  as `d8bb20d`, with SHA-256
  `7c60ee8f74e7ea275951b50e5d05945a73972dcf0f0e5edc411be947a176e220`. An
  unsupported target was refused before any output was written.

In an Ubuntu 24.04 container on arm64, `tools/ci.sh checks`, `tools/ci.sh miri`,
and all 41 debug cases passed, and the archive had the same SHA-256 before and
after the change. That run used the first version of this change. The later
edits moved the end of a user program into common code, tightened the layout
check, and corrected comments and documents.

Known limits: the kernel has one backend, and nothing here has run on ARM64.
The layout check finds mistakes and cannot stop code that hides a name on
purpose. The emergency serial output can still wait without limit if the UART
stops. The next milestone, the ARM64 boot, has not started.

## M29a kernel interface decisions, part 1

Complete. This is a documentation change. It accepts three records that
define the new kernel interface before any of it is built.

- [ADR 0044](adr/0044-kernel-abi-version-and-entry-library.md) gives the
  kernel ABI a version, defines the library through which programs enter the
  kernel, lists what the one break removes, and widens handles to 64 bits.
- [ADR 0045](adr/0045-memory-objects-and-user-copy.md) defines memory objects,
  mappings, and how a system call reads and writes user memory that can change
  or be absent.
- [ADR 0046](adr/0046-handles-and-messages.md) makes a sent handle move, allows
  one receiver for each channel end, and defines `channel_call`. It ends the
  known stall in `netd` and `wcd` once it is built.

The design, the record index, the roadmap, and the security policy refer to
them. No code, invariant, or public ABI value changed, and no dependency was
added.

A compile check on the pinned toolchain confirmed the record sizes and offsets
for x86-64 and for `aarch64-apple-darwin`. Nothing else in the records has been
built or run. The rules for several CPUs and for ARM64 are unverified. Each
record lists its open decisions with a deadline and the tests that must prove
it. The next milestones for these records have not started.

`tools/check-layout.sh` and a check of every link in the documents passed.

## M28 service wire format

Complete. [ADR 0043](adr/0043-service-message-format.md) defines
one format for the network and counting services. Their clients now
negotiate version 2.0 with HELLO and correlate replies on each channel.
Released version 1 clients and services use different message layouts.

`protocols/wire/` supplies bounded field codecs and the shared headers.
`protocols/network/` and `protocols/word-count/` each keep a number
inventory and golden vectors. `runtime/native/` handles HELLO and the
synchronous request lifecycle. The network and counting service programs,
utilities, and their guest fixtures use the typed messages. The kernel
uses the new crates only in test images. No registry dependency was added.

Each service checks handles before work where the kernel supports a
check. A transferred stream endpoint without `WRITE` may pass the
waitability check. Its first failed send ends only that connection.
A failed count after reading some of a file reports an unknown outcome
because reads advance the shared offset. Closing a TCP stream after
SHUTDOWN now aborts the connection, including if data or the FIN is still
queued. A message after SHUTDOWN ends the stream with `BadRequest`.

On macOS with the pinned nightly and QEMU 11.1.2, `tools/ci.sh checks`,
`tools/test-serial.sh`, and `tools/test-serial.sh --release` passed, with
all 41 cases in both builds. The host tests of `wire`, `word-count`,
`net-protocol`, and `net-stack` passed. The `netd`, `tcp`, `services`, and
`ipc` guests passed 39, 27, 48, and 49 checks. The TCP guest verified that
another client sees the surviving connection after the first ends. The
`netd` and `services` guests connect both ends of one channel as two
clients, and other clients are still served. Without the rule that refuses
a reply sent to a service, both cases fail.

The interactive smoke test with `tools/run-qemu.sh --release --internet`
passed: `net`, `ping`, `host` with a known and an unknown name, `fetch` over
HTTP and HTTPS, `wc`, `nc` to a silent and a refused port, `ls`, the same
object counts afterwards, and `reboot`.

Scratch mutations verified the original decoder refusal rules and the
new golden vectors. Each of five field-order changes and two enum
renumberings failed its intended assertion.

| Program | Starting revision | Final release image |
| --- | ---: | ---: |
| `fetch` | 116 | 117 |
| `netd` | 24 | 25 |
| `net` | 7 | 8 |
| `host` | 5 | 6 |
| `ping` | 5 | 7 |
| `nc` | 6 | 8 |
| `wc` | 5 | 6 |
| `wcd` | 4 | 4 |

The 903,792-byte release boot archive has SHA-256
`7c60ee8f74e7ea275951b50e5d05945a73972dcf0f0e5edc411be947a176e220`.
The Miri driver tests passed before the last changes, which do not touch the
drivers. The next milestone has not started.

In an Ubuntu 24.04 container, `tools/ci.sh all` passed its checks and Miri, and
40 of 41 QEMU cases. `edit` failed because the disk returned an I/O error on the
first save. It then passed six times on this change and six times on the revision
before it. The cause is not proven. One disk request that took longer than the
kernel's limit of one second would explain it. All 41 cases passed on the hosted
runners.

## Editor save message after 0.5.3

Complete. When the storage failed during the final rename of a save, `edit`
said that the file was unchanged. The kernel's `rename` applies the change and
then syncs, so the new contents could already be in place. `edit` now says that
the file may have been replaced. It also no longer names a temporary file that
the rename had already moved.

The change is in `system/utilities/edit/core/src/file.rs` and `editor.rs`, with
R6 and the README corrected. Two new host tests failed before the fix and pass
with it. `cargo test -p edit-core`, Clippy for `edit-core`, formatting, and
`tools/test-serial.sh edit editor` pass on macOS with QEMU 11.1. No QEMU case
makes the storage fail between a rename and its sync. There are no new
dependencies, and the kernel ABI is unchanged.

## Documentation corrections

Complete. A review of the restructured documents against the code corrected
the invariants on boot order, physical memory, open FAT32 nodes, network
replies, and what a failed save leaves behind. The archive index now links each
old ADR to the active records that restate it. The roadmap names more of the
1.0 scope and what is planned after it. ADR numbers 0043 to 0047 are reserved.
Only documents changed. The layout check, formatting, `atlas doctor`, and the
relative link check pass.

## Documentation restructure

Complete. Axiom now has separate documents for the [implemented architecture](ARCHITECTURE.md),
[design](DESIGN.md), and [development workflow](DEVELOPMENT.md). The public
[roadmap](roadmap.md) summarizes work toward 1.0. The
[former build specification](archive/BUILD_SPEC-0.5.md),
[earlier status log](archive/status-0.5.md), and [ADRs 0001 through 0031](archive/adr/)
preserve the prototype record. [New ADRs](adr/) record decisions for the
target design.

The layout checker allows `system/linux/` for the Linux service, drops
`runtime/linux-compat/`, and allows an architecture directory for each of
x86-64 and ARM64. Only x86-64 has an implementation. Atlas project rules and
repository links point to the current documents. The restructure changes
documentation and source placement rules and adds no dependencies.

`tools/check-layout.sh` passed under macOS bash 3.2. `shellcheck tools/*.sh`,
`cargo metadata --no-deps --format-version 1`, `cargo fmt --all --check`,
and the relative Markdown link and anchor check passed. `atlas sync`
regenerated `AGENTS.md` at 23,149 bytes and `atlas doctor` passed.
A citation search found no links or references to the old live build spec
or numbered Source layout section. QEMU and full CI were outside this check.

## Dependency update after 0.5.3

Complete. The host-side test peer now uses `rustls` 0.23.46. That release
fixes the four advisories `deny.toml` had excepted, so the exceptions are
gone. The guest does not use `rustls`, and the 0.5.3 image is unaffected.
`cargo deny check` and the 46 `netpeer` tests passed, and CI passed on the
change.

## 0.8.0 today

This section describes Axiom 0.8.0. The [release notes](releases/v0.8.0.md)
list what changed since [0.7.0](https://github.com/DashBrains/axiom/releases/tag/v0.7.0),
whose tag marks commit `a82e840`. The release workflow publishes the x86-64
UEFI image, `THIRD-PARTY-NOTICES.txt`, `RUST-LIBRARY-NOTICES.html`, and
`SHA256SUMS` when the tag is pushed.

On x86-64, Axiom boots in QEMU with a serial recovery shell and shows its boot
messages and panics on the screen. On ARM64, a minimal kernel boots, prints to
the serial port, and handles a breakpoint. The rest of this section describes
x86-64. The kernel runs validated static ELF programs in ring 3, preempts them,
and contains their faults. Programs can delegate rights through typed handles,
create and share memory objects, use a heap, run several threads with x87, SSE,
SSE2, and thread-local storage, exchange messages over native channels, wait on
atomic words, wait sets, and timers, and read monotonic and UTC clocks in
nanoseconds. The user shell and utilities use a writable RAM filesystem and a
FAT32 data disk that can survive reboot. The editor runs in the serial terminal.
User-space `netd` provides DHCP, DNS, ping, outbound TCP, and one default route.
`fetch` handles HTTP and HTTPS, including public sites when a data disk supplies
trust anchors.

The kernel ABI has version 1.13, which is provisional. It keeps calls 1 to 29
of version 1.0. The new calls have numbers from 64 to 106. Number 73 is not used
again, and 87, 88, and 90 to 96 are reserved for later device calls. Error codes
go from 1 to 25, and 128 means an unknown outcome. The highest object kind is 31.
The operations of the `netd` protocol go up to 8, and its statuses up to 14. The
counting protocol has version 2.1, and its operations go up to 3.

The
[ADR index](adr/README.md) lists the accepted records. Jobs, revocation,
user-space fault handling, delegated process creation, drivers outside the
kernel, scheduling on several CPUs, and system services are not built yet.

### Current limitations

- **Platform and authority.** The reference machine is single-CPU x86-64
  QEMU q35 with UEFI, local and I/O APIC, a calibrated 100 Hz local APIC timer
  (calibrated against the ACPI PM timer or PIT channel 2), and a COM1 console.
  The screen shows only boot messages and panics, and the shell stays on the
  serial port. The ARM64 kernel has no memory management, devices, or programs,
  and the release ships no ARM64 image. Physical hardware is unverified. PCI
  and polled VirtIO drivers, the VFS, filesystems, and the loader run in kernel
  space. The x86-64 kernel can bind MSI and MSI-X vectors and assign and reset
  PCI functions, but VirtIO block and network drivers still poll, no driver
  runs outside the kernel, no call starts or maps a device, and a normal boot
  grants no devices-root handle. Kernel locks are ranked ticket locks checked
  in debug builds, while scheduling remains single-CPU. Axiom has no IOMMU
  isolation, user-space interrupt delivery, hotplug, generic capability
  revocation, or service supervisor. The kernel supports one block device and
  one NIC. It does not restart boot services when they end.
- **Kernel and programs.** Round-robin preemption covers ring 3. A polled
  block request can hold a syscall for up to a second. The kernel has a 4 MiB
  heap, 32 user thread slots (up to 16 per process), 32 address spaces, 1,024
  object slots, 256 handles per process, and 64 kernel handles. Shipped
  programs still run one thread each. Each initial stack and runtime thread
  stack is 64 KiB, loaded programs take at most 120 pages, and `spawn` takes up
  to four grants. Each address space holds at most 256 ranges, memory objects
  cap at 512 MiB system-wide (leaving 1,024 frames for the kernel), physical
  memory is tracked below 8 GiB, only the normal cache mode exists, and no
  live pager exists. Any program can create executable memory. No single mapping
  is writable and executable, but two mappings of the same memory can be one of
  each. No limit for each program exists, so one program can take almost all
  memory, and two can take all threads. The program heap caps at 64 segments per program. User mode
  supports x87, SSE, and SSE2, while AVX stays disabled and no call exposes
  stored vector state yet. Thread-local variables have no destructors, and a
  detached thread keeps its stack until a later spawn, join, handle drop, or
  process exit reclaims it. The system has no dynamic loader, signals,
  user-space fault handling (`kernel/fault-port/` is unused), delegated process
  creation (`abi::start` is unused), or job quotas. All four shell grant slots
  are assigned. The console has a 255-byte input buffer. The editor handles
  ASCII on a fixed 80-by-24 screen with one 64 KiB heap buffer. It has no undo
  or search. Saving needs room for the original and temporary file.
- **Channels and services.** Legacy channels carry up to 256 bytes and four
  handles, with four messages per endpoint and eight handles in `wait_any`, and
  cycle refusals return `Busy`. Native channels carry up to 8,192 bytes and
  eight handles, with four messages per endpoint, one reader per end, a shared
  1 MiB payload allowance, and 16 active or abandoned calls per endpoint, with
  cycle refusals returning `TransferBlocked`. Wait sets hold up to 1,024
  entries per set, 2,048 per process, and 8,192 system-wide (four per object
  per process and 128 per object total), return up to 64 events per wait, and
  do not accept assigned devices or interrupts yet. `wcd` finishes one count before it takes the next
  request, so a client that counts a large file delays the others. The exhaustion
  of shared resources in [SECURITY.md](../SECURITY.md) stays until quotas exist.
- **Filesystems.** RamFs has a 2 MiB data budget. Only the whole-disk FAT32
  volume mounts at `/disk`, with at most 128 open files and directories
  together across all programs. `system/filesystem/ext4/` provides a
  host-tested `no_std` ext4 reader, writer, and journal recovery library, but
  no service mounts or exposes it yet. The library recovers only what Axiom itself
  left unfinished, and refuses such a volume from another system. It does not write
  extended attributes or access lists. No test mounts a volume that it wrote under
  Linux. Indexed directory reads rescan prior
  entries. FAT32 updates are ordered but can leave damaged metadata after a
  crash, and ordinary file access does not detect volume-wide cross-links. The
  kernel mounts an unclean FAT32 volume read-only and does not repair it. Open
  FAT32 nodes can block removal or rename. Namespace changes and the last close
  of a written file trigger sync, but close only logs a sync failure. Use
  `sync` for an explicit result. FAT32 mutation timestamps are fixed at
  1980-01-01.
- **Networking and time.** One NIC and IPv4 interface support one default
  route, no fragments, IPv6, multicast, or ICMP errors. UDP is internal to the
  stack. DNS uses UDP and resolves IPv4 addresses. `netd` serves four control
  clients and two outbound TCP connections, with 4 KiB TCP buffers. There is no
  TCP listen, reordering buffer, or congestion control beyond retransmission
  backoff. `netd` retries queued TCP deliveries each tick when message memory
  is full instead of waiting for space, and notices a closed full-buffer stream
  only when space opens or the connection ends. The kernel reads CMOS once at
  boot. It advances both clocks and the wait-set timers in steps of 10 ms and never
  adjusts them. If the reading is invalid or after April 2262, there is no date
  until the next boot, and the calls return `Unavailable`. Entropy comes from RDRAND with no fallback.
  `netd` reports a predictable seed when it must fall back to MAC and ticks.
  The production image does not reinitialize a failed NIC. Internet-mode ping
  depends on the host allowing unprivileged ICMP sockets.
- **Downloads and trust.** `fetch` makes one HTTP GET and reports redirects
  without following them. It bounds the body and individual waits but has no
  overall completion deadline. HTTPS uses TLS 1.3 with one cipher suite and key
  exchange group, and up to five certificates. The pinned TLS library refuses
  split handshake messages and advertises Ed25519, which the verifier refuses.
  The locally implemented RSA encoding checks have not been audited. The TLS
  side-channel advisory remains in [SECURITY.md](../SECURITY.md). Trust anchors
  are on a writable data disk and update with an explicit `webpki-roots`
  update. The interactive source-built disk contains the test CA as well as
  public roots. The release does not ship that disk. There is no revocation
  checking, Certificate Transparency, or distrust-after policy.
- **Verification and packaging.** The TLS authentication fix has host
  regression coverage without a corresponding QEMU case. VirtIO-net's simulator
  acts on notifications. Ext4 crash and fuzz tests run against simulated
  devices and e2fsprogs 1.47.0 rather than a mounted volume on real storage.
  Lock-order and multi-CPU rules have run only on one CPU in QEMU. Public
  Internet smoke tests depend on remote sites and are excluded from
  deterministic checks. The UEFI stage has a separate lockfile outside
  `cargo deny`'s workspace check. It links an affected `xmas-elf` 0.8.0
  (RUSTSEC-2025-0018) while parsing only Axiom's own kernel, as well as
  unmaintained or yanked crates. Nine notice entries use standard license text
  with a placeholder copyright line because their crates ship no license file.
  The manifests and README declare the source licenses.

## Public repository

Complete. The public repository keeps the project history with the author's
GitHub noreply address. Commit hashes changed and the original public
documents were updated to use them. The last private commit and its rewritten
copy have identical files. Releases 0.1.0 through 0.5.2 retain their tags and
notes without images. CI runs on GitHub-hosted Ubuntu 24.04 runners.

## 0.5.3 patch

Complete. Commit `04696a8` made `netd` validate endpoints before adding them
to its wait set. It drops invalid `CONNECT` handles and answers invalid
`OPEN` handles with `BadRequest`. `wcd` and `netd` share
`user_runtime::is_waitable`. The ABI, disk formats, and wire and service
message layouts remain unchanged.

`tools/notices.sh` generates both release notice files with cargo-about
0.9.3, a host tool. It checks `about.toml` and includes the UEFI stage, its
embedded font, and compiler-builtins notices. CI tests notice generation
before tagging. The UEFI stage links `ucs2` 0.3.3 under MPL-2.0.

Patch verification on macOS 27.2 and QEMU 11.1 reproduced the failure in
`tools/test-serial.sh netd tcp` against the old service. With the patch,
`tools/test-serial.sh netd tcp services` and the 41 release QEMU cases
passed. The relevant Clippy checks, formatting, ShellCheck, layout, and
notice generation under bash 3.2 passed. The patch record did not include
a local container run or interactive smoke test. The [tag-triggered workflow](https://github.com/DashBrains/axiom/actions/runs/52348724832)
ran the full check set and release QEMU cases before publishing the release.
See the [historical status log](archive/status-0.5.md#053-patch-not-a-milestone)
for the commands and changed files.
