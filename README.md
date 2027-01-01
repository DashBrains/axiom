# Axiom

[![CI](https://github.com/DashBrains/axiom/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/DashBrains/axiom/actions/workflows/ci.yml)

A small Rust operating-system prototype for x86-64 UEFI under QEMU with a
serial console. The x86-64 kernel mirrors boot diagnostics and panics to
a supported UEFI framebuffer. The ARM64 canary boots Axiom's own UEFI loader on QEMU
`virt` and exercises kernel entry, serial output, exceptions, and panic.
The [architecture](docs/ARCHITECTURE.md) describes
what runs today, and [status](docs/status.md) tracks releases and limitations.
See the [design](docs/DESIGN.md) and [roadmap](docs/roadmap.md) for the path to
1.0, and the [development guide](docs/DEVELOPMENT.md) for the workflow and checks.

Native programs use a 1 GiB address window. Foreign x86-64 processes and wide
test spaces use `[0x10000, 0x3fff_ffff_f000)` with a cap of 515 private page
tables. The kernel waits for every x86-64 CPU that can use a changed address
space to discard its old translations before it reuses frames or grants new
access.

## Host prerequisites

| Tool | Version verified | Notes |
|---|---|---|
| rustup | 1.29.1 | Installs the pinned toolchain automatically from `rust-toolchain.toml` |
| Rust toolchain | `nightly-2026-09-27` (rustc 1.101.0-nightly 75a75c3e0 2026-09-26, cargo 1.101.0-nightly 3d7cf6e93 2026-09-25) | Components: `rust-src`, `llvm-tools-preview`, `rustfmt`, `clippy`; targets: `x86_64-unknown-none`, `aarch64-unknown-none-softfloat`, `aarch64-unknown-uefi` |
| QEMU | 11.1.1 (`qemu-system-x86_64`) | macOS: `brew install qemu`; Debian/Ubuntu: `apt install qemu-system-x86` |
| x86_64 UEFI firmware | edk2 `edk2-x86_64-code.fd` bundled with QEMU 11.1.1 | Linux: `apt install ovmf`; or point `OVMF_CODE` at any OVMF code image |
| ARM64 QEMU and UEFI firmware | QEMU 11.1.2, `edk2-aarch64-code.fd` and `edk2-arm-vars.fd` | macOS: `brew install qemu`. Ubuntu: `apt install qemu-system-arm qemu-efi-aarch64` |
| bash | 3.2+ | For `tools/*.sh` |
| e2fsprogs | 1.47.0 or later | For `tools/ci.sh ext4` and `all` on Linux. On macOS, start Docker to run the tools in Ubuntu. |

Network access is needed on the first build: the `bootloader` crate's build
script fetches and compiles the UEFI bootloader stage from crates.io.

Verified host: macOS (Apple silicon, Darwin 27.2.0). The run script also looks
for x86-64 OVMF at common Linux paths and ARM64 AAVMF at the Ubuntu package
paths.

## Build and run

```sh
tools/run-qemu.sh
```

This builds the kernel for `x86_64-unknown-none` and the programs for
`x86_64-axiom-user` ([target file](runtime/targets/x86_64-axiom-user.json)), with
`core` and `alloc` from the `rust-src` component. It wraps both into a UEFI disk
image at `target/axiom-uefi-debug.img`, and boots it headless in QEMU with
the serial port on your terminal. A 34 MiB FAT32 data volume
(`target/fat-disk.img`, rebuilt by `tools/mkfatdisk` on every run unless
`--keep-disk` is given) is attached as a writable VirtIO block device and
mounted at `/disk`; the kernel writes only to a disk whose serial is
`axiom-data`. Each boot gets a fresh copy of the firmware's variable store
(`OVMF_VARS`, found beside the code image), so the firmware writes no disk. The kernel installs the user programs from
the boot archive in `/bin`, prints `Axiom: booted` and a memory summary,
starts the 100 Hz timer, reads the CMOS clock (`Axiom: clock: … UTC`) and
looks for RDRAND, which the emulated CPU has (`-cpu qemu64,+rdrand`;
`Axiom: entropy: RDRAND`; ADR 0028), and runs the kernel shell, which also serves as the
recovery console:

```text
Axiom 0.8.0
axiom> help
help  echo  clear  mem  uptime  objects  usermode  devices  sector  reboot
axiom> echo hello
hello
axiom>
```

| Command | Behavior |
|---|---|
| `help [command]` | List commands, or describe one |
| `echo <text>` | Print text |
| `clear` | Clear the terminal (ANSI) |
| `mem` | Physical memory statistics (frames in use, free list, user pages, address spaces) and heap usage |
| `uptime` | Timer ticks and seconds since the timer started |
| `objects` | Kernel handle-table statistics (slots in use, count per kind) and live objects |
| `usermode <program> [arguments]` | Start `/bin/<program>` in its own address space with the console and the root directory (`usermode: started`), and report its exit (`usermode: exited with N`). The program owns the console until it exits. One child at a time |
| `devices` | PCI functions (address, vendor:device, class), the block and network devices' state, and MMIO/DMA page counts |
| `sector <n>` | Read one sector of the data disk and show its first 16 bytes (read-only) |
| `reboot` | Reset the machine; QEMU exits because it runs with `-no-reboot` |

On a connected x86-64 display, boot diagnostics fill the upper rows and stop
when those rows are full. A panic writes in the bottom four rows. The screen
can show boot and panic messages without a serial device. Shell input and
output use the serial console.

Lines hold up to 128 characters; backspace and DEL edit, and arrow keys are
ignored. Quit QEMU with `reboot`, or with `Ctrl-A` then `X`.

`usermode sh` starts the user-space shell. It has the builtins `help`,
`echo`, `clear`, and `exit`, and runs any other name from `/bin`. `exit`
returns to the kernel shell:

```text
axiom> usermode sh
usermode: started
axiom> Axiom user shell
axiom$ mkdir /notes
axiom$ write /notes/hello.txt hello
axiom$ cat /notes/hello.txt
hello
axiom$ ls /notes
hello.txt
axiom$ exit

usermode: exited with 0
axiom>
```

| Program | Behavior |
|---|---|
| `sh` | The user shell |
| `ls [path]` | List a directory (directories end in `/`) |
| `cat <path>` | Print a file |
| `write <path> <text>` | Replace a file's contents with the text and a newline |
| `edit [path]` | Edit a file full-screen (see below) |
| `mkdir <path>` | Create a directory |
| `rm <path>` | Remove a file |
| `rmdir <path>` | Remove an empty directory |
| `stat <path>` | Print a node's kind and size |
| `sync` | Make every change on `/disk` durable and mark it cleanly unmounted |
| `wc <path>` | Print a file's lines, words, and bytes, as counted by the running `wcd` service |
| `ping <address> [count]` | Send ICMP echo requests (default 3, at most 10) to a host through the network service, and print each reply |
| `net` | Print the network service's address and DHCP lease, servers, device state, where its identifiers come from (the kernel's entropy source, or predictable without one), frame, DHCP, DNS, and TCP counters, TCP connections, and ARP cache |
| `host <name>` | Look a name's IPv4 address up through the network service (DNS) |
| `nc <host> <port> [text]` | Open a TCP connection through the network service, send the text and a newline, and print what comes back until the peer closes |
| `date` | Print the UTC date and time from the kernel's clock (the CMOS clock read at boot, plus the ticks since) |
| `fetch <url> [file]` | Get an `http://` or `https://` URL through the network service and print the body, or save it to `file`, which it replaces only after a complete response; redirects are reported, not followed. HTTPS is TLS 1.3 with ECDSA (P-256, P-384) and RSA certificates, checked against the trust anchors in `/disk/etc/anchors` (ADR 0029, ADR 0031) |
| `hello` | Print `hello from user mode` and exit with 42 |
| `crash` | Write to an unmapped address; the page fault ends only this program |

Programs run from `sh` get the console and the base directory with `READ`,
`WRITE`, `DUPLICATE`, and `TRANSFER`, so they can pass them on to programs
they start.
When the kernel shell starts, it starts the boot service, `/bin/wcd`
(`Axiom: services: wcd started`; ADR 0021). Programs started by `usermode`,
and by `sh`, get a writer for its connect channel in grant slot 2. `wc`
creates a channel, moves the service end in HELLO, and moves the file
with `READ` in a `channel_call`. Without slot 2 it prints
`wc: no counting service` and exits with status 1. `wcd` serves up to
seven clients at once and disconnects clients that stop reading. Counting
protocol 2.1 adds counts of up to 1 MiB through a read-only shared memory
grant. The service answers ready clients
in turn. Run `tools/test-serial.sh shm` to see that request and
the channel waits for queue space, a message, or a deadline.

The provisional kernel ABI 1.26 offers channels with up to 8,192 bytes
and eight handles per message. Each end has one reader. A message can move
or copy handles with the same or fewer rights, including process handles after
the first start and transferable address-space handles. The receiver sees the direct
sender's process label. `channel_call` sends a request and waits for its
reply until a deadline. Both boot services use these operations. Run
`tools/test-serial.sh msg msg-negative msg-call` to exercise
the message operations through ring 3.

The same ABI lets a program create a stopped process with separate process and
address-space handles. Before starting the first thread, the creator maps
code and a stack and can use `process_install` to move or copy up to eight
handles at a time. `process_end` requests an end, and `process_exit_info`
reads the reason after teardown. Run `tools/test-serial.sh delegate-end delegate-negative`
to check the lifetime rules and create a child through the runtime. The
`process-builder` library loads an ELF byte slice, installs grants, and starts
the child. Run `tools/test-serial.sh delegate-spawn` to exercise it, and
`tools/test-serial.sh delegate-smp` for four-CPU teardown and remote mapping
confirmation.

On x86-64, `device_ports` opens a checked I/O BAR for its running driver.
A process with the serial input grant can hold the receiver through an interrupt
handle and read it with `port_read`. The kernel keeps serial output and takes
input back when the interrupt closes. Only test images hand out the serial
grant. Run `tools/test-serial.sh udev-negative udev-restart` to exercise the
port permissions and handoff.

A program can handle faults of its own threads or of a process it controls.
It binds a fault port to a thread or process. The receiver reads a report with
a single-use ticket and can resume the thread, supply new registers, or pass the
fault outward. If the last handler gives up, the fault ends the process and
`process_exit_info` reports it. Run `tools/test-serial.sh exceptions`
to exercise native faults and their handlers. An authorized program can also
create a foreign process bound to a fault port on x86-64. The foreign process
has no handles and uses the wide address range. Each new thread delivers a start
report, `int 0x80` and `syscall` deliver a system call report instead of
reaching native calls, and answer 3 ends a stopped foreign thread. With a live
ticket, the receiver can read or write up to 8,192 bytes in the stopped foreign
process. Run
`tools/test-serial.sh tickets tickets-negative` to exercise foreign processes.

ABI 1.26 adds `fault_stop`. A fault port receiver can request a new report
from a live foreign thread even when the thread keeps running without a call.
Run `tools/test-serial.sh tickets-stop` for the local cases and
`tools/test-serial.sh tickets-stop-smp` for the cases between CPUs.

`object_wait` waits until one object has one of the conditions that a program
names, or until a deadline. A channel can be readable, writable, or closed. A
process, a thread, and a device can be settled. A fault port can be readable or closed. A process is settled when its threads
have stopped and its handles and memory are gone. The call returns the conditions
that hold and takes nothing.

A wait set does the same for many objects at once. A program adds up to 1,024 entries
for handles of its own to a set, and `wait_set_wait` returns up to 64 events with the keys that
the program chose. Channels, processes, threads, fault ports, the network device, and an assigned device with its
interrupts can be in a set.
`user_runtime::WaitSet` is the type for it. Run `tools/test-serial.sh waitset` to see it with a
service of eight clients and with three threads that share one set.

A set can also have timers, which are due once or at an interval. An event says how many times
the timer was due since the last one. `WaitSet::add_timer` adds one. Run
`tools/test-serial.sh timers` to see timers beside channels and with several threads.

`clock_read` gives the time since boot or the date in nanoseconds, in steps of
10 ms, and `clock_info` describes each clock. Deadlines of the provisional calls
are times of the clock since boot. Run `tools/test-serial.sh clock` to see both.

A program can have up to 16 threads, and all programs together 32. They share the memory
and the handles of the program. Each thread has its own x87 and SSE registers and its
own thread pointer. The programs are compiled to use SSE and SSE2.
`user_runtime::thread::spawn` runs a closure as a thread, with a stack of 64 KiB and its
own copy of the thread-local variables, and `join` returns its value. The programs in
the image still use one thread each. Run `tools/test-serial.sh threads threads-negative`
to exercise the calls through ring 3, and `tools/test-serial.sh thread-program tls` for
the threads of the runtime.

`atomic_wait` lets a thread sleep until another one changes a word in memory and calls
`atomic_wake`. The two threads can be in one program, or in two that share a memory object.
The runtime's `Mutex`, `Condvar`, and `Once` use private words. Dropping a join handle detaches
its thread. The detached thread keeps its handle slot until a later spawn, join, or handle drop
finds it stopped. If its closure returned and the worker released the result, the runtime then
frees its stack. Run `tools/test-serial.sh futex` to exercise the locks and detaching.

With a network device (`tools/run-qemu.sh --net`), the kernel shell also
starts the network service, `/bin/netd` (`Axiom: services: netd started`;
ADR 0024–0026). It holds the kernel's frame handle and runs Ethernet, ARP,
IPv4, ICMP, UDP, TCP, and DHCP and DNS clients in user space. It takes its
address from DHCP. Programs get its connect endpoint in grant slot 3;
`ping`, `net`, `host`, `nc`, and `fetch` are its clients; each TCP
connection is a channel of its own. `--net` also starts
`tools/netpeer`, the test peer at `10.0.2.2`, which leases `10.0.2.15/24`,
serves DNS for `axiom.test`, and serves HTTP on port 80 and HTTPS on port
443 (and a certificate behavior per port from 4431, for the tests: RSA,
P-384, and deep chains among them), with the
repository's test certificates (`tools/netpeer/certs`). It is also the
guest's router, with one host behind it, `far.axiom.test` (`192.0.2.80`;
ADR 0030):

