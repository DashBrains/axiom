# Linux behavior matrix

The BusyBox rows use the pinned Docker Official Image
`1.35.0-musl` amd64 executable on Alpine Linux 6.18.60 x86-64
under QEMU TCG. The trace begins after host `execve`. The Ubuntu
reference harness checks applet output and exit status. The
syscall evidence comes from the Alpine trace. The [fixture recipe](applets.recipe) and
[expected frames](applets.expected.frames) specify the four cases.

| Case | Linux calls | Axiom calls | Observed output and status |
| --- | ---: | ---: | --- |
| `echo axiom` | 10 | 10 | Stdout `axiom\n`, exit 0. |
| `ls -1 /fixtures` | 21 | 23 | Stdout `hello.txt\n`, exit 0. |
| `cat /fixtures/hello.txt /dev/null` | 12 | 12 | Stdout `hello from the fixture\n`, exit 0. |
| `cat /fixtures/missing` | 6 | 6 | Stderr `cat: can't open '/fixtures/missing': No such file or directory\n`, exit 1. |

The `linux-applets` QEMU case compares every stdout, stderr and exit
frame with the Linux reference and checks baseline resources after each
guest settles. The Axiom call counts come from a release boot on
QEMU 11.1.2 with one x86-64 vCPU and TCG instruction counting.
This profile has no vDSO, so musl's time lookup in `ls` issues
`clock_gettime` (228) and falls back to `gettimeofday` (96).
Axiom's dispatcher returns `ENOSYS` for both. Linux's vDSO supplies
the time without a syscall. [Linux vDSO](https://man7.org/linux/man-pages/man7/vdso.7.html)
and [musl clock fallback](https://raw.githubusercontent.com/ifduyue/musl/v1.2.3/src/time/clock_gettime.c).

## Startup probes

The freestanding [startup probe](probes/startup.rs) ran in the Alpine
x86-64 reference guest and in Axiom. The [startup frames](startup.expected.frames)
report properties at the point of observation.

| Property | Observed Linux and Axiom result |
| --- | --- |
| Entry stack | The stack pointer is 16-byte aligned, `rdx` is zero and `argc` is 3. The argv and environment pointers name the recipe strings in order, with a null terminator after each vector. |
| Auxiliary vector | The program-header records and entry agree with the mapped ELF. Page size is 4,096. The base, flags, user and group IDs and secure value are zero. The stack contains the executable name and 16 random bytes disjoint from the argument, environment and executable strings, with at least one nonzero byte. The vector ends with a zero `AT_NULL` value. |
| FS base | The base starts at zero. `ARCH_SET_FS` installs the test address. Both `ARCH_GET_FS` and a direct load using FS observe it. A second `ARCH_GET_FS` confirms that clearing the base restores zero. |
| Static PIE | The entry and program headers agree with the live bias. Axiom runs the same image at 0x400000 and 0x800000. The first live stdout buffer addresses are 4 MiB apart. Linux selects its own addresses. |
| Raw thread exit (60) | Argument `0x1234a5` yields exit status 165. |

## I/O and memory probes

The [I/O recipe](io.recipe) runs four fresh guests. The owned [probe
source](probes/io.rs) reports named results for raw x86-64 syscalls.
The [Linux frames](io.expected.frames) record Alpine 3.23.8 x86-64
under QEMU. The [Axiom differences](io.axiom.tsv) list the exact stdout
lines affected by the protection and vector validation policies.

| Case | Observed Linux and Axiom behavior |
| --- | --- |
| `io-files` | Raw negative return values expose descriptor, access mode, pointer, length, flag and path error precedence. The probe checks relative and rooted paths, descriptor reuse, and close-on-exec flags. It compares stable mode, padding, link count, device number and file size bytes. Repeating each stat call with a complementary buffer verifies that the full record is written, including provider-dependent fields whose values stay out of the frames. |
| `io-partial` | A read into an unmapped page stops after four bytes and the next read resumes at the committed offset. Scalar and vector writes emit only their mapped prefix. The vector checks verify rejection before output when a later descriptor has an invalid length or address. A directory read across a hole returns one whole record. The next read returns the other records, which the probe compares independently of directory order. The probe checks `sendfile` fallback, both output streams, EOF and a read that crosses the guest copy limit. |
| `io-partial`, oversized `writev` aggregate | The first vector extends outside user memory and the total exceeds `SSIZE_MAX`. Linux returns `EFAULT` for the range. Axiom validates the signed lengths and aggregate first and returns `EINVAL`. |
| `io-memory` | Growing and shrinking the break retains the first page and discards the released page. Anonymous maps start zero-filled, and unmapping the middle page leaves both neighboring pages intact. Protection changes span adjacent mappings, split an individual mapping and preserve its contents. Fixed none guards can reserve a free page, replace a mapped page, or stay reserved across a repeated call. Enabling a fixed guard gives zeroed backing. A mixed unmap removes both the reservation and its mapped neighbors. |
| `io-memory`, protection across a hole | Both return `ENOMEM`. Linux already protected the first page, so a subsequent `read` into that page returns `EFAULT` and the byte remains 65. Axiom preflights complete coverage before issuing one native protection operation. The first page stays writable, the read returns 1 and changes the byte to 97. |
| `io-fault` | Linux terminates with `SIGSEGV` and reports `SEGV_MAPERR` at 0x18000000. Axiom reports a terminal guest memory fault for a write without a mapping at the same address and settles the guest. The fixture adapter encodes that diagnosis as the matching frame. This profile has no Linux signal delivery. |

The reference runner reads the child's fault address using
[`PTRACE_GETSIGINFO`](https://man7.org/linux/man-pages/man2/ptrace.2.html).
`SEGV_MAPERR` identifies an unmapped address.
See [sigaction(2)](https://man7.org/linux/man-pages/man2/sigaction.2.html)
and [getdents(2)](https://man7.org/linux/man-pages/man2/getdents.2.html).

## Measured calls

The instruction ABI is x86-64 `syscall`. Addresses and TIDs below
describe properties of the observed values.

| Linux call | Fixture and arguments | Linux result | Axiom |
| --- | --- | --- | --- |
| `read` (0) | Cat, fd 3 for null, count 4,096 | 0, EOF. | `linux-applets` matched output and exit; `linux-io` checked null EOF, regular reads, short reads, and `EFAULT`/`EBADF` returns. |
| `write` (1) | Echo fd 1, missing file fd 2 | 6 and 63 bytes respectively. | `linux-applets` matched exact stdout, stderr, and exit; `linux-io` checked scalar writes, short writes, and `EFAULT`/`EBADF`. |
| `open` (2) | Cat and ls, `O_RDONLY\|O_LARGEFILE`, with `O_CLOEXEC\|O_DIRECTORY` for ls | Fd 3 on success, `ENOENT` for the missing path. | `linux-applets` matched output and exit; `linux-io` checked open flags, `O_CLOEXEC`, lowest-fd reuse, and `ENOENT`/`ENOTDIR`/`EISDIR`/`EFAULT`. |
| `close` (3) | Cat and ls close fd 3 | 0. | `linux-applets` matched output and exit; `linux-io` checked live and closed `close` return values. |
| `stat` (4) | Ls, `/fixtures` | 0, directory mode 0755, uid/gid 0. | `linux-applets` matched output and exit; `linux-io` checked all 144 bytes were written and compared selected fields and padding. |
| `lstat` (6) | Ls, `/fixtures/hello.txt` | 0, regular mode 0644, size 23, uid/gid 0. | `linux-applets` matched output and exit; `linux-io` checked all 144 bytes were written and compared selected fields and padding. |
| `mmap` (9) | Echo and ls, fixed anonymous none heap guard and private RW anonymous buffers of 4,096 or 8,192 bytes | Guard at the requested address. The kernel selects an address for each RW buffer. | `linux-applets` matched output and exit; `linux-io` checked anonymous maps, fixed none guard reservation/replacement, and error returns. |
| `munmap` (11) | Echo and ls, one RW buffer | 0. | `linux-applets` matched output and exit; `linux-io` checked middle-page unmap, mixed guard/mapping unmap, and hole handling. |
| `brk` (12) | Echo and ls, query then raise by 8,192 bytes | Previous break on query, requested break on successful growth. | `linux-applets` matched output and exit; `linux-io` checked aligned query, growth, shrink retention, and discarded pages. |
| `ioctl` (16) | Ls, `TIOCGWINSZ` on fd 0 and 1 | `ENOTTY`. | `linux-applets` matched output and exit; `linux-io` checked `ENOTTY` on null and `EBADF` on a bad fd. |
| `writev` (20) | Ls, fd 1, lengths 9 and 1 | 10 bytes. | `linux-applets` matched stdout and exit; `linux-io` checked vector validation, partial writes, and limits (one aggregate-overflow difference in `io.axiom.tsv`). |
| `sendfile` (40) | Cat, fd 1 from fd 3, null offset, count 16,777,216 | Regular file gives 23 and then 0. Null input gives `EINVAL` and cat falls back to `read`. | `linux-applets` matched stdout and exit; `linux-io` checked stdout/stderr transfers, EOF, and `EINVAL` fallback on null and directory sources. |
| `fcntl` (72) | Ls, fd 3, `F_SETFD` with `FD_CLOEXEC` | 0. | `linux-applets` matched output and exit; `linux-io` checked `F_GETFD`, `F_SETFD`, flag masking, and `EINVAL`/`EBADF`. |
| `getuid` (102) | All applets | 0. | `linux-applets` matched output and exit; `linux-io`, `linux-stop`, and `linux-batch` checked return value `0` and ignored arguments. |
| `arch_prctl` (158) | All applets, `ARCH_SET_FS` with the musl thread pointer | 0. | `linux-applets` matched output and exit; `linux-startup` and `linux-io` checked `ARCH_SET_FS`, `ARCH_GET_FS`, live FS loads, and error returns. |
| `getdents64` (217) | Ls, fd 3, buffer 2,048 | 80 bytes for `.`, `..`, and `hello.txt`, then 0. | `linux-applets` matched stdout and exit; `linux-io` checked single-record reads, partial-fault cursor resume, EOF, and error returns on its own directory fixture. |
| `set_tid_address` (218) | All applets, clear-child-tid pointer | Positive TID. | `linux-applets` matched output and exit; `linux-io` checked positive repeated TID without dereferencing the pointer. |
| `exit_group` (231) | All applets, status 0 or 1 | Process exits with the given status. | `linux-applets`, `linux-probe`, and `linux-io` matched exact exit status frames. |
| `clock_gettime` (228), `gettimeofday` (96) | Ls time lookup | The vDSO lookup makes no kernel call in the Linux trace. | Both raw calls return `ENOSYS`. The measured output and status still match. |
| `write` (1), `exit_group` (231) | Owned `write-exit` probe | Reference frames contain stdout `axiom probe\n` and exit 37. | `linux-probe` returns `EFAULT` for an unmapped buffer, then matches the reference frames in debug and release. |

## Other call and argument classes

The manual edge checks ran on 2026-12-31 using Alpine Linux
6.18.60-0-virt x86-64 under QEMU TCG.

| Linux x86-64 syscall or instruction ABI | Arguments and evidence | Linux result | Axiom | Follow-up |
| --- | --- | --- | --- | --- |
| `read` (0), `write` (1), `writev` (20) | Manual edge check, valid zero-length I/O, high raw pointers, and bad fd with zero vectors | Valid zero-length transfers give 0; bad fd or mode gives `EBADF` first; raw pointer above user range gives `EFAULT` before EOF, `EISDIR`, null discard, or zero-length return. Negative signed iovec length gives `EINVAL` before vector range checks; a high base in any vector rejects the whole `writev` with `EFAULT` before writing bytes; one valid vector larger than the transfer cap is capped at `0x7ffff000`. | Host model checks fd and mode first, validates raw user ranges arithmetically against the guest ceiling before capping or early returns, checks all signed iovec lengths before vector ranges, and commits only mapped page prefixes. | The owned I/O probes verify whole-vector validation, the raw range refusals, offset advancement and the committed read, write and writev prefixes. |
| `write` (1), `writev` (20) | Bounded output capture sink full | Real files return a short write or `ENOSPC`; pipes block or return `EPIPE`. | `BoundedSink` returns a short write for remaining capacity and `ENOSPC` when full. | Replace `BoundedSink` with a granted native console or pipe `ByteSink` adapter. |
| `open` (2) | Manual edge check, writable null | Open succeeds. | Permits writable opens of `/dev/null`. | Keep `/dev/null` open behavior across native providers. |
| `open` (2) | Write or truncate flags on regular fixture files, `O_CREAT`, or `O_CREAT\|O_DIRECTORY` | Writable filesystems allow writes and creation; read-only filesystems return `EROFS`. `O_CREAT\|O_DIRECTORY` returns `EINVAL` before copying the pathname; `O_CREAT` on an existing directory (including `O_CREAT\|O_EXCL` with a trailing slash) returns `EISDIR`; empty path returns `ENOENT` before `EMFILE`. | Read-only fixture tree matches flag, empty-path, and capacity precedence, returning `EINVAL` for `O_CREAT\|O_DIRECTORY`, `EROFS` for regular-file writes/truncation/creation, `EISDIR` for directory writes/truncation or directory creation, and `EEXIST` for `O_CREAT\|O_EXCL` on an existing entry without a trailing slash. | Swap `FixtureTree` for granted writable directories when writable environments are added. |
| `open` (2) | `O_PATH` flag | Opens a path-only descriptor that allows metadata and path operations and rejects data `read`/`write` with `EBADF`. | Narrow policy refuses `O_PATH` with `EINVAL` before copying the path or checking descriptor capacity. | Add path-only descriptors if a guest workload requires `O_PATH`. |
| `open` (2) | Access mode 3 (`O_ACCMODE == 3`) | Opens a descriptor with neither read nor write data access (returning `EISDIR` on a directory). | Narrow policy refuses access mode 3 with `EINVAL` before copying the path or checking descriptor capacity. | Add non-data open mode if a guest workload requires access mode 3. |
| `mmap` (9), `mprotect` (10), `munmap` (11) | Manual edge check, write-only, execute-only and W+X permissions, fixed none guard, holes | Linux accepts a write-only map. Both `mprotect(PROT_EXEC)` and `mprotect(PROT_WRITE\|PROT_EXEC)` return 0. A none guard maps and reads zero after enabling read access. Unmap across two spans and a hole succeeds. | Host ledger promotes write-only to RW and execute-only to RX, preserves fixed one-page `PROT_NONE` guards with fresh zeroed backing on enable, refuses W+X with `EACCES`, and skips holes on `munmap`. | The owned I/O probe verifies fixed guard reservation, replacement, fresh backing and mixed unmap in a live foreign address space. |
| `mmap` (9) | Non-anonymous file mapping on an open descriptor | Regular files map; unreadable descriptors give `EACCES`; directories and `/dev/null` give `ENODEV`. | Unreadable or invalid descriptors return `EBADF`; readable fixture descriptors return `ENODEV`. | Add file-backed mappings when native memory-object files are supported. |
| Protection-key calls | `pkey_alloc`, `pkey_free`, `pkey_mprotect` | The manual edge check did not exercise protection keys. | Returns `ENOSYS`. | The initial profile has no protection keys. |
| `ioctl` (16) | Terminal and device requests beyond the measured `TIOCGWINSZ` | Returns `EBADF` for invalid descriptors and `ENOTTY` for non-TTY descriptors; terminal commands vary by device. | Checks descriptor validity (`EBADF`) and returns `ENOTTY` for valid non-TTY fixture descriptors without writing to guest memory. | Add TTY or console ioctl handling if terminal mode is added. |
| `sendfile` (40) | Manual edge check, explicit offset, `O_APPEND` output, and count above `SSIZE_MAX` | Explicit offset from a regular file to null transfers bytes and updates `*offset`. `O_APPEND` output gives `EINVAL`. Count above `SSIZE_MAX` gives `EINVAL` after checking `in_fd` and before checking `out_fd`. | Checks `in_fd` and readable mode, then rejects counts above `SSIZE_MAX` with `EINVAL` before checking `out_fd`. Rejects any non-null offset, `O_APPEND` output, or non-regular input with `EINVAL` so callers fall back to `read`/`write`. | Add explicit-offset support if a workload needs it without fallback. |
| `fcntl` (72) | `F_GETFD`, `F_SETFD`, and commands beyond them | `F_GETFD`/`F_SETFD` read and update `FD_CLOEXEC`; Linux also supports `F_DUPFD`, `F_GETFL`, `F_SETFL`, and locks. | Supports `F_GETFD` and `F_SETFD` (masking to `FD_CLOEXEC`); returns `EBADF` for invalid descriptors and `EINVAL` for other commands. | Add `F_GETFL` or `F_DUPFD` when needed by later guests. |
| `arch_prctl` (158) | `ARCH_SET_FS` at or above guest limit, `ARCH_GET_FS`, and GS codes (`ARCH_SET_GS`, `ARCH_GET_GS`) | Linux checks the canonical user ceiling (`EPERM` at or above it), writes the base on `ARCH_GET_FS` (`EFAULT` on bad destination), and supports GS codes. | Permits `0` or addresses below the guest upper bound (`2^46 - 4096`), else `EPERM`; supports `ARCH_GET_FS` (`EFAULT` on bad destination); returns `EINVAL` for GS and unknown codes. | Keep GS codes unsupported unless a guest runtime requires them. |
| `getdents64` (217) | Signed 32-bit count (`UINT32_MAX`), partial fault, and alignment padding | With `UINT32_MAX`, returns `EBADF` on bad fd, `ENOTDIR` on non-directory, `0` at EOF, and `EINVAL` when entries remain. On a partial fault Linux may touch bytes past the last returned record and leave alignment padding untouched. | Interprets count as signed 32-bit (`EBADF`, `ENOTDIR`, `0` at EOF, `EINVAL` when entries remain), copies whole records only, zeros alignment padding, and advances the directory cursor after each copied record. | Keep whole-record copy and zeroed padding for clean guest visibility. |
| `clone` (56), `fork` (57), `execve` (59), `futex` (202) | Known x86-64 numbers outside the first profile | Guest calls unmeasured. | Returns `ENOSYS`. | Compare threaded and guest exec behavior when supported. |
| Unknown x86-64 `syscall` number | No name for an unassigned number; high 32 bits set on a known number | Linux normalizes the selector to the low 32 bits of `rax` and returns `ENOSYS` for unassigned numbers. | Normalizes the selector to the low 32 bits of `rax` before x32 classification and dispatch; unassigned numbers return `ENOSYS`. Verified by `linux-io` (`io-files`) and `linux-core` host tests. | Keep coverage in `linux-io`. |
| x32 `syscall` ABI | x32 number bit set (bit 30) | Kernel configuration and assigned number determine support. | Refuses x32 bit 30 as an unsupported instruction ABI with `ENOSYS`. | Check instruction ABI refusal with an owned probe. |
| IA32 `int 0x80` ABI | Instruction selects the 32-bit syscall table | Kernel configuration and assigned number determine support. | Refuses `int 0x80` as an unsupported instruction ABI with `ENOSYS`. | Check instruction ABI refusal with an owned probe. |

See the [planned mapping policies](../../../docs/adr/0064-forwarding-linux-system-calls.md#guest-memory-and-mappings)
for the initial profile and the [Linux canary gap report](../../../docs/reports/linux-canary.md)
for the complete list of closed, open, and foreseen gaps. See
[syscall(2)](https://man7.org/linux/man-pages/man2/syscall.2.html)
for the instruction ABIs and the behavior of an unimplemented call.
