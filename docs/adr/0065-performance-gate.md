# ADR 0065: Performance gate

- Status: proposed
- Date: 2026-12-31

## Decision

Measure release Axiom and Linux guests on the same Ryzen laptop booted into
Linux with KVM. Both probe binaries use the pinned Rust compiler, optimization
level 3, enabled integer overflow checks, and the `x86_64-axiom-user` target's
x86-64 baseline with SSE and SSE2. Kernel builds use each guest's own settings.
Use the results to decide whether IPC, memory and scheduling
can support the next services. This work measures the current mechanisms.
Repeat the suite after jobs and revocation at the ABI 2 candidate. At that
point, compare the empty call and message round trip via `int 0x80` and
`syscall` with matched test paths through the entry library, and decide the
native instruction. The current gate uses native `int 0x80`.
[Design](../DESIGN.md#23-what-to-prove-first),
[ADR 0044](0044-kernel-abi-version-and-entry-library.md#native-trap-instruction),
[ADR 0062](0062-several-cpus.md#open-decisions).

Use ring-3 probes and one local runner, `tools/bench-performance.sh`.
Guest timestamps resolve individual operations and tails. Measuring batches
from the host would simplify guest clock use but charge for device exits,
host scheduling and wakeups at each boundary. Batch averages would also hide
individual stalls. Keep host-side measurement for following up a doubtful
result. The runner offers `--smoke` under TCG, `--smoke --kvm` for functional
KVM boots, and `--gate` for qualification under KVM.

## Guests and clock

Use QEMU 8.2.2 with `pc-q35-8.2`, 256 MiB preallocated RAM, OVMF, serial and
the same device topology. Use one socket, one or four cores, and one thread per
core. Disable display and network. Each KVM command uses
`-accel kvm,kernel-irqchip=on` as the sole accelerator and
`-cpu host,+invtsc` on a host with invariant TSC. A KVM launch error
leaves the gate unavailable. Boot Axiom from its UEFI disk. Boot the pinned
Alpine 3.23.8 x86-64 `virt` kernel via its EFI stub with an owned initramfs
and an unused disk on the same controller. Use 4 KiB pages and disable
transparent huge pages in Linux. Keep Linux's default mitigations.
[QEMU 8.2.2 options](https://github.com/qemu/qemu/blob/v8.2.2/qemu-options.hx),
[QEMU 8.2.2 Linux boot](https://raw.githubusercontent.com/qemu/qemu/v8.2.2/docs/system/linuxboot.rst),
[Alpine kernel configuration](https://raw.githubusercontent.com/alpinelinux/aports/3.23-stable/main/linux-lts/virt.x86_64.config).

Plug in the laptop and keep its power profile fixed. Pin the vCPU threads to
distinct physical cores on the same package and keep the same CPU 0 in both
profiles. Identify them by QEMU 8.2.2's `CPU N/KVM` thread names and refuse
missing or duplicate IDs. Prefer four cores sharing an L3 cache. Start QEMU
and run its helper threads and the runner on CPUs outside the selected cores
and their SMT siblings. If no spare CPU is available, share the last selected
CPU with housekeeping and record that placement. Pin guest roles with the Axiom test placement
fixture and Linux `sched_setaffinity`. In each boot, read host vCPU
`schedstat` before and after each case. Require the host's scheduler
statistics to be enabled. If needed, enable `kernel.sched_schedstats=1` when
setting up the host and verify that the runnable-delay counter advances.
Invalidate a pair if any active vCPU waited runnable for over 0.5% of a
case's elapsed time. This is a common proxy for host steal and excludes
time when the host vCPU thread sleeps. Run the same fixed-work integer loop
on the same host core once before and after each VM's workloads. Invalidate
the pair if the fastest and slowest of the four control times differ by over
5% of the fastest. The loop flags sustained speed changes, including changes
in core frequency. Keep delays in samples from otherwise valid runs.
[QEMU 8.2.2 vCPU names](https://raw.githubusercontent.com/qemu/qemu/v8.2.2/accel/kvm/kvm-accel-ops.c),
[Linux scheduler statistics](https://docs.kernel.org/scheduler/sched-stats.html#proc-pid-schedstat).

On KVM require invariant TSC and RDTSCP in both guests. Stamp with
`MFENCE; RDTSCP; LFENCE` and a compiler barrier. Use a trailing `MFENCE`
on AMD hosts that lack the CPUID bit for serializing LFENCE. Use the same
sequence in both guests. Take both stamps on one vCPU and verify the CPU
tag via AUX, with test-only AUX setup on Axiom. Before and after the work,
bracket a vCPU 0 TSC interval of at least one second with two serial
commands timed by host `CLOCK_MONOTONIC_RAW`. For each stamp, the host send
and reply times bound its time. The launcher waits at least four seconds on
the raw clock and dates the first byte of each matched reply. Convert with the midpoint of the resulting
rate bounds. Require a frequency bracket width at most 0.25% of the midpoint
and agreement within 0.5% before and after each boot and between the paired
boot rates. Compare each pair of rates relative to their mean. Use the mean
of the initial and final rate midpoints as the boot rate and evaluate the
budgets with exact durations. On every active vCPU measure 4,096 adjacent stamp pairs. Require p50
at most 200 ns and p99 at most 500 ns. Publish the stamp cost without
subtracting it. TSC measures elapsed time, including descheduling. KVM can
offset, scale or intercept reads. The checks bound clock uncertainty and
the observed read cost. Investigate exits only if the readings are suspect.
[AMD instruction manual](https://www.amd.com/content/dam/amd/en/documents/processor-tech-docs/programmer-references/24594.pdf#page=27),
[AMD memory ordering](https://www.amd.com/content/dam/amd/en/documents/processor-tech-docs/programmer-references/24592.pdf#page=135),
[KVM x86 timekeeping](https://docs.kernel.org/virt/kvm/x86/timekeeping.html#tsc-hardware).

## Workloads and budgets

Run on one vCPU unless specified. Prefault code, data buffers and sample
space. Exclude setup, checks and output unless the table puts them inside
the workload. Bound boot at 120 s and each KVM case at 60 s. Use raw calls. Keep the hardware timers and release
kernel paths active.

| Case | Timed interval and Linux comparison | Warm-up / samples per boot | Proposed budget |
| --- | --- | --- | --- |
| Message round trip | Two processes echo 32 bytes with a sequence, with one request outstanding and no transferred handles. On Axiom time client `channel_call` from trap to return. The server waits for readability, receives and sends back the bytes with the received reply tag. On Linux time from before the send to after the reply receive over `AF_UNIX SOCK_SEQPACKET`. Both take four guest calls per steady-state exchange. Axiom adds capability and reply checks and can run the boot CPU's kernel thread. Linux has socket bookkeeping. | 512 / 4,096 | **Stop:** p50 ≤10 µs, p99 ≤40 µs, p50 ≤2× Linux. |
| Shared memory | On guest CPUs 1 and 2 of a four-vCPU VM, time from before writing all 64-bit words in a resident 4 MiB buffer to receipt of an acknowledgement of the consumer's full checksum. Use separate acquire/release sequence and acknowledgement words. Count 4 MiB once. Linux uses a prefaulted shared memfd and the same loops. The cost of the mappings sits outside the interval on both. Cache placement affects both. | 32 / 512 | **Stop:** median ≥1 GiB/s and ≥80% of Linux. Publish p99 time. |
| Context-switch round trip | Use two private 32-bit words and two threads in one process. Time from before A publishes and wakes B to A observing the return turn while waiting on its word. Both guests run the same exchange with their native wait and wake calls. Verify the user turns with the generation checks and per-thread switch counts. Repeat with four concurrent pairs, one per vCPU. | 512 / 4,096 per pair | **Stop:** one vCPU p50/p99 ≤10/40 µs. For four vCPUs use the worst secondary pair, capped at 20/80 µs. Publish CPU 0 separately in the four-CPU run. |
| Map and unmap | Time each call separately at 1 and 512 pages. Axiom maps a retained object writable at a fixed free address and unmaps it to free. Linux maps a retained, prepopulated memfd with `MAP_SHARED\|MAP_FIXED_NOREPLACE`, then calls `MADV_POPULATE_WRITE` before the map end stamp, and separately times `munmap`. Linux's extra prefault syscall and possible PTE-table release and reallocation favor Axiom. Use aligned ranges with free neighbors. | 256 / 4,096 per size and operation | **Stop:** p50/p99 ≤8/30 µs for either one-page operation, ≤80/250 µs for the 512-page map, ≤60/200 µs for the 512-page unmap. |
| Recoverable page fault | Time an initial store to an absent reserved 4 KiB page through the end of the resumed store. A same-process handler checks the write fault, maps an already zeroed retained page in the reservation and answers the fault. Verify one fault and the stored value. Reset outside the interval. Linux times the first write to a fresh private anonymous page. In-kernel resolution favors Linux. Allocating and zeroing in the interval favors Axiom. | 256 / 4,096 | **Stop:** p50 ≤15 µs, p99 ≤60 µs. |
| Futex wake | The waiter announces a fresh generation immediately before its private wait on an unchanged word. The waker yields, then stamps around `atomic_wake(address, 1, PRIVATE)`. After a zero return it yields and retries, up to 16 attempts per generation. Fail the workload if none wakes a waiter. Count zero returns separately and invalidate the pair if they exceed 1% of attempts. A return of one supplies the sample. Require one waiter acknowledgement before reuse. Linux uses the same protocol and `FUTEX_WAKE_PRIVATE`. Both time the waker's return. The kernels can reschedule at different points. | 512 / 4,096 successful wakes | **Stop:** p50 ≤2 µs, p99 ≤8 µs. |
| Forwarded Linux syscall | Time a raw x86-64 `getuid` from the foreign trap to user return through the normal Axiom Linux service. Check the UID each time. Linux uses the same raw call and UID. Linux resolves it in kernel. Axiom's worker returns a fixed UID in the register image without a guest-memory payload. | 512 / 4,096 | **Stop:** p50 ≤15 µs, p99 ≤60 µs. |
| Four-CPU lock contention | In the four-vCPU VM use one or four independent client/server pairs, each pair on its own vCPU. Each client does 64 of the 32-byte RPCs. After every 16 RPCs it duplicates and closes a retained one-page MemoryRegion handle with read, write and duplicate rights, then maps and unmaps that object. Pin and start the pairs together. The CPU 0 client stamps before release of the start flag and after all pairs acknowledge completion. Linux uses the same mix with distinct processes, sockets and retained memfds. Independent Linux descriptor tables avoid the shared object lock. | 16 / 256 blocks per pair count | **Stop:** median aggregate ≥25,000 RPC/s for one pair and ≥100,000 RPC/s for four. Four must also deliver ≥1.25× the one-pair rate. Publish the Linux ratios and p99 block time. |
| Empty native call | Stamp around native `int 0x80` with unassigned legacy number 0 and verify `InvalidArgument`. This takes the existing entry and empty dispatch path. Linux uses raw x86-64 syscall number −1 and verifies `ENOSYS`. Linux can use a different return path. | 512 / 4,096 | **Publish:** p50/p99 target 1/4 µs and ratio to Linux. |

After warm-up, each same-CPU pair starts its samples at a shared barrier.
A publishes an odd generation on its return word and wakes B, which
waits on a separate unchanged word. A waits for its own word to change.
B checks the request, publishes the next even generation, wakes A and
waits again. A stamps after reading the reply. If the request wake
finds B still entering its wait, A yields and retries inside the
interval, up to 16 attempts.

- Axiom normally delivers two wakes and blocks in two waits between
  the stamps. A wakes B and blocks. B wakes A and blocks again. The two
  user turns may include a turn through the kernel thread on CPU 0.
  Secondary CPUs skip that turn. The waits and wakes use the objects lock.
- Linux often switches to B as A leaves its request wake. B's reply wake
  finds nobody and B blocks again. A resumes and its wait returns
  `EAGAIN`. This path contains four calls, one delivered wake and one
  blocking sleep. If A blocks first, Linux can switch back during B's
  reply wake. This path contains three calls, two delivered wakes and
  one blocking sleep when B's next wait falls after A's end stamp.

Both paths take A to B and back to A. The comparison measures the same
exchange as a program sees it under each native scheduler. The switch
stop budgets apply directly to Axiom. A confirms B's wake result after
the end stamp and before starting the next exchange. The probe checks
both user turns for each generation and reports per-thread switch
counts across warm-up, samples and the final exchange. Axiom reads
switch-ins. Linux reads voluntary plus involuntary switches out with
`getrusage(RUSAGE_THREAD)` while the calling thread runs. Each role
needs at least one switch per exchange. The responder uses RDPID for
its in-sample CPU check when available. Without RDPID, only the checks
of each thread's CPU before and after the work cover the responder. Both
guests make them, and A checks both sample tags.

The futex wake smoke probe runs on CPU 0 in both topologies. The one-CPU
workload has the budget in the table. Each successful sample keeps the
program-visible time through the waker's return. Linux can schedule
the waiter before that return. On both guests the waiter records a
TSC marker after its wait returns. The waker compares it with the end
stamp after the acknowledgement and tags the sample when the marker
precedes that stamp. The marker is one RDTSCP. It falls inside the
interval only in the tagged samples, so it adds its own time to them.
A waiter that the kernel resumed but that was interrupted before its
marker counts as not run. The untagged samples are the cost of a wake
alone. The host reports a count and median for each tag,
and uses the combined median for the budget. Attempt and acknowledgement
counts include warm-up and the untimed final generation. Both guests
finish and report their data when the zero-wake rate exceeds 1%. The host
then marks a one-vCPU pair invalid. The four-vCPU wake series is diagnostic.

Both cases end with one untimed exchange, and all switch pairs finish
sampling before any pair tears down. Setup, output and sample stores
sit outside the stamps. Each pair's word state occupies its own
128-byte-aligned storage away from the shared barriers. The Axiom test
fixture pins threads before start, clears placement after join and
checks nudges against the CPUs in the current case.

The four-vCPU shared-memory case uses two pinned threads in one process.
CPU 1 stores four 64-bit words per loop iteration into one alias, then
publishes the generation with a release store. CPU 2 observes it with an
acquire load, adds every word through the other alias, checks its CPU tag,
and publishes the sum before releasing the acknowledgement. CPU 1 ends
the sample as soon as it observes the acknowledgement, then checks the
sum and its two stamp tags. The words are the generation plus the word index.
The checksum covers all 4 MiB and changes each time. Both guests use the
same loops and bounded polling on two separate cache lines. Code, aliases,
and sample storage are warm before sampling. One untimed transfer follows
the last sample so neither thread tears down during it. Axiom uses 4 KiB
user mappings. Linux uses ordinary memfds and also disables transparent
huge pages for the process. Both guests therefore incur 4 KiB translation
costs for this case.

Map and unmap run on CPU 0 in the one-vCPU boot. Each size maps offset zero
of the same retained 512-page backing at a 2 MiB-aligned address with free
neighbors. A writable alias keeps the backing resident on both guests.
An untimed map and unmap at each size checks every page's presence,
frame identity against its alias, writability, and absence after removal.
The timed rounds issue one map and one unmap with separate stamp pairs and
touch no data at the target address. Axiom's first checked cycle installs
one level-1 table for both sizes. The root and upper tables already exist, and
unmap retains the level-1 table until address-space teardown. No Axiom
page-table pages are made or freed in the timed rounds. Linux stamps
`mmap` and, on success, `madvise(MADV_POPULATE_WRITE)` together so that
the map result includes resident page-table entries on both guests.
The Linux unmap interval contains only `munmap`. It can return the empty
target page table, so the next populate can allocate a table. The Linux
calls can allocate or free mapping metadata. Backing data frames are
already resident and retained on both guests.

The page-fault probe uses CPU 0 in the one-vCPU boot. Both guests run
the same 64-bit store at the same virtual address, then check the value
and restore the absent page outside the interval. Both keep their
address-space range across rounds. Axiom reserves it and zeroes the
retained backing through an alias. The store enters the page-fault handler,
queues a report, wakes the pager and parks. The pager returns from its
wait, receives the 72-byte report and checks its thread, address and
absent-write cause. It maps the retained page in the reservation and
answers with a 32-byte record that leaves the registers unchanged.
It ordinarily waits again before the original thread resumes the store.
The two user threads share a root. The boot CPU can run the kernel
thread in between.
Warm-up installs the private page tables. The samples install one PTE
each. Linux keeps a private anonymous VMA and resets it with
`MADV_DONTNEED`. The first store allocates and clears a data page in
the kernel and installs its PTE before returning to the store, with no
pager turn. The warm-up populates the page-table path. Resetting a
single base page keeps that path in the Linux reference. Linux measures
one minor fault and zero major faults per round using thread counters
bracketing the store. The transition from nonresident to resident at
the sole memory operand establishes the address and write access.
[Linux anonymous fault](https://github.com/torvalds/linux/blob/v6.18/mm/memory.c#L4818),
[page-table reclaim threshold](https://github.com/torvalds/linux/blob/v6.18/mm/pt_reclaim.c#L7).

For `getuid`, the two guests run the same performance ELF on one
vCPU and expect UID 0. The first argument register carries the round
number, which both Linux implementations ignore. On Axiom the normal
launcher starts a foreign guest with its test allowlist permission.
The service worker runs its ordinary decoder and handler. It returns
from its wait set, receives the report with the saved registers and answers by
copying back the registers with UID 0. The test kernel checks the
answering process, syscall, round and UID after validating the live
ticket. Answering removes the ticket and wakes the guest. The worker
records the result and ordinarily parks in its next wait before the original
thread is scheduled and restores its frame. The two address spaces
differ, and CPU 0 can give the kernel thread a turn. These are the
register and report copies of the forwarding transport. No guest
memory payload is copied. So `getuid` measures only the least cost of a
forwarded call. A call with a buffer or a path adds at least one
`fault_memory_read` or `fault_memory_write`, the copy, and its file or
memory work, and this budget does not cover them. Linux returns UID 0 from the kernel without a
user service turn. A read-only data disk supplies the ELF to Axiom's
launcher. The matched Linux boot attaches the same disk and leaves it
unused. The foreign process sends its samples to the service only
after the measured calls.

The pager and forwarding worker each serve one unreported final
round. The host accepts a complete series only with the verified
fault or UID-return count across warm-up, samples and that round.
Axiom also reports the service's accepted answer count. Native
memory, objects, handles and the live-ticket index must settle
before the boot ends.

The contention mix exercises service calls and occasional handle and mapping
work. A loop of only duplicate and close would spend most of its time on
the lock, so a scaling miss there would establish little about service
workloads. The four-pair minimum allows up to 40 µs per request per active
pair at equal rates, including the occasional memory work. The 1.25× floor
requires some gain from concurrency. seL4 uses independent same-core
IPC pairs across cores to expose contention. Axiom sets its own scaling target. The shared-memory absolute floor allows
about 4 ms per 4 MiB transfer.
[seL4 SMP benchmark](https://github.com/seL4/sel4bench#smp).

Each pair owns its address spaces, channel or socket, and retained page.
Linux fork can share immutable executable pages. Axiom loads private
copies. Clients alone map the shared control page. CPU 0 stamps around
release of each block and collection of every completion. A block shows
overlap when every client receives its first reply before any client starts
its last RPC. Smoke requires overlap in at least one measured four-pair
block. A gate pair requires 244 of 256 overlapping blocks per guest. Zero
overlaps fails the workload. The host also checks 17,408 RPCs and 1,088
memory cycles per client, including warm-up.

Each memory cycle duplicates and closes the duplicate before it maps
and unmaps the retained page at a fixed address. Linux uses `dup` and a
writable shared memfd mapping, with `MADV_POPULATE_WRITE` as in the map
case. A writable alias keeps the backing resident on both guests. The
first untimed map prepares the path. Axiom retains the page table and
Linux can free it. Axiom's object and scheduler locks can serialize
independent pairs. Linux uses independent socket and descriptor-table
locks, with scheduler work on the pairs' assigned CPUs. Both guests
defer teardown until CPU 0 takes the last end stamp.

Axiom's kernel thread can run on CPU 0 during measured blocks. Its
`reaper::run()` takes the objects lock four times on a turn, even
when its queues are empty. The test polls process exits once per tick.
Both guests yield while waiting for setup and result publication.
Linux checks for a child exit if the leader spins for a prolonged wait.

Published numbers set the scale for the caps. The p99 caps are engineering
allowances for tail latency on this VM, with no claim that the published
tests measured the same tail.

- seL4 on bare Haswell reports about 0.43 µs for the two IPC legs and 0.45 µs
  for notify. Allow for Axiom's 32-byte copy, checks, four guest calls and
  scheduling, and for the different wake path. L4Linux's zero-payload
  two-process switch benchmark reports about 17 µs on a 133 MHz Pentium.
  Axiom's one-vCPU case uses threads in one address space on a modern CPU.
  The four-vCPU cap allows for the two shared locks.
  [seL4 measurements](https://sel4.systems/performance.html),
  [L4Linux Tables 2 and 3](https://os.inf.tu-dresden.de/pubs/sosp97/).
- L4's user pager mapped an existing page and resumed the faulting access
  in 6.2 µs. Axiom's cap allows for its separate port receive, map and answer.
  CapBuddy's seL4 prototype reports roughly 4.1 µs each for a 4 KiB
  allocation plus map and a deallocation plus unmap on Cortex-A53.
  Axiom's retained-object case excludes allocation. CapBuddy's batched
  figures include allocation or free. Axiom's own 512-page TCG samples
  counted about 51,000 map and 49,000 unmap instructions. Use these as
  workload context for the wider range caps. Instruction counts cannot
  establish elapsed KVM time.
  [L4 pager, Table 5](https://os.inf.tu-dresden.de/pubs/sosp97/),
  [CapBuddy, Table 5 and Figure 12](https://arxiv.org/pdf/2611.13036#page=21),
  [Axiom instruction counts](../status.md).
- L4Linux measured 3.95 µs for a minimal forwarded syscall with a single
  server. Axiom's worker answers an ordinary call alone, with four syscall
  entries and two switches between guest and worker. A native message round
  trip has about the same work, so the budget is its 10 µs plus half for the
  fault report and the saved registers. The empty-call target likewise allows headroom above
  L4Linux's 82-cycle bare entry and return comparison.
  [L4Linux Table 2](https://os.inf.tu-dresden.de/pubs/sosp97/),
  [Axiom forwarding design](0064-forwarding-linux-system-calls.md#routing-and-ownership).

## Decision and follow-up

Report per boot nearest-rank p50, p99 and interquartile range. Report byte
and RPC rates from block durations. Use a p99 to stop work only with at
least 4,096 samples per boot and series. Compare with the paired Linux
boot and retain all sample values. A valid pair passes only when every
**Stop** budget for its topology passes. Published targets never affect
that result.

For each topology run three fresh pairs in Linux/Axiom, Axiom/Linux,
Linux/Axiom order. Three passes qualify the topology. Zero or one pass
fails it. Two passes require three more pairs in reverse order. All three
must pass to qualify the topology, and any other result fails it.
Replace an invalid pair in its original position, at most twice per topology
across both rounds. If replacements run out or the host is unavailable,
the gate fails to qualify for lack of evidence and needs a fresh run after
the cause is corrected. A wrong result or workload timeout fails immediately.
The gate passes when both topologies qualify. A failure blocks proceeding.
Collect the initial measurements for both topologies when the probes work and
the host qualifies. Skip further repeats once the gate has failed.

After a budget miss, diagnose the failing mechanism before changing it.
Add a narrow lock profiling build only for a reproduced contention or
switch miss that needs attribution. Shorten an excessive hold first.
Split the objects lock in the first step of Jobs and quotas if short
holds serialize the mixed workload. Use per-CPU queues in the scheduling
part of Jobs and quotas if the shared scheduler is the measured cause.
Keep the current locks on a pass. Trace KVM exits only to resolve a
doubtful clock or virtualization result. Add 100,000-call batches only
if the forwarding result misses or needs a routing diagnosis. Rerun the
paired gate after any fix. [ADR 0062](0062-several-cpus.md#the-kernel-lock),
[ADR 0064 cost plan](0064-forwarding-linux-system-calls.md#forwarding-cost-and-limits).

## Reproduction and CI

Save raw ticks, counts, controls, failures, paired summaries, revision,
image and firmware hashes, host CPU and microcode, topology, affinity and
QEMU command under `target/performance/<run-id>/`. Publish the figures,
decision and data needed to recompute them. Keep the suite version and
settings with the results.

The smoke runner uses the same machine, firmware, memory and storage
controller for both guests. Linux boots a minimal initramfs with the pinned
BusyBox fixture and the freestanding performance probe. Axiom boots a test
image and runs the native ring-3 probe. The smoke command attaches the QEMU
test exit device to both guests so a native test panic terminates the boot.
Both check the number of online CPUs and pin both processes to CPU 0 for
the empty call and message round trip.
Each probe follows the per-case warm-up and sample counts in the workload
table. Linux drains pending serial output before the warm-up. The
message probes check the return values, full echo and peer
closure. Axiom checks the endpoint handles and kernel object counts. Linux
checks the socket descriptors and reaps the echo process. The client sends one
untimed exchange after the last measured reply so the server can wait again
before closing. The server checks its CPU tag before and after the exchanges.
Axiom's test placement directs wakes to the assigned CPU when it is idle. The
four-CPU smoke boot checks that the message pair sent zero nudges to the
secondary CPUs. It also checks that the switch and futex wake cases sent
zero nudges to CPUs outside their placement. The TCG run checks
workloads and serialization without evaluating timing budgets.

Each serial frame starts on a fresh line with `AXIOM_PERF`. Version 2
opens with `AXIOM_PERF 2 boot GUEST CPUS`. A case emits `AXIOM_PERF case
NAME` and `AXIOM_PERF case-end NAME` at the start and end of its work.
The host can observe those markers to bound the case and read vCPU
scheduling counters. The guest sends the case's data after `case-end`.
For `forwarded-getuid` on Axiom, the pair also encloses the start of the
launcher, the reads of the program, the forwarded writes of its output and the
end of the guest, because the service holds the output until then. The
ticks of the samples do not include that work. The limit of a case and the
scheduling counters do.
Each series starts with `AXIOM_PERF series NAME CPU COUNT`, followed by
`COUNT` frames of the form `AXIOM_PERF sample INDEX TICKS`. The smoke series name contains the case name and boot CPU count. Indices
start at zero in each series. Futex wake appends a `0` or `1` tag to
each sample frame to mark whether the waiter ran. `AXIOM_PERF count NAME
CPU VALUE` reports a scalar counter. Names can recur on different CPUs.
The shared-memory counter reports 4,194,304 bytes per sample. The
map-unmap case reports four series named for the operation and page count.
Ticks and counters are unsigned 64-bit values.

A boot with clock checks reports `AXIOM_PERF clock INVARIANT RDTSCP LFENCE`
before the cases. These flags are `0` or `1`. `LFENCE` indicates a
serializing LFENCE. The vCPU 0 calibration replies have the form
`AXIOM_PERF stamp PHASE INDEX TSC AUX`. `PHASE` is `before` or `after`
the cases, `INDEX` is `0` or `1`, and `AUX` is an unsigned 32-bit tag.
Host send and receive times bound these guest replies. Stamp costs use an
ordinary `stamp-cost` series on each CPU between the initial stamps and first
case. A guest reads a line with `s` to start ordinary smoke or `c` to start
the clock protocol. Calibration commands are `0` and `1`, each on its own
line. `AXIOM_PERF ready after` announces the second calibration. Each case
waits for `g` before starting. The host reads scheduler counters before
sending it and again when it receives the case-end marker.

`AXIOM_PERF end` closes the boot. The parser checks the expected cases,
series, counters and clock records in order. The smoke runner and replay
require the expected CPU count and a clean shutdown transcript. Axiom emits
the end frame after checking the process exits and releasing their handles,
then reboots. Linux reports power down after the probe completes.
The live runner also requires QEMU to exit with zero. Smoke disables
RDPID because QEMU 8.2.2 TCG tests the wrong CPUID word when decoding
it. CPU tag checks use the existing RDTSCP fallback.
[QEMU 8.2.2 TCG decoder](https://github.com/qemu/qemu/blob/v8.2.2/target/i386/tcg/translate.c#L3692).

Run `tools/bench-performance.sh --smoke` with Python 3.10 or newer, QEMU,
OVMF and `bsdtar`. Use `tools/bench-performance.sh --replay RUN` to recompute
the summaries and decision from the saved serial logs and host evidence.
Exit codes are `0` for a
pass, `1` for a budget miss, `3` for an invalid smoke pair or an
unqualified or unavailable gate, and `4` for a harness or workload failure. The smoke manifest leaves affinity
and host controls empty. An interrupted run saves partial evidence and exits
`130` for SIGINT or `143` for SIGTERM.

GitHub announced KVM-backed Android testing on standard x64 hosted Linux
runners. Expect `/dev/kvm` on those runners and check access in a job that
uses it. The public standard Ubuntu runners have four vCPUs and the private
standard ones have two. GitHub offers no nested VM stability or performance
guarantee. Until repeatability is shown, use hosted jobs for functional
smoke and parser tests only, with neither gate decisions nor timing
regression alerts. The independent, non-required Performance smoke
(emulation) job runs the TCG smoke within a 15-minute job limit. It
uses the hash-checked Alpine and BusyBox inputs and uploads only the
serial logs and manifest on failure.
[GitHub KVM announcement](https://github.blog/changelog/2024-04-02-github-actions-hardware-accelerated-android-virtualization-now-available/),
[Runner sizes](https://docs.github.com/en/actions/reference/runners/github-hosted-runners),
[GitHub nested VM support](https://docs.github.com/en/actions/concepts/runners/github-hosted-runners#runner-images).

## Implementation order

Keep each step around 800 changed lines or fewer, including checks. Use
the existing image and fixture tooling and the pinned Rust toolchain.
The first six steps work under TCG. The last needs the laptop.

| Step | Files and dependencies | Check |
| --- | --- | --- |
| 1. Parser and runner | `tests/integration/performance/`, `tools/bench-performance.sh`, existing Linux fixture and image tooling. | Boot both shapes in smoke mode. Check parser counts, replay, every decision branch, timeout and cleanup. |
| 2. Empty call and IPC | Axiom probe in `tests/kernel/performance/`, Linux probe in `tests/compatibility/linux/`, test-only stamps and image wiring. After step 1. | Check both return codes, 32-byte echo, missing peer and no leaked handles. |
| 3. Switch and wake | Both probes and existing `kernel/src/tests/` placement and switch-count fixtures. After step 2. | Check both turns, boot CPU separation, wake retry and confirmed one-waiter delivery. |
| 4. Shared memory and maps | Both probes. After step 3. | Check full checksum, mapping coverage and cleanup for both sizes. |
| 5. Fault and forwarding | Both probes, the native fault-port test pattern and existing Linux launcher and service fixtures. After step 4. | Check fault and resumed store, UID and settlement through the existing service. |
| 6. Mixed load and CI | Both probes and existing CI smoke wiring. After steps 2–5. | Check all cases under TCG, one/four-pair overlap and exact RPC, handle and page counts. |
| 7. KVM qualification | Host preflight and rate conversion in the runner, guide and status log. After step 6. | Verify the KVM boot, clock and host rejection paths on the laptop, then save and replay the first paired run. |

The configuration, budgets and gate outcome still need the laptop run.
