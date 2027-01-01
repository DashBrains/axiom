# ADR 0064: Forwarding Linux system calls

- Status: accepted
- Date: 2026-12-31

## Decision and scope

An ordinary x86-64 ring-3 service runs static musl BusyBox `echo`,
`ls` and `cat` with one thread per guest process and a small RAM tree.
It uses [ADR 0050](0050-exceptions-and-foreign-execution.md) to find
gaps in the native interface before it freezes. The kernel selects
foreign execution before interpreting a syscall number. The launcher
needs explicit authority. An ELF file never selects the mode, and
foreign programs have no native handles. Several guest threads, fork,
file mappings, guest exec, dynamic linking, signals and sockets are
follow-up work.

## Routing and ownership

Use one fault port per guest process and one service worker per guest
thread. The service keeps the receiver and gives its launcher a
`WRITE` copy without `READ`. The test image starts the launcher from
the kernel's foreign-creation allowlist. The launcher creates the guest and first thread, reads the thread's
label, and starts it with a null start pointer. Until the service
accepts the guest, the launcher keeps a process handle with `ADMIN` and
`READ`, and sends the label, a duplicate process handle with the rights
the service needs, and the address-space handle in one handoff. It drops
the thread handle and its port copy. If the handoff fails, the launcher
ends the guest and waits for its settlement before releasing guest
resources. Once the service accepts the guest, the launcher drops its
process handle so the service holds the only one and the last close ends
the guest if the whole service dies. If the launcher dies before sending
the process handle and the handoff channel is drained and closed with no
handle received, the service finalizes the guest run at once (keeping
any earlier cause) without claiming a guest existed or settled. That is
safe because the kernel ends a process on the drop of its last handle,
and releasing the guest's resources closes its fault port, which ends
every guest bound to it so nothing can run on. The service's own
settlement waits for its foreign children, and that is what a supervisor
waits for. Thread handles cannot travel.

Inside the service, the control thread owns the process handle, stops,
replies, revocations, process end, resource release and final outcome.
Its worker receives and answers fault reports, runs handlers and applies
their VM effects and guest copies. Both update one lifecycle. The control
thread retains the state and its effects if the worker returns an error.

Control waits for worker readiness before offering the port. If the
run deadline has already passed, control reports a timeout before the
offer. The control thread receives and validates the handoff before the
worker reads the port.
Compare both report labels with the process handle and the handoff. An
unexpected label fails the run. The initial start report can wait in the
port throughout handoff. The worker receives reports and owns all uses of
the delivered ticket, including its answer. Control and worker share the
one receiver handle. Control retains it through guest settlement and worker
join, so an ordinary worker error leaves the port open for control to
record worker loss. The worker gives its control channel priority when the
port is also readable, and waits again after `Busy`.

The first implementation uses a private version 1 channel. The service
moves a write-only port copy to the launcher. The launcher sends one
40-byte record containing a version tag, the process and thread labels,
entry address and stack pointer. The same message carries a process
handle with `READ | ADMIN` and moves the address-space handle with
`READ | WRITE`. The service drains the full message and refuses a wrong
record size or handle count, then checks kinds, rights, process label,
address-space liveness and register bounds before sending acceptance.
On rejection, control requests an end for every transferred process
handle that grants both `READ` and `ADMIN`. It waits for settlement after
a successful end request. It checks the reported
thread label on the first port report of an accepted run. The launcher
keeps its original process handle until acceptance and ends and waits for
the guest if the handoff fails. Both sides use the private endpoint to
detect peer closure and place a deadline on the handshake.

The worker waits on the port and a notification channel. The leader waits
on the guest, the worker and the other end of the channel. The worker
publishes a handle from `thread_self` so the leader can observe loss
without calling join. Both threads reduce one `GuestLifecycle` under a
short lock. The worker decodes, dispatches and answers ordinary reports
locally. The channel carries a wake for handoff, a released hold or an
effect the other thread owns. The shared state records that effect before
the send. All native calls, channel operations, handlers and waits run
outside the lock. The common cleanup path ends any guest whose settlement
the leader has yet to observe, waits for settlement, closes the channel
and joins the worker before releasing the receiver.

The native process label is available through `handle_info`. The
address-space handle has no process label, so its association with
the process depends on the private launcher channel. The service uses
`fault_stop` for explicit stops through the private control channel of
[ADR 0066](0066-linux-service-stop-controls.md).

The x86-64 decoder takes the number from `rax`, and arguments from
`rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`. Decode field widths per syscall.
Return the signed result or negative errno in `rax` using the saved
post-trap frame. The CPU has changed `rcx` and `r11`. Return `ENOSYS`
for x32 and `int 0x80` as unsupported instruction ABIs. Linux handlers
see a typed call, a guest-memory accessor and an execution disposition.
Transport code owns tickets, registers, cancellation and process control.