```text
axiom$ ping 10.0.2.2
PING 10.0.2.2: 32 data bytes
32 bytes from 10.0.2.2: seq 1, ttl 64, time 10 ms
32 bytes from 10.0.2.2: seq 2, ttl 64, time 10 ms
32 bytes from 10.0.2.2: seq 3, ttl 64, time 0 ms
--- 10.0.2.2: 3 sent, 3 received
```

Times are whole 10 ms timer ticks. Hosts off `10.0.2.0/24` are reached
through the router DHCP gave (one default route); addresses that are not
hosts (`10.0.2.255`, `127.0.0.1`) have no route.

```text
axiom$ host peer.axiom.test
peer.axiom.test has address 10.0.2.2 (ttl 60 s)
axiom$ host peer.axiom.test
peer.axiom.test has address 10.0.2.2 (cached, ttl 59 s)
axiom$ host nope.axiom.test
host: nope.axiom.test: not found
axiom$ nc peer.axiom.test 7 hello over tcp
hello over tcp
axiom$ nc 10.0.2.2 9999
nc: 10.0.2.2 9999: connection refused
axiom$ fetch http://peer.axiom.test/small.txt
hello from netpeer
axiom$ fetch http://peer.axiom.test/big.bin /disk/big.bin
fetch: saved 20000 bytes to /disk/big.bin
axiom$ fetch http://peer.axiom.test/redirect
fetch: http://peer.axiom.test/redirect: 301 Moved Permanently; redirect to http://peer.axiom.test/small.txt not followed
axiom$ fetch https://peer.axiom.test/small.txt
hello from netpeer
axiom$ fetch https://peer.axiom.test:4432/small.txt
fetch: https://peer.axiom.test:4432/small.txt: the certificate has expired
```

