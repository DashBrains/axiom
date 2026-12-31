# Linux behavior matrix

The BusyBox rows use the pinned Docker Official Image
`1.35.0-musl` amd64 executable on Alpine Linux 6.18.60 x86-64
under QEMU TCG. The trace begins after host `execve`. The Ubuntu
reference harness checks applet output and exit status. The
syscall evidence comes from the Alpine trace. The [fixture recipe](applets.recipe) and
[expected frames](applets.expected.frames) specify the four cases.

| Case | Guest calls | Observed Linux output and status |
| --- | ---: | --- |
| `echo axiom` | 10 | Stdout `axiom\n`, exit 0. |
| `ls -1 /fixtures` | 21 | Stdout `hello.txt\n`, exit 0. |
| `cat /fixtures/hello.txt /dev/null` | 12 | Stdout `hello from the fixture\n`, exit 0. |
| `cat /fixtures/missing` | 6 | Stderr `cat: can't open '/fixtures/missing': No such file or directory\n`, exit 1. |

## Measured calls

The instruction ABI is x86-64 `syscall`. Addresses and TIDs below
describe properties of the observed values.

| Linux call | Fixture and arguments | Linux result | Axiom |
| --- | --- | --- | --- |
| `read` (0) | Cat, fd 3 for null, count 4,096 | 0, EOF. | |
| `write` (1) | Echo fd 1, missing file fd 2 | 6 and 63 bytes respectively. | |
| `open` (2) | Cat and ls, `O_RDONLY\|O_LARGEFILE`, with `O_CLOEXEC\|O_DIRECTORY` for ls | Fd 3 on success, `ENOENT` for the missing path. | |
| `close` (3) | Cat and ls close fd 3 | 0. | |
| `stat` (4) | Ls, `/fixtures` | 0, directory mode 0755, uid/gid 0. | |
| `lstat` (6) | Ls, `/fixtures/hello.txt` | 0, regular mode 0644, size 23, uid/gid 0. | |
| `mmap` (9) | Echo and ls, fixed anonymous none heap guard and private RW anonymous buffers of 4,096 or 8,192 bytes | Guard at the requested address. The kernel selects an address for each RW buffer. | |
| `munmap` (11) | Echo and ls, one RW buffer | 0. | |
| `brk` (12) | Echo and ls, query then raise by 8,192 bytes | Previous break on query, requested break on successful growth. | |
| `ioctl` (16) | Ls, `TIOCGWINSZ` on fd 0 and 1 | `ENOTTY`. | |
| `writev` (20) | Ls, fd 1, lengths 9 and 1 | 10 bytes. | |
| `sendfile` (40) | Cat, fd 1 from fd 3, null offset, count 16,777,216 | Regular file gives 23 and then 0. Null input gives `EINVAL` and cat falls back to `read`. | |
| `fcntl` (72) | Ls, fd 3, `F_SETFD` with `FD_CLOEXEC` | 0. | |
| `getuid` (102) | All applets | 0. | |
| `arch_prctl` (158) | All applets, `ARCH_SET_FS` with the musl thread pointer | 0. | |
| `getdents64` (217) | Ls, fd 3, buffer 2,048 | 80 bytes for `.`, `..`, and `hello.txt`, then 0. | |
| `set_tid_address` (218) | All applets, clear-child-tid pointer | Positive TID. | |
| `exit_group` (231) | All applets, status 0 or 1 | Process exits with the given status. | |
| `write` (1), `exit` (60) | Owned `write-exit` probe | Stdout `axiom probe\n`, exit 37. | |

## Other call and argument classes

The manual edge checks ran on 2026-12-31 using Alpine Linux
6.18.60-0-virt x86-64 under QEMU TCG.

| Linux x86-64 syscall or instruction ABI | Arguments and evidence | Linux result | Axiom | Follow-up |
| --- | --- | --- | --- | --- |
| `read` (0), `write` (1), `writev` (20) | Manual edge check, valid zero-length I/O and bad fd with zero vectors | Valid zero-length transfers give 0; bad fd gives `EBADF`; a directory read gives `EISDIR`. Negative signed iovec length gives `EINVAL`; one valid vector larger than the transfer cap is capped at `0x7ffff000`. | | Check guest pointers and partial copies. |
| `open` (2) | Manual edge check, writable null | Open succeeds. | | Check fixture write policy, modes and descriptor exhaustion. |
| `mmap` (9), `mprotect` (10), `munmap` (11) | Manual edge check, write-only, execute-only and W+X permissions, fixed none guard, holes | Linux accepts a write-only map. Both `mprotect(PROT_EXEC)` and `mprotect(PROT_WRITE\|PROT_EXEC)` return 0. A none guard maps and reads zero after enabling read access. Unmap across two spans and a hole succeeds. | | The planned profile promotes execute-only to RX. Exercise protection policy, reserved backing and partial unmap. |
| Protection-key calls | `pkey_alloc`, `pkey_free`, `pkey_mprotect` | The manual edge check did not exercise protection keys. | | The initial profile has no protection keys. |
| `ioctl` (16) | Terminal and device requests beyond the measured `TIOCGWINSZ` | Varies by terminal and command. | | Keep unsupported device behavior explicit. |
| `sendfile` (40) | Manual edge check, explicit offset from a regular file to null | Succeeds for a two-byte transfer. Offset advances from 7 to 9. | | Check explicit-offset fallback and unsuitable descriptor modes. |
| `fcntl` (72) | Commands beyond the measured `F_SETFD` | Varies by command and descriptor. | | Check `F_GETFD` and unsupported commands. |
| `clone` (56), `fork` (57), `execve` (59), `futex` (202) | Known x86-64 numbers outside the first profile | Guest calls unmeasured. | | Compare threaded and guest exec behavior when supported. |
| Unknown x86-64 `syscall` number | No name for an unassigned number | Linux documents `ENOSYS`. | | Add an owned raw syscall probe. |
| x32 `syscall` ABI | x32 number bit set | Kernel configuration and assigned number determine support. | | Check instruction ABI refusal with an owned probe. |
| IA32 `int 0x80` ABI | Instruction selects the 32-bit syscall table | Kernel configuration and assigned number determine support. | | Check instruction ABI refusal with an owned probe. |

See the [planned mapping policies](../../../docs/adr/0064-forwarding-linux-system-calls.md#guest-memory-and-mappings)
for the initial profile. See [syscall(2)](https://man7.org/linux/man-pages/man2/syscall.2.html)
for the instruction ABIs and the behavior of an unimplemented call.