| Possible native addition | First programs | Threaded follow-up |
| --- | --- | --- |
| Combined answer and receive | No. Separate calls preserve the outcome of each operation. | Revisit after KVM measurements. A candidate must distinguish a committed answer from a cancelled or failed receive. |
| Port per foreign thread | No. A single-thread guest already has a dedicated port. | Try one receiver routing by label to bounded worker mailboxes. Measure contention and wakeups before adding foreign thread bindings. Preserve ticket ownership and teardown. |
| Read and write saved vector state | No. The kernel preserves a thread's state across stops. | Needed to copy x87, XMM and MXCSR for the threaded fork probe. Test both copied state and stale tickets using ADR 0059's separate `VectorState` record. |

## Stopping and ending

The kernel owns stopped, delivered, running, ended and settled. The
worker answers a delivered ticket at most once. The service owns the
Linux outcome and the pending controls. For a normal guest exit, stage
the low eight status bits and use action 3 for `exit` or `exit_group`.
Report the staged result once, when settlement with native reason 1 code
0 confirms that the answer committed. For a fault,
keep the report and end the process. Compare the abnormal outcome and
fault details in the harness. A CPU-refused return under ADR 0050 E5
can instead end with native reason 2. There is no signal delivery here.

One owner serializes administrative ends because `process_end` also
succeeds on an ended process. A reason of 3 alone cannot identify the
winning caller. An incomplete handoff, lost worker or timeout ends the
guest. A deadline also applies during a handler or an answer. Control
issues the end immediately and can observe settlement before the worker
reports its result. A late result cannot resume the guest. If an exit answer
committed first, native reason 1 code 0 confirms the staged exit. Axiom ends the whole service process when any thread faults or
panics because that thread could hold a shared lock (ADR 0059), and no
native call kills another thread. A worker is therefore lost only at a
point it chooses itself, outside every shared lock: it gives up and
reports loss. Ending the guest interrupts a native call waiting on its
ticket, so the worker returns from the call with an error. The lifecycle
and process handle survive a worker's error return. Service death closes its receivers
and voids tickets. The kernel ends its guests with reason 5 when that
cause wins, and waits for their settlement before settling the service.
An external end or invalid ticket cancels every held or pending request.
Keep the handles needed to observe settlement, then release the worker
and guest resources. The supervisor waits for settlement before
replacing the service.

For one guest thread the leader calls `fault_stop` on the service port
as soon as the worker has verified the labels. Further callers may join
the pending hold until the worker classifies the marked report. The
leader acknowledges each caller separately. It removes canceled or lost
callers by ID and drains queued commands before canceling all remaining
IDs on control peer loss. An empty pending hold stays pending until its
report arrives and can admit another caller without another native stop.

Flag 4 marks the boundary before dispatching the underlying event.
Hold that event until all callers release or cancel, then handle it
normally, including start, syscall, fault or explicit stop. If a
report is already delivered, a new stop opens the next hold and
issues one new kernel request. An older report follows its own
disposition. When an answer resumes the guest, the kernel publishes
the new report before its next instruction. A terminal disposition
or external end fails every outstanding hold promptly. A marked
report with no remaining callers proceeds through its normal handler.
Test these orders with two callers, a competing release and named
four-CPU hooks.

In the threaded follow-up, preserve that order per guest thread at the
router and its worker. Marked reports must keep their event and owner
through mailbox transfer. A threaded `exit` ends only its thread.
`exit_group` selects one outcome and terminates the whole process, so
all its workers cancel pending holds. The router never answers a
worker's ticket.

## Guest memory and mappings

Use ticket copies for every live guest load or store. A nonempty copy
of up to 8,192 bytes costs one entry. ADR 0050 checks the ticket,
ranges and permissions and copies all bytes or none. A wait can be
cancelled by end or answer. Guest access refusal is `EFAULT`, a void
ticket is cancellation, and a bad service scratch buffer fails the
service operation. For short file I/O, copy bounded chunks at page
boundaries and commit offsets or output only for transferred bytes.
Use complete writes for fixed records. Snapshot argument structures
once. Another guest thread can still change bytes between copies.
Serialize VM changes per process and hold no service lock across a
copy that can wait.

Shared aliases would save copy entries after a local map per object
and a later unmap. They would need their own revocation, permission
and fault rules, and still would not freeze the guest's writes.
Use a temporary writable alias only to initialize a new image or stack.
Remove it before running the guest.

Keep addresses below `2^46` for the guest and the high user half free
for a future restricted transport. Use `address_space_info` for the
range from `0x10000` to the reported exclusive end, `2^46 - 4096`.
Place image, heap, mapping area and stack in a compact 1 GiB span.
Promote write-only to RW and execute-only to RX on this x86-64
profile. Preserve `PROT_NONE` and refuse W+X. The profile has no
protection keys.

