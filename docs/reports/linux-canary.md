# Linux canary gap report

This report records the gaps found while running unmodified static
x86-64 Linux programs on Axiom through a user-space service, and the
mechanisms needed for multi-threaded programs, `fork`, `execve`,
signals, file mappings, `epoll`, and cancellation. The evidence comes
from ABI 1.26, host tests in `system/linux/core`, `elf-check`, and
`process-builder`, and six x86-64 QEMU cases (`linux-probe`,
`linux-applets`, `linux-startup`, `linux-io`, `linux-stop`, and
`linux-batch`) compared against real x86-64 Linux.

## Freeze assessment

**No kernel interface gap was found that blocks an additive path after
the ABI freeze.** Every missing native mechanism for the harder shapes
either already has a reserved slot in `protocols/kernel-abi` or can be
added as a new system call or relaxed refusal without breaking existing
callers.

Two pre-freeze design choices remain worth settling while the interface
is still provisional:

1. **Unavailable pages during ticketed copies.** `fault_memory_read`
   (116) and `fault_memory_write` (117) return `PageUnavailable` (22)
   for both a missing service buffer page and a missing foreign guest
   page (`kernel/src/syscall/fault.rs`, [ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#failures)).
   When pager-backed file mappings arrive, the service must tell a
   guest pager failure apart from a fault in its own buffer. Keeping
   service scratch buffers in non-swappable resident memory resolves
   this without changing existing error codes. Changing the error code
   of calls 116 and 117 for a remote page must happen before the freeze
   if a distinct error code is preferred.
2. **Pairing transferred `Process` and `AddressSpace` handles.**
   `handle_info` reports a process or thread label for `Process` and
   `Thread` handles, and `0` for `AddressSpace`
   (`kernel/src/syscall/messages.rs`, [ADR 0046](../adr/0046-handles-and-messages.md#calls)).
   The Linux service therefore trusts its private launcher channel to
   pair the two handles (`system/linux/server/src/handoff.rs`). Keeping
   that trust boundary or adding a new query call later is additive.
   Populating `HandleInfo.label` on `AddressSpace` handles is cleaner
   before the freeze because ADR 0046 documents `0` for other kinds.

## Gaps

The table groups every gap into three classes:

- **Closed** (10): gaps exposed and closed while building the foreign
  transport and first Linux service.
- **Open** (11): gaps present in the current canary build, either
  intended differences or deferred service and kernel work.
- **Foreseen** (7): gaps expected for the harder Linux shapes before
  and after the ABI freeze.

| Group | Gap and reproducer or test | Linux result | Axiom result | Owner | User consequence | Decision |
| --- | --- | --- | --- | --- | --- | --- |
| Closed | Foreign execution isolation, wide `[0x10000, 2^46 - 4096)` address space, empty handle table, start reports, `int 0x80` forwarding, action 3, and server settlement (`tickets`, `tickets-negative`) | Linux runs user binaries in a wide canonical user space and isolates them from host services. | Before ABI 1.24, processes had a 1 GiB window, native handle tables, and native syscall dispatch. ABI 1.24 added foreign processes with wide limits, empty handle tables, `EVENT_START`, `int 0x80` forwarding, `END_THREAD`, and server settlement after foreign children. | kernel | Static Linux executables could not load at standard x86-64 addresses or be isolated from native syscalls. | Closed by ABI 1.24 (`kernel/src/objects/fault_port.rs`, `kernel/src/process/mod.rs`, [ADR 0050](../adr/0050-exceptions-and-foreign-execution.md)). |
| Closed | x86-64 `syscall` instruction entry (`tickets`, `tickets-negative`, `exceptions`, `cpu-start`) | Standard x86-64 Linux binaries invoke system calls with `syscall`. | Before per-CPU `IA32_LSTAR` stubs, `syscall` raised `#UD` for all processes. Foreign threads now deliver `EVENT_SYSCALL` (`SYSCALL_INSTRUCTION`) with `IA32_FMASK` clearing `TF/IF/DF/IOPL/NT/RF/AC`, while native `syscall` still faults with `#UD`. | kernel | Unmodified x86-64 Linux binaries crashed on their first system call. | Closed in ABI 1.24 (`kernel/src/arch/x86_64/entry.rs`, [ADR 0050](../adr/0050-exceptions-and-foreign-execution.md)). |
| Closed | Ticketed cross-process guest memory copies (`tickets`, `tickets-negative`, `linux-probe`, `linux-io`) | The Linux kernel reads and writes caller paths, buffers, and wire records directly during a system call. | Before ABI 1.25, a fault receiver had no way to copy bytes to or from a stopped foreign process without shared memory aliases. ABI 1.25 added `fault_memory_read` (116) and `fault_memory_write` (117) for 1 to 8,192 bytes under the live ticket. | kernel | The service could not copy syscall buffers or fixed records in and out of a guest. | Closed by ABI 1.25 (`kernel/src/syscall/fault.rs`, `system/linux/server/src/native.rs`, [ADR 0050](../adr/0050-exceptions-and-foreign-execution.md)). |
| Closed | Asynchronous stop of a running foreign thread and service hold arbitration (`tickets-stop`, `tickets-stop-smp`, `linux-stop`) | Linux can interrupt a spinning or blocked thread for signals, `execve`, or tracing. | Before ABI 1.26, a spinning foreign thread could not be stopped without ending its process. ABI 1.26 added `fault_stop` (118) with peer CPU confirmation and flag 4 (`SATISFIES_REQUEST`). The service added bounded per-caller stop holds. | kernel, service | A running guest thread could not be paused without terminating the process. | Closed by ABI 1.26 and the stop-control service (`kernel/src/syscall/fault.rs`, `system/linux/server/src/control.rs`, [ADR 0066](../adr/0066-linux-service-stop-controls.md)). |
| Closed | Linux static ELF and static PIE validation, load bias, and initial stack/auxv (`linux-startup`, `linux-applets`, `elf-check` and `linux-core` host tests) | Static `ET_EXEC` (BusyBox, 291 load pages) and self-relocating static PIE `ET_DYN` load with a 16-byte-aligned stack, `argv`, `envp`, and `auxv`. | The native loader enforces a 120-page limit, rejects `ET_DYN`, and requires an Axiom ABI note and start record. A separate Linux ELF policy, shared bias-aware segment materializer, and initial stack planner now prepare Linux guests without changing native loading. | service | Linux static binaries and PIEs could not be checked, mapped, or started. | Closed in `system/process/elf-check/src/linux.rs`, `system/process/process-builder/src/segments.rs`, and `system/linux/core/src/start.rs` ([ADR 0064](../adr/0064-forwarding-linux-system-calls.md)). |
| Closed | Three channel round trips per ordinary forwarded syscall (`linux-stop`, `linux-probe`, `linux-batch`) | One kernel entry and return per system call. | The first two-thread service used 25 syscall entries, 6 worker-leader messages, 10 thread switches, and a median of 96,975 TCG instructions for a 12-byte `write`. Worker-local dispatch under one shared lifecycle lock reduced `getuid` to 4 syscall entries and 0 messages, and the 12-byte `write` to 23,083 instructions. | service | Unneeded latency on every ordinary Linux system call. | Closed by worker-local forwarding (`system/linux/server/src/worker.rs`, `control.rs`, [status](../status.md)). |
| Closed | Linear 256-slot scan in `HandleTable::free_slots` on every channel receive (`linux-probe` instruction count, `handle-table` host tests) | Not applicable (native kernel IPC path). | Profiling a 6-byte forwarded `write` found `free_slots` scanning all 256 slots on every zero-handle `channel_receive` (13,884 instructions). Storing a maintained `free` count removed the scan and saved 13,864 instructions per 12-byte forwarded `write`. | kernel | Extra per-IPC overhead for all native and Linux services. | Closed in `kernel/handle-table/src/lib.rs` ([status](../status.md)). |
| Closed | Syscall argument precedence, partial transfers, fixed guards, and deferred page-table charging (`linux-io`, `linux-core` host tests) | Linux checks raw user ranges before EOF/`EISDIR`/zero-length early returns, masks the syscall selector to 32 bits, uses signed 32-bit `getdents64` counts, checks `sendfile` `SSIZE_MAX` before `out_fd`, commits partial mapped prefixes, and reserves fixed `PROT_NONE` guards. | Early host models diverged on these error orders, zero-length `writev` base validation, `getdents64` cursor commit on fatal fallback, and `PROT_NONE` page-table charges. All were corrected to match Alpine 3.23.8 x86-64 Linux. | service | Wrong `errno` values or corrupted file and directory offsets on edge inputs. | Closed in `system/linux/core/src/calls.rs` and `memory.rs`, verified across 273 named measurements in `linux-io` ([behavior matrix](../../tests/compatibility/linux/behavior.md)). |
| Closed | Ambiguous `NotFound` from native VM calls on an ended address space (`linux-probe` `vm-ended` scenario) | Linux tracks process teardown inside the kernel. | `address_space_unmap`, `address_space_protect`, and `address_space_map(MAP_IN_RESERVED)` return `NotFound` for both an ended space and a missing range. `NativeVm` checks `address_space_info` after any native VM error to detect an ended space before settlement. | service | A concurrent guest end during a VM call could be misclassified as ledger drift or `ENOMEM`. | Closed in `system/linux/server/src/native.rs` ([ADR 0064](../adr/0064-forwarding-linux-system-calls.md)). |
| Closed | Stop-notice delivery order and pre-handoff setup failure replies (`linux-stop` `stop-before-first`, `stop-setup-error`, `stop-invalid-control`, `linux-core` host regression) | Not applicable (internal stop-control protocol). | The leader could process a release before delivering a worker's `Held` reply or leave queued stop requests unanswered when setup failed on a full handle table. The leader now drains worker notices before control transitions, ignores early releases, and replies `BeforeHandoff` on setup errors. | service | A caller could see a resumed guest before `Held`, or block when setup failed. | Closed in `system/linux/server/src/control.rs` and `stops.rs` ([ADR 0066](../adr/0066-linux-service-stop-controls.md), [status](../status.md)). |
| Open | No vDSO (`clock_gettime` 228 and `gettimeofday` 96 return `ENOSYS`; `linux-applets` `ls -1 /fixtures`) | Linux maps a vDSO so `ls` reads time without entering the kernel (21 syscalls). | No vDSO is mapped (`AT_SYSINFO_EHDR` absent). Musl falls back to `clock_gettime` and `gettimeofday`, both returning `ENOSYS` (23 syscalls). Output and exit status match. | service | Programs requiring monotonic or wall time fail with `ENOSYS` today, and time lookups trap. | Additive later in Stage 4 (Linux and Server) using existing native `clock_read` and `clock_info` ([behavior matrix](../../tests/compatibility/linux/behavior.md)). |
| Open | `mprotect` across an unmapped hole does not partially protect the mapped prefix (`linux-io` `io-memory`, `tests/compatibility/linux/io.axiom.tsv`) | Returns `ENOMEM` after changing protection on the first mapped page (`read` returns `EFAULT`, byte stays 65). | Preflights full coverage before one native `address_space_protect` call and returns `ENOMEM` with no page changed (`read` returns 1, byte becomes 97). | service, kernel | Programs relying on partial side effects of a failing `mprotect` see unchanged permissions. | Intended difference (all-or-nothing check per [ADR 0045](../adr/0045-memory-objects-and-user-copy.md) and [ADR 0064](../adr/0064-forwarding-linux-system-calls.md); per-span service calls are possible later without kernel changes). |
| Open | `writev` aggregate above `SSIZE_MAX` with first vector outside user memory (`linux-io` `io-partial`, `tests/compatibility/linux/io.axiom.tsv`) | Returns `EFAULT` (-14) for the invalid user range. | Checks signed vector lengths and aggregate overflow before per-vector range checks, returning `EINVAL` (-22). | service | Different error code when both an invalid aggregate length and an out-of-range vector are supplied together. | Intended difference in the first profile (`tests/compatibility/linux/io.axiom.tsv`, [ADR 0064](../adr/0064-forwarding-linux-system-calls.md)). |
| Open | W+X mappings refused (`EACCES`), write-only and execute-only promoted to RW and RX, and no protection keys (`linux-core` host tests, `behavior.md`) | Linux allows `PROT_WRITE\|PROT_EXEC` and supports PKU (`pkey_*`) on capable CPUs. | Kernel and service refuse W+X (`EACCES`), promote write-only to RW and execute-only to RX, and return `ENOSYS` for `pkey_*`. | kernel, service | Programs requiring simultaneous W+X pages or protection keys fail. | Intended difference (W^X is a core Axiom invariant in [ADR 0045](../adr/0045-memory-objects-and-user-copy.md); JITs write RW then `mprotect` to RX). |
| Open | No Linux signal delivery (`linux-io` `io-fault`, `behavior.md`) | Terminates with `SIGSEGV` (`SEGV_MAPERR` at `0x18000000`) and allows user handlers via `rt_sigaction`. | Service observes the native fault report at `0x18000000`, ends the guest, and encodes the matching fault frame without signal delivery. | service | Programs cannot install or catch Linux signals yet. | Additive later in Stage 4 (Linux and Server), with additive kernel `VectorState` calls in Stage 2 (Service boundary). |
| Open | Read-only RAM fixture tree, `BoundedSink` capture, and narrow file/syscall profile (`linux-applets`, `linux-io`, `linux-core` host tests, `behavior.md`) | Writable filesystems, pipes, TTYs, `open(O_PATH)`, access mode 3, explicit-offset `sendfile`, full `fcntl`/`ioctl`, GS `arch_prctl`, and other syscalls. | `FixtureTree` is read-only (`EROFS`), `BoundedSink` returns `ENOSPC` when full, `O_PATH`/mode 3/non-null `sendfile` offset/GS `arch_prctl`/extra `fcntl` return `EINVAL`, `ioctl` returns `ENOTTY`, and unimplemented calls return `ENOSYS`. | service | Only read-only single-process applets and probes run; writable files, pipes, sockets, and TTYs are absent. | Additive later in Stage 4 (Linux and Server) by replacing `FileProvider` and `ByteSink` with granted native services and expanding dispatch. |
| Open | `HandleInfo.label` is `0` for `AddressSpace` (`system/linux/server/src/handoff.rs`, `kernel/src/syscall/messages.rs`) | Single kernel owns process and address space together. | `handle_info` reports labels for `Process` and `Thread` handles but `0` for `AddressSpace`. The service trusts its private launcher channel to pair them. | kernel | None with a trusted launcher; a service cannot verify an arbitrary `AddressSpace` handle's owner from the kernel alone. | Pre-freeze choice in Stage 2 (Service boundary): keep launcher trust, populate `HandleInfo.label` before the freeze, or add an additive query later. |
| Open | Foreign-process creation authority is a boot-time kernel allowlist (`kernel/src/process/mod.rs`, `tickets-negative`, ADR 0050) | Any Linux process can call `fork` or `clone`. | Only named kernel-started test binaries hold `can_create_foreign`; it is never inherited. A launcher-started or restarted service cannot create foreign children. | kernel | Production Linux services cannot spawn child processes until job policies exist. | Additive later in Stage 2 (Service boundary: Jobs and quotas, [ADR 0048](../adr/0048-jobs-and-quotas.md) policy bit 1 via existing `ProcessRequest.job`). |
| Open | Fixed pre-job kernel limits: 32 user threads, 16 threads/process, 32 unsettled processes, 256 handles/process, 1,024 objects, 256 ranges and 515 page tables/space (`linux-batch`, ADR 0064) | Scales dynamically with available memory and resource limits. | Four concurrent single-thread guests fit; 16 guests exceed both thread limits (34 stack slots, 17 service threads). | kernel | Bounds concurrent Linux processes, threads, open handles, and virtual memory regions. | Additive later in Stage 2 (Service boundary: Jobs and quotas replace fixed limits without changing ABI layouts, [ADR 0045](../adr/0045-memory-objects-and-user-copy.md), [ADR 0048](../adr/0048-jobs-and-quotas.md)). |
| Open | Unverified live `x32` and `int 0x80` guest refusal probes and unenforced `PT_GNU_RELRO` (`elf-check`, `linux-core` host tests, `behavior.md`) | Dynamic loader or musl protects `PT_GNU_RELRO` read-only; `x32` and `int 0x80` follow kernel config. | `linux-core` rejects `x32` and `int 0x80` with `ENOSYS` in host tests, and `linux-io` tests high selector bits and unknown syscall `0x3fff` on QEMU. Live `x32`/`int 0x80` probes and launcher RELRO enforcement are not built yet. | service | Static PIEs rely on musl to issue `mprotect` for RELRO; `x32`/`int 0x80` refusal lacks a live guest probe. | Additive later in Stage 2 (second canary probes) and Stage 4 (dynamic linking). |
| Open | Native worker thread cannot be killed from outside; direct `thread_exit` retains stack until service exit (`linux-probe` `join-worker`, ADR 0059, `docs/ARCHITECTURE.md`) | Not applicable (internal service runtime contract). | Axiom ends the whole process on a thread fault or panic and provides no per-thread kill call. A worker returning normally frees its stack on join; a direct `thread_exit` keeps its stack until process end. | kernel, runtime | A worker stuck outside a guest-cancellable native call cannot be terminated alone without restarting the service. | Intended difference ([ADR 0059](../adr/0059-threads-thread-local-storage-and-vector-state.md)); services avoid unbounded non-cancellable waits. |
| Foreseen | Multi-thread guests (`clone`, per-thread TLS, `exit` vs `exit_group`, thread-level stop routing, `futex`) | Multiple threads share an address space, each with its own TLS, TID, stack, and futex waits. | Kernel already supports `thread_create`/`thread_start` on running foreign processes, `Registers.fs_base`/`gs_base`, `END_THREAD`, and `fault_stop`. Service is single-thread only. Per-thread `fault_bind` (`Unsupported`), atomic 4-byte `fault_memory_read` guarantee, and combined answer-and-receive do not exist yet. | service, kernel | Multi-threaded Linux programs cannot run yet. | Additive later in Stage 2 (Service boundary, second canary) and Stage 4 (Linux and Server); see mechanism table below. |
| Foreseen | `fork` (copy-on-write snapshot, shared mappings, child register and vector state copy, creation permission) | Child starts with COW private mappings, shared mappings kept shared, and an exact copy of parent registers, TLS base, and x87/SSE state. | Copying `Registers` to a child's `EVENT_START` works today (`tickets`). COW memory objects (`kind=2`), `VectorState` read/write syscalls, and job-policy foreign creation do not exist yet. | kernel, service | Linux programs cannot `fork` yet. | Additive later in Stage 2 (Service boundary: Jobs, COW paging, `VectorState` calls, second canary) and Stage 4 (Linux and Server); see mechanism table below. |
| Foreseen | `execve` (stop and end sibling threads, renew calling thread ticket, replace address space, dynamic linker) | Replaces the image atomically after ending sibling threads; no stale copy or thread survives into the new image. | `fault_stop`, `END_THREAD`, ticket renewal (`fault_stop` + `RESUME` voiding old tickets and waking blocked copies), and `address_space_unmap`/`map` all exist today. Multi-thread orchestration and `PT_INTERP` dynamic linking are not built yet. | service | Linux programs cannot `execve` or run dynamically linked binaries yet. | Additive later in Stage 2 (Service boundary, second canary exercises multi-thread `execve` and ticket renewal) and Stage 4 (dynamic linking); no kernel ABI break. |
| Foreseen | Signals (`rt_sigaction`, `rt_sigreturn`, async delivery, fault-to-signal mapping, `SIGBUS`) | Kernel builds `rt_sigframe` with general and x87/SSE registers on the guest stack and restores them on `rt_sigreturn`. | `fault_stop`, `FaultReport` (all 8 classes and 5 memory causes), `Registers`, and `fault_memory_read`/`write` exist today. `VectorState` read/write syscalls do not exist yet. | service, kernel | Linux programs cannot catch or return from signals yet. | Additive later in Stage 2 (`VectorState` syscalls before freeze) and Stage 4 (Linux and Server); see mechanism table below. |
| Foreseen | File-backed mappings (`mmap` file private/shared, pager faults, truncation races, multi-page `MAP_FIXED` replacement) | Pages fault in on demand from files, truncation raises `SIGBUS`, and `MAP_FIXED` atomically replaces overlapping mappings. | Pager-backed memory objects (`kind=3`), pager protocol, and single-call atomic `MAP_FIXED` replacement do not exist yet. `PageUnavailable` on ticketed copies does not separate caller vs guest pages. | kernel, service | File-backed `mmap`, shared file mappings, and general fixed replacement are unavailable. | Additive later in Stage 2 (Service boundary: file-backed paging and second canary before freeze) and Stage 4 (Linux and Server); settle `PageUnavailable` before freeze. |
| Foreseen | `epoll` (multiplexing files, pipes, sockets, timers, eventfds) | Scales to many descriptors with level-triggered, edge-triggered, and one-shot readiness. | Native `WaitSet` with `ONCE` and `TIMER` exists today (1,024 entries/set, 2,048/process, 8,192 system-wide). Quota-backed scaling and service-side `epoll` dispatch do not exist yet. | service, kernel | Event-driven Linux servers (such as nginx and PostgreSQL) cannot use `epoll` yet. | Additive later in Stage 2 (quota-backed `WaitSet` limits) and Stage 4 (Linux sockets and event interfaces); no kernel ABI break. |
| Foreseen | Cancellation (interrupting blocked guest syscalls, page waits, ticket copies, and downstream service waits) | Signals, `execve`, `exit_group`, and timeouts promptly cancel blocked waits (`EINTR`) and in-flight copies. | `fault_stop` wakes guest mapping-change waits (`tickets-stop-smp`), voiding a ticket wakes blocked `fault_memory_read`/`write` (`tickets-negative`), and `WaitSet` wake channels plus `atomic_wake` wake blocked service workers. `channel_call` has no external cancel call, so cancellable service paths use `channel_send` plus `WaitSet`. | service, kernel | Blocked guest waits cannot be interrupted by signals yet. | Additive later in Stage 2 (second canary tests shared-wait and copy cancellation) and Stage 4 (Linux and Server); no kernel ABI break. |

## Native mechanisms for the harder shapes

Every native mechanism needed for the seven foreseen shapes is checked
below against `protocols/kernel-abi/src/` and `kernel/src/`.

| Shape | Native mechanism | Exists today? | Breaks interface if added later? | How we know |
| --- | --- | --- | --- | --- |
| Threads | Create and start threads in a running foreign process, `fs_base`/`gs_base`, `END_THREAD` | Yes | No (built) | `kernel/src/syscall/threads.rs`, `protocols/kernel-abi/src/arch/x86_64.rs`, `tickets` and `tickets-negative` in ABI 1.24. |
| Threads | Per-thread foreign fault ports (`fault_bind` on a foreign thread) | No (`Unsupported`) | No (additive) | Lifting `Unsupported` for a foreign thread bound to another port of the same serving process adds behavior without breaking callers ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#what-stays-open-for-the-linux-service)). One port per process already routes by `FaultReport.thread`. |
| Threads | Combined answer-and-receive call | No | No (additive) | Separate new syscall number; existing `fault_answer`, `wait_set_wait`, and `fault_receive` stay unchanged ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#what-stays-open-for-the-linux-service), [ADR 0064](../adr/0064-forwarding-linux-system-calls.md#routing-and-ownership)). |
| Threads | Atomic 32-bit guest word load for multi-CPU `futex` | No (4-byte `fault_memory_read` reads 4 bytes via `AtomicU8`) | No (additive) | `kernel/src/arch/x86_64/paging/user_bytes.rs` uses `AtomicU8` for lengths under 8 bytes while `load_u32` exists beside it. Strengthening aligned 4-byte copies or adding an atomic remote word call breaks no caller. |
| `fork` | Copy-on-write memory objects (`kind=2`) | No | No (additive) | `protocols/kernel-abi/src/memory.rs` reserves `kind = 2` in `MemoryInfo`/`RegionInfo`; new creation call produces a `MemoryRegion` handle accepted by existing mapping calls ([ADR 0045](../adr/0045-memory-objects-and-user-copy.md#memory-objects)). |
| `fork`, signals | Read and write saved x87/SSE `VectorState` of a stopped thread | Record exists, calls do not | No (additive) | `abi::arch::x86_64::VectorState` (576 bytes, self-versioned with `size`, `format`, `components`) is already separate from `Registers` in `protocols/kernel-abi/src/arch/x86_64.rs` ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#what-stays-open-for-the-linux-service), [ADR 0059](../adr/0059-threads-thread-local-storage-and-vector-state.md#the-stored-format)). |
| `fork` | Job policy for foreign process creation and quota-backed limits | No (boot allowlist and fixed limits) | No (additive) | `ProcessRequest.job` is already reserved at offset 0 of the 64-byte record (`protocols/kernel-abi/src/process_control.rs`, [ADR 0048](../adr/0048-jobs-and-quotas.md), [ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#limits-until-jobs-exist)). Kernel caps are not fixed ABI layouts. |
| `execve`, signals, cancellation | Stop running or blocked foreign thread (`fault_stop`) and renew ticket (`fault_stop` + `RESUME`) | Yes | No (built) | `kernel/src/syscall/fault.rs`, `kernel/src/objects/fault_port.rs`, `tickets-stop`, `tickets-stop-smp`, and `linux-stop` in ABI 1.26 ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#replacing-the-program)). |
| File mappings | Pager-backed memory objects (`kind=3`) and pager protocol | No | No (additive) | `protocols/kernel-abi/src/memory.rs` reserves `kind = 3` and `MemoryInfo.flags` bit 0; `FaultReport` cause 3 and `AxiomError::PageUnavailable` already exist ([ADR 0045](../adr/0045-memory-objects-and-user-copy.md#memory-objects)). |
| File mappings | Distinguish caller vs guest `PageUnavailable` in `fault_memory_read`/`write` | No (both return code 22) | Changing existing error code post-freeze would break callers; keeping resident scratch or adding a new call is additive | `kernel/src/syscall/fault.rs` and [ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#failures) row 15 return `PageUnavailable` for either side. Settle before the ABI freeze during paging work, or keep service copy scratch non-swappable ([ADR 0045](../adr/0045-memory-objects-and-user-copy.md#pagers-stay-resident)). |
| File mappings | Atomic multi-page `MAP_FIXED` replacement over existing mappings | No (`AlreadyExists` over mapped ranges) | No (additive) | `MapRequest.flags` has 31 unused bits (`protocols/kernel-abi/src/memory.rs`), and [ADR 0045](../adr/0045-memory-objects-and-user-copy.md#what-the-first-version-leaves-out) reserves atomic replacement as an additive flag or call. A service can also retry transient sibling faults under its VM lock. |
| `epoll` | `WaitSet` with `ONCE`, `TIMER`, and channel/process/thread/port/interrupt readiness | Yes (pre-job entry caps) | No (built; raising caps is additive) | `protocols/kernel-abi/src/wait_set.rs`, `kernel/src/syscall/wait_set.rs`, `waitset`, `timers`, `udev-set`, `linux-stop`. `wait_set_create` takes a `u64` capacity, so raising limits with job quotas breaks no caller ([ADR 0061](../adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#wait-sets)). |
| Cancellation | Cancel blocked ticket copy (`fault_memory_read`/`write`) and wake blocked service worker | Yes | No (built) | Voiding a ticket wakes `Event::FaultResume` (`kernel/src/syscall/fault.rs`, `tickets-negative`). Service workers unblock via `WaitSet` wake channels or `atomic_wake` (`linux-stop`, `futex`). Avoid unbounded `channel_call` on cancellable paths; use `channel_send` plus `WaitSet`. |

## Forwarding costs (QEMU TCG only)

All numbers below come from QEMU 11.1.2 TCG software emulation in
release builds on an Apple M2 Pro host ([status](../status.md)). They
measure mechanism counts and emulated instructions only. They do not
measure KVM or physical hardware latency.

### Empty `getuid` cycle (`linux-stop`, release, QEMU 11.1.2 TCG)

| Configuration | Syscall entries | Worker-leader messages | Wake requests | Thread switches | Address-space switches (root loads) | Source |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Before worker-local forwarding (1 vCPU, 2 samples each) | 25 | 6 | 7 | 10 (12 with timer preemption) | 7 (9 with timer preemption) | `docs/status.md` (stop controls and forwarding count) |
| After worker-local forwarding (1 vCPU, 2 samples each) | 4 | 0 | 2 | 3 (2 guest-worker + 1 boot kernel thread) | 3 | `docs/status.md` (worker-local Linux forwarding) |
| After worker-local forwarding (4 vCPUs, 2 samples each) | 4 | 0 | 2 | 4 (2 guest-worker + kernel/idle) | 4 | `docs/status.md` (worker-local Linux forwarding) |

The four syscall entries per ordinary call are the foreign `syscall`
trap, `wait_set_wait`, `fault_receive`, and `fault_answer`.

### Forwarded `write` instruction counts (release, 1 vCPU, QEMU 11.1.2 single-threaded TCG, `-icount shift=0,sleep=off`)

| Stage | Workload | Instructions per forwarded call | Notes |
| --- | --- | ---: | --- |
| Raw kernel forwarding baseline (`tickets`, no Linux service) | Empty `int 0x80` / `syscall` (99 round trips) | 14,902 / 14,913 | 4 kernel entries, 2 thread switches, 2 address-space switches (`docs/status.md`). |
| Initial two-thread service (before free-slot count) | 6-byte `write` (`linux-probe`) / BusyBox `echo` | 103,195 / 104,878 | Whole `echo` run from thread-start trap to settlement: 1,600,952 instructions; start trap to guest entry (`linux-probe`): 248,469 instructions (`docs/status.md`). |
| Initial two-thread service (before free-slot count) | 12-byte `write` (`linux-probe`, 20 steady-state runs) | 106,177 (105,137 first run) | Includes six 256-slot `free_slots` scans per write (`docs/status.md`). |
| After `HandleTable::free_slots` counter | 12-byte `write` (`linux-probe`, 20 steady-state runs) | 92,313 (91,273 first run) | Saved 13,864 instructions per write (`docs/status.md`). |
| Before vs after worker-local forwarding (25 samples each) | 12-byte `write` (`linux-probe`, median) | 96,975 -> 23,083 | Saved 73,892 instructions (-76.2%) (`docs/status.md`). |

### Concurrent guest batches (`linux-batch`, release, QEMU 11.1.2 TCG)

Four simultaneous single-thread guests running in independent services
completed 20,480 checked `getuid` calls (20 batches of 256 calls per
guest) with 0 worker-leader messages on both 1 and 4 vCPUs. Per-guest
batch medians were 75.5 to 75.6 million virtual TSC ticks on 1 vCPU and
54.1 to 56.8 million virtual TSC ticks on 4 vCPUs (`docs/status.md`).

### Binary sizes (release)

- Test Linux service: 153,488 bytes, 38 load pages (native limit: 120
  pages; `docs/status.md`).
- Test Linux launcher: 73,136 bytes, 18 load pages (`docs/status.md`).
- Pinned BusyBox `1.35.0-musl` amd64 ELF: 1,181,592 bytes, 291 load
  pages ([ADR 0064](../adr/0064-forwarding-linux-system-calls.md#loading-and-initialization)).

## What was not checked

- **Physical x86-64 hardware (Intel and AMD):** Not checked. TCG
  emulation does not exercise SMAP/SMEP, `EFER.FFXSR` leaks on AMD,
  `#XM` or reserved `MXCSR` bits, real `mov ss` plus `TF` behavior,
  non-canonical `iretq` differences between vendors, hardware NMIs in
  the first `syscall` stub instructions, or real memory-ordering
  contention ([ADR 0050](../adr/0050-exceptions-and-foreign-execution.md#what-the-emulator-does-not-show),
  [ADR 0059](../adr/0059-threads-thread-local-storage-and-vector-state.md#tests-and-evidence)).
- **KVM and native Linux latency comparison:** Not checked. All cost
  figures are from QEMU TCG. Real round-trip latency, single-lock SMP
  contention, and per-CPU queue delay wait for the hardware-hypervisor
  performance gate ([ADR 0065](../adr/0065-performance-gate.md)).
- **ARM64 (`aarch64`):** Not checked. The ARM64 canary currently boots
  EL1, prints on PL011, and handles breakpoints and panics
  ([architecture](../ARCHITECTURE.md)). ARM64 user mode, MMU, `svc`
  forwarding, 280-byte `Registers`, `TPIDR_EL0`, NEON `VectorState`,
  and AArch64 Linux binaries are unbuilt.
- **More than one guest thread:** Not checked. All canary guests run
  one thread per guest process (`linux-batch` runs four separate
  single-thread guests in independent services). Multi-thread `clone`,
  shared-port routing, `futex`, thread-only `exit` vs `exit_group`,
  multi-thread `execve`, `fork`, file-backed mappings, signals, dynamic
  linking, and `epoll` are unbuilt and untested.
- **Live `x32` and `int 0x80` refusal probes and hosted CI:** `x32` and
  `int 0x80` refusal in `linux-core` are verified by host tests only
  (while kernel `int 0x80` forwarding is verified by `tickets`).
  Verification for this report used local checks without hosted CI.
