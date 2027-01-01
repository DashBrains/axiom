# Linux canary gap report

This report summarizes the gaps found while running static x86-64 Linux
programs on Axiom ABI 1.26 and the mechanisms foreseen for harder Linux
shapes. Evidence comes from host tests (`linux-core`, `linux-recipe`,
`elf-check`, `process-builder`, `tests/compatibility/linux/`) and six
x86-64 QEMU cases (`linux-probe`, `linux-applets`, `linux-startup`,
`linux-io`, `linux-stop`, `linux-batch`). Four of those cases compare
output and terminal frames against real x86-64 Linux. `linux-stop` and
`linux-batch` check Axiom stop ordering, counts, and cleanup.

## Freeze assessment

The single-thread canary found no mechanism that has been shown to
require changing a frozen interface. The paths below use new calls or
explicit opt-ins that preserve existing requests, refusals, and output.
The threaded and paging cases must test those paths before the freeze
assessment is complete.

Under [ADR 0044](../adr/0044-kernel-abi-version-and-entry-library.md),
1.x kernels serve only 1.0 and the exact provisional minor, while 2.x
kernels must keep valid older 2.x requests, refusals, and decoded
outputs working through versioned entry-library symbols (which have not
run yet). Two pre-freeze choices are worth settling while 1.x is still
provisional: whether `fault_memory_read`/`write` keep shared
`PageUnavailable` (22) with resident service scratch or separate remote
page failures, and whether `HandleInfo.label` stays `0` on
`AddressSpace` handles ([ADR 0046](../adr/0046-handles-and-messages.md#calls)).

## Closed gaps

| Gap and test | Linux | Axiom before and after | Owner | User effect | Closed by |
| --- | --- | --- | --- | --- | --- |
| Foreign isolation, wide range, start reports, `int 0x80`, action 3, server settlement (`tickets`, `tickets-negative`) | Wide user range isolated from host ABI. | Added `[0x10000, 2^46 - 4096)`, empty handle table, `EVENT_START`, `int 0x80` forwarding, `END_THREAD`, and server settlement after foreign children. | kernel | Static binaries could not load or stay isolated. | ABI 1.24 ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md)). |
| x86-64 `syscall` entry (`tickets`, `tickets-negative`, `exceptions`, `cpu-start`) | Linux binaries trap with `syscall`. | Added per-CPU `IA32_LSTAR` stubs and `IA32_FMASK` clearing `TF/IF/DF/IOPL/NT/RF/AC`; foreign delivers `EVENT_SYSCALL`, native stays `#UD`. | kernel | Linux binaries faulted on first call. | ABI 1.24 (`kernel/src/arch/x86_64/entry.rs`). |
| Ticketed guest copies (`tickets`, `tickets-negative`, `linux-probe`, `linux-io`) | Kernel copies syscall buffers directly. | Added `fault_memory_read` (116) and `fault_memory_write` (117) for 1 to 8,192 bytes under the live ticket. | kernel | Service could not read/write guest buffers. | ABI 1.25 (`kernel/src/syscall/fault.rs`). |
| Asynchronous stop and hold arbitration (`tickets-stop`, `tickets-stop-smp`, `linux-stop`) | Can stop a running thread without killing its process. | Added `fault_stop` (118) with peer CPU confirmation, flag 4, and per-caller stop holds. | kernel, service | Spinning guests could not be paused. | ABI 1.26 and [ADR 0066](../adr/0066-linux-service-stop-controls.md). |
| Linux static ELF/PIE check, load bias, stack/auxv (`linux-startup`, `linux-applets`, host tests) | Loads 291-page `ET_EXEC` and self-relocating `ET_DYN` with auxv. | Added Linux ELF policy, bias-aware segment materializer, and stack/auxv planner; native 120-page policy unchanged. | service | Static binaries and PIEs could not start. | `elf-check`, `process-builder`, `linux-core` ([ADR 0064](../adr/0064-forwarding-linux-system-calls.md)). |
| Three channel exchanges per ordinary syscall (`linux-stop`, `linux-probe`, `linux-batch`) | One kernel entry and return. | Empty `getuid` dropped from 25 entries, 6 messages, and 10 switches to 4 entries, 0 messages, and 3 switches (1 vCPU). 12-byte `write` median fell from 96,975 to 23,083 instructions (TCG). | service | High latency on every ordinary call. | Worker-local forwarding ([status](../status.md)). |
| Linear 256-slot handle-table scan on IPC receive (`linux-probe`, `handle-table` tests) | Not applicable. | Maintained `free` count removed the scan and saved 13,864 instructions per 12-byte forwarded `write` (TCG). | kernel | Extra IPC cost across services. | `kernel/handle-table/src/lib.rs` ([status](../status.md)). |
| Syscall precedence, partial I/O, fixed guards, deferred page tables (`linux-io`, `linux-core` tests) | Exact edge `errno`, partial prefix commits, fixed `PROT_NONE` guards. | Fixed raw range order, 32-bit selector mask, signed `getdents64`, `sendfile` `SSIZE_MAX`, cursor commit, and `PROT_NONE` page-table charges. | service | Wrong `errno` or offset drift on edges. | `linux-core`, verified by 273 checks in `linux-io` ([behavior.md](../../tests/compatibility/linux/behavior.md)). |
| Ended space vs missing range `NotFound` (`linux-probe` `vm-ended`) | Kernel tracks `mm` teardown internally. | `NativeVm` queries `address_space_info` after VM errors to detect an ended space before settlement. | service | Concurrent exit looked like ledger drift. | `system/linux/server/src/native.rs`. |
| Stop-notice order and setup rejection (`linux-stop`, `linux-core` tests) | Not applicable. | Leader drains worker notices before control transitions, ignores early release, and replies `BeforeHandoff` on setup errors. | service | Early resume before `Held`, or hung caller. | `system/linux/server/src/control.rs` ([ADR 0066](../adr/0066-linux-service-stop-controls.md)). |