`tools/run-qemu.sh --internet` attaches the NIC to QEMU's user networking
instead (ADR 0030): the real Internet, outbound only, through the host's
sockets, with QEMU's DHCP (router `10.0.2.2`) and DNS forwarder
(`10.0.2.3`). Ping works where the host allows unprivileged ICMP (macOS
does). Every `run-qemu.sh` volume (with `--net`, `--internet`, or
neither) holds Mozilla's root store (from the pinned `webpki-roots`) and
the test roots in `/disk/etc/anchors`, so `fetch https://` works with
public sites (ADR 0031); the tests' volumes hold the test roots only.
The private keys of the test roots are public in this repository, so this
volume is for development. The released image does not include it.
Servers that split a handshake message across records (Meta's) are
refused, as are TLS 1.2-only servers. No test uses it.

```text
axiom$ host example.com
example.com has address 104.20.23.154 (ttl 50 s)
axiom$ ping 1.1.1.1 2
PING 1.1.1.1: 32 data bytes
32 bytes from 1.1.1.1: seq 1, ttl 255, time 10 ms
32 bytes from 1.1.1.1: seq 2, ttl 255, time 20 ms
--- 1.1.1.1: 2 sent, 2 received
axiom$ fetch http://google.com
fetch: http://google.com: 301 Moved Permanently; redirect to http://www.google.com/ not followed
axiom$ fetch https://www.python.org/robots.txt disk/robots.txt
fetch: saved 537 bytes to disk/robots.txt
```

Files outside `/disk` live in memory and are lost at reboot. `/disk` is the
FAT32 volume, and what `sh` writes there persists:

```text
axiom$ write /disk/notes/hello.txt hello
axiom$ sync
axiom$ exit
axiom> reboot
```

Then `tools/run-qemu.sh --keep-disk` boots the same volume, and `cat
/disk/notes/hello.txt` prints `hello`.

`edit /disk/notes/hello.txt` opens the file full-screen (ADR 0019): type to
insert, Enter, Backspace, Delete, arrows, Home/End, and PageUp/PageDown
edit and move; **Ctrl-S** saves, **Ctrl-W** saves under another name,
**Ctrl-Q** quits (twice, if there are unsaved changes), and Ctrl-C cancels
a prompt. It edits ASCII text up to 64 KiB on an 80x24 VT100 terminal. A
save writes a temporary file, renames it over the original, and syncs; if
anything fails (a full disk, an I/O error, a read-only disk), the status
line says which and the buffer is kept. The file is unchanged, unless the
storage fails during or after the rename; then the status line says so. Lookups on the volume ignore case,
but names keep the case they were created with. Every `sh` command leaves
the volume synced. The kernel shell's `reboot` syncs and keeps the disk turn
through reset. A volume left
unsynced (QEMU killed while a file was open for writing) mounts read-only
on the next boot (ADR 0018). On the host, `cargo run -p mkfatdisk --
--list target/fat-disk.img` lists the image with an independent reader,
`--read target/fat-disk.img <path>` prints one file of it, and `--check` runs
the kernel's structural check on it.

Options:

- `tools/run-qemu.sh --release` for an optimized kernel.
- `tools/run-qemu.sh -- <qemu args>` to pass extra arguments to QEMU.
- `tools/run-qemu.sh --keep-disk` to boot the data volume the previous run
  left.
- `tools/run-qemu.sh --net` for the NIC and `netpeer`, or `--internet` for
  the NIC on QEMU's user networking (the real Internet, outbound only).
- For x86-64, `tools/run-qemu.sh` starts four virtual CPUs by default.
  Set `AXIOM_CPUS` to override the count. Axiom schedules user threads on up
  to eight CPUs. The boot CPU also runs the kernel executor.
- For x86-64, set `QEMU`, `OVMF_CODE`, or `OVMF_VARS` to override the
  emulator, firmware code, or variable-store template.
- For ARM64, set `QEMU_AARCH64`, `AAVMF_CODE`, or `AAVMF_VARS` for the
  same overrides.
- `tools/build-image.sh [--arch ARCH] [--release] [--test] [--test-case NAME]` builds the
  image without booting it; `--test` enables the kernel's `qemu-test`
  feature, and `--test-case NAME` enables `test-NAME`.

## Automated QEMU tests

```sh
tools/test-serial.sh                               # all x86-64 cases
tools/test-serial.sh boot panic                    # selected x86-64 cases
tools/test-serial.sh --shard 1/3                   # shard 1 of 3 (x86-64)
tools/test-serial.sh --arch aarch64 boot breakpoint panic
```

ARM64 runs the first three cases in the table. Its images include only the
loader and kernel. The runner uses QEMU `virt-8.2` under TCG, enables
semihosting for the test exit, and writes logs to
`target/test-serial-aarch64-CASE.log`. Run `tools/run-qemu.sh --arch aarch64`
to watch a normal image print its banner and halt. Press Ctrl-A then X to
quit QEMU.

The x86-64 serial cases build test-mode images
(`target/axiom-uefi-debug-test*.img`) and check the serial log
(`target/test-serial-CASE.log`) and QEMU's exit status. The framebuffer cases
capture screen dumps through the monitor and check the decoded text.
The x86-64 cases use four CPUs by default. Set `AXIOM_CPUS=1` to run
on one CPU wherever the case leaves the topology open.
Every case pins QEMU's clock to 2024-02-29 12:00:00 UTC (`-rtc base=…`).

| Case | Expected output | QEMU status |
|---|---|---|
| `boot` | Exactly one `Axiom: booted` on both architectures | 33 (success) |
| `breakpoint` | `EXCEPTION: BREAKPOINT at 0x…`, then `test breakpoint: returned`, on both architectures | 33 |
| `panic` | `KERNEL PANIC at …: intentional test panic` on both architectures | 35 (failure exit) |
| `framebuffer-panic` | A panic interrupts a boot write. The decoded VGA grid shows the partial boot line and the panic in the reserved area. | 0 (monitor quit) |
| `framebuffer-boot` | With `-serial none`, the production image shows the boot banner, memory summary, and shell-service startup in the decoded VGA grid. | 0 (monitor quit) |
| `page-fault` | `KERNEL PANIC at …: EXCEPTION: PAGE FAULT accessing 0xdeadbeef000, …` | 35 |
| `double-fault` | `KERNEL PANIC at …: EXCEPTION: DOUBLE FAULT, …` (stack overflow) | 35 |
| `bad-root` | `KERNEL PANIC at …: switch_root: 0x1001 is not a page-table frame (P7)` | 35 |
| `memory` | `Axiom: memory …`, `test memory: heap ok, …`, `test memory: frames ok, …` | 33 |
| `heap-oom` | `KERNEL PANIC …: memory allocation of N bytes failed` | 35 |
| `timer` | `test timer: N ticks (… ms at 100 Hz), tasks polled A and B times in R rounds, …` | 33 |
| `apic` | Drains inherited interrupts, checks the serial route, and compares timer calibration against both reference clocks. A spurious vector leaves the timer interrupt in service. The guest receives a line from the harness. EDU delivers MSI, and e1000e holds an MSI-X message pending while masked and delivers it on unmask. | 33 |
| `apic-pit` | The local timer uses PIT channel 2 when the power-management reference is skipped. | 33 |
| `apic-no-reference` | Interrupt setup stops with `NoClockReference` when neither reference is available. | 35 |
| `apic-no-acpi` | Interrupt setup stops with `NoAcpiRoot` when no root is passed. | 35 |
| `shell` | Scripted session: `help`, `echo`, backspace/DEL edits, empty line, overlong line, CRLF, unknown command, `mem`, `uptime`, `objects`, `devices`, `sector` (a fixture sector, out of range, usage), `usermode` (usage, an unknown program, then `hello`), `clear`, then `reboot` | 0 (reset) |
| `user` | A ring-3 program writes through `int 0x80` and exits 7; timer ticks are taken in ring 3; the kernel stays responsive | 33 |
| `elf` | `hello` from the boot archive is validated, mapped W^X (checked page by page), run twice (exit 42), and the kernel stays responsive | 33 |
| `elf-malformed` | Six corrupted copies of the real image (bad magic, truncated headers, W+X, outside the window, non-executable entry, `ET_DYN`) are rejected before anything is mapped; three malformed archives install nothing, and a malformed program inside a valid archive is skipped | 33 |
| `abi-version` | 23 checks on `spawn` and the ABI version note, from ring 3, with patched copies of `hello`: this kernel's version runs, and so does the archived 1.0 program with a 1.0 note or with none; the note alone decides how a program finds its handles; `hello` and the archived `hello` of release 0.7.0, which is of version 1.0, run side by side, and every earlier version since 1.1 refuses the first and accepts the second; a later provisional version, the next major version, and major version 0 are `AbiMismatch`, and the console names both versions; a note with flags and a second note are `InvalidImage`; the provisional call numbers are `InvalidArgument` for a program of version 1.0; a refused program creates nothing | 33 |
| `process` | 50 spawn/wait/destroy cycles (clean exit, fault, rejected image) leave frames in use, user pages, address spaces, objects, handles, and ring-0 stacks at baseline; shared kernel half, separate user frames, stale handles and ids, spawn rights | 33 |
| `delegate-end` | Process teardown, waits, the first exit reason, last close, and changes in other address spaces | 33 |
| `delegate-negative` | Delegated process rights, validation order, process limit, fault names, and a runtime-built child | 33 |
| `delegate-spawn` | A ring-3 loader starts an archive image with explicit grants, matches the register and record layout of `spawn`, and releases resources when the creator ends | 33 |
| `delegate-smp` | Four CPUs: three threads of a delegated child write a shared counter across `exit`, a fault, and `process_end` while a hook keeps one thread from stopping (channel stays open until it stops, counter stays 0 through settlement); a ring-3 loader on another CPU unmaps and protects child pages while confirmation is held back (confirming the child root and keeping frames until answered, and returning `NotFound` when the child ends meanwhile). Counts return to baseline after each check | 33 |
| `handles` | `duplicate` (subset, no escalation, needs `DUPLICATE`, unknown bits), `close` (then double close and write fail), and `yield` from ring 3; references back to baseline | 33 |
| `sched` | A spinning program does not freeze the kernel (a kernel task keeps being polled, the ELF program runs beside it); two spinners are both charged ticks and both finish; a sleeper beside a spinner is switched in at most 3 times; `read` validation; programs that calculate with SSE and x87 finish; AVX, `xgetbv`, and `rdfsbase` → #UD contained; kills of runnable and blocked threads and every exit return counts to baseline | 33 |
| `fpu-preempt` | Two boots, on the default CPU and on `-cpu max`, 10 checks each. Programs load a pattern into all x87 and XMM registers and both control registers, and compare it while the kernel switches each of them in 50 times: two programs side by side, and one beside the kernel thread, whose saved registers are checked as well; a program finds its registers unchanged after a `sleep` and after a `yield`, with another program run in between; a program in a used slot starts in the initial state; a pending x87 error ends only the program that caused it; segment selectors and bases do not reach the next program, also when one program is switched directly to another; AVX, `xgetbv`, and `rdfsbase` are contained; the control registers have their settings; counts at baseline | 33, then 33 |
| `input` | Interactive: a thread blocked in `read` has 0 switch-ins over 20 quiet ticks, then receives `xyz\n` (`got: xyz`, exit 4) while the shell runs beside it and leaves the input alone; the shell then runs `echo shell` and `reboot` | 0 (reset) |
| `serial-input` | COM1 delivery epochs, competing console producers, line errors across reads and handoffs, receive rearm, wake without a tick, and panic with the receiver held. | 33, 35 |
| `fs` | Through a ring-3 syscall proxy holding a delegated root directory: `mkdir`, create, 9,000 bytes written in 1,000-byte writes across page and block boundaries, seek and identical read-back, truncate down and up, a zero-filled hole, `readdir` in name order, append, shared offsets between duplicates, rename, unlink while open, and close; each open-file description is reclaimed with its last handle, and counts return to baseline | 33 |
| `fs-negative` | 67 checks: rights (read-only directory and file handles, reduced duplicates, no `ADMIN`), kind misuse (`WrongKind`, `NotDirectory`, `IsDirectory`, `NotEmpty`, `AlreadyExists`), invalid paths (NUL, bad UTF-8, control characters, `..` escape, too long or deep) and pointers, and exhaustion of directory entries, nodes, file size, the data budget, and the handle table, each leaving the tree unchanged | 33 |
| `spawn` | 127 checks, through a ring-3 syscall proxy acting as a user parent: `/bin` programs run with arguments and report their status; `crash` is contained; a child holds exactly its grants, and rights never grow; malformed requests and non-program files are refused with nothing built; 30 spawn/wait cycles and a scripted `sh` running 20 programs leak nothing; closing a child's handle, or destroying its parent, kills it; running out of threads is `OutOfMemory`; the registers and each byte of the start record of a new program, and the registers of an archived 1.0 program, for up to four grants and arguments of 0 to 256 bytes, also bytes that are no text; only zeros above the record; a damaged start record or a wrong address for it ends the program with 101; a start that lacks an object, a frame, a kernel stack, or a handle slot at any step leaves nothing, not even heap memory; lines typed ahead of `usermode sh` reach `sh`, not the kernel shell | 33 |
| `fat` | 44 checks on the read-only FAT32 volume at `/disk`, from ring 3: the root lists the fixture in disk order; `big.bin` (196 clusters) and a fragmented file read back exactly in 1,000-byte syscalls (at most 3 block requests each); windows across cluster boundaries; case-insensitive lookup, the 8.3 alias of an over-long name, and a `/disk` base handle that cannot climb out; every mutation `Unsupported`; the mount point cannot be removed or renamed; `/disk/bin/hello` spawns; a failed device gives `Io` and recovers; counts and disk pins at baseline | 33 |
| `disk` | Interactive: M12's `ls`, `cat`, and `stat` on the volume through `sh` (including case-insensitive paths and refused writes), then the host lists the same image with `fatfs` and sees the same files and sizes | 0 (reset) |
| `fat-write` | Two boots of one writable, nearly-full volume (64 free clusters). Boot 1, 86 checks from ring 3: overwrite, extend, and create with exact case (long names and a plain 8.3 name); `mkdir`, `rmdir`, rename across directories, into a directory that grows, and onto a file, a directory move; open files cannot be unlinked or renamed (`Busy`); with 128 files and directories open, one more is refused before anything is created; writes stop with `NoSpace`, all or nothing; truncate down and up; the last close, namespace changes, and `sync` leave the volume clean; a remount reads everything back; an injected device write failure degrades the volume, and the next mount is read-only; counts at baseline. The host check then finds the volume consistent but unclean. Boot 2, interactive: it mounts read-only (not cleanly unmounted), reads work, writes are refused | 33, then 0 |
| `edit` | The editor from keys injected into the console ring, on a writable, nearly-full volume (29 checks): create, edit with arrows, Home/End, and Delete, reopen, save as, edits on the RAM file system, quit warnings (a second Ctrl-Q discards, any other key keeps editing), an existing `.EDIT-0.TMP` never touched, files over 64 KiB and directories not opened, a full buffer taking only what fits, and saves that fail on a full disk (`NoSpace`), a failing device (`Io`), and the remounted read-only volume (`Unsupported`), each leaving the file unchanged with no temporary file; the status-line messages appear; counts at baseline; the host check finds the volume consistent | 33 |
| `editor` | Two interactive boots of one writable volume. Boot 1: `edit` through `sh` with raw keystrokes (End, typing, Ctrl-S), then a change discarded with a second Ctrl-Q; `cat` shows the saved text, and the host check passes, clean. Boot 2: the edit is still there | 0, then 0 |
| `persist` | Two interactive boots of one writable volume. Boot 1: `sh` creates `/disk/notes/hello.txt` and `MixedCase.md`, removes a file and a directory, refuses a non-empty `rmdir`, runs `sync`, and the kernel shell reboots. The host lists the exact names and case, and its check passes, clean. Boot 2: the same content reads back, read-write | 0, then 0 |
| `block` | 46 checks on the VirtIO block device and the fixture data disk: only the virtio-blk function is bound (not the boot disk's AHCI controller), writes are gated on the `axiom-data` ID, RAM is refused as device memory; known sectors (single, 11-sector, 64-sector) match the fixture; a scratch sector is written, flushed, and reread; out-of-range and badly sized requests never reach the device; device `IOERR`/`UNSUPP` fail cleanly; a lost notification times out within 100 ticks and a bogus completion is rejected, both resetting the device, which works again after re-initialization; no request allocates | 33 |
| `device-reset` | 37 checks with two more disks behind root ports that no driver owns: the kernel's disk and the function behind the screen cannot be claimed or reset; the ranges of the firmware tables; the checks of groups, register pages, and ports; six confirmed resets with the settings back and the content still readable; a hidden confirmation is a failure, and the next reset succeeds; nobody can claim or reset a function during its reset; the MSI-X table is mapped once, by the first assignment | 33 |
| `udev-reset` | 86 checks on the calls for devices from ring 3, with the disks of `device-reset`: the records of all functions; assignment and the first reset, after which the kernel can use the disk again and reads its content; a hidden confirmation makes the device stuck, and a second try works while the old handle reads ended; the last handle goes while the device is preparing, ready, stuck, and ended, with a message, and with its process; both calls that wait for a device, with every kind of deadline; waits with two threads, a close, and a kill; 20 processes end beside a device that waits, an idle CPU sleeps in each tick, and a device reset advances during a kernel disk wait; a stuck device keeps the pinned memory of a driver that is gone, also through a second try and without a handle, and the next confirmed reset frees it; counts at baseline. The harness also counts the log lines for each assignment and each stuck device | 33 |
| `udev-stop` | 92 checks on one process that drives a device: every aligned field of configuration space; a stop by the driver, by another process, and in each state; the last handle of a device in use, in a message, and in the middle of the teardown; the end of the driver by `exit`, `thread_exit`, and a kill, before, in, and after its start, while another process waits; the devices of a driver stop one in each step, before another process sees the end of its channel; two devices of one driver; what `reboot` does to a device before its first reset and in the silence of it; a hidden confirmation in the teardown, which leaves the device stuck; bus mastering is on after `device_start` and off when each of these returns, and the steps of the teardown come once and in order; after each kind of end, 32 pinned pages stay out of use until the fence, and go one in each turn of the kernel, before the vector and the device are free; `devicetest`, an ordinary program that only this image contains, uses every call through the runtime and a register of the disk; counts at baseline | 33 |
| `udev-restart` | Interactive: `reboot` while a program runs one device and another device is stuck, both with bus mastering on. Directly before the reset it is off in both, and still on in the kernel's own disk | 0 (reset) |
| `udev-blk` | 67 checks on the interrupts and the memory of a disk, which its driver waits for: a message before a wait, in it, and just before the park; the source stops at the second message that nobody has acknowledged, while 100 reads go on, and one wait starts it again; two messages in the middle of an unmask; one entry opened 200 times with one vector; a late message of the use before, which only counts; a close, a stop by another process, the last device handle in another process, and the end of the driver, each beside a wait; MSI-X and bus mastering are off when the stop returns; the vectors come back after the fence, and one turn later if the CPU has a message left to take; a stuck device keeps them; 12 uses in a row; `devicetest` sets a queue up, reads a sector, and sleeps until the interrupt, with addresses from `device_pin`; its driver is killed in a read that is under way, the pages of the read are free only after the fence, and their next owner finds nothing of the read in them for 4 seconds; counts, vectors, and mapped device pages at baseline after each part | 33 |
| `udev-driver` | 46 checks on a driver outside the kernel, `disk-driver`, and its client, which the kernel's test starts as a device manager would: at work the driver has a device, an interrupt, and a channel, and no other handle; the client copies a file between `/disk` and the disk of the driver, and back in pipelined steps, and the host compares the result; invalid hellos and requests with up to 8 KiB and 8 handles, including a channel without room for the reply handle; shared memory that changes during a write; a client that closes before connecting, queues a write and closes, or reads no reply; starts without a device, a channel, or a time limit; a driver that is killed while its client waits, and the next one, which finds what a flush had confirmed; a disk that is taken away, idle and during a request; a disk that reports an unknown request, a wrong length, or a wrong index, or sends interrupts beyond the deadline without completing a request after a successful read; 50 starts and ends, two at a time; reads through the driver and through the kernel, measured and not checked; counts, vectors, and mapped device pages at baseline after each part | 33 |
| `udev-set` | 112 checks on wait sets with a disk and its interrupt: a message before the add, directly after the look at the count, just before the park, for a paused entry, and in the middle of an acknowledgment; two sources with a bit each, which both report in one round and take turns; two threads, of which one takes the bit and fails for its page, and entries that report once; an interrupt that is added, removed, closed, or moved to another set beside a wait; an entry and `interrupt_wait` exclude each other in both orders, and the deadline 0 acknowledges; a device in its first reset, ready, running, ended, and stuck, and one whose event comes with its last pin; a stop with a paused entry; a stop by another process, the last device handle, and the end of the driver, each beside a wait, which report the count 0; the next driver gets the same source, and nothing of it reaches the old entry; each failure and which of two wins; `devicetest` pins a page and waits in one set for a channel, a timer, its disk, and the interrupt; counts, vectors, and mapped device pages at baseline after each part. A second boot runs the driver and two cleanup checks with four CPUs. | 33 |
| `udev-negative` | 350 checks on device calls, `object_wait` for a device, and a wait set with the devices root: a program of version 1.0 and the numbers of later calls; handles, rights, numbers, and output pages, and which of two failures wins; the kernel's disk and the function behind the screen are `Busy`, and a bridge, one of several functions, and a function without a reset `Unsupported`; what each state of a device refuses; widths, offsets, and functions that do not exist, and a process that is not the driver; no free object or handle; an MSI-X table in RAM, one without room in the kernel's window, and one that stays mapped after an assignment without room; a deadline of 0 and of 5 ticks; the registers of a disk, which a program writes and reads: uncached pages without code, also in parts of a BAR, an object, and a mapping, no buffer and no word for a call, and none for another process; a protect over the registers of two devices; their end one group of pages in each step, before the reset begins, also beside a map, a protect, an unmap, and an exit of other threads, and without a free frame or range; a thread that still uses one faults; each entry of the MSI-X table that a program may not have, a device that does not keep a message, whose vector counts as never used, and no room for an interrupt, its handle, or its vector; counts that `interrupt_wait` refuses, which acknowledge nothing; each row of `device_pin` and which of two wins, a stop, a close of either handle, and an unmap of the addresses while it waits for a page, its limits of 32 pins and 4,096 pages, parts of an object, pins that outlive a protect, an unmap, and a close, and memory that its program still has after the end of the pins. Direct I/O checks cover a switch between two drivers, shared bitmap bytes, access boundaries, and immediate revocation. Serial input checks cover an exclusive receiver, a 300-byte burst, error preservation, wait-set cleanup, and the return to the kernel. Each group leaves resource counts at baseline. A secondary CPU confirms port and register withdrawal, and a serial receive edge is rearmed with bytes pending. A four-CPU boot checks grant and withdrawal while a sibling runs on another CPU. | 33 |
| `userland` | Interactive: `usermode sh`, then the acceptance transcript (`mkdir`, `write`, `cat`, `ls`, `stat`), `hello`, `date` (on the pinned clock) and its usage, `crash`, an unknown program, and failing programs; `exit` back to the kernel shell with the same objects and frames in use; a second `sh` still reads the file; then `reboot` | 0 (reset) |
| `ipc` | 49 checks on channels from ring 3 (the syscall proxy): messages both ways and in order, the 4-message queue limit (`Busy`), refusals (oversized payloads, too many handles, bad pointers, wrong kinds, missing rights) that queue nothing, messages that do not fit staying queued, file handles transferred with reduced rights, every transfer refusal (rights not held, no `DUPLICATE`, endpoints, invalid handles), a full receiver table, `channel` with one free handle or arena slot; between two processes, a blocked receiver off the CPU until a message arrives, `PeerClosed` on the peer's death, messages delivered before it, and queued handles released with their endpoint; native counting requests, file transfers and client and service closure; counts at baseline | 33 |
| `net` | 28 checks on the VirtIO network device from ring 3, against `netpeer` (a host process on QEMU's `dgram` netdev, ADR 0023): the MAC; exact echoes of short, minimum, and full-size frames; refused sizes, pointers, kinds, and rights; a frame that does not fit staying; `wait_any` on the device beside a channel, and a waiter blocked on it woken by a frame; a 40-frame burst left unread filling exactly the 16 receive buffers, then arriving whole and in order; an injected malformed completion failing the device (`Io`) until re-initialized; counts at baseline. The peer's log must show the burst, the quit, and no stray frames | 33 |
| `netd` | 65 checks on the network service, started with the NIC's handle and driven from ring 3 against `netpeer` (now also `10.0.2.2`, answering ARP and ICMP echo and running commands carried in echo data): status and counters once DHCP has configured the address; a ping resolving the peer with one ARP request, then cached; a silent host unreachable after 3 ARP requests; addresses that are not hosts refused with nothing sent; a timeout; 14 malformed frames from the peer (bad checksums, fragments, oversized lengths, bad headers, other addresses and protocols), each dropped by its exact reason and none answered; the peer's ARP and echo requests answered; version negotiation and refused requests; a wrong-direction message closes only its client; a program that connects both ends of one channel stops nothing; concurrent clients, the 5th refused, a client that always has a request ready beside a new client, three others, two connections, a frame, and a timeout; a request behind one in progress; a connection that ends in the same wait as its data; frames taken before the clients of the same wait; a client that leaves and one that does not read; a directory or an endpoint without `READ` sent to connect refused, with the service still running; an injected device failure reported without spinning, then recovery; single-reader connection moves, channels one byte below and exactly at the largest reply, handle-table refusals, and service end before and after request commit; counts at baseline. The peer's log must show each ARP request and reply, and nothing bad, unexpected, or foreign from the guest | 33 |
| `dns` | 22 checks on DHCP and DNS in the network service, against `netpeer`'s servers (a 20 s lease): the lease in one exchange, a ping at that address, and the renewal at T1; answers, CNAMEs, the cache (without case) and TTL expiry; `NXDOMAIN`, no address, and server failure; truncated, oversized, and compression-loop responses refused; a response with another ID ignored and the right one taken; a silent server timing out after three sends; invalid names refused without a query; a slow lookup not holding up another client, with the request behind it answered after it; exact DHCP and DNS counters; counts at baseline. The peer's log must show every DHCP message and DNS query, and nothing bad from the guest | 33 |
| `tcp` | 40 checks on the network service's TCP client against `netpeer`'s scripted ports: 3,000 bytes echoed exactly and a clean close; a dropped segment retransmitted once; an upload larger than the send buffer; an unread 10,000-byte transfer held at the channel and buffer (the window closes), then read whole and in order; a zero window making sends `Busy`; refused, silent (timed out by the deadline, with data and a request that wait meanwhile), and reset ports; four invalid segments dropped and counted while the connection continues; two connections at once, a third `Busy`, and a snapshot of the surviving connection; sending or closing after shutdown aborts the stream; an `OPEN` with a directory, a channel without `READ`, one a byte too small, or one with no reader left refused; an `OPEN` without `WRITE` is refused before a TCP connection starts; streams that end with the client that opened them, also when a program that ends had both ends of a channel in `netd`, or one in `wcd`, or offered its control ends as streams; a transfer that stays whole while message memory is used up; counts at baseline. The peer's log must show every connection's side | 33 |
| `http` | 13 checks on `fetch`, run as `usermode` runs it, against `netpeer`'s HTTP server on a fresh writable volume: a small resource printed; 20,000 bytes (many segments) and a chunked body saved and read back exactly; a body ended by the close; a URL by address replacing an existing file; a 404 and a redirect (not followed); a head over 4 KiB, too many header lines, two lengths, a length with chunked coding, invalid chunk framing, a body cut short, and a silent server (timed out) refused; `ftp://`, a bad URL, an unknown host, and no arguments. A response that fails leaves no file and no `.part`, and an existing file unchanged; counts at baseline. The peer's log must show every request as sent; the host lists the saved files and finds the volume clean | 33 |
| `clock` | Two boots with the NIC and `netpeer`, QEMU's clock pinned to 2024-02-29 12:00:00 UTC (as for every case). Boot 1, 23 checks, with RDRAND: `time` from ring 3 at or after the pinned time, advancing 3 s in 300 ticks, and within 2 s of a fresh CMOS reading; `clock_read` agrees with `ticks` and `time`, the date moves in the same steps, and `clock_info` describes both clocks; without a date only the monotonic clock can be read; other clocks, bad records, and a program of version 1.0 are refused; the last date that fits, and a date before the boot; `random` filling 256 bytes (two fills differ); a length over 256 and unmapped, read-only, kernel, and partly mapped buffers refused, with nothing written; 10 failed attempts (injected) `Busy` with nothing written, 9 retried; `netd`'s identifiers from the entropy source. Boot 2, 19 checks, without RDRAND (`-cpu qemu64`): the clocks as in boot 1, `random` `Unavailable` for every length, `netd`'s identifiers predictable. Counts at baseline | 33, then 33 |
| `https` | Two boots with the NIC and `netpeer`, on a fresh writable volume with the test trust anchors. Boot 1, 14 checks, with RDRAND: `fetch` over TLS 1.3 for a small resource, 20,000 bytes saved and read back, a URL by address, a chain through an intermediate, a body ended by `close_notify`, an RSA chain (RSA-PSS in the handshake, 20,000 bytes saved), a P-384 chain, and a deep chain of five certificates; refused, each by its reason: another name, expired, not yet valid, an unknown issuer, bad P-256, RSA, and P-384 signatures, a leaf acting as a CA, six certificates, a TLS 1.2 downgrade, and a body cut without `close_notify` (a framed one is complete); a refused save leaves nothing; with the clock hidden or `random` failing, HTTPS is refused before connecting and HTTP still works. Boot 2, 3 checks, without RDRAND: HTTPS refused, HTTP works. Counts at baseline; the peer's log shows every TLS 1.3 handshake and request; the host lists the saved files and finds the volume clean | 33, then 33 |
| `route` | 15 checks on routing (ADR 0030), with `netpeer` as the router and a host behind it (`192.0.2.80`) that is also the lease's DNS server: a ping, lookups, and 2,000 bytes echoed over TCP reach it through the router, with ARP asking only for the router; an off-link address with nothing behind the router times out; a silent on-link host is asked for (not routed) and unreachable; our own, broadcast, loopback, and multicast addresses have no route, with nothing sent; counts at baseline. The peer's log must show the far host's answers, and that every frame went to the router's MAC and no ARP request named an off-link address | 33 |
| `ping` | Interactive, with the NIC and `netpeer`: `ping` through `sh` (slot 3) gets 3 replies from `10.0.2.2` at the address DHCP gave, and one from the host behind it as router; an unreachable host, an address with no route, and bad arguments; `net` shows the lease, servers, and counters; `host` resolves a name, then from the cache, and refuses a missing and an invalid one; `nc` echoes a line over TCP and reports a refused port; `fetch` prints a resource over HTTP and HTTPS, and from the host behind the router; `net` reports identifiers from the entropy source; the kernel shell's object counts are the same before and after | 0 (reset) |
| `services` | 71 checks: legacy channel readiness and endpoint transfer, counting clients on native channels, refusal and closure, channels one byte below and exactly at the largest reply, dedicated readers, call ordering and handle ownership, a client that always has a request ready, `wc` with and without the boot service, unknown outcomes, and resource counts at baseline | 33 |
| `service` | Interactive: `wc` through `sh`, connected to the boot service, on a file, a large file, a directory, a missing file, and no argument; the kernel shell's object counts are the same before and after | 0 (reset) |
| `user-negative` | 24 checks: bad buffers, lengths, handles (stale, wrong kind, read-only, undelegated kernel values), unknown syscall, and contained #UD, #GP, #DE, #SS, and #PF (unmapped, kernel page, W^X, NX, guard) | 33 |
| `user-copy` | 187 checks on what a call does when a page of its buffer is absent, leaves, or changes, from ring 3 and against `netpeer`: every kind of call with a buffer waits, shows no effect meanwhile, and then completes once; a page that cannot be supplied is `PageUnavailable`, and a passed deadline `TimedOut`; an unmap, a protect, or a closed handle during the wait ends the call with its error; an arrival between the check and the sleep is not lost; grant records are read once; a file call checks its handle and output again after the disk work; the kernel never uses a user address and marks the pages it writes; a waiter killed before or after its disk work leaves nothing; the first outcome of a wait stays, no wake moves a deadline, and a handle or buffer that went away at the deadline is reported first; a call goes on with interrupts enabled after a wait; counts at baseline | 33 |
| `mem-objects` | 118 checks on memory objects and the mappings of a program, from ring 3: zeroed objects of a fixed size; mappings at chosen and fixed addresses, of parts, and twice of one page; a mapping outlives its handle, and the last one frees the frames; unmaps in the middle and over several ranges; reservations; the access that each permission gives to a page, which a call obeys too; a protect of a part, of several mappings, and of 1,100 pages, which keeps the bytes; a call whose buffer loses its write permission during its wait; a protect that finishes though another call took the last range; a fault on an unmapped page that was just in use; calls that wait for a range in an unfinished change; more than 1,024 freed frames come back; a program killed while an object is cleared, or in the middle of a map, a protect, or an unmap, leaves nothing | 33 |
| `mem-negative` | 203 checks on refusals of the memory calls: sizes, ranges, permissions, rights, flags, and pointers; which error comes first; overlaps with a mapping, a reservation, the stack, and the program; the limits of 256 ranges, of 1,024 objects that several programs use up, and the frames that objects cannot take; a protect above the maximum, over a hole, or of program code; the reserved cache modes; a memory object without `TRANSFER` stays in its process; a program of version 1.0 reaches none of the calls or new rights; no refusal has an effect. A wide target checks bounds, the table budget, and sparse teardown | 33 |
| `mem-program` | 22 checks with `memtest`, an ordinary program that only this image contains: `map`, `map_in_reserved`, and `protect` of the runtime; code that the program writes, changes, and runs; `Box`, `Vec`, and `String`; heap cycles of 1,500 pages with the same counts afterward; four threads that share the heap, each with its own thread pointer; a heap without memory or without a free object, which refuses and then works again; a failed first allocation that keeps no handle; a write, a read, and a jump that a protect has just forbidden fault at the right address; an allocation that cannot fail ends the program, and so does a panic in the message of a panic | 33 |
| `stop` | 137 checks on the end of a process at each point of a call, with hooks at the exact place: a kill in every kind of wait, before the first entry, and in ring 3; an end in each phase of a `channel_call`, and a timed one whose handle is closed at its deadline; a map, protect, or unmap in an ending address space stops in its next hold; the first reason stays; early wakes, and input or a frame just before the park; the console claim ends with the last handle to read; a stop with full tables and 64 queued handles; a process with 256 ends of channels, whose peers all see it gone after one step of the kernel and are woken one end at a time; two such processes in turn; an end in the queue of an ended process, also if another process can still write to that queue; frames, objects, handles, stacks, and heap memory back at the start | 33 |
| `last-close` | 22 checks on closing the last handle to a process, from a version 1.0 parent: 50 closes of a shell with a running child, each followed at once by a `spawn` that needs every slot; processes that drop each other or themselves; a closer that ends before and during its wait; a chain; a `spawn` without room for its handle, from a program and from the kernel | 33 |
| `delegate-end` | 193 checks on what an ended process gives back, and when: the kernel does one step at a time, and `wait` and `object_wait` return only when handles and memory are gone, although a handle to the process exists; which of two reasons counts; a process whose steps are held back stops no other one; a process that never ran closes its channels; the console input goes back though nobody waits; `close` waits for processes that the closed one had dropped, also from the queue of a channel, and also if another process closes a handle to that channel first; processes that keep themselves or each other; three threads that nobody started; an archived program of version 1.0 that closes its running child, and one that ends before it. Handles keep ended address spaces after teardown, and all six operations refuse them. Waits wake at their target, including a query with an absent output page. Bad arguments keep their prescribed error order. Map, protect, and unmap give up when the target ends and its root is reused. A live target gets the whole change if the caller ends or closes its handles. A thread outside the native window uses its own space and releases it at settlement. | 33 |
| `limits` | 42 checks on full tables: a program with 256 handles refuses one more from every call, uses the slots again in another order, spawns with a grant from the last slot, and ends with 200 ends of channels; the kernel has 1,024 objects, and each call that makes one is refused without an effect; almost all of them are channel ends with full queues, which fit the kernel heap; a heap without room for a handle table refuses a new process and leaves nothing, and a full heap does the same for a thread; two programs with channel ends stop before the reaper runs | 33 |
| `fault-wait` | 31 checks on page faults in a range that is changing: loads, stores, and jumps during a map, protect, and unmap wait if the finished change allows them, and end the program at once if not; no page is writable while another view is executable; a thread that waits for one change does not wait for a later one too; a protect over mixed permissions and over two views of the same frames | 33 |
| `threads` | 159 checks on programs with several threads: the registers, stack, and thread pointer of a new thread; the first thread leaves first, and the last one ends the process with 0; one of three threads faults; `exit` beside a created thread and beside threads in each kind of wait; 200 threads in turn without a handle; the last handle to a created thread; several threads wait for one; a wait with every kind of deadline; `object_wait` until a thread or a process has settled, also by a fault, which is not before the last thread has stopped; each thread keeps its thread pointer over 50 switches; loads, stores, and jumps beside a map, protect, and unmap, also while the changes repeat; a call whose output lies in a changing range; two threads that change one range, create memory objects, use one endpoint, read one file, or wait for one child; a handle that another thread closes during a wait; a `spawn` beside the end of its process; counts at baseline after each group | 33 |
| `threads-negative` | 61 checks on refusals of the thread calls: a version 1.0 program has none of them; each row of the failure tables and pairs of rows, where the first one wins; 16 threads in a process, 32 in the system, no free object, and no free handle; missing rights; no message and no grant carries a thread; a refused call changes nothing | 33 |
| `smp-lock` | Fifteen boots for the order of the kernel locks. Boot 1: two locks in order, a replaced hook, which locks this CPU holds, and which code is an interrupt handler. Boots 2 to 11 make one mistake each: a lock out of order, two locks of one rank, a lock held at a park, at a switch, and at the return to a program, a lock in an interrupt handler, once while the console is locked, a lock that the CPU already holds, and the lock of an interrupt source that is asked for or released with interrupts on. A debug kernel panics with the names of the locks. A release kernel has no checker and goes on. Boot 12: a message on a vector that no device has had stops both. Boots 13 and 14 ask for confirmation holding a lock and with interrupts off. A three-CPU boot checks ticket order through 1,000 rounds. | 33 for boots 1 and 15, 35 for boots 2 to 14 (release 35 only for boot 12) |
| `cpu-data` | Four boots for what the kernel keeps and sets for each CPU. Boot 1: the index of the CPU, write protection, the memory types, and machine checks, all of which a hook had changed before the kernel set them, global pages, which stay off, and three emergency stacks of its own for each CPU. Boot 2: the kernel cannot write to a constant. Boot 3: an NMI without a usable stack reports. Boot 4: so does a double fault, and an NMI during it leaves its stack alone. | 33, then 35 |
| `exceptions`, boots 1 to 9 | The ways into the kernel and back. Boot 1 has 34 checks: the registers for entries (including `IA32_STAR`, `IA32_FMASK`, `IA32_LSTAR`, and `EFER.SCE`), all of which a hook had changed before the kernel set them, and the gates; twelve instructions that fault with AC, NT, DF, and in all but one TF set, each with its class, address, vector, error, and the value that `wait` shows; an NMI before CPU 0's `syscall` stub switches stacks seeing masked flags; two programs that keep their registers and flags across system calls, ticks, and the interrupts of devices; an NMI before the first instruction of `int 0x80`, and a tick during one; a mark directly before the return from a system call, a tick, and each kind of device interrupt, and before the first instruction; a return that the CPU refuses, which ends only its process; a handler grows a stack by 16 pages with its general registers, segment bases, flags, and SSE value preserved; counts at baseline. Boot 2: a return to the kernel with a bad frame is fatal. Boots 3 and 4: a debug trap and a machine check in the kernel report without a usable stack. Boots 5 to 7: an NMI, a machine check, and a double fault report by name while a program runs. Boot 8: an NMI cannot go back to a program from its stack. Boot 9: a debug trap at the return to a program is fatal. | 33, then 35 |
| `exceptions`, boot 10 | Fifteen groups cover receiver rights and legacy refusals, invalid outputs and register answers, stale tickets and bindings, both waits, closure and unbinding, receivers that fault, mapping changes, a full port, and the order of reaper turns. Counts return to baseline after each group. | 33 |
| `tickets` | Eleven groups cover foreign processes on x86-64: a ring-3 service handling a start report, 100 `int 0x80` calls, 100 `syscall` calls with `rcx`/`r11` answers, a page fault, a copy of the call's buffer and of its result through the ticket, vector and base preservation, a second thread in a running child, and a second child from the first's registers; two foreign threads taking turns on one CPU through `syscall` with per-thread registers and checked entry stacks; a separate launcher handing a started foreign child and its address space to a service; server end across six lifecycle stages settling each child first with reason 5; server teardown with the child's sole handle below empty ports recording reason 5 while preserving an earlier reason 3; action 3 on the last live thread ending the process and an unstarted sibling in the same hold while the thread is held; a closed port with a held reaper isolating the child's report path across `int 0x80`, `syscall`, and faults, plus post-close `thread_start`; a server waiting for a held foreign child with zero reaper steps; server or port closure between the two holds of `process_create`; server chains, `OUTLIVE_HANDLES`, legacy `wait`, and a version 1.0 caller. Counts return to baseline after each group. | 33 |
| `linux-probe` | A ring-3 launcher and service run the source-built Linux probe from a read-only FAT32 volume. The runner matches output and exit frames against the Linux reference. It checks malformed handoffs, guest faults, rejected and void answers, guest end during native work, deadlines, worker error and service death. The kernel checks resource counts across 20 guests in one live service. | 33 |
| `linux-applets` | Run four pinned BusyBox cases in fresh guests and compare their stdout, stderr and exit frames with Linux. The runner verifies the executable in a private local cache and fails the case if the executable is unavailable. | 33 |
| `linux-startup` | Run a source-built Linux PIE at two biases. Compare its entry stack, auxiliary vector, FS base and raw exit status with Linux. | 33 |
| `linux-io` | Compare raw file calls, partial transfers, mapped memory and an unmapped write with x86-64 Linux. | 33 |
| `linux-stop` | Check Linux service stop holds and cleanup. On one CPU an empty `getuid` takes four call entries and sends no messages to the leader. | 33 |
| `linux-batch` | Count and time batches of forwarded `getuid` calls for one and four simultaneous guests in separate QEMU TCG boots. Each boot checks cleanup. | 33 (four boots) |
| `tickets-negative` | Four groups cover foreign-process refusals: permission inheritance, forgery, and port validation; empty handle tables and refusal order for `process_install`, `fault_bind`, `thread_start`, and `fault_answer` across mapping changes and void tickets; wide address-space bounds, the 515-table cap, and register bounds; the two copies with their refusal order, limits, overlapping pages, changing mappings and absent pages on both sides, and each way to lose the ticket; the trap matrix for `syscall`, `int 0x80`, `sysenter`, `int3`, `int1`, another `int`, and a far call in foreign and native processes with all ten user flags and `NT` set, after `mov ss`, and from the last mapped bytes (including foreign `syscall` forwarding, post-`syscall` single-step and flag answers, unmapped range-end resume, and native `#UD` at the `syscall` address with `rcx`/`r11` preserved). Counts return to baseline after each group. | 33 |
| `tickets-stop` | Foreign stop requests (`fault_stop`), report ordering, native and ABI 1.0 refusals, and resource baselines on one CPU. | 33 |
| `tickets-stop-smp` | Eleven four-CPU foreign stop ordering cases, including peer CPU confirmation, page-wait and park races, port closure, process end, slot reuse, migration, `syscall`, and debug traps. | 33 |
| `smp` | Four CPUs run ring-3 programs. A lone thread keeps its CPU through 100 local ticks. Six unplaced threads finish when idle secondaries see their deadlines. Repeated executor wakes leave room for boot CPU threads and the reaper. A thread migrates 32 times and keeps its XMM, x87, MXCSR, and thread pointer. A sibling exit, a fault, and a kill each stop a remote spinner with its timer masked. | 33 |
| `smp-stress` | Four unplaced processes meet at a ring-3 barrier in each seeded round. The case checks that several CPUs ran them, verifies every memory region passed around the ring and every shared-file append, and checks resource cleanup. It runs with four CPUs and QEMU's `-cpu max`. | 33 |
| `smp-ipc` | 22 checks on one CPU, where a hook does what another CPU would do: a thread is woken, marked, gets its byte or the message of a device in its wait set, or stops between the save of its registers and the last step of the switch, and no other CPU can take it before that step; a new thread that is marked before its first turn; a wake directly before a park; a thread, an input byte, a mark, a wake of the kernel thread, and the end of a process at each point between two looks of an idle CPU, with the timer stopped; a wait of the kernel thread halts after each look that finds nothing; the number of idle CPUs that are woken, also by a wake of three threads and by the start of one; the nudge of the CPU whose thread is marked, and none for a thread that has stopped; a closed wait set, a stopped thread, an ended process, and a wake each tell the kernel thread, but the same call for the reset of a device is not checked; one last step for each switch; counts at baseline after each group. A separate four-CPU boot exchanges messages and calls with the clock stopped, checks a wake while a thread is claimed, wakes the kernel thread for an exit, and checks three nudges from a single send. It also delivers one serial interrupt that wakes two readers on secondary CPUs with their timers masked. | 33 |
| `cpu-start` | Boots with 1, 2, 8, and 9 advertised CPUs, checks frames, nudges, per-CPU `IA32_LSTAR` and equal `IA32_STAR`/`IA32_FMASK`, and a secondary-CPU `syscall` probe, stops the peers of a panic, drains pending diagnostic records, and reboots with a clean disk while a stopped CPU owns PCI | 33, 35 on panic, 0 on reboot |
| `cpu-start-late` | Refuses a late CPU and a differing CPU, checks `Settings` comparisons including `IA32_STAR` and `IA32_FMASK`, starts a later CPU, and stops the machine during bring-up | 33, then 35 |
| `cpu-start-no-frame` | Boots with one CPU when the low startup frame is unavailable | 33 |
| `smp-files` | 30 checks on one CPU: shared offsets and separate append descriptions, seeks without the disk turn, handover to marked waiters and the reaper with the timer stopped, marked writes and last closes, open reservations and closing the base handle, absent pages and closed read handles, staged FAT32 growth and cancellation, and a reboot beside writes. A four-CPU boot repeats the shared writes and reboots with a disk write queued. The host checks that the disk is clean | 0 (reset) |
| `smp-holds` | 27 checks that use hooks to choose what happens between two holds of one call: a thread that is marked directly before a hold adds no handle, object, thread, or child in ten calls; an `open` that cannot store its handle still syncs the volume; no thread is created or started in a process that has ended; a child that is finished after the end of its parent never runs and gets no handle; an endpoint in an unread message, in the queue of a closed endpoint, or in a reply that is given back takes no other endpoint until its reference is released, one that is kept takes others again after that; a discarded reply changes no such count, and the release of a full queue stays at its bound; a `write` prints after its last hold, and an empty one does not ask for the console; one byte ends one of two reads; a read whose byte was taken waits again; the kernel's shell takes no byte after the claim of a program; counts at baseline | 33 |
| `smp-unmap` | Seven boots with the requested CPU count, one boot with eight CPUs, and one with four. In the first seven a hook does what another CPU would do. Boot 1 has 34 checks: a page that became writable, executable, mapped, or present between a fault and its handler lets the program go on after one drop of the old translation; a page that did not, or that has less access than its record, ends the program and not the kernel; a bit that a page walker sets during a change stays; a fault for a reserved bit, or with any bit in its error that says more than the access, ends the program without a look at the tables; the kernel maps nothing below an entry that it did not write; a copy from or to a program, and a message, whose memory changes meanwhile has each word as it was read once; a copy at each alignment, and at the end of a page; the old and the new page tables count as used between the steps of a switch; every page table of a full address space and every frame of a large object go back in the expected number of holds, and between two of them no page is found through the tables that go and the promise of the frames stays; counts at baseline. Boots 2 to 7 panic: an entry that is writable or executable over a record that is not, a page without a record, a record without its page, and page tables that go while a CPU uses them or is about to. Boot 8 checks seven peer replies before reuse, delayed replies with diagnostic ticks and a busy console, retries and timer fallback, a local reload after a group on another CPU, both roots during a load, a reply from a lock wait with interrupts off, simultaneous removals, a removal whose target ends, and a blocked shell write that lets the reaper settle a process while a full console write finishes. Boot 9 moves an unmap syscall to another CPU between page groups and checks confirmation from the CPU still running its sibling. | 33, then 35 for boots 2 to 7, then 33 |
| `thread-program` | 21 checks with `threadtest`, an ordinary program that only this image contains: closures as threads take values and return them; 200 threads in turn; threads that start and join threads at once; the size of a stack and the guard page below it; a start without handle slots, addresses, ranges, or threads left, which drops the closure and leaves nothing; live detached threads retain their handles, and a later operation reclaims threads that returned; a thread that leaves with `thread_exit`; a thread that joins itself; a stack overflow, a frame that is larger than the guard page, a panic, and an `exit` in one thread end the program | 33 |
| `tls` | 17 checks on thread-local variables in three programs that only this image contains: variables with data and with zeros and an alignment of 64, variables with zeros only, and variables with an alignment of 4,096; the initial values and the thread pointer in the first thread and in four others at once, each with its own copy; the same counts afterward; four threads that divide with rounding modes of their own, beside Rust code that rounds to nearest; two programs that keep different sums in SSE registers while each is switched in 50 times | 33 |
| `futex` | 284 checks on threads that wait for a word in memory, most of them for a private wait and for one through the memory object: a store and a wake before the call, and between the check and the park; two programs that have one object at different addresses; words, pages, addresses, and programs that must not meet; the number of threads that a wake takes, and their order; 30 threads at one word; a thread that has to stop, before and after a wake chose it; every kind of deadline; an unmap, a protect, and a new use of the address, before the thread runs; changes elsewhere, closed and moved handles, which must not wake it; a change that is not finished; a page that is absent, leaves, comes back with another value, comes late, or never comes; the last handle to the object; the other kinds of wait beside it; bad addresses, flags, values, and counts; a program of version 1.0; an ordinary program that uses the calls of the runtime; mutex contention and its syscall-free fast path, condition notifications, one-time initialization, and detached-thread cleanup; counts at baseline after each group. A second boot runs 17 program checks with four CPUs. | 33 |
| `waitset` | 209 checks on wait sets, from ring 3 and with a program that uses the type of the runtime: a set with 64 channels that get a message one after another and all at once; the same number of looks for one message with 8, 64, and 900 entries; the order of reports, and entries that report once; a condition that comes true before the add, between the check and the park, and before an entry is armed again; two and three threads that share a set; 300 entries that are ready no more; an absent, changing, or read-only page for the events and for the record of an entry, every kind of deadline, a wait for room that a message on another channel cancels, and the network device; handles that are closed, moved in a message or a call, or replaced by a new one in the same slot; each condition of a channel, a process, and a thread, by a call, a close, and the end of a process; a set with 900 entries that closes, and its thread or its process ends meanwhile, with at most 64 entries in each hold; sets that are closed at once, by two threads and with the reaper; a process that ends with several sets; the limits of 4 entries for an object, 2,048 for a process, and 8,192 in all; every refusal, and which of two reasons wins; a program of version 1.0; counts at baseline after each group | 33 |
| `timers` | 92 checks on timers in wait sets, most of them with a clock that the test moves on by hand: a timer beside a channel; one event for all the times that a program missed, and an interval that keeps its grid, also with one and a half ticks for 100 periods; 200 timers that are due at each tick; 1,000 timers in shuffled order, of which some are removed or changed; a timer and a channel that take turns; deadlines around a tick, of 0, of long ago, and of all ones, and an interval whose next time does not fit; an absent page for the events; timers that are added, changed, and removed while a thread waits, and after they were due; a deadline of the wait before, at, and after a timer; three threads that share a timer, and one that fails; a set with 900 timers that closes, and a process that ends with one; every refusal, and which of two reasons wins; a program that uses the types of the runtime while the clock runs; counts at baseline after each group. A second boot runs six program checks with four CPUs. | 33 |
| `shm` | Counting 1 MiB through a shared memory grant to `wcd`, both orders of process teardown while memory is shared, blocked senders woken by queue space, a wait for a message and for space at once, a deadline, and peer closure | 33 |
| `shm-negative` | Version 1.0 and current transfer rights, receive with a full table or arena, queued-handle cleanup, a read-only mapping that faults on a write, and refused readiness requests | 33 |

The `fat-write`, `persist`, and `editor` cases boot more than once against
one data disk, which is never rebuilt between their boots (logs
`target/test-serial-CASE-N.log` for boot N > 1). Their interactive boots
use the `disk` image (the kernel shell).

The `shell`, `input`, `userland`, `smp-lock`, `cpu-data`, `exceptions`, `linux-batch`, `cpu-start`, and `smp-unmap` cases drive the guest over a FIFO. The
shell case sends each line only after the previous `axiom> ` prompt appears,
and waits for the asynchronous `usermode: exited` report and the prompt after
it. The input case sends its line once the guest reports its reader blocked.
The `smp-lock`, `cpu-data`, `exceptions`, `linux-batch`, `cpu-start`, and `smp-unmap` cases send the number of a step at each boot.
The userland case waits for the next `axiom> ` or `axiom$ ` prompt, as
appropriate (`AXIOM_STEP_TIMEOUT`, default 30 s per step). All nine check
the full transcript.

Every case also requires exactly one boot banner on its checked output.
A case fails on timeout (`AXIOM_TEST_TIMEOUT`, default 60 s per case), an
unexpected status, or missing output. The script prints the serial log of each
failed case and includes the decoded grid for framebuffer cases.

## Checks

```sh
tools/ci.sh           # checks, ext4, miri, and qemu, exactly as CI runs them
tools/ci.sh checks    # format, lint, host tests, release image, notices
tools/ci.sh ext4      # compare the generated ext4 images with e2fsprogs
tools/ci.sh miri      # VirtIO, disk-protocol, the program heap, and runtime locks under Miri
tools/ci.sh qemu [N/M]          # QEMU cases only (or shard N of M)
tools/ci.sh qemu-release [N/M]  # the QEMU cases against release builds (or shard N of M)
```

`tools/ci.sh checks` runs `tools/check-layout.sh`, `cargo fmt --all --check`,
`shellcheck` on `tools/*.sh` and the ext4 fixture scripts, `cargo metadata`, `cargo
deny check` (advisories, licenses, bans, and sources, per `deny.toml`), and `cargo
clippy --workspace --all-targets -- -D warnings`. It repeats clippy for every
`qemu-test`/`test-*` kernel feature (read from `kernel/Cargo.toml`) and once for all
of them together with `lint-all-cases` (dead code across the test code), and checks
the programs for their own target. Then it runs `cargo test --workspace --exclude
kernel`, `tools/build-image.sh --release`, `tools/check-vector-use.sh` on the kernel
it built (no vector registers), `tools/check-programs.sh` on the programs (no AES,
carry-less multiply, SHA, or AVX instructions, and no paths of the build machine),
and `tools/notices.sh` (needs cargo-about 0.9.3). `tools/ci.sh ext4` checks the
generated images at 1, 2, and 4 KiB block sizes and the hashes of the committed ext4
volumes, and lets `e2fsck` recover the disks of the ext4 crash tests. `tools/ci.sh
miri` runs the host tests of the VirtIO drivers, `disk-protocol`, and the programs' heap
and locks under Miri, with smaller sizes under `cfg(miri)`: the ring-wrap tests go around the
ring a few hundred times instead of past the 16-bit index wrap, and virtio-blk's
simulated disk has 256 sectors. `tools/ci.sh qemu` runs `tools/test-serial.sh` for
x86-64 and for the three ARM64 cases.

Measured on an Apple M2 Pro (12 cores) with a warm cache: `checks` about
25 s, `miri` about 6 min, `qemu` about 5 min, and `tools/ci.sh all` about
11 min. These times are from 45 QEMU cases. Cases have been added since, so
`qemu` now takes longer. From a cold cache in the Ubuntu 24.04 container on the
same machine, `tools/ci.sh all` takes about 12 min.

## Continuous integration and releases

- **CI** (`.github/workflows/ci.yml`) runs on pushes to `main`, pull
  requests, and manual dispatch on Ubuntu 24.04. One job runs
  `tools/ci.sh checks` and `tools/ci.sh ext4`, and a second runs
  `tools/ci.sh miri`. The debug and release QEMU runs each split into three
  parallel matrix parts (`tools/ci.sh qemu N/3` and
  `tools/ci.sh qemu-release N/3`) using the distribution's QEMU and UEFI
  firmware packages. The `QEMU tests` and `QEMU tests (release)` jobs wait for
  all three parts of their profile and fail unless every part succeeds. Within
  each profile, the three parts share one Rust cache key and only part 1 saves
  it. When a QEMU case fails, its part uploads its serial logs as the
  `serial-logs-part-N` or `serial-logs-release-part-N` artifact.
- **Releases** (`.github/workflows/release.yml`) run when a `vX.Y.Z` tag is
  pushed. The workflow checks that the tag matches the workspace version and
  that `docs/releases/vX.Y.Z.md` exists, runs `tools/ci.sh all` and the
  release-build QEMU cases, and then publishes a GitHub release with the
  UEFI image, `SHA256SUMS`, and both third-party notice files.

See [Cutting a release](docs/DEVELOPMENT.md#cutting-a-release) for the procedure.

Releases, each with its notes in `docs/releases/`:

| Release | Milestones | Outcome |
|---|---|---|
| v0.1.0 | M0–M6 | UEFI boot, serial shell, memory, timer, typed handles |
| v0.2.0 | M7–M10 | Preemptible user programs from validated ELF images |
| v0.3.0 | M11–M16 | User shell and tools; files that survive reboot; an editor |
| v0.4.0 | M17–M25 | Channel IPC, a user-space network service, HTTP and HTTPS |
| v0.5.0 | M26–M27 | Routing, the real Internet, HTTPS to public sites |
| v0.5.1 | — | A codebase cleanup: bug and security fixes, stricter checks |
| v0.5.2 | — | A patch: a `wcd` denial-of-service fix, a recorded TLS advisory |
| v0.5.3 | — | A patch: the same fix in `netd`, licenses, third-party notices |
| v0.6.0 | M28, M29a, M30 | One message format for services, the design of the new kernel interface, one interface for machine-specific code |
| v0.7.0 | M29b, M31, M32 | A first ARM64 boot in QEMU, boot messages and panics on the screen, the design of the system manifest, service lifecycle, and audit |
| v0.8.0 | M33 to M36, M38, M60, M61, and parts of M37 and M39 to M42 | Shared memory and a program heap, threads, larger messages, wait sets, timers, and clocks, an ext4 library that the system does not use yet |

v0.2.0 to v0.4.0 were released after the fact (on 2026-10-17), each from a
`release/0.N` branch with one release commit on the milestone commit that
reached it; `main` merges those branches for their notes.

## Layout

The [Source layout](docs/ARCHITECTURE.md#source-layout) defines where files
belong. CI enforces it with `tools/check-layout.sh`. Directories appear when
their first code lands.

```text
Cargo.toml                  workspace manifest
rust-toolchain.toml         pinned nightly toolchain
.cargo/config.toml          per-package feature resolution (see ADR 0001)
kernel/                     the kernel crate (built for x86_64-unknown-none by default)
  src/main.rs               crate root: modules, panic handler
  src/arch/x86_64/           bootloader entry, GDT/TSS/IDT, kernel entries and returns, paging, local and I/O APIC, message interrupts, serial, ring 3, context switch, vector state, CMOS, RDRAND
  src/arch/aarch64/         EL1 entry, PL011, vector table, and QEMU test exit
  loader/                   ARM64 UEFI application with a host-tested loader core
  boot-handoff/             loader-to-kernel record
  acpi-tables/              no_std ACPI table validation and decoding (host-tested)
  src/boot/                 boot data and initialization order
  src/memory/               frames, pages of memory objects, kernel paging, heap
  src/synchronization/      the kernel's lock type, the lock order, and its checker for debug builds
  src/scheduler/            preemptive scheduler, the switch, data of each CPU, idle CPUs, timer ticks, cooperative executor
  src/objects/              object arena, kernel handles, object lifetimes, address spaces
  src/syscall/              int 0x80 dispatch and user-memory validation
  src/ipc/                  channel endpoints: pairs, queued handles, waiter wakeups
  src/process/              processes, user layout, ring-0 stacks, program loading, boot services
  src/console/              serial console, input, boot and panic display, recovery shell
  src/filesystem/           the RAM root with the FAT32 volume mounted at /disk, and its sync points
  src/devices/              PCI scan, block and network device binding (MMIO, DMA, polling), the wall clock, RDRAND
  src/tests/                QEMU test cases (test images only)
  handle-table/             no_std bounded handle table with generation/kind/rights checks (host-tested)
  object-arena/             no_std reference-counted object arena (host-tested)
  cpu-state/                no_std claims of threads, idle CPUs, and confirmations of several CPUs, with models of their steps (host-tested)
  wait-set/                 no_std entries of wait sets, with their lists (host-tested)
  fault-port/               no_std rules for stopped threads and their tickets (host-tested)
  mapping-table/            no_std table of the ranges of an address space (host-tested)
  message-queue/            no_std bounded message queue for channel endpoints (host-tested)
  cmos-rtc/                 no_std CMOS clock reading and strict decoding (host-tested)
protocols/kernel-abi/       no_std kernel ABI: handles, rights, kinds, errors, syscalls, records (host-tested)
protocols/network/          no_std network service protocol, version 2.0 (host-tested)
protocols/wire/             no_std bounded service message codecs and framing (host-tested)
protocols/word-count/       no_std counting service protocol, version 2.1 (host-tested)
system/device-manager/pci/  no_std bounded PCI enumeration, BAR decoding, capability walks (host-tested)
drivers/virtio/core/        no_std VirtIO 1.x transport and multi-chain split virtqueue (host-tested)
drivers/storage/virtio-blk/ no_std VirtIO 1.x block driver core, tested against a simulated device
drivers/network/virtio-net/ no_std VirtIO 1.x network driver core, tested against a simulated device
system/filesystem/ext4/     no_std ext4 reader and writer (host-tested)
drivers/display/boot-text/  no_std bounded ASCII text renderer for framebuffer diagnostics
system/filesystem/fat32/    no_std FAT32 backend: validated reads, ordered writes, a structural check (host-tested)
system/filesystem/vfs/      no_std VFS protocol, path normalization, bounded RAM file system (host-tested)
system/networking/stack/    no_std Ethernet, ARP, IPv4, ICMP echo, UDP, TCP, and DHCP and DNS clients for the network service (host-tested)
system/networking/http/     no_std HTTP/1.1 client: URLs, the request, an incremental bounded response parser (host-tested)
system/networking/tls/      no_std TLS 1.3 client: embedded-tls, certificates checked by rustls-webpki, P-256, P-384, and RSA, trust anchors (host-tested)
system/networking/netd/     the network service (package user-netd)
system/process/elf-check/   no_std validation of static ELF64 x86_64 executables, their thread-local segment, and their ABI version note (host-tested)
system/process/initramfs/   no_std canonical boot-archive format: parser and builder (host-tested)
system/shell/core/          no_std line editor, command dispatch, shell session (host-tested)
system/shell/sh/            the user shell (package user-sh)
system/utilities/           ls, cat, write, edit, mkdir, rm, rmdir, stat, sync, wc, wcd, ping, net, host, nc, fetch, date, hello, crash (packages user-<name>)
system/utilities/edit/core/ no_std editor logic: buffer, key decoder, screen, saving (host-tested)
runtime/native/             no_std user runtime: entry, syscall wrappers, heap, threads, panic handler
runtime/targets/            the compiler target of the programs, x86_64-axiom-user
runtime/native/heap/        no_std heap that grows by memory objects and gives them back (host-tested)
runtime/native/thread-block/ no_std layout of the thread-local variables around a thread pointer (host-tested)
tests/kernel/devicetest/    the program of the udev-stop, udev-blk, and udev-set cases (package user-devicetest)
tests/kernel/disk-driver/   a driver for a VirtIO disk outside the kernel, for the udev-driver case (package user-disk-driver)
tests/kernel/disk-client/   the client that tests and measures it (package user-disk-client)
tests/kernel/disk-protocol/ no_std private protocol of the two (host-tested)
tests/kernel/memtest/       the program of the mem-program case (package user-memtest)
tests/kernel/threadtest/    the programs of the thread-program, tls, futex, waitset, timers, spawn, and tickets cases (package user-threadtest)
tests/kernel/archived/      version 1.0 programs that the abi-version, delegate-end, and spawn cases run
tools/boot-image/           host tool: kernel ELF + ramdisk -> UEFI disk image
tools/debugger/             host tool: decode QEMU screen dumps into text
tools/mkinitramfs/          host tool: packs elf-check-validated programs into the boot archive
tools/mkext4/              host tool: builds deterministic ext4 test volumes
tools/mkfatdisk/            host tool: builds, lists, reads, and checks the deterministic FAT32 data volume
tools/netpeer/              host tool: the controlled peer for the network cases (ARP, ICMP, DHCP, DNS, TCP, HTTP, TLS, a router with one host behind it; test certificates in certs/)
tools/mkdatadisk/           host tool + no_std fixture description: the disposable test data disk
tools/build-image.sh        build the programs (release), the archive, the kernel, and the image
tools/programs.sh           the list of programs, their target, and its cargo settings (sourced)
tools/run-qemu.sh           build and boot in QEMU (--net: with the NIC and netpeer; --internet: on QEMU's user networking)
tools/test-serial.sh        automated QEMU test cases
tools/qemu-env.sh           shared QEMU/firmware discovery (sourced)
tools/notices.sh            the third-party notices a release ships (cargo-about, about.toml)
tools/check-programs.sh     no crypto or AVX instructions and no host paths in built programs
tools/check-layout.sh       source-layout and rule-8 check (first CI step)
tools/ext4-images.sh        compare ext4 test volumes with e2fsprogs, or build the committed ones
tools/ci.sh                 every required check, as run by CI
.github/workflows/          CI and tag-driven release workflows
docs/                       architecture, design, development, status, invariants, ADRs, release notes
```

## License

Copyright 2026 DashBrains

Unless a file or crate states otherwise, Axiom uses these licenses:

- Code uses MPL-2.0 by default ([`LICENSE`](LICENSE)).
- Crates in `protocols/` and `runtime/native/` use MIT OR Apache-2.0 at your option ([`LICENSE-MIT`](LICENSE-MIT), [`LICENSE-APACHE`](LICENSE-APACHE)).
- Documentation under `docs/` uses CC-BY-4.0 ([`docs/LICENSE`](docs/LICENSE)).

> This Source Code Form is subject to the terms of the Mozilla Public
> License, v. 2.0. If a copy of the MPL was not distributed with this
> file, You can obtain one at https://mozilla.org/MPL/2.0/.

These licenses do not cover the Axiom name or logo. Third-party crates keep their own licenses. `tools/notices.sh` lists them, and each release ships that list.

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for how to contribute and [`SECURITY.md`](SECURITY.md) for reporting security issues.