| Call | Policy and native operation |
| --- | --- |
| `brk` | Track the byte break above the page-rounded image end. Grow with zeroed anonymous objects and shrink by releasing full pages. Keep bytes on pages still retained. A failed change returns the previous break. |
| `mmap` | Support bounded private anonymous maps. Round length up and treat non-fixed address hints as advisory. A one-page fixed none guard uses `address_space_reserve` on a free page or unmap-to-reservation on a mapped page. A guard already reserved as anonymous none stays reserved. Use fresh zeroed backing if later enabled. An invalid descriptor is `EBADF` for a file map, a fixture file without mapping support gives `ENODEV`, and unsupported shared or fixed forms give `EINVAL`. W+X is refused with `EACCES`. |
| `munmap` | Validate start, length and overflow, then walk the ledger and skip holes. Unmap each contiguous mapped or reserved span and update the ledger after each success. A range of holes succeeds. Preflight ledger splits. If the native range limit refuses a later span, return `ENOMEM` and retain already committed removals in the ledger. Record any observable partial update in the matrix. |
| `mprotect` | Protect a mapped span within recorded maximums. Enable a whole anonymous guard with a new object. For mixed mapped and reserved ranges outside this profile, return `ENOMEM`. Preflight full coverage. A hole gives `ENOMEM` without changing any protections. W+X or permissions above policy give `EACCES`. |

Return `EINVAL` for invalid alignments and consumed flag or
protection values as applicable. Bound the ledger and committed
pages. Count retained backing even after a partial unmap and
page tables until settlement. Exhaustion of the service VM budget
is `ENOMEM`. After a failed native VM operation, the owned address-space
handle reports `NotFound` from `address_space_info` as soon as the target
ends. The service classifies that as target end even before settlement.
For a live space, it uses the VM operation's error to distinguish an
ordinary refusal from a broken ledger. Record supported-call policy differences separately
from missing calls. See [ADR 0045](0045-memory-objects-and-user-copy.md)
for map limits and native failure rules.

## Loading and initialization

The pinned BusyBox is static musl x86-64 `ET_EXEC`, 1,181,592 bytes
with 291 load pages and an entry at `0x40111d`. It has no interpreter,
dynamic dependencies or relocations at startup. An owned static musl
PIE probe also tests `ET_DYN` with relative relocations at two biases.
The measured Alpine reference is a static PIE using `DT_RELR`.
Keep that shape in the loader tests without depending on the Alpine
APK. The service supplies mappings and lets musl self-relocate.
For this scope the service does not enforce RELRO on a self-relocator
before it has finished.

Extend `system/process/elf-check` with a Linux policy and checked
load bias. Validate envelope, segment bounds, alignments, entry, page
overlaps and relative relocation ranges. Reject an interpreter,
dependencies, executable stacks, loads without any read, write or execute
permission, W+X segments, and unsupported relocation types. Extend
`system/process/process-builder` with a bias-aware segment materializer
for an already created address space.
Share the current allocation, temporary writable alias, byte copy,
zero tail and final map path. On failure the caller ends the
unpublished process. Native `Image::prepare` keeps its native policy,
start record, grants and entry library.

`system/linux/core` builds the bounded initial stack. Align `rsp` to
16. Write `argc`, argv and envp pointers with their null terminators,
then auxv pairs through `AT_NULL`. Put argument bytes and auxv targets
within the stack and leave a guard page below it. Emit `AT_PHDR`
as bias plus the load's virtual address plus `e_phoff - p_offset`.
The table must start at an 8-byte boundary and fit in the file bytes of
the first load. Check any `PT_PHDR` against the result. Emit `AT_PHENT`,
`AT_PHNUM`, `AT_ENTRY`, `AT_PAGESZ`, `AT_BASE=0`, `AT_FLAGS=0`, `AT_EXECFN`,
the uid and gid
pairs, `AT_SECURE=0` and `AT_RANDOM`. Fill the 16 random bytes through
the native entropy call and fail the start if it fails. Report only
supported hardware features, without FSGSBASE. The first profile
can omit optional hardware capability entries. The vDSO and both
`AT_SYSINFO` forms are absent. Start at the planned entry with zero
segment bases and `rdx=0`. musl sets its TLS with `ARCH_SET_FS`,
which updates the guest's saved base only. The guest copies any
`PT_TLS` template into storage that satisfies its alignment.

The ELF checker now accepts this limited static profile. It checks that
REL, RELA and RELR tables fit in file-backed loads and their write
destinations fit in writable loads. It leaves the tables and target
bytes for the guest. The start planner caps the initial payload at
128 KiB, including pointers and padding, and leaves room below the
stack pointer for the 128-byte red zone. Host fixtures cover the ELF
checks at two biases and the exact initial stack bytes. The test
launcher validates the fixture within a compact 1 GiB window and checks
that the new address space contains that window. It maps the segments
and stack and removes the writable stack alias before starting the
guest. The launcher starts the same owned static PIE at two fixed load
biases (0x400000 and 0x800000). On Linux the kernel chooses each bias.
The probe verifies the entry and program headers against its live load
address, without using absolute addresses in the reference frames.

## Files and crate ownership

`system/linux/core` is a host-tested `no_std` library. It owns Linux
dispatch and record encoding, VM ledger and operation plans, initial
stack and auxv, lifecycle and stop state, and file policy. A
`FileProvider` boundary separates the RAM tree from future native
file operations. Fd slots carry close-on-exec. The open-file description owns
access mode, shared position and directory cursor. Keep VM effects and guest copies
behind narrow boundaries with native and in-memory test implementations.
`system/linux/server` executes native operations and owns their
handles. It returns effects to core so the ledger only records
committed work. Do not duplicate ELF parsing or segment mapping.