## Open gaps

| Gap and test | Linux | Axiom today | Owner | User effect | Decision |
| --- | --- | --- | --- | --- | --- |
| Time calls (`clock_gettime` 228, `gettimeofday` 96) and no vDSO (`linux-applets` `ls`) | vDSO avoids kernel traps (21 calls); raw calls work. | No vDSO (`AT_SYSINFO_EHDR` absent); `ls` makes 23 calls and both raw calls return `ENOSYS`. Output matches. | service, kernel | Time queries fail with `ENOSYS`; no trap-free clock. | Forwarded calls use existing `clock_read`/`clock_info` in Stage 4. A trap-free vDSO needs a proposed guest time-page ABI ([vdso(7)](https://man7.org/linux/man-pages/man7/vdso.7.html)). |
| `mprotect` across a hole (`linux-io` `io-memory`, `io.axiom.tsv`) | Protects first page, then returns `ENOMEM`. | Preflights full range; returns `ENOMEM` with first page unchanged. | service, kernel | No partial prefix mutation on failure. | Intended difference ([ADR 0045](../adr/0045-memory-objects-and-user-copy.md), [ADR 0064](../adr/0064-forwarding-linux-system-calls.md)). |
| `writev` aggregate `> SSIZE_MAX` with high first base (`linux-io` `io-partial`, `io.axiom.tsv`) | Returns `EFAULT` (-14). | Checks aggregate first; returns `EINVAL` (-22). | service | Different `errno` when both errors combine. | Intended difference in first profile (`io.axiom.tsv`). |
| W+X refused, write/exec-only promoted, no PKU (`linux-core` tests, `behavior.md`) | Allows W+X and PKU on capable CPUs. | Refuses W+X (`EACCES`), promotes W to RW and X to RX, `pkey_*` gives `ENOSYS`. | kernel, service | Simultaneous W+X JITs and PKU fail. | Intended difference (W^X invariant in [ADR 0045](../adr/0045-memory-objects-and-user-copy.md)). |
| No Linux signal delivery (`linux-io` `io-fault`, `behavior.md`) | `SIGSEGV` (`SEGV_MAPERR`) or user handler. | Ends guest on native fault and encodes matching frame. | service | Programs cannot catch signals. | Additive later in Stage 4; `VectorState` calls in Stage 2. |
| Read-only fixture tree, `BoundedSink`, narrow syscalls (`linux-applets`, `linux-io`, `behavior.md`) | Writable FS, pipes/TTYs, `O_PATH`, mode 3, offset `sendfile`, GS `arch_prctl`. | Read-only `FixtureTree` (`EROFS`), `BoundedSink` (`ENOSPC`), narrow flags (`EINVAL`/`ENOTTY`), others `ENOSYS`. | service | Only read-only single-process applets run. | Additive later in Stage 4 over native namespace, FS, and network services. |
| `HandleInfo.label` is `0` on `AddressSpace` (`handoff.rs`, `messages.rs`) | Single kernel owns process and `mm`. | Only `Process` and `Thread` return labels; launcher channel pairs handles. | kernel | Service cannot verify space owner from kernel alone. | Pre-freeze choice in Stage 2; keep launcher trust or add new query. |
| Foreign creation uses boot allowlist (`kernel/src/process/mod.rs`, `tickets-negative`) | Any process can `fork`/`clone`. | Only kernel-started test binaries hold `can_create_foreign`. | kernel | Launcher-started services cannot `fork`. | Stage 2 Jobs policy bit 1 ([ADR 0048](../adr/0048-jobs-and-quotas.md), [ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#limits-until-jobs-exist)). |
| Pre-job caps at the time of the canary (32 threads, 16/proc, 32 procs, 256 handles, 1,024 objects, 256 ranges, 515 tables; `linux-batch`) | Scales with RAM and limits. | 4 concurrent guests fit; 16 exceed thread caps. | kernel | Caps concurrent guests, threads, and mappings. | Stage 2 Jobs and quotas ([ADR 0048](../adr/0048-jobs-and-quotas.md)); keep `wait_set_create` domain rule below. |
| No live `x32`/`int 0x80` guest refusal probe; RELRO unenforced (`elf-check`, `linux-core` tests) | Musl/loader applies `PT_GNU_RELRO`; `x32`/`int 0x80` follow config. | Host tests check `x32`/`int 0x80` -> `ENOSYS`; `linux-io` checks unknown syscall `0x3fff` and high selector bits. | service | Static PIEs rely on musl `mprotect` for RELRO. | Additive probes in Stage 2; dynamic RELRO in Stage 4. |
| Native worker cannot be killed alone (`linux-probe` `join-worker`, [ADR 0059](../adr/0059-threads-thread-local-storage-and-vector-state.md)) | Not applicable. | Fault/panic ends service; direct `thread_exit` keeps stack until process end. | kernel, runtime | Stuck non-cancellable worker requires service restart. | Intended difference ([ADR 0059](../adr/0059-threads-thread-local-storage-and-vector-state.md)). |

## Foreseen gaps for harder shapes

Designs below are **proposed** until tested in the second canary and
Stage 4. Priority inheritance, `futex` requeue/bitset, `vfork`/shared
`CLONE_VM` across processes, and `ptrace` tracing are explicitly outside
the next threaded profile unless added later as opt-ins.

| Shape | Gap | Owner | Roadmap and notes |
| --- | --- | --- | --- |
| Threads (`clone`) | Service handles one guest thread; needs port router by `FaultReport.thread`, per-thread TLS/TID, and `exit` vs `exit_group`. | service, kernel | Stage 2 second canary, Stage 4 ([clone(2)](https://man7.org/linux/man-pages/man2/clone.2.html)). |
| Futex wait/wake | 4-byte `fault_memory_read` uses byte loads (`user_bytes.rs`), and compare plus enqueue can lose wakes without serialization; native `atomic_wait`/`wake` act only on the calling process. | service, kernel | Stage 2 second canary, Stage 4. Requeue, bitset, and priority inheritance stay out of next profile ([futex(2)](https://man7.org/linux/man-pages/man2/futex.2.html)). |
| Futex exit cleanup | `set_tid_address` stores the pointer only; `process::end` voids address space and tickets at once, too late for post-settlement `clear_child_tid` or robust-list walks. | service, kernel | Stage 2/4. Run before ticket teardown on guest exit/exec; external-end cleanup needs a proposed hook ([set_tid_address(2)](https://man7.org/linux/man-pages/man2/set_tid_address.2.html), [get_robust_list(2)](https://man7.org/linux/man-pages/man2/get_robust_list.2.html)). |
| `fork` VM and state | `NativeVm::map` drops object handles after mapping; COW objects (`kind=2`), consistent multi-object snapshot under sibling writes, and `VectorState` copy do not exist. | kernel, service | Stage 2 COW paging and second canary, Stage 4 ([ADR 0045](../adr/0045-memory-objects-and-user-copy.md)). |
| `vfork` and `CLONE_VM` | Each process owns one address space that ends with the process (`process/mod.rs`); child `execve` cannot detach from a shared parent space, and child exit would end it. | kernel, service | Explicitly out of the next profile; later requires proposed opt-in shared-space owner and detach ([vfork(2)](https://man7.org/linux/man-pages/man2/vfork.2.html)). |
| `madvise`, `mremap`, `MAP_FIXED` | Needs `MADV_DONTNEED` zero/refault, `MADV_DONTFORK`, `mremap` move/resize, and failure-safe replacement without sibling-visible holes (retrying transient faults cannot undo partial replace). | kernel, service | Stage 2/4 ([madvise(2)](https://man7.org/linux/man-pages/man2/madvise.2.html), [mremap(2)](https://man7.org/linux/man-pages/man2/mremap.2.html), [mmap(2)](https://man7.org/linux/man-pages/man2/mmap.2.html)). |
| `execve` | Multi-thread stop, sibling `END_THREAD`, calling-thread ticket renewal (`fault_stop` + `RESUME`), space replacement, and `PT_INTERP` dynamic linking are unbuilt in the service. | service | Stage 2 second canary (static multi-thread `execve`), Stage 4 (dynamic linking). |
| Signals and restart | Needs per-thread `sigaltstack`, masks, frame validation, `VectorState` save/restore consistent with `Registers`, and syscall restart (`EINTR` vs partial count vs original-args restart). | service, kernel | Stage 2 (`VectorState` calls), Stage 4 ([sigaltstack(2)](https://man7.org/linux/man-pages/man2/sigaltstack.2.html), [signal(7)](https://man7.org/linux/man-pages/man7/signal.7.html)). |
| `ptrace` tracing | Service holds the sole receiver; TF single-step is no interface promise ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#consequences)); needs authorized tracer protocol, stop causes, stepping, and vectors. | service, kernel | Explicitly out of the next profile; Stage 4 debugging ([ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html)). |
| `exit_group` and cancellation | Threaded `exit_group` must commit one status, stop siblings, reject late copies, and distinguish itself from racing external `process_end`; queued downstream channel requests need protocol cancellation. | service, kernel | Stage 2 second canary (`tickets-negative` already tests single-thread end-during-copy), Stage 4 ([exit_group(2)](https://man7.org/linux/man-pages/man2/exit_group.2.html)). |
| File mappings and `SIGBUS` | Pager objects (`kind=3`) do not exist; fault cause 3 already covers ordinary missing backing (`page_fault.rs`); shrink/truncation needs alias invalidation and fault vs copy disambiguation. | kernel, service | Stage 2 paging and second canary, Stage 4. |
| `CLONE_FILES` and `epoll` | `FdTable` embeds one description per slot; `CLONE_FILES` needs shareable slot tables (unshared on `execve`). Native `WaitSet` reports levels, not `EPOLLET` drain/refill edges, and Linux `epoll` excludes regular files and directories. | service, kernel | Stage 4 ([epoll(7)](https://man7.org/linux/man-pages/man7/epoll.7.html), [epoll_ctl(2)](https://man7.org/linux/man-pages/man2/epoll_ctl.2.html)). |

## Native mechanisms for harder shapes

Every unbuilt entry below is **proposed**. Preserved results are the
current ABI 1.26 behaviors tested in-tree that existing callers must
continue to observe.

| Mechanism | Exists | Owner | Additive form and preserved results today | What must be decided |
| --- | --- | --- | --- | --- |
| Foreign `thread_create`/`start`, `fs_base`/`gs_base`, `END_THREAD`, `fault_stop`, ticket renewal | Yes | kernel | Built (ABI 1.24, 1.26; `tickets`, `tickets-stop`, `tickets-stop-smp`). | Multi-thread router and `execve` orchestration in service. |
| Per-thread foreign fault ports | No | kernel | **New call or opt-in creation mode.** Ordinary foreign `fault_bind` must keep `Unsupported` before `PeerClosed` (`tickets_negative.rs`, `fault_port.rs`). | Who can rebind routes and how outstanding tickets drain. |
| Combined answer-and-receive | No | kernel | **New call.** Existing `fault_answer`, `wait_set_wait`, and `fault_receive` keep their results. | Output distinguishing committed answer from refused/closed/timed-out receive so ticket ownership stays clear. |
| Futex wait/wake and exit cleanup | Partial | service, kernel | **Service queue** (serialized compare/enqueue/wake with retained backing keys) **or new opt-in guest atomic/wait calls.** Native `atomic_wait`/`wake` flags, error order, and results stay unchanged. | Whether aligned 4-byte guest load stays in service or gets a new call; pre-teardown hook for external-end robust lists. |
| Jobs, foreign creation, and `WaitSet` capacity | No | kernel | **Opt-in job handle (`ProcessRequest.job`) and new call or opt-in flag for wait-set capacity `> 1,024`.** Keep `job=0` unprivileged `AccessDenied`, non-job `WrongKind`, root-job no-new-limit default ([ADR 0048](../adr/0048-jobs-and-quotas.md)), and `wait_set_create(1025, 0)` `InvalidArgument` (`wait_set.rs`). | Root-job default vs `QuotaExceeded` (26) and entry-limit opt-in before freeze. |
| COW (`kind=2`), VM snapshot, and `vfork` detach | No | kernel, service | **New calls** (COW create, optional snapshot/shared-space opt-in). Keep `memory_create` eager, `MemoryInfo` anonymous kind 1, and per-process space teardown. | Service VM-quiesce rendezvous vs kernel snapshot; retain backing handles in `NativeVm`; scope of `vfork`. |
| `madvise`/`mremap` and atomic `MAP_FIXED` | No | kernel, service | **New call or opt-in `MapRequest` flag for new ABI callers.** Keep `flags=0` overlap `AlreadyExists`, missing reservation `NotFound`, and `reserved=0` checks (`memory.rs`). | Failure rollback and sibling quiescence for supported remap/replace shapes. |
| `VectorState` read/write (fork, signals) | Record only | kernel | **New ticket-scoped calls.** Keep 576-byte FXSAVE validator (`arch/x86_64.rs`), `FaultAnswer` `reserved=0` and actions 1 to 3, and `FaultReport` vocabulary on ordinary ports. | Atomicity between vector write and `fault_answer` resume; negotiated format for future extensions. |
| `ptrace` tracing | No | service, kernel | **Brokered service protocol or opt-in tracing channel.** Keep existing port receiver, `FaultAnswer` `reserved=0`, and `ExitInfo` class/cause ranges (`process_control.rs`). | Tracer authority, stable stop causes, single-step contract, and vector access (Stage 4). |
| `exit_group` and downstream cancellation | Partial | service, kernel | **Service coordinator (or new ticketed group-end call).** Keep `END_THREAD` native exit 0 on last thread, `process_end` reason 3, and `channel_call` `OutcomeUnknown` ([ADR 0046](../adr/0046-handles-and-messages.md)). | Separating service `exit_group` from racing external `process_end`; downstream service cancel protocol. |
| Pager objects (`kind=3`) and truncation/`SIGBUS` | No | kernel, service | **New pager calls and opt-in status query.** Keep fault cause 3 and code 22 (`PageUnavailable`) on existing ports/calls (`page_fault.rs`, `fault.rs`). | Backing identity/offset, shrink alias invalidation, fill/writeback order, and resident scratch vs remote copy error. |
| `CLONE_FILES` and `epoll` edges | Partial | service, kernel | **Service only** for shared fd-slot tables and open descriptions (`files.rs`). **Service transitions or opt-in wait condition** for `EPOLLET`; existing `WaitSet` stays level-triggered (`wait_set.rs`). | Edge delivery across aliases, final-close rules, and rejecting non-pollable regular files/directories. |

## Forwarding costs (QEMU TCG only)

All numbers below come from release QEMU 11.1.2 TCG runs recorded in
[status.md](../status.md). They count emulated operations and
instructions only, not KVM or physical hardware latency.

### Empty `getuid` cycle (`linux-stop`, release, QEMU 11.1.2 TCG)

| Configuration | Syscall entries | Worker-leader messages | Wake requests | Thread switches | Root loads |
| --- | ---: | ---: | ---: | ---: | ---: |
| Before worker-local (1 vCPU, 2 samples) | 25 | 6 | 7 | 10 (12 with timer) | 7 (9 with timer) |
| After worker-local (1 vCPU, 2 samples) | 4 | 0 | 2 | 3 | 3 |
| After worker-local (4 vCPUs, 2 samples) | 4 | 0 | 2 | 4 | 4 |

The four entries after worker-local forwarding are the foreign trap,
`wait_set_wait`, `fault_receive`, and `fault_answer`.

### Forwarded `write` instruction counts (release, 1 vCPU, QEMU 11.1.2 single-threaded TCG, `-icount shift=0,sleep=off`)

| Stage | Workload | Instructions | Source note (`docs/status.md`) |
| --- | --- | ---: | --- |
| Raw kernel baseline (`tickets`, no service) | Empty `int 0x80` / `syscall` (99 round trips) | 14,902 / 14,913 | 4 entries, 2 thread switches, 2 root loads. |
| Initial two-thread service | 6-byte `write` (`linux-probe`) / BusyBox `echo` | 103,195 / 104,878 | Whole `echo` start to settlement: 1,600,952; start trap to entry: 248,469. |
| Before `HandleTable::free_slots` counter | 12-byte `write` (`linux-probe`, 20 steady-state runs) | 106,177 (105,137 first) | Includes linear 256-slot free-slot scan. |
| After `HandleTable::free_slots` counter | 12-byte `write` (`linux-probe`, 20 steady-state runs) | 92,313 (91,273 first) | Saved 13,864 instructions per write. |
| Before vs after worker-local (25 samples each) | 12-byte `write` (`linux-probe`, median) | 96,975 -> 23,083 | Saved 73,892 instructions (-76.2%). |

### Concurrent batches and initial binary sizes

In `linux-batch` (release, QEMU 11.1.2 TCG), four simultaneous guests
completed 20,480 checked `getuid` calls with 0 worker-leader messages;
per-guest medians per 256-call batch were 75.5 to 75.6 million virtual
TSC ticks (1 vCPU) and 54.1 to 56.8 million (4 vCPUs). On the initial
release probe build (`docs/status.md`), the test service was 153,488
bytes (38 load pages) and the launcher was 73,136 bytes (18 load pages),
within the 120-page native limit. Pinned BusyBox `1.35.0-musl` is
1,181,592 bytes (291 load pages).

## What was not checked

- **Physical x86-64 hardware (Intel and AMD):** SMAP/SMEP, AMD
  `EFER.FFXSR`, `#XM`, reserved `MXCSR`, real `mov ss` + `TF`,
  non-canonical `iretq`, hardware NMIs in `syscall` stubs, and real
  memory-order contention ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#what-the-emulator-does-not-show),
  [ADR 0059](../adr/0059-threads-thread-local-storage-and-vector-state.md#tests-and-evidence)).
- **KVM and native Linux latency:** Real round-trip latency, single-lock
  SMP contention, and per-CPU queue delay await the performance gate
  ([ADR 0065](../adr/0065-performance-gate.md)).
- **ARM64 (`aarch64`):** Only the EL1 boot canary runs today; user mode,
  MMU, `svc` forwarding, 280-byte `Registers`, `TPIDR_EL0`, and NEON
  `VectorState` are unbuilt.
- **More than one guest thread:** All canary guests are single-threaded.
- **Live `x32`/`int 0x80` guest refusal probes and hosted CI:** `x32`
  and `int 0x80` dispatch refusals are host-tested only, and this report
  used local checks without hosted CI.

## What the second canary must prove before the freeze

1. **Multi-thread `clone`, TLS, and vector state:** Two or more guest
   threads run concurrently on 4 vCPUs, keep distinct `fs_base` and
   x87/SSE values across switches and stops, and route reports cleanly.
2. **Futex ordering and cancellation:** Serialized wait/wake loses no
   wake under 4-vCPU contention, cancelling a shared wait unblocks the
   guest cleanly, and thread exit clears and wakes `clear_child_tid`.
3. **Multi-thread `execve` and ticket renewal:** Failing before sibling
   end leaves the old image running; succeeding ends siblings, renews
   the calling thread's ticket, and fails in-flight copies with the old
   ticket so nothing reaches the new image.
4. **Threaded `fork` with COW and `VectorState`:** A child forked from a
   multi-threaded parent snapshots private pages consistently, keeps
   shared mappings shared, and receives parent registers, TLS base, and
   x87/SSE state.
5. **File-backed paging, truncation, and W^X:** An absent page supplied
   by a test pager completes a guest load and a ticket copy, a shrunk or
   unavailable page reports the agreed distinction without corrupting
   caller vs guest errors, and a RW -> RX transition runs generated code.
6. **Backward-compatibility preservation:** Every new call or opt-in
   flag added for items 1 to 5 leaves existing ABI 1.26 / candidate 2.0
   requests, refusals (`Unsupported`, `AlreadyExists`, `NotFound`,
   `InvalidArgument`, `AccessDenied`), and decoded `FaultReport`/
   `ExitInfo` outputs unchanged for old callers.