The owned probe uses the shared version-1 recipe for its executable
path, arguments, environment and read-only tree. The launcher and test
service read the same executable from the read-only probe volume.
The service uses the checked load plan and known stack and guard ranges
to seed the ledger after it receives the actual native address bounds.
The worker decodes through the core dispatcher and applies the returned
register values and lifecycle disposition. The test entry point captures
output separately by stream and emits frames once the guest settles.

The fixture builds a bounded read-only tree with `/fixtures/hello.txt`,
directories and `/dev/null`. Paths are byte strings in that tree with
rooted `..` and no symlinks. Fd 0 starts on null, and 1 and 2 go to
separate sinks. A console adapter can use a granted native console
as a byte sink. Null reads EOF and discards writes. Report fixture
times, inode identities and uid/gid 0 for the root-run tests.
Linux IDs confer no native authority. The environment follow-up
swaps the RAM provider for operations on granted directories and
real files. Guest paths never resolve against an unrestricted host
or native directory.

## The first calls

The selected fixture ran on Alpine Linux 6.18.60 x86-64 under QEMU
TCG, with stdin null and separate stdout/stderr files. The four runs
made 18 distinct guest syscalls. The Linux launcher exec is excluded.

| Arguments | Linux calls | Axiom calls | Stdout | Stderr and exit |
| --- | ---: | ---: | --- | --- |
| `echo axiom` | 10 | 10 | `axiom\n` | Empty, 0 |
| `ls -1 /fixtures` | 21 | 23 | `hello.txt\n` | Empty, 0 |
| `cat /fixtures/hello.txt /dev/null` | 12 | 12 | `hello from the fixture\n` | Empty, 0 |
| `cat /fixtures/missing` | 6 | 6 | Empty | `cat: can't open '/fixtures/missing': No such file or directory\n`, 1 |

Axiom's release trace records two extra calls in `ls`. The startup
profile has no vDSO. Musl falls back to the raw `clock_gettime`
and `gettimeofday` calls, which this profile returns as `ENOSYS`.
Stdout, stderr and exit frames match Linux. See the
[behavior matrix](../../tests/compatibility/linux/behavior.md) for evidence.

| Call | Observed arguments and service behavior |
| --- | --- |
| `arch_prctl` (158) | `ARCH_SET_FS` with the musl thread pointer. Permit zero or a base below the guest limit, otherwise `EPERM`. `ARCH_GET_FS` copies eight bytes for probes, with `EFAULT` for a bad destination. Other requests return `EINVAL`. |
| `set_tid_address` (218), `getuid` (102) | Store the supplied clear-child-tid word without dereferencing it and return a positive Linux TID. There is no shared-address-space clear/wake in this profile. Return the fixture UID for `getuid`. |
| `brk` (12), `mmap` (9), `munmap` (11) | Echo and ls query and grow the break by 8,192, then replace the first heap page with a fixed 4,096-byte none guard. Their RW anonymous buffers use null hints, fd -1 and offset 0. They map and unmap 4,096 or 8,192 bytes. Apply the mapping rules above. |
| `mprotect` (10) | Owned probe only. Change permissions or enable an anonymous guard as above. |
| `open` (2), `close` (3) | Open readonly with `O_LARGEFILE`, plus `O_DIRECTORY` and `O_CLOEXEC` for ls. Accept inert `O_NOCTTY`, `O_NOFOLLOW`, `O_NONBLOCK` and ignore unknown bits as applicable to raw `open`. Permit write opens of null. Directory writes give `EISDIR`, regular-file writes and creation give `EROFS`. Missing path gives `ENOENT`, wrong path type `ENOTDIR`, bad pointers `EFAULT`, length `ENAMETOOLONG`, and table exhaustion `EMFILE`. Close frees the slot or gives `EBADF`. |
| `read` (0), `write` (1) | Cat reads 4,096 from null and gets EOF. Echo writes six bytes to fd 1, and the missing-path case writes 63 to fd 2. Return the transferred count. Check fd and mode, including for zero lengths. A directory read gives `EISDIR`. A zero-length transfer uses no ticket copy. A first bad data page gives `EFAULT` where bytes are consumed. |
| `writev` (20) | Ls writes lengths 9 and 1 to fd 1. Check fd and count 0 through 1,024. Zero count returns 0 for a writable fd. Snapshot up to 16,384 bytes of descriptors in at most two copies. Reject invalid signed lengths or totals exceeding `SSIZE_MAX` with `EINVAL`, validate every vector's raw user address range (including zero-length bases) with `EFAULT` before writing, skip reading payload bytes for zero-length bases, and cap a valid transfer at `0x7ffff000`. Bad pointers yield `EFAULT` or the committed short count. |
| `stat` (4), `lstat` (6) | `/fixtures` and `/fixtures/hello.txt`. Encode the x86-64 record with zeroed padding and copy it whole. Return `ENOENT` or `EFAULT` where applicable. The fixture has no symlinks. |
| `getdents64` (217) | Fd 3 and count 2,048. Return 80 bytes for dot, dot-dot and hello.txt, then EOF. Return whole aligned records with opaque cookies. Bad fd or type gives `EBADF` or `ENOTDIR`. A too-small buffer gives `EINVAL`. Advance only for records copied. |
| `fcntl` (72), `ioctl` (16) | Accept `F_SETFD, FD_CLOEXEC` and `F_GETFD` for the probe. Unknown fcntl commands give `EINVAL`, and bad fds give `EBADF`. `TIOCGWINSZ` on fd 0 and 1 gives `ENOTTY` without writing the output. |
| `sendfile` (40) | Fd 1 from fd 3, null offset and count 16,777,216. Return 23, then 0, for the regular file. Null input gives `EINVAL`, triggering cat's fallback. Use `EBADF` for unsuitable fd modes and `EINVAL` for unsupported endpoint and explicit-offset shapes so callers can fall back. Advance the input offset by committed bytes and cap count at Linux's maximum. |
| `exit_group` (231), `exit` (60) | Exit-group codes 0 and 1 were observed. A raw thread exit is an owned probe. Apply the end rules. |
| Other syscall numbers | `ENOSYS`. Name the architecture, instruction ABI, number and known Linux name in the matrix. |

The owned I/O probes compare named measurements with x86-64 Linux.
Axiom's `mprotect` checks complete coverage before issuing one native
operation. Linux can protect a prefix before returning `ENOMEM` for
a hole. The comparison lists the two output lines affected by that
policy. It also records the `writev` result when the aggregate exceeds
`SSIZE_MAX` and the first range extends outside user memory. Axiom
validates the aggregate first and returns `EINVAL`. The Linux probe
gets `EFAULT` for the invalid range. For the terminal unmapped write, Linux produces a
`SIGSEGV` with `SEGV_MAPERR`. The Axiom service observes the native
fault and ends the guest. The fixture comparison encodes the observed
address and equivalent diagnosis in either case.

The matrix lives in `tests/compatibility/linux/behavior.md`.
Record fixture, argument class, Linux and Axiom results, evidence and
follow-up, including `execve`, `clone`, `fork` and `futex` until
they arrive. Keep explicit rows for supported calls with narrower
mapping, descriptor, terminal or protection behavior.

## Fixture supply and differential tests

Fetch Docker Official Image `library/busybox:1.35.0-musl` by its
amd64 manifest digest. Use the public OCI HTTPS API with an
anonymous pull token. No Docker client, tag lookup or container is
needed. Verify the manifest and layer digests and extract the single
bounded binary from the layer in scratch. Verify its SHA-256.
Keep the pins in the fixture lock. It is older than seven days.

| Pin | SHA-256 |
| --- | --- |
| amd64 manifest | `e0b2a0f0bbb24966adb038db1fba7f45d25804602b53d901474b21122399962d` |
| Gzip layer | `1f553cf7fa7b057d86820f44fd2889eacc63859abb1588d132dd8c5b37b87dbd` |
| BusyBox ELF | `7aa708d20fc2c6feb57e7f081404e2cf60f48567388c18214b03580d838fb6a9` |

The older manifest remains fetchable even though newer releases exist.
The upstream versioned 1.35.0 download also passed the instruction check,
but has a different ELF and trace. The 1.37.0-musl image is static PIE
and fails the checker on SHA instructions. The rolling Alpine APK
retains no observed superseded revisions. Use its existing trace as
PIE evidence. A registry outage, HTTP 404 or rate limit gets a named
`fixture unavailable` result with a bounded retry policy. It never
becomes a passing comparison. Wrong bytes or behavior fail separately.
Keep required owned probes buildable from provisioned tools so their
execution needs no fixture download.

Keep GPL-2.0-only BusyBox in private machine-local caches or non-exported
job scratch. Keep URLs, hashes, results, recipes and original sources
in Git. Rebuilding BusyBox adds source and toolchain upkeep without
improving the reference comparison. It is outside this plan. Sharing a
cache, image, artifact or release that contains BusyBox is distribution.
Axiom does not distribute it or mirror it. A future distributor would
need the GPLv2 license and exact corresponding source, including
patches, config and build and install scripts under section 3(a), or
another applicable section 3 option. A link to an upstream tarball
alone is insufficient. Public artifacts can contain owned probes and
required notices for linked components.

Put the verified binary, recipe and case list on a private FAT32
fixture disk built with `tools/mkfatdisk`, mounted read-only as
`/disk`. Pass a directory grant to the service. The service reads and
bounds the recipe and stages the guest executable and RAM tree.
The test disk needs no boot archive or RAM filesystem changes.
The [versioned recipe](../../tests/compatibility/linux/README.md#recipe-version-1)
specifies cwd, argv, env, paths, bytes, modes and case order. The same
inputs feed a Linux chroot on Ubuntu 24.04.
Use `LC_ALL=C`, `TZ=UTC`, `PATH=/bin`, fixed umask and separate
redirected streams. In debug and release, run
`tools/test-serial.sh linux-applets linux-startup linux-probe linux-io`.
The applet case starts a fresh guest, launcher and service for each
recipe entry. The serial runner compares the complete frames byte for
byte and the kernel checks baseline resources after each guest. The
host attaches BusyBox only to `linux-applets`. Failed fixture setup fails
that named case, and the runner continues to the other selected cases.
On macOS use the pinned Alpine x86-64 kernel in QEMU TCG. The guest
runs the same recipe and chroot code. An absent reference leg is
incomplete. Use bounded timeouts and
remove temporary fixture disks.

Emit serial lines `LINUX_FRAME case=<id> stream=<out|err|result> seq=<n> hex=<bytes>`.
The fields are exact, hexadecimal is lowercase and even-length,
and each case starts at sequence zero. Hex-encode at most 128 guest
bytes per output line. The final result starts with a one-byte
tag. Tag 0 carries the Linux exit byte, tag 1 the fault record and
tag 2 the transport failure code. The [frame schema](../../tests/compatibility/linux/README.md#frame-version-1)
fixes their widths. The fault record carries a Linux signal, its
`si_code` and the normalized fault address. Reject unknown IDs, duplicate
or out-of-order sequences and absent terminal frames. Service
control messages are private and versioned under
[ADR 0043](0043-service-message-format.md). One setup runs at a time
per handoff channel. Explicit cancellation and peer-close release
outstanding control requests. The runner owns the test deadline.

Build original probes with the pinned Rust toolchain. The write,
startup and I/O probes are freestanding Rust. The startup probe checks stack
alignment and vector order, required auxv values, the live FS base and
the low exit byte of a raw thread exit. The probe checks address and
entropy properties before emitting frames. Linux can supply optional
auxv entries, such as a vDSO, beyond the entries compared by the probe.
Future probes for libc startup use static musl. Compare raw return
words, output bytes and changed memory. Report addresses, TIDs and
fixture-dependent metadata by property.
Cover entry stack and auxv, TLS and static PIE, unknown and raw exit
calls, zero lengths, bad fds and pointers, vector I/O, partial copies,
directory cursors, break changes, mixed unmap, guard replacement,
permissions, terminal faults and cleanup. Do not compare real times
or random bytes. Pin toolchain inputs independently of BusyBox and
keep the original sources and notices.

## Forwarding cost and limits

An ordinary `getuid` takes four call entries over a report cycle. The
guest traps and its worker waits for a report, receives it and answers.
The worker sends zero messages to the leader. Two direct scheduling and
address-space switches suffice for guest and worker. The boot CPU can
schedule the kernel thread in between. `linux-stop` asserts the entries
and message count on one CPU and reports actual switches, root loads
and wake requests. Count extra copies, timer entries and retries
separately. Combining answer and receive could save two entries.

On release QEMU 11.1.2 TCG, the initial two-thread service used 25
syscall entries, six worker-leader messages, seven wake requests, ten
thread switches and seven root loads for one empty `getuid` on one vCPU
(two samples). On a separate 12-byte forwarded `write` workload (25
samples, single-threaded TCG with `-icount shift=0,sleep=off`), it took
a median of 96,975 executed instructions after a maintained handle-table
free-slot count saved 13,864 instructions per write. Moving ordinary
forwarding onto the worker reduced empty `getuid` to four syscall
entries, zero messages and two wake requests, with three switches and
root loads on one vCPU and four of each on four vCPUs, and cut the
12-byte `write` median to 23,083 instructions (TCG only). On the initial
release probe builds, the test service was 153,488 bytes (38 load pages)
and the launcher was 73,136 bytes (18 load pages), both within the
120-page native limit.

The bounded TCG case `linux-batch` runs 20 samples of 256 checked
`getuid` calls per guest and an empty-loop baseline. It reports per-guest
median and p95 in virtual TSC ticks and runs counting in separate boots.
The workload has one or four simultaneous guests with independent
services. Four simultaneous guests completed 20,480 checked calls with
zero worker-leader messages, at per-guest medians of 75.5 to 75.6 million
virtual TSC ticks per 256-call batch on one vCPU and 54.1 to 56.8 million
on four vCPUs (QEMU 11.1.2 TCG only). The measurements apply to the
emulator and host. The KVM gate calls for larger batches, per-CPU queue
delay and a native Linux comparison on the same performance host.

The x86-64 limits are 32 user stack slots of 16 KiB each, at most 264 bytes
per stop record, 16 threads per process, 32 unsettled processes,
1,024 handles per process ([ADR 0068](0068-growing-handle-tables.md)),
2,048 object slots ([ADR 0067](0067-root-job-accounting.md)), 256 ranges
and 515 private page table frames per address space. Wait sets allow
1,024 entries per
set, 2,048 per process, 8,192 total, four per object per process
and 128 watchers on an object. One wait returns at most 64 events.
The kernel has a 4 MiB heap, a 1,024-frame reserve and a 512 MiB
global memory-object cap. The QEMU configuration has 256 MiB RAM.

Assume one service leader and one launcher. Per guest, the service
keeps a port, process, address space, worker join handle, wait set
and two leader-to-worker endpoints, for seven handles.
Fixed service handles are the console, fixture directory, launch
endpoint and runtime's shared own-address-space handle. Count
temporary staging handles separately. The guest thread object
still exists even after the launcher drops its handle.

| Count with one thread per guest | 1 | 4 | 16, arithmetic only |
| --- | ---: | ---: | ---: |
| User stack slots including leader and launcher | 4 | 10 | 34 |
| Service threads including leader | 2 | 5 | 17 |
| Kernel stack capacity taken | 64 KiB | 160 KiB | 544 KiB |
| Stop records, bytes | 992 | 2,480 | 8,432 |
| Unsettled processes including leader's process and launcher | 3 | 6 | 18 |
| Stable service handles for guests | 7 | 28 | 112 |
| Wait sets / entries | 1 / 3 | 4 / 12 | 16 / 48 |
| Guest-related objects at applet peak, estimate | 17 | 68 | 272 |
| Guest pages at applet peak, estimate | 312 | 1,248 | 4,992 |
| Native worker stack and TLS backing, at least | 68 KiB | 272 KiB | 1,088 KiB |
| Committed guest backing cap proposed by the service | 4 MiB | 16 MiB | 64 MiB |
| Guest table frames at kernel maximum | 515 | 2,060 | 8,240 |

The guest estimate includes 291 image pages, 16 stack pages and
five heap and anonymous pages from ls. Compact placement can use
six private tables per guest. Count actual resources and
settlement deltas in the test. Sixteen guests exceed both thread
limits. The first concurrent test admits four.

The native server and launcher each must fit 120 load pages and
the native file limit. Estimate 40 to 70 pages for the server and
8 to 20 for the launcher, based on existing native binaries and
with fixture bytes, output buffers and ledgers allocated at run
time. Measure page-rounded `PT_LOAD` and file sizes in each release
build. The normal image validator remains the gate. If the program
does not fit, inspect segment and symbol sizes, remove unused code
or static buffers from the binary, and remeasure. A remaining
overflow blocks the canary and needs a separate loader-capacity decision.

## What is built and what the evidence changed

All 13 steps of the order of work are complete. Steps 1 to 6 use host
tests and the Linux reference harness (step 6 also runs native
`delegate-spawn` in QEMU). Steps 7 to 12 run the six x86-64 QEMU guest
cases (`linux-probe`, `linux-applets`, `linux-startup`, `linux-io`,
`linux-stop` and `linux-batch`) in debug and release on one and four
vCPUs; the first four compare frames against real x86-64 Linux, and the
last two assert Axiom stop ordering, counts and cleanup. Step 13 is the
[gap report](../reports/linux-canary.md), which records closed, open
and foreseen gaps, TCG measurements and unverified areas (physical
hardware, KVM, ARM64 and multi-thread guests).

Evidence from implementation and differential testing changed the
initial design in six concrete ways:

- **Fixture pin.** Rolling Alpine `busybox-static` dropped superseded
  revisions with HTTP 404, and official `1.37.0-musl` failed
  `tools/check-programs.sh` on SHA instructions. The suite pins Docker
  Official Image `1.35.0-musl` amd64 by manifest digest without Docker
  and tests static PIE startup with an owned freestanding probe.
- **Worker-local ordinary forwarding.** On empty `getuid` (one vCPU),
  the initial three-exchange worker-leader path took 25 syscall entries,
  six messages and ten switches; moving ordinary dispatch onto the
  worker under one `GuestLifecycle` lock cut `getuid` to four entries,
  zero messages and three switches. On the separate 12-byte `write`
  workload, the median fell from 96,975 to 23,083 TCG instructions.
- **Maintained free handle-slot count.** Profiling the forwarded `write`
  showed a 256-slot scan on every channel receive. Maintaining a free
  count in `kernel/handle-table` saved 13,864 instructions per 12-byte
  write.
- **Stop-control protocol and notice order.** Explicit stop controls
  were specified in [ADR 0066](0066-linux-service-stop-controls.md),
  using per-request reply channels, draining worker notices before
  control transitions, and rejecting queued requests with
  `BeforeHandoff` on setup errors.
- **VM failure classification and profile differences.** Because native
  VM calls return `NotFound` for both an ended space and a missing
  range, `NativeVm` queries `address_space_info` on error to detect
  target end before settlement. Differential runs against Alpine
  x86-64 Linux recorded two `mprotect` preflight lines and one `writev`
  aggregate-before-range line in `tests/compatibility/linux/io.axiom.tsv`,
  and two extra `ls` syscalls (`clock_gettime`, `gettimeofday`) from
  the absent vDSO.
- **Deferred native additions and freeze assessment.** The single-thread
  canary found no mechanism that has been shown to require changing a
  frozen interface. Combined answer-and-receive, per-thread foreign
  fault ports, `VectorState` calls and other foreseen mechanisms use
  new calls or explicit opt-ins that preserve existing requests,
  refusals and output. The threaded and paging cases must test those
  paths before the freeze assessment is complete. Two pre-freeze
  choices (`PageUnavailable` on ticketed copies and `HandleInfo.label`
  on `AddressSpace` handles) are recorded in the gap report.

## Order of work

Each row is separately testable and built.

| Step | Paths and check | Prerequisite |
| --- | --- | --- |
| 1. Reference harness (built) | `tests/compatibility/linux/`. Pin OCI bytes and musl tools, define recipe and frame vectors, and verify the Linux comparison and its fail paths. | Host only. |
| 2. Lifecycle model (built) | `system/linux/core` lifecycle module. Test cancellation, marked event dispatch, the next hold, owner loss and terminal settlement. Own core's crate wiring here. | Host only. Parallel with 1. |
| 3. VM model (built) | `system/linux/core` VM module. Fake effects test guards, permissions, split ranges, failure and limits. | Host only, after 2. |
| 4. File and call model (built) | `system/linux/core` files and dispatch. Host-test fixture results and wire records. Probe comparison comes later. | Host only. |
| 5. Start plan (built) | Extend `system/process/elf-check` and core stack planner. Check ELF policies, malformed spans, both PIE biases and auxv. | Host only. |
| 6. Segment materializer (built) | Extend `system/process/process-builder`. Exercise the existing native `delegate-spawn` path and image limits after sharing the segment mapper. | Existing native ABI. |
| 7. Launcher and worker (built) | `system/linux/server`, test launcher, foreign allowlist, build wiring and private handoff. Check start labels and death at both sides of the move. | ADR 0050 step 5a. |
| 8. Copies and VM effects (built) | `system/linux/server` applies core effects and ticket copies. Check invalid pointers, partial I/O and ledger updates after native errors. | ADR 0050 steps 5a and 5c. |
| 9. Applet comparison (built) | `tests/compatibility/linux/` and serial harness. Attach read-only FAT fixture, exercise four applet cases in debug and release, and verify frame parsing. | ADR 0050 steps 5a to 5c. |
| 10. Owned startup probes (built) | `tests/compatibility/linux/`. Compare entry stack, auxv, TLS, two PIE biases and raw exit. | ADR 0050 steps 5a to 5c. |
| 11. Owned I/O and VM probes (built) | `tests/compatibility/linux/`. Compare bad arguments, file records, partial I/O, mmap, unmap and mprotect. Include one terminal fault. | ADR 0050 steps 5a to 5c. |
| 12. Stop and cost cases (built) | `system/linux/server` and test runner. Run four-CPU interleavings, one- and four-guest counts and timing, and verify cleanup. | ADR 0050 step 6 and ADR 0062 scheduling support. |
| 13. Gap report (built) | `docs/reports/linux-canary.md`, `docs/status.md` and `tests/compatibility/linux/behavior.md`. Record reproducer, Linux result, Axiom result, owner, consequence, named test and additive decision or follow-up. Include counts, host settings and unverified checks. | Debug and release evidence. |

## Sources

- [x86-64 psABI](https://gitlab.com/x86-psABIs/x86-64-ABI), [syscall(2)](https://man7.org/linux/man-pages/man2/syscall.2.html), [elf(5)](https://man7.org/linux/man-pages/man5/elf.5.html), [getauxval(3)](https://man7.org/linux/man-pages/man3/getauxval.3.html), and [musl 1.2.6](https://musl.libc.org/releases/musl-1.2.6.tar.gz), especially `crt/rcrt1.c`, `ldso/dlstart.c` and `src/env/`.
- [brk(2)](https://man7.org/linux/man-pages/man2/brk.2.html), [mmap and munmap(2)](https://man7.org/linux/man-pages/man2/mmap.2.html), [mprotect(2)](https://man7.org/linux/man-pages/man2/mprotect.2.html), [arch_prctl(2)](https://man7.org/linux/man-pages/man2/arch_prctl.2.html), and [set_tid_address(2)](https://man7.org/linux/man-pages/man2/set_tid_address.2.html).
- [open(2)](https://man7.org/linux/man-pages/man2/open.2.html), [read(2)](https://man7.org/linux/man-pages/man2/read.2.html), [write(2)](https://man7.org/linux/man-pages/man2/write.2.html), [writev(2)](https://man7.org/linux/man-pages/man2/writev.2.html), [sendfile(2)](https://man7.org/linux/man-pages/man2/sendfile.2.html), [stat(2)](https://man7.org/linux/man-pages/man2/stat.2.html), [getdents(2)](https://man7.org/linux/man-pages/man2/getdents.2.html), [fcntl(2)](https://man7.org/linux/man-pages/man2/fcntl.2.html), [null(4)](https://man7.org/linux/man-pages/man4/null.4.html), and [exit_group(2)](https://man7.org/linux/man-pages/man2/exit_group.2.html).
- [Docker Official BusyBox](https://hub.docker.com/_/busybox), [OCI Distribution API](https://github.com/opencontainers/distribution-spec/blob/main/spec.md), [upstream BusyBox binaries](https://busybox.net/downloads/binaries/), [BusyBox licensing](https://busybox.net/license.html), and [GPL version 2](https://www.gnu.org/licenses/old-licenses/gpl-2.0.html).
