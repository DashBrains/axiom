# Developing Axiom

Read [AGENTS.md](../AGENTS.md) and the latest entry in [status.md](status.md)
before changing code. [ARCHITECTURE.md](ARCHITECTURE.md) describes the running
system and its source layout. [DESIGN.md](DESIGN.md) describes the target.
[invariants.md](invariants.md) records guarantees the code must preserve.
The [roadmap](roadmap.md) gives the public milestone summary.

## Non-negotiable rules

1. Keep every completed QEMU case and host test green.
2. Implement only one milestone per run.
3. Every `unsafe` block has a nearby `SAFETY:` comment naming its invariant.
4. Validate user pointers, syscall numbers, lengths, handles, ELF fields,
   device descriptors, packet fields, and on-disk fields before use.
5. Resolve user-visible handles only through the calling process's handle
   table. Handle values are identifiers. Never pass raw kernel pointers as
   authority.
6. Rights never increase through duplication, transfer, or process creation.
7. Interrupt, exception, panic, and early-boot paths do not allocate or take
   locks that normal code can hold when interrupted.
8. Keep architecture-specific mechanisms under `kernel/src/arch/`, in one
   directory per architecture and behind narrow interfaces.
9. Public ABI layouts, syscall numbers, object kinds, rights, and error codes
   require an ADR to change once user code consumes them.
10. Optimize after a reproducible benchmark. Prefer the simplest mechanism
    whose correctness can be tested.
11. Use a separate data image for disk tests. Never use the UEFI boot image as
    a writable test filesystem.
12. Keep co-author trailers and agent or model attribution out of commits.

## Milestone workflow

Milestone briefs are maintained outside this repository. Give the person or
agent doing the work a brief with the prerequisites, scope, acceptance tests,
and stop conditions. Start a fresh coding-agent session for a milestone.
Inspect the code and tests first. Stop and mark the milestone blocked when a
prerequisite is missing or the brief contradicts the implementation. Do not
begin another milestone to fill the gap.

Record material boundary and invariant changes in an [ADR](adr/). Give the
evidence or requirement, alternatives, decision, and verification. Update the
design, architecture, or invariants that the decision affects. State which
behavior is proposed and which has been verified.

Document and uphold each unsafe operation's local preconditions. For every
service protocol, state its version, ownership rules, backpressure,
cancellation, peer-death handling, and relevant timeouts. Give
security-sensitive designs a threat model that covers inputs, arithmetic,
resource exhaustion, DMA, side channels, and confused-deputy risks as
applicable. Require explicit rights for privileged inspection and define
how hardened builds can restrict it.
Run the acceptance and regression checks and record the evidence and remaining
limits in [status.md](status.md). Mark the next milestone unstarted there.

After acceptance, review the remaining briefs against the evidence and revise
their scopes before beginning the next milestone. Split work that cannot be
reviewed and tested independently. Preserve superseded plans in history and
decision rationale in ADRs. Prepare the version and notes for approval when a
milestone completes a release horizon.

## Regression checks

Run `tools/ci.sh all` for each milestone. CI runs the same checks on
Ubuntu 24.04 and adds release QEMU runs. The debug cases run as three
parallel parts (`1/3` to `3/3`) and the release cases as five (`1/5` to
`5/5`), because a release build takes longer. The `QEMU tests` and
`QEMU tests (release)` jobs fail unless all parts of their profile succeed:

- `tools/ci.sh checks` runs the layout and rule 8 check, `cargo fmt --all --check`,
  `shellcheck` on `tools/*.sh` and the ext4 fixture scripts,
  `cargo metadata --no-deps`, and `cargo deny check`.
  It runs workspace Clippy with warnings denied for the normal image, each
  x86-64 kernel test feature, and all x86-64 cases together with
  `lint-all-cases`. It also checks the ARM64 loader and the kernel in its
  normal and three test configurations, and every program for
  `x86_64-axiom-user`. It then runs `cargo test --workspace --exclude kernel` and
  the host tests of runtime locks, UART polling, APIC register validation, timer calibration,
  and the CPU features for vector state. The standalone runtime lock fixture also has a
  `rustfmt` check and runs through Clippy. It builds the release image, prints the SHA-256
  of its boot archive for a comparison with other machines, checks that its kernel uses
  no vector register, runs `tools/check-programs.sh` on its programs, and
  generates third-party notices against `about.toml`.
  It also runs the Python 3.10+ performance harness host tests. Use
  `tools/bench-performance.sh --smoke` to run the four TCG boots locally.
- `tools/ci.sh ext4` runs in the checks job with a five-minute limit. It
  compares generated ext4 images at 1, 2, and 4 KiB block sizes with
  `e2fsck`, `dumpe2fs`, and `debugfs`. It also checks that `e2fsck`
  rejects an image with a damaged superblock checksum and that the committed
  volumes of the ext4 tests still have their recorded hashes. It gives 16,268
  disks of the ext4 crash tests to `e2fsck`, before and after Axiom's
  recovery, and compares the files with the model. Linux requires
  e2fsprogs 1.47.0 or later. On macOS the check uses Docker and a pinned
  Ubuntu 24.04 image. `tools/ci.sh checks` runs the ext4 Rust tests,
  which read the committed volumes, without these tools.
- `tools/ci.sh linux-reference` builds the three freestanding compatibility
  probes and compares them and four pinned BusyBox cases against
  expected frame streams. Ubuntu 24.04 x86-64 uses native chroots. macOS uses the
  pinned Alpine x86-64 kernel in QEMU. The independent CI job has a
  four-minute limit. It stays outside `tools/ci.sh all` and never uploads
  the fixture cache. See the [fixture guide](../tests/compatibility/linux/README.md)
  for prerequisites and comparison commands.
- `tools/ci.sh miri` runs the host tests of `virtio-core`, `virtio-blk`,
  `virtio-net`, `disk-protocol`, `program-heap`, and the runtime lock fixture under Miri. The
  wrap tests use fewer requests there, the simulated block disk is smaller, and
  the heap tests use fewer sizes and rounds. `program-heap` adds about half a
  minute.
- `tools/ci.sh qemu [N/M]` runs all x86-64 cases and the three ARM64 cases,
  or shard `N` of `M` when `N/M` is given. Cases have guest success and
  failure criteria and a host timeout.
- `tools/ci.sh qemu-release [N/M]` runs the same cases against release
  builds, or shard `N` of `M`. `tools/ci.sh all` leaves it out.
  Both profiles also run `boot sched threads` with one CPU in an
  unsharded run or in the last shard.
- `tools/ci.sh kvm [REPEATS [CASE...]]` runs the five SMP cases (`smp`,
  `smp-ipc`, `smp-unmap`, `smp-files`, `smp-lock`), or the named x86-64
  cases, under KVM with four CPUs on an x86-64 Linux host with a usable
  `/dev/kvm`. `REPEATS` defaults to 100. It prints the host CPU model,
  kernel release, and QEMU version at the start, builds each image once
  when cases repeat, and stops at the first failure with its serial
  log. `tools/ci.sh all` leaves it out.

Also run `tools/ci.sh qemu-release` and repeat `tools/ci.sh all` in an
Ubuntu 24.04 container with the CI packages `qemu-system-x86`, `ovmf`,
`qemu-system-arm`, and `qemu-efi-aarch64`.
On a Mac, exercise changed scripts through their normal entry points under
bash 3.2 because CI covers Linux. Boot the normal image with
`tools/run-qemu.sh`, drive the shell through stdin, and end with `reboot`.
For the ARM64 interactive smoke test, run `tools/run-qemu.sh --arch aarch64`,
observe the banner, and quit QEMU with Ctrl-A then X. Record both smoke tests.

A prior warm-cache run on an Apple M2 Pro took about 25 seconds for checks,
6 minutes for Miri, and 5 minutes for QEMU. A cold Ubuntu 24.04 container run
took about 12 minutes for the full set. See the
[historical status log](archive/status-0.5.md) for the run details.

The serial runner writes a line to stdout as each case finishes:

```text
RESULT case=NAME result=pass|fail boots=N status=S seconds=T accel=A [cpus=C [cpu_thread=multi]] [reason=TEXT]
```

`boots` counts the boots that ran. `status` is the last QEMU exit status or
`none` if QEMU never ran. `seconds` is wall time. `accel` is the QEMU
accelerator (`tcg` or `kvm`). x86-64 runs append `cpus`, and TCG runs also
append `cpu_thread=multi`. Failures append the first
reason with newlines replaced by spaces. Every case fails if the kernel log says that
the release of a reference failed, because then something dropped it twice.

### Kernel stack room

Test kernels (`qemu-test`) check unused room on every kernel stack: user-thread
kernel stacks, secondary-CPU idle stacks and the boot (kernel-thread) stack.
Normal kernels compile none of this code. Each stack is filled with a non-zero
pattern before its thread first runs and is never refilled while it runs. The
reaper scans a reclaimed user stack upwards from its guard page, stopping at
the first modified word, and the test runner scans the boot stack and any
still-live stacks when the case ends. Unused slots are skipped. If any scanned
stack left fewer than 512 bytes untouched (interrupts included), the kernel
panics. Each normally ending x86-64 case prints one line,
`Axiom: stack: deepest N of M bytes`, and `tools/test-serial.sh` fails if that
line is missing.

The network cases use UDP ports
47201 for QEMU and 47202 for `netpeer`. Set `AXIOM_NET_PORT` to move the pair
to that port and the next one for parallel runs. `tools/qemu-env.sh` reads it
for both the test runner and `tools/run-qemu.sh --net`. Use separate checkouts
for simultaneous runs. Images, logs, and FIFOs use fixed paths within each
checkout. Pass `--shard N/M` to `tools/test-serial.sh` (with `1 <= N <= M`).
The runner assigns the longest cases first to the shard with the lowest
estimated time. Cases run in table order within each shard. A shard without
a case passes. Use this option with `--release` or `--arch`. The runner accepts either a shard or
named cases and reports the number of cases in the shard.

### KVM runs

Set `AXIOM_ACCEL=kvm` to run x86-64 guests with KVM instead of the default
`tcg` emulation. `tools/qemu-env.sh` reads and checks `AXIOM_ACCEL` in one
place for `tools/test-serial.sh` and `tools/run-qemu.sh`. Selecting `kvm`
for ARM64 or on a host without a readable and writable `/dev/kvm` exits
with an error before launching QEMU.

```sh
AXIOM_ACCEL=kvm tools/test-serial.sh boot smp
tools/ci.sh kvm 100
tools/ci.sh kvm 10 smp-unmap
```

Under KVM, `tools/qemu-env.sh` passes `-accel kvm` in place of
`-accel tcg,thread=multi` (`thread=multi` is TCG-only; KVM runs one host
thread per vCPU and defaults to `kernel-irqchip=on` in QEMU 8.2). The
machine (`-machine q35`), memory (`-m 256M`), CPU model (`-cpu qemu64,+rdrand`,
or the per-session override), and RTC (`-rtc base=2024-02-29T12:00:00,clock=vm`)
stay the same. With KVM, QEMU 8.2 automatically enables KVM CPUID leaves and
`x2apic` while turning off `svm`, `acpi`, and `monitor` on `qemu64`;
`+rdrand` requires host hardware support; `-cpu max` acts as `-cpu host`;
and guest time and interrupts follow host hardware rather than emulation.

`.github/workflows/kvm.yml` is an optional workflow for hosted x86-64
Ubuntu 24.04 runners. It enables `/dev/kvm` via udev and splits the five
SMP cases across parallel jobs (splitting `smp-unmap` and `smp-lock` into
two halves above 50 repeats). Trigger it manually with `workflow_dispatch`
(validated `repeats` from 1 to 200 and optional space-separated x86-64
`cases`). Pull requests that modify the workflow or `tools/qemu-env.sh`
run two repeats of the five cases automatically.

### Performance gate on Ubuntu 24.04

Enable virtualization in firmware and boot Ubuntu 24.04. Allow at least 5 GB
free for the packages, toolchain, build and run records. The first run needs
network access for Rust crates and the pinned Alpine and BusyBox fixtures.

```sh
sudo apt update
sudo apt install build-essential git curl python3 qemu-system-x86 ovmf libarchive-tools power-profiles-daemon
sudo usermod -aG kvm "$USER"
```

Sign out and back in, then install Rust and enter the repository.

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none
. "$HOME/.cargo/env"
git clone https://github.com/DashBrains/axiom.git
cd axiom
```

Plug in the laptop, close other workloads and use
`powerprofilesctl list` to choose a profile to keep for the run. Run
`qemu-system-x86_64 --version` and check for 8.2.2. Allow four physical cores
on one package in the process affinity. The runner prefers a shared L3 and
keeps its work and QEMU helpers off the selected cores and SMT siblings when
spare cores are available. The run record identifies any shared core.

```sh
powerprofilesctl set balanced
sudo sysctl -w kernel.sched_schedstats=1
rustup toolchain install
tools/bench-performance.sh --gate
```

Allow several minutes for 12 to 32 boots, plus the first build and download.
The printed run directory holds `manifest.json` with outcomes, reasons and
comparisons, and the serial logs. Replay with `tools/bench-performance.sh
--replay RUN`. Exit 0 qualifies both topologies, 1 means a budget miss, 3 means
unqualified and 4 means a workload or harness failure. Ctrl-C saves partial evidence.

For functional smoke, select **Run the paired performance smoke under KVM** in
the KVM workflow, or use `tools/bench-performance.sh --smoke --kvm`.

### Linux reference commands

| Command | Result |
| --- | --- |
| `tools/ci.sh linux-reference` | Run the harness tests and all four Linux suites. A fixture outage or an absent Linux leg fails the comparison. |
| `python3 -B tests/compatibility/linux/reference.py fetch` | Fetch or verify the pinned executable in the private cache. |
| `python3 -B tests/compatibility/linux/reference.py compare applets REFERENCE CANDIDATE` | Validate both complete frame streams and compare output and exit status. Use `probe`, `startup` or `io` for the owned probes. |
| `tests/compatibility/linux/build-probe.sh lint` | Run Clippy for the freestanding Linux probes. |

### Linux compatibility in Axiom

Run `tools/test-serial.sh linux-probe` to build the owned static Linux
probe from Rust source and boot it from a read-only FAT32 volume. The
serial runner compares the two `LINUX_FRAME` lines byte for byte with
`tests/compatibility/linux/probe.expected.frames`. The probe first
expects a write from an unmapped guest address to return `EFAULT`, then
writes its line and exits with code 37.

The kernel checks baseline frames, objects, handles, threads, heap and
wait registrations after each pair exits. It warms up and then compares
resource and handle counts after 20 more guests in the same live service
and launcher. A separate run holds the worker at return and checks that
the control thread blocks in join. The test covers malformed handoff and its rejection reply,
launcher death at each handoff phase, worker error, service death,
an already expired deadline, deadlines during handoff and a call,
setup failure after handoff, a reported guest fault, refused and void
answers, an external end before address-space settlement, and ledger
drift. The VM case exercises reserve, map, unmap-to-reservation,
protection and ticket copies. A
second source-built probe verifies that an `ARCH_SET_FS` result reaches
the hardware FS base. The case uses the runner's requested CPU count.

Run `tools/test-serial.sh linux-applets linux-startup linux-io` for the
applet, startup and I/O comparisons. Each suite uses a private read-only
FAT32 volume with its executable and recipe. The service builds a
fresh file tree from the recipe for each guest. The startup program
reports stack, auxv and TLS properties and exercises raw thread exit.
The runner verifies the spacing of live stdout buffer addresses across
the two PIE placements. The I/O probe reports named syscall outcomes,
record fields, partial transfers, mapping contents and a terminal
unmapped write. The runner compares the frames against Linux. The
kernel checks resources after each guest. These cases use one CPU by
default.

Run `tools/test-serial.sh linux-stop` with `AXIOM_CPUS=1` or `4` to
exercise stop holds through the Linux service. The case checks separate
replies to two callers, cancellation and release, a stop while an older
report is delivered, and a syscall marked before dispatch. It also stops
a guest that runs without calls and checks exit, outside end, worker
loss, a deadline with active holds and invalid callers. The four-CPU
run checks a stop against a guest on a peer CPU.
Resource counts must return to baseline after each order. The case prints
call entries, scheduler switches, root loads and wake requests for two
empty `getuid` calls. The one-CPU case asserts four entries per call and
zero messages between the worker and the leader.

Run `tools/test-serial.sh --release linux-batch` with `AXIOM_CPUS=1` or
`4` to measure one and four simultaneous guests under QEMU TCG. Each guest
runs 20 batches of 256 checked `getuid` calls and measures an empty loop
with the same iteration count. The runner boots separately for timing
and counting. Counts include the first answer, final write and exit, and
teardown. Each boot has a 60-second limit and checks resource and wait
registration counts after the guests settle. Timings are virtual TSC
ticks for the test image and emulator.

The applet case checks the pinned BusyBox executable in a private cache.
The cache and the applet disk live under `RUNNER_TEMP` in CI and under
`target` for local runs. A cache miss requires access to
`auth.docker.io` and `registry-1.docker.io`. Network timeouts, HTTP
408 and 429, and server errors retry with growing pauses within a
90-second budget. A size or digest mismatch fails immediately. The
required QEMU checks and the release depend on that fetch. During an
outage, rerun the failed jobs once registry access returns. Keep the
fixture checks enabled.

### Delegated process cases

Run `tools/test-serial.sh delegate-end delegate-negative` to check process teardown
and direct creation through ring 3. Run `tools/test-serial.sh delegate-smp` on four CPUs
to check teardown channel withdrawal while a remote thread still runs and confirmation
of remote unmap and protect requests, including target end while an answer is held back. The tests park waiters and step the reaper
explicitly. They verify the per-process and system limits, check that validation
precedes publication, and build a child from a shared memory object through the
runtime. They install a channel reader with a queued byte before starting the child,
race an install against a start, and check that a move removes wait set entries and
wakes a sibling. The runner also checks that the kernel prints the full process and
thread names when an unhandled fault ends the process.

### Fault-port cases

Run `tools/test-serial.sh exceptions` to exercise the native fault
calls in ring 3. The first boot of `exceptions` runs a program with a handler
that maps 16 pages of a stopped thread's stack. The thread retries each
store with its general registers, flags, segment bases, and vector register
preserved. The runner checks that these faults leave no diagnostic.
The tenth boot reuses the same kernel image and reports its checks as
`fault-negative`. It checks refusal order, tickets, reaper work, readable
and closed waits, process teardown with 31 stopped threads, and delivery
across changes of a mapping. It can advance the reaper one step at a time
to check the order of turns without concurrent CPUs.

Run `tools/test-serial.sh delegate-spawn` to exercise the process builder.
The creator loads an archive image from a memory object with no file or directory
handle. Its child reports the exact grants. The case compares the same program's
initial registers and record through `spawn` and the builder, checks a record
that spans 64 KiB, and ends the creator after each call and between groups of a
source mapping. It checks that an opted-in running child can still answer a third
process. `cargo test -p process-builder` checks the ELF plan, validation order,
and how the record fits in memory.

Run `tools/test-serial.sh tickets tickets-negative` to exercise foreign
processes and ticketed memory copies in ABI 1.25. `tickets` runs ring-3 programs (`foreign-service` and
`foreign-launcher`, binaries of `user-threadtest`) to serve a foreign child's
start, 100 `int 0x80` calls, 100 `syscall` calls (verifying `rcx` and `r11`
reports and answered values), a page fault, vector and base preservation,
a second thread in the running child, a second child started from the first's
registers, and separate launcher-to-service handoff. The service reads a child's
write buffer through the ticket and writes back a result the child checks. It also checks two foreign
threads taking turns on one CPU through `syscall` with exact per-thread
registers and checked entry stacks, server death across six lifecycle stages, a
closed port with a held reaper (across `int 0x80`, `syscall`, and page fault),
a server waiting for a held foreign child with zero reaper steps, server or
port closure between the two holds of `process_create`, server chains,
`OUTLIVE_HANDLES`, legacy `wait` reason 5, and a version 1.0 caller.
`tickets-negative` checks permission inheritance and port refusals, empty
handle tables and refusal order for `process_install`, `fault_bind`,
`thread_start`, and `fault_answer`, wide foreign address limits and a
refusal without frames for page tables, and the trap matrix across `syscall`, `int 0x80`, `sysenter`,
`int3`, `int1`, another `int`, and a far call in both foreign and native
processes with `TF`, `NT`, `AC`, and `DF` set in ring 3, after `mov ss`, and
from the last mapped bytes (including `syscall` forwarding with detail 0 for
foreign threads, single-step and direct-answer flag and `rcx`/`r11` checks
after `syscall`, resume at the unmapped range end, and native `#UD` naming
the two-byte `0f 05` opcode for both unprefixed and `48 0f 05` prefixed
`syscall` with `rcx`/`r11` preserved and re-fault on resume without registers).
It checks copy refusal order,
the 8,192-byte bound, all-or-nothing writes, overlapping aliases, changes in
either address space, and invalidation of a ticket during a wait. Mapping changes
settle before an absent-page request or refusal. The case checks refusal scope,
the end of a waiting sibling, and two siblings copying in opposite directions.

Measured on x86-64 QEMU 11.1.2 (16,384-byte kernel stack): foreign-process
paths in `tickets` at revision `85d64cd`, the `syscall_instruction` paths at
revision `bdd033c`, and the two copies in `tickets-negative` at revision
`2a21297`. Debug figures include debug info unless noted.

| Path | Revision | Debug stack bytes | Release stack bytes |
| --- | --- | ---: | ---: |
| `process_create` (foreign) | `85d64cd` | 9,720 | 2,416 |
| `thread_create` (foreign) | `85d64cd` | 10,168 | 2,064 |
| `thread_start` (foreign) | `85d64cd` | 9,312 | 2,072 |
| `report_start` | `85d64cd` | 4,968 | 1,968 |
| `report_syscall` (`int 0x80`) | `85d64cd` | 5,224 | 1,984 |
| `syscall_instruction` (foreign `syscall`, `tickets`) | `bdd033c` | 5,064 | 1,768 |
| `syscall_instruction` (foreign `syscall`, `tickets-negative`) | `bdd033c` | 5,032 | 1,832 |
| `syscall_instruction` (native `syscall` `#UD`, `tickets-negative`) | `bdd033c` | 5,352 | 1,928 |
| `report` (foreign fault) | `85d64cd` | 5,816 | 2,320 |
| `fault_receive` | `85d64cd` | 9,928 | 2,384 |
| `fault_answer` | `85d64cd` | 11,080 | 3,024 |
| `fault_memory_read`, unaligned 8 KiB | `2a21297` | 7,352 without debug info | 2,032 |
| `fault_memory_write`, unaligned 8 KiB | `2a21297` | 7,368 without debug info | 2,016 |

Under QEMU `-icount shift=0,sleep=off` (release build, 99 complete forwarded
round trips, measuring emulator instruction and entry counts rather than
hardware time), one forwarded call through `int 0x80` and one through `syscall`
each make 4 kernel entries (the trap plus `object_wait`, `fault_receive`, and
`fault_answer`), 2 thread switches, and 2 address-space switches, taking 14,902
guest instructions for `int 0x80` and 14,913 for `syscall`.

### Wide address-space checks

Run `tools/test-serial.sh mem-negative delegate-end smp-unmap` to check
bounds, page-table builds and refusals, and teardown. The wide fixture prepares tables
in all 128 usable top-level entries, and tries to map and protect with too
few free frames for the tables. It checks mappings, frames, tables, objects, heap
allocations, handles, and references on refusal. The delegated fixture
starts a thread with high code, stack, and buffers. The root-in-use panic
checks use native roots. Sparse teardown uses the same root check and
verifies both per-hold limits on a wide root.

The figures below were measured with the original wide fixture in QEMU
11.1.2 with `-icount shift=0,sleep=off`. Its map and protect requests changed
one or two pages at a time. Its unmap still examined up to 511 slots past
the end of a mapping. The current fixture checks that each removal group
stops at the end of contiguous pages with entries to change. A map or
protect looks at no more than 1,024 parent entries and builds no more than 32
tables in one hold. The figures of this table are older than that change. See
[ADR 0062](adr/0062-several-cpus.md#the-longest-holds) for other holds.

| Operation | Fixture's longest release hold, guest instructions | Release stack bytes | Debug stack bytes without debug info | Debug stack bytes with debug info |
| --- | ---: | ---: | ---: | ---: |
| Map | 5,548 | 2,624 | 8,872 | 11,848 |
| Protect | 2,090 | 2,416 | 8,128 | 10,128 |
| Unmap | 49,741 | 1,896 | 6,048 | 7,408 |
| Teardown of 515 private tables | 171,960 | 2,168 | 3,936 | 4,488 |

The stack watermark includes syscall dispatch and the probe. The deepest
sample leaves 3,864 bytes of the 16 KiB kernel stack after reserving
672 bytes for a timer interrupt. See [ADR 0062](adr/0062-several-cpus.md#the-longest-holds)
for the measurement method.

### PCI message interrupt case

Run `tools/test-serial.sh apic` to check MSI on EDU and MSI-X on e1000e.
The runner adds both PCI devices to that session. The guest tests delivery,
masking, pending bits, and a message that arrives after the source is
disabled. `cargo test -p pci` checks malformed capabilities and the order of
the configuration and table accesses.

### Device reset case

Run `tools/test-serial.sh device-reset` to reset two disks that no driver owns.
The runner puts each one behind a `pcie-root-port`, because QEMU's
`virtio-blk-pci` has a function-level reset only there. The second disk has
`disable-legacy=off`, which gives it an I/O BAR. The other cases keep their
machine, and the kernel still binds the first modern disk on bus 0. A hook hides
the confirmation of one reset. `cargo test -p pci` runs the same steps against a
made-up device and clock, and holds the tests of every check.

### Device access cases

Run `tools/test-serial.sh udev-reset udev-stop udev-restart udev-blk udev-driver udev-set udev-negative` to exercise the
calls for devices through ring 3. The cases have the two disks of `device-reset`. The first one has an
MSI-X table of 12 entries, which is more than the 8 interrupts that a device can have.
`udev-negative` adds a second transitional disk for direct I/O checks. A secondary
CPU loads the driver root and inspects the hardware bitmap around grants,
withdrawal, and reset. It also holds a confirmation while the case inspects a
marked register range and an ended driver's changed prefix. Its
ring-3 proxy reads a real VirtIO register immediately after opening its BAR.
It also checks isolation on a direct switch between two drivers, access widths
at the boundary, revocation on the return from a stop, and disjoint ranges
sharing one bitmap byte. The host sends 300 bytes through COM1 during the
same boot. Loopback gives real bytes to the handoff tests. Injected UART
line-status bits exercise error handling on the normal and emergency output
paths. The restart case loads an open range immediately before the reboot
code must disable the map.

`udev-negative` also has a VirtIO entropy device that says it is one of several
functions. It could be reset, so only its group keeps it from being assigned. Another one
sits on the root bus, where QEMU gives it no reset. The feature
`device-hooks` adds fourteen switches. One stops all steps of the resets, so a test can look at a
device that is preparing or stopping. One holds `device_start` before it looks at the device, so a
test can end the process there. One hides the confirmation. One keeps transactions pending and
stops the clock of the reset, so the wait lasts as long as the test needs. One makes a device
refuse the command that lets it answer, and two more do that for MSI-X and for bus mastering. One
hides that an entry of the MSI-X table has kept its message. One puts a table that is mapped for the
first time in RAM, and one makes it too long for the kernel's window for device memory. One sends two messages in the middle
of an unmask, and one sends a message directly before a vector comes back. One takes all physical
addresses from the CPU for `device_memory`. One makes each group of a change to an address space
one page, so a change of four pages can be stopped in the middle. The same switch lets the kernel thread release
one pin of a device in each turn. No check depends on the speed of
the host. The runner also counts the log lines about devices that are assigned or stuck.

`device_start` turns bus mastering on, so a test that starts a device has one that can write to
memory. The hook `note` records the close, the end of the withdrawal, the start of the reset, the
restored BARs, the fence, and the release. `take_events` returns them as one number, with 4 bits
for each and the newest one lowest, so `0x123456` is a whole teardown. Event 7 is the return of
all vectors, between the fence and the release, event 8 a try that found a message on its way, and
event 9 the release of the last pin, directly before event 7. A device without an interrupt or a pin does
not record them. `watch` names four pages, and `left_at_start` tells
how many of them the page tables still showed when the next reset began. `udev-stop` also runs
`tests/kernel/devicetest`, which exits with 0 or prints the step that failed.

In `udev-blk` a program has the interrupt of the first disk and waits for it. The test kernel starts most
reads with its own code for the disk. `devicetest` runs there too, with a memory object from the test
kernel. It pins the object, sets a queue up by itself, reads a sector, and sleeps until the interrupt comes.
With one more object it starts a read that does not end, and writes the addresses that it got from
`device_pin` into that object. For this case the runner limits the disk to 512 bytes in a second, after
a first amount of 100 KiB. The program reads more than that at first, so the disk holds its next read back
for minutes. The test kernel ends the program meanwhile.

`udev-driver` runs a driver outside the kernel, `tests/kernel/disk-driver`, and its client,
`tests/kernel/disk-client`. The test kernel sends the client jobs as text, such as `write 384 64 1`.
For checks that need a request in flight, the driver publishes it and the test controls when
the disk is notified. Afterward the host compares `big.bin` and `copy.bin` on the writable
volume using `mkfatdisk --read`, and the sectors from 1,024 on of
`target/test-port-disk-1.img`. `cargo test -p disk-protocol` gives the parser of the requests random and
changed messages.

The last part of the case measures reads through this driver and through the one of the kernel. It prints
the least, median, and most time for the samples. For client jobs it prints totals from
dispatch through receipt of the timing report for calls, switches, and interrupts. A debug build makes 50 requests of each kind, to check that the measurement works, and a release build
1,000. No check depends on a time. For numbers that mean something, run it alone on an idle host:

```sh
tools/test-serial.sh --release udev-driver
grep -a -E 'times in us|calls|in the kernel' target/test-serial-udev-driver.log
```

`NewOwner` in `kernel/src/tests/devices/pins.rs` shows whether a frame is free. It takes every free frame
up to the ones that a case watches, and counts how many of these are among them.

`arch::testing::send_message` sends a message of a vector from the CPU to itself. It stands for one that a
device had on its way. A device cannot be stopped at the right moment for that.

`udev-set` puts the same disk and its interrupt in wait sets. The hook `arm_look` runs an action once,
directly after a round has looked at an entry, with the kernel lock held. A message there comes after the look at the count.
`send_in_place` in `sets.rs` sends one and spins until the handler has counted it, because nothing else can run at that point.
The hook must not take a lock or allocate, so make everything before it is armed. Most checks wait until a thread is parked and then
read which sources its park watches. A message that is lost leaves the thread parked, and the case fails when its
turns run out. A check that needs the disk itself waits until the disk has finished, and gives up after a time that
fails the case. `devicetest` with one memory object takes `set` behind the number of the disk. It pins its page as in `udev-blk`, and then waits for a channel, a timer, its disk, and the
interrupt in one set. The first boot uses one CPU for the ordered fixture.
The second boot runs `devicetest` with four CPUs and checks device, vector,
and resource cleanup again.

`udev-restart` starts the kernel shell beside a program that drives a disk, and the runner
types `reboot`. A hook in `arch::reboot` prints whether bus mastering is on directly before the
reset. The kernel cannot count checks after that, so the runner counts these lines.

### ARM64 boot cases

```sh
tools/test-serial.sh --arch aarch64 boot breakpoint panic
tools/test-serial.sh --arch aarch64 --release boot breakpoint panic
```

`tools/build-image.sh --arch aarch64` builds the UEFI loader and the
soft-float kernel. It puts both on one GPT EFI system partition. The ARM64
runner uses QEMU `virt-8.2`, Cortex-A72, TCG and a fresh copy of the firmware
variable store for each boot. It enables semihosting for trusted test images
built by the script. An ordinary ARM64 image prints its banner and halts.
The ARM64 serial logs use the prefix `target/test-serial-aarch64-`.
Set `QEMU_AARCH64`, `AAVMF_CODE`, or `AAVMF_VARS` to override the ARM64
emulator, firmware code, or variable-store template. The x86-64 runner reads
`QEMU`, `OVMF_CODE`, and `OVMF_VARS` for those overrides.

### Framebuffer cases

```sh
tools/test-serial.sh framebuffer-boot framebuffer-panic
```

The runner uses QEMU's monitor over a pipe to capture PPM dumps with
`screendump`. The host tool `framebuffer-dump` recognizes glyphs using
the renderer's font and prints a text grid. Assertions match decoded lines.
The runner waits for the monitor prompt and polls once a second.
`framebuffer-boot` runs the normal image with `-serial none` and captures
until the screen reports the shell's boot service starting. `framebuffer-panic`
panics while the boot writer holds its cursor lock. The runner waits for the
serial panic report, then captures until the message appears in the first
panic row. The panic guest halts because this case omits the debug-exit
device. The monitor's `quit` ends each run with status 0. The runner keeps
the monitor log, last PPM and decoded grid under `target/`.

### Adding a QEMU case

1. Add `test-<name> = ["qemu-test"]` in `kernel/Cargo.toml`. Include it in the
   case count and dispatch in `kernel/src/tests/mod.rs`, plus the feature lists
   for the syscall proxy and `counts()` if used.
2. Use `ExitCode::Success` for success (host status 33). Expected fatal cases
   use the panic path (35). A guest `reboot` under `-no-reboot` exits with 0.
3. Add the case to `session_table` and `check_case` in `tools/test-serial.sh`.
   The table selects the image, driver, link, disk, CPU, and description.
   Later boots use `CASE-N` rows. Interactive cases use `shell_steps` or a
   dedicated step list that `drive_guest` calls. Use `wait_for_count` for the
   correct `axiom> ` or `axiom$ ` prompt.
4. Assert exact lines or counts, with a deterministic timeout. TCG emulates
   time and every image starts the timer. Keep wall time out of assertions.
   Prompts have no newline, so a subsequent line can start with one or more
   prompts. Match it with `^(axiom[$>] )*` before the assertion text.
5. Update the [README test table](../README.md#automated-qemu-tests). Ensure
   CI covers the new case. Its Clippy and QEMU steps read the manifest and
   session table, respectively.

## Cutting a release

1. Update the workspace version in `Cargo.toml` and the lockfile if needed.
   Add `docs/releases/vX.Y.Z.md` and prepare a `release:` commit for approval.
2. After approval, land the release commit on `main` and confirm CI passed
   on that revision. Create an annotated tag there with
   `git tag -a vX.Y.Z -m "Axiom X.Y.Z"` and push it with
   `git push origin vX.Y.Z`.
3. The tag triggers `.github/workflows/release.yml`. It checks the tag, version,
   and notes, runs `tools/ci.sh all` and `tools/ci.sh qemu-release`, and
   publishes the UEFI image, `SHA256SUMS`, `THIRD-PARTY-NOTICES.txt`, and
   `RUST-LIBRARY-NOTICES.html`. Check that the workflow completed and published
   all four assets. The shell banner prints the workspace version.

## Engineering notes

These notes cover the implementation through 0.8.0. The
[0.1 build specification](archive/BUILD_SPEC-0.1.0.md) records earlier lessons.

### Build and tools

- The pinned toolchain is in `rust-toolchain.toml`. Keep per-package feature
  unification in `.cargo/config.toml` so host-only features stay out of bare
  metal. Test dependencies can still change target features in a workspace
  build. Put independent comparisons that need `std` or conflicting features
  in a host-only crate such as `netpeer`. Run workspace Clippy and tests.
- Use a `user-<name>` crate with `default-target = "x86_64-unknown-none"`,
  `user-runtime`, and `user_runtime::main!`. Its `build.rs` passes
  `-T link.ld --no-pie -znorelro --strip-all` with `rustc-link-arg-bins`.
  This makes only the program `ET_EXEC` and keeps the kernel a static PIE.
  RELRO can share a page with `.bss`, which the loader rejects. The runtime
  emits the ABI version note as `.note.axiom`. Each `link.ld` keeps that
  section beside `.rodata` and discards other notes. It places `.data.rel.ro`
  in `.data`, because that section makes its segment writable, and the
  read-only note cannot share a page with it. It also reserves the block of
  thread-local variables of the first thread at the start of `.bss`, and describes
  their template in `axiom_thread_local` at the end of `.rodata`. A program whose
  script lacks that symbol does not link. The part is the same in every script, so
  copy a whole script for a new program. Keep symbols out of `.tdata` and `.tbss`,
  because a symbol keeps an empty section in the file. Unstripped
  symbol names hash the checkout path. Bare-metal-only crates set
  `default-target` and `test = false` so mixed workspace commands can
  build host tools on ARM64 hosts. Use Cargo `--target` to override the
  package default. The layout check rejects `forced-target`.
- Build an x86-64 image with `tools/build-image.sh`, or pass
  `--target x86_64-unknown-none` explicitly. That is the target of the kernel. The
  programs always get `x86_64-axiom-user`. The script runs the packers for the
  host and rejects unsupported image targets before it writes artifacts.
  `--target aarch64-unknown-none-softfloat` selects the ARM64 image explicitly.
- `tools/programs.sh` has the list of programs, the target file, and the cargo
  settings for it. The image build and the Clippy step for programs in `tools/ci.sh`
  share them. The compiler flags are in `.cargo/config.toml` below the name of the
  target. Cargo builds `core` and `alloc` for it from `rust-src`, which takes about 10
  seconds once in a new `target` folder.
- Plain commands such as `cargo clippy --workspace` check the programs for their Cargo
  default, `x86_64-unknown-none`. No setting is needed, because the toolchain has a
  `core` for it. They skip only code behind a condition that differs between the two
  targets, such as `target_feature = "sse2"`. To check a program as it ships, run:

  ```sh
  cargo clippy --target runtime/targets/x86_64-axiom-user.json -Zjson-target-spec \
      -Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem \
      -p user-hello -- -D warnings
  ```

- The format of the target file is not stable. After a toolchain update, compare it
  with `rustc -Zunstable-options --print target-spec-json --target
  x86_64-unknown-none`, and check the data layout first.
- Register new programs in the list in `tools/programs.sh` and
  in the README program table. Archive names drop the `user-` prefix.
  Programs always build in release. Debug programs would consume most of
  the RAM filesystem's data budget. `mkinitramfs` refuses a program whose
  version note is missing or not the present version, also 1.0. `--archived NAME`
  accepts one program without a note or with version 1.0, for a binary kept from a
  release or built from the sources of one. `tests/kernel/archived` has three. A change to the version in `abi::version` needs a rebuild
  of every program, because a 1.n note must match the kernel exactly.
- Build reproducible archives through `tools/build-image.sh`. rustc can
  translate `/rustc/<commit>/...` panic locations into a machine-local
  toolchain path when `rust-src` is installed. The target rustflags keep
  the untranslated form. `core` and `alloc` of the programs are built from the local
  source, so the script replaces that path with the same form. Recheck the flag after toolchain changes. Cargo's
  `trim-paths` changed `edit`'s code only on Linux and was rejected.
- Cargo mixes host triples into build-script and proc-macro crate metadata.
  Those hashes propagate to dependent symbols and can change rustc's ordering
  of generic instances. `tools/rustc-stable-metadata.sh` supplies stable
  metadata for target crates. The image build also remaps cargo-home paths
  from registry panic locations. Cargo does not fingerprint the wrapper.
  After editing it, rebuild with a clean `target/x86_64-axiom-user` and
  `target/x86_64-unknown-none`. If
  archives differ, compare each program, its strings, and its disassembly.
- The programs use SSE and SSE2, and the kernel saves these registers. AES, GHASH,
  and SHA-2 use portable backends. `tools/check-programs.sh PROGRAM...` disassembles
  built programs and refuses AES, carry-less multiply, SHA, and AVX instructions. It
  also refuses a program that names the checkout, the cargo home, or the toolchain of
  the build machine. Run it after adding a dependency that can select such
  instructions. Turning SSE on for `x86_64-unknown-none` with a target feature is not
  supported.
- Rust code expects round to nearest and masked errors. Code that changes `MXCSR` or
  the x87 control word has to be assembly that puts the old value back before it
  returns to Rust. `tests/kernel/threadtest/src/rounding.rs` is an example.
- `tools/check-vector-use.sh KERNEL...` disassembles a built x86-64 kernel
  with `llvm-objdump` from the pinned toolchain. It refuses every vector
  register, every address relative to `fs` or `gs`, and the instructions for
  their bases. `fxsave64` must start the save function, and `fninit` with
  `fxrstor64` the load function. `llvm-objdump` does not print the segment of
  `xlatb`, `monitor`, `monitorx`, `umonitor`, and `clzero`, so the script
  refuses these as a whole. Each run first checks short listings that it has to
  refuse. New assembly in the kernel must keep to this. Programs that use these registers in a test belong in
  `arch/x86_64/testing/programs.rs`, which is data to the kernel.
- QEMU's emulation does not raise #XM, accepts reserved bits in `MXCSR`, and does
  not keep the x87 instruction and data pointers. The host tests of `abi` and
  the disassembly cover what a guest cannot show.
- On the pinned nightly, `__cpuid` is safe and atomic `fetch_update` is
  deprecated in favor of `try_update`. Adding an ABI error code can break
  exhaustive matches such as the editor's error text table. Update callers
  so each program can choose its message.
- Keep host scripts compatible with macOS bash 3.2. Avoid `timeout(1)`,
  associative arrays, fractional `read -t`, and `source <(...)`. Guard empty
  arrays under `set -u` and use `grep -a` on transcripts. Under
  `set -euo pipefail`, a no-match `grep` or a pipeline closed early by
  `head` can stop the script. Handle those expected statuses explicitly.
  Calling a function in an `||` list suppresses its normal `errexit` behavior.
- The normal image and `lint-all-cases` check for dead code. Single-case
  images need a crate-wide `expect(dead_code)` because each leaves dozens
  of test hooks or production paths unused. The cleanup measured 44 to
  119 unused items per feature. Per-item feature lists would cover about
  60 items and would have to track every case.
- Use a scratch index and `git write-tree` and `git commit-tree` to snapshot
  uncommitted work for a fresh-clone check without changing the real index.
  Check available disk space before running the Ubuntu container (about 3 GB).
  Copy the source and Git metadata without `target/` and install Git for
  `git ls-files`. Copied target timestamps can fool Cargo into reusing stale
  artifacts. Compare `sha256sum target/initramfs.img` across hosts and clean
  up the temporary copy and cargo home after the check.

### Memory, processes, IPC, and the console

- Level-4 entry 0 holds the bootloader's identity mappings, including the
  GDT and context-switch pages. Leave it untouched. Entry 1 is the user
  window `[0x80_0000_0000, 0x80_4000_0000)`. Entries 256 through 509 hold
  the bootloader's dynamic mappings, including the kernel image at
  `0xffff_8000_0000_0000`, stack and guard, boot info, framebuffer, physical
  alias, and ramdisk. Entry 510 holds the kernel heap at
  `0xffff_ff00_0000_0000`, the ring-0 stack pool 1 GiB above it, and the MMIO
  and DMA windows. The first user address space freezes the kernel half's
  top-level entries. Map new kernel areas under existing entries or before
  that point. The kernel's own root never maps user pages.
- User-reachable exception vectors 0, 1, 3 through 7, 10 through 14, 16, 17,
  and 19 have handlers that contain ring-3 faults and panic on kernel
  faults, except that a breakpoint of the kernel is only reported. The gates of `int 0x80` and of the
  breakpoint have DPL 3, and no others. QEMU TCG does not raise #SS on
  non-canonical stack addresses. QEMU 11.1 raised #GP in the test and 8.2
  raised #PF. Assert containment across versions. To exercise #SS itself,
  `test-user-negative` adds a not-present stack segment.
- Kernel code, including syscalls, runs until an explicit switch point. Block or
  yield only with locks released. A new lock is a `synchronization::Lock` with a
  `LockName` and a rank in `order.rs`. Take it in rising order, and drop values that
  free heap memory after a lock of rank 7 or 8 is released. A new interrupt handler
  calls `synchronization::enter_handler` first and drops the guard after it
  acknowledges the interrupt. Run the changed path in a debug build once, because
  only that checks the order. The reaper frees a user thread's ring-0 stack from the
  kernel thread after the thread has stopped. Keep syscall scratch buffers within
  the 16 KiB kernel stack budget. Current paths use at most two 256-byte paths, a
  1,024-byte I/O buffer, or one 1,514-byte frame. If a call uses a buffer for one kind
  of object only, put that part into a function that is not inlined, as `write_console`
  is. Then the other kinds do not carry the buffer. Message payloads and the reply of
  a `channel_call` use heap memory. Work for a stopped thread or an ended process
  belongs in a step of the reaper, and never on top of a call of another process.
  These are the deepest stacks observed on the paths exercised in debug on QEMU, measured
  from the top of the stack. The first table uses `CARGO_PROFILE_DEV_DEBUG=0`. A timer interrupt adds up to 488 bytes there at any depth. The
  probe filled the free part of the stack with a pattern before each call, and looked for the
  lowest changed word after it. It skipped calls in which the clock advanced, unless they had the same
  depth in each run. It also skipped calls in which a test hook ran, because a hook can run a whole
  second call on the same stack. The page fault was not measured with the others. `spawn` and the
  timer interrupt were measured again with the start record and the common frame of all entries.
  `write` was measured again when its part for the console got a function of its own. Its deepest path
  in debug is a file on the FAT32 volume, with the 6,920 bytes of the table and 8,416 with debug
  info. In release that path takes 3,088 bytes. There the console is deeper, with up to 3,848, because
  its buffer stays on the stack until the bytes are printed.
  The other rows are older, also than the atomic copies and page-table entries. A comparison before and after
  those showed `spawn` unchanged, and up to about 330 bytes more on the other paths that copy user memory or
  change a mapping. The deepest place of `spawn` is the check of the ELF file, in
  `elf_check::SegmentHeader::parse`.

  | Path | Bytes |
  | --- | --- |
  | `channel_call` without a file in a queue | 8,616 |
  | `channel_call` that moves a reader, with a changed file on the FAT32 volume in its queue, or gives back a reply with one | 8,600 |
  | `open` that creates a file on the FAT32 volume | 8,408 |
  | `map` | 8,176 |
  | `channel_send` that discards a reply with the last handle to such a file | 8,120 |
  | `rename` on the FAT32 volume, into a directory that has to grow | 7,960 |
  | `protect` | 7,456 |
  | `close` that writes a changed file to the FAT32 volume | 7,016 |
  | `write` | 6,920 |
  | `channel_create` | 6,856 |
  | `mkdir` on the FAT32 volume | 6,712 |
  | `read` | 6,504 |
  | `channel_receive` | 6,152 |
  | `wait_set_wait` | 5,808 |
  | `close` in every other case, such as the last handle to a process or a wait set | 5,352 |
  | `wait_set_change` | 4,736 |
  | `atomic_wake` | 4,728 |
  | `wait_set_add` | 4,664 |
  | `wait_set_create` | 4,584 |
  | `object_wait` | 4,496 |
  | `atomic_wait` | 4,376 |
  | `thread_wait` | 4,344 |
  | `sync` of the FAT32 volume | 3,136 |
  | A page fault that waits | 1,864 |
  | `thread_exit` | 1,808 |
  | The reaper on the kernel thread, whose stack has 80 KiB, without what lies above it | 5,208 |

  The process and thread calls below were measured again with a stack watermark
  around syscall dispatch in `delegate-negative`, `delegate-end`, and `spawn`.
  The table includes the probe's frame. The clock stayed put except in the
  debug-info samples for install and send, which can include a timer interrupt.

  | Path | Bytes without debug info | Bytes with debug info |
  | --- | --- | --- |
  | `process_create` | 7,464 | 8,936 |
  | `process_install`, eight moves into the last eight slots | 7,600 | 9,064 |
  | `channel_send`, 8 KiB and eight moves from a full table | 8,904 | 11,704 |
  | `process_end` | 3,376 | 4,312 |
  | `process_exit_info` | 6,424 | 7,832 |
  | `thread_create` | 7,784 | 10,424 |
  | `thread_start` | 7,184 | 8,608 |
  | `spawn` | 11,592 | 12,680 |

  The install and send rows used a caller with 256 handles. The install sample
  did not detach a reader's queue, so it does not measure releasing a queue
  with a modified file.

  **An ordinary debug build and CI include debug info.** Reserving the 672 bytes
  measured earlier for a timer interrupt leaves 3,032 bytes on the deepest path
  in this table. Measure both builds again after a change on one of
  these paths. Each value move in debug takes its size again. A large record in
  `Object` or in a process deepens every path that releases a reference.
- The end of a process does not remove its threads. It sets a mark, and each
  thread unwinds and stops at the return to user mode (S4, U9). A call that
  waits uses `objects::wait::until`, or `complete` if it has buffers. The round
  checks, and registers with `Wait::register` in the same hold. The loop removes
  the registrations and checks the mark. Pass `CallError::Ended` up with `?`,
  after giving back what the call holds. It never reaches a program.
- Several threads of one process can be inside calls at once (S8). Never find the
  work of a call through its process. Use `scheduler::current_thread`, or keep the
  value on the kernel stack. After each point that gives up the CPU, take the handle
  and the object again, because another thread can have closed or changed them.
- Release references outside the lock, with `objects::release`. A handle goes with
  `objects::close_handle` in the hold and `finish` after it. From the kernel thread,
  closing the last handle to a process runs user threads until it is gone.
- A new system call with a buffer goes through `syscall::user_memory`. Name
  each buffer once as a `UserBuffer`, then do the checks, the copy, and the
  effect in one `complete` round. The closure can run several times, so it
  must change nothing before `ready` succeeds, and it must take nothing from
  a value it computed in an earlier round. Device work goes between rounds,
  on kernel memory. A call can keep heap memory or a promise on its stack while
  it gives up the CPU, because a thread that has to stop unwinds (U9).
- `objects::address_space` makes every change to a user mapping. Prepare the
  change under `OBJECTS`, then call `Change::complete` without a lock. It owns one
  reference to the target until it returns. Look up the live address space on every
  hold. A wait for a range registers at the target. The reaper frees any ranges of an
  ended target, and the changer releases anything it already took out of the table.
  Only the mapping code writes user page-table entries, because the table of ranges
  must agree with them.
- A program finds its grants and arguments in the start record, whose address is in `rsi`.
  The kernel's `process/start.rs` and `process-builder` both use `abi::start` to write it.
  `Start` in the runtime reads it. Programs of version 1.0
  get grants in `rdi`, `rsi`, `rdx`, and `rcx`, and argument bytes through `r8` and `r9`. The small
  test programs inside a test kernel have no note and no record. `process::configure` gives them
  the registers that their case names. The shells use slot 0 for console and slot 1 for the base
  directory. The two service endpoints fill the remaining slots.
  `process::services::Service` lists a service's program, availability,
  and grants. A new service also needs a way for clients to reach it.
  Zero-length user buffers skip address validation. An empty Rust slice may
  have a dangling non-null pointer.
- Programs use a 64 KiB stack and at most 120 pages of ELF segments including
  BSS. Count the pages from the program headers. Take large buffers from the
  heap, which costs none of these pages. BSS costs pages, while a nonzero
  static initializer costs file bytes. Preserve the ABI rule when changing
  stack or program limits. Raising the page limit to 128 would put the
  `spawn` case's oversize file beyond RamFs's 512 KiB file limit.
- A program uses the heap after `extern crate alloc`. Use `try_reserve` where
  the program can go on without the memory, and allocate before the first effect
  that would need cleanup. A value that is large for the stack must be built in
  place: `vec![0; n]` does this, and `Box::new(value)` does not. Without `alloc`,
  a program makes no memory call.
- `user_runtime::thread::spawn` runs a closure as a thread. A dropped
  `JoinHandle` detaches it. The thread keeps its handle slot until a later
  spawn, join, or handle drop finds it stopped. The runtime then frees the
  stack if the closure returned and released its result. If no later operation
  runs, or the thread leaves with `thread_exit` before releasing its result,
  the stack stays mapped until process exit. A start temporarily needs a slot
  for the stack's memory object. The first start also needs a handle for the
  address space if the heap has not taken one. The program ends when `run`
  returns, also if threads still run. A new thread starts with the default
  rounding modes.
- `#[thread_local]` works with the pinned toolchain on both x86-64 targets, and needs
  `#![feature(thread_local)]`. Such a static needs no `Sync`, so use `Cell` or
  `RefCell`. Never hold a reference to one across an `await`: the pinned compiler
  accepts that, and the future could use the variable after its thread is gone. The
  block of the first thread counts toward the 120 pages. No destructor runs at the end
  of a thread.
- Large state of a service that must not run out of memory belongs in a constant static initialized in place.
  `Option::insert(value)` and `*self = Self::new()` first build the value
  on the stack. `netd` uses `Static::new(Service::EMPTY)` and resets a
  `tcp::Connection` field by field. Measure stack requirements at the
  greatest allowed path depth. The original HTTPS case hit the user
  guard page at 16 KiB, failed at 20 KiB, and passed at 24 KiB in that
  measurement. The later, deeper case failed at 44 KiB and passed at 48 KiB.
- The x86-64 framebuffer inherits the bootloader's mapping and cache
  attributes. The adapter bounds its layout before the console takes it.
  Preserve the boot and panic row split when changing renderer dimensions
  or output. [ADR 0057](adr/0057-framebuffer-emergency-output.md)
- The foreground child, or a process with a thread that parked for console
  input, keeps its claim on the input. It ends when the process loses its last
  console handle with `READ`, at the latest in the teardown after its end, also if
  nobody waits for it. The kernel shell reads nothing while it
  owns input. Shells handle one line per poll. COM1 initialization clears
  the UART FIFOs, so wait for the first prompt before sending input.
  Test ordering with `console::inject_input` because prompt-driven tests
  hide races. The editor draws immediately when a key produces a message
  so further keys in the same read do not erase it before display.
- Transfer copies authority. Close the sender's copy before expecting
  `PeerClosed` when the receiver closes its copy. An endpoint sent just
  after connecting can get `Busy` while its peer still sits in the
  connect queue. Retry briefly, as `nc` does, or make a plain request
  first.
- `sleep` and the times in service messages are ticks from now. The
  provisional calls that wait take a deadline on the monotonic clock. Make it once
  with `Deadline::after`, and pass the same one when a call has to be repeated. A
  client that gives a service some ticks waits for that time and a little longer.
  A service that keeps its times in ticks, such as `netd`, uses `Deadline::at_tick`.
- A service with a wait set pauses the entry of a client that it does not want to
  read. If it only skips the event, the next wait returns at once and the service
  never sleeps. It arms the entry in the same place that ends the reason. A dropped
  client needs no call for its entry. Events of one wait that are handled after each
  other can be out of date, so find the client by the entry number and not by its
  place, or take one event at a time.
- A channel in a wait set can also report room for a message. `netd` does not use
  that. It has to try again for want of message memory too, so it retries each
  tick. A blocked cancellation can go unnoticed until another timeout when the
  service does not read that channel.

### Storage and devices

- Run `tools/ext4-images.sh check` to compare all six ext4 image sets with
  e2fsprogs. To keep a sparse image and its expected contents, run
  `cargo run --locked -p mkext4 -- empty 4096 empty.img > empty.list` in
  the workspace. The tool requires a new image path. The manifest writes
  directory names and journal bytes in hexadecimal.
- The volumes in `system/filesystem/ext4/tests/images/` come from e2fsprogs.
  To add one, extend `tools/mkext4/fixtures/make.sh`, run
  `tools/ext4-images.sh make NEW-DIRECTORY` with Docker, compare the result
  with the committed files, and copy only the new ones. Then update
  `size.index`, `SHA256SUMS`, and the README there. Never replace an old
  volume to make a test pass. The fixture recipe replays the checksum-v3
  transaction on a copy with `e2fsck` and compares the file bytes after replay.
- The ext4 unit tests build journal transactions in memory, including a fixed
  seed run over the header, descriptor, payload and commit. Run them with
  `cargo test -p ext4 --lib journal::tests`.
- The crash tests of the ext4 writer run with
  `cargo test -p ext4 --lib writer::tests`. Add `-- --nocapture` to see the
  number of disks. `disk.rs` keeps every write since the last flush, `cuts.rs`
  chooses which of them survive, `recovery.rs` opens each disk, and `walk.rs`
  counts every block, link, and free bit of the result. `life.rs` has the
  model. None of them uses the library's parsers. A failure names the event of
  the cut and the kind of cut, and every run uses the same seed.
- `orphans.rs` has the traces of files that wait to be removed or shortened,
  and `damage.rs` changes one structure at a time. `files.rs` plants files with
  a given tree in `lost+found`. After each step the model writes new bytes to
  freed blocks that the writer calls usable. A block that is used too early
  then shows as damage after a cut.
- `writes.rs` has the traces of writes and growing files, and `history.rs`
  keeps every version of their bytes. `allocation.rs` damages what an allocation
  reads. `limits.rs` has the dearest writes, full trees, and calls that must
  change nothing.
- `names.rs` in the tests changes names in the model and in the volume, and
  compares each answer. `directories.rs` has the traces of names, `scans.rs` the
  end of scans and listings during changes, and `refusals.rs` the calls that
  must change nothing. `bounds.rs` builds the dearest directories by hand.
- `random.rs` plants files with random extents and shortens them to random
  sizes. Its other test writes at random places. `random_names.rs` mixes all
  operations, with few names and sizes, so that they collide. The model says
  what each call must give, and the test names the results that it must reach.
  For a longer run, raise `ROUNDS` in these files.
- `costs.rs` pins the blocks, visits, and device requests of ordinary calls, and
  `tests/memory.rs` the memory of a mounted volume. ADR 0058 repeats these
  numbers, so change both together.
- A new operation of the ext4 writer needs its calls in a trace of
  `simulation.rs`, `orphans.rs`, `writes.rs`, or `directories.rs`, its calls in
  `faults.rs`, and its effect in the model. A rule whose loss can damage a volume
  also needs a variant of `Mistake` in `src/mistake.rs`, with the scenario in
  `mistakes.rs` that finds it. Only the test build can plant a mistake.
- `tools/mkext4/fixtures/crash.pl` runs `e2fsck` on the disks of the crash
  tests. It accepts a line of output only if the disk has the cause for it, and
  compares the numbers in it. `tools.rs` reads these causes from the disk. Add
  a line only after the cause is known. A disk with a file that waits to be
  shortened goes to `debugfs`, which only replays the journal, because `e2fsck`
  1.47.0 can damage such a file. A repair rebuilds each directory of three
  blocks or more that has no index, apart from `lost+found`. The test names
  these directories and compares their entries. `DISKS` in `tools.rs` has the
  number of disks of each trace. A change of a trace or of the writer can change
  them, and then the check fails. Find out why before you write down new ones.
- `cargo test -p ext4 --test fuzz` damages ext4 volumes in memory. Every run
  uses the same seed and 20,000 cases. A failure prints the seed and the
  case. Set `AXIOM_EXT4_FUZZ_SEED` and `AXIOM_EXT4_FUZZ_CASES` for another
  or a longer run, which must end before the watchdog's 120 seconds. Give
  each fault that it finds a small test of its own in `mounted.rs`.
- `cargo test -p ext4 --test write_fuzz` damages 5,000 ext4 volumes and makes 32
  changes on each, through the public calls of the writer. `guard.rs` is the
  device. It has a parser of its own, checks each write when it arrives, and
  knows which blocks the running call may reach. `service.rs` makes the calls and
  compares what they promise. `ground.rs` counts a whole volume after its
  changes. A failure prints the seed and the case. Set `AXIOM_EXT4_FUZZ_CASE` to
  run one case that prints its calls. The seed and the number of cases have the
  variables of the other test, and the number must be greater than the case. `REACHED` in `run.rs`
  has the least number of each result, which only a run of 5,000 cases must
  reach. Give each fault that it finds a small test of its own in
  `src/writer/tests/` or `src/journal/tests.rs`.
- Inspect QEMU's `info pci` after OVMF assigns BARs. Keep driver logic in
  host-tested crates and simulate DMA by physical address. Test each
  acceptance and rejection. Put QEMU fault hooks behind the driver's
  `testing` feature. Compare simulated device behavior with QEMU. Early
  `virtio-net` expected `num_buffers == 1` but QEMU wrote zero without
  mergeable buffers. The dropped-frame counter exposed it. Keep counters
  visible in boot diagnostics or the `devices` command.
- Driver requests use tick deadlines, so start the timer before probing.
  A block request can stall its caller up to one second. Take leak
  baselines after initialization, including 10 block DMA pages, 18 NIC
  DMA pages when attached, and the window page tables. Fill and measure
  the entire receive pool before draining it to catch a lost re-post.
  Virtqueue descriptor 0 is valid within a chain. Track chain lengths in
  driver memory without reading back the device-visible descriptor table.
- The namespace is `Mounted<RamFs, Fat32<BlockDisk>>`. A node ID's top byte
  tags the volume. Backends keep it zero. Always resolve paths beneath
  granted directories. The VFS node interface defaults to `Unsupported`
  for unimplemented mutations. RamFs caps nodes at 128, data at 2 MiB,
  file size at 512 KiB, and directory entries at 64. Paths, names, and
  depth are bounded at 256 bytes, 64 bytes, and 16 components.
- RamFs reserves fallibly before mutation. Check its tree with
  `RamFs::check` after filesystem tests. `/bin` occupies space at boot
  and appears in root listings. Compare usage to that baseline.
- Place large caches on the heap with fallible allocation. An 8 KiB inline
  cache copied in a debug build double-faulted the boot stack. Indexed
  listings rescan from the start and cost quadratic time. Cap FAT32
  directories at 4,096 slots so even a looping directory returns.
- Test FAT32 with images from the independent `fatfs` implementation and
  with a disk that panics on out-of-bounds reads. Include invalid entries
  at chain boundaries. `fatfs` can miscount FSInfo free space, put
  long-name entries before `.` and `..`, and use the root cluster number
  instead of 0 in a child's `..`. Compare entries by name and count free
  space with `fat32`. Accept both root-parent encodings.
- Sync at explicit `sync`, last close of a written description, namespace
  changes on `/disk`, standalone `truncate`, the undoing of a changing open,
  and kernel-shell reboot. A change and its sync share the same disk turn.
  Closing only logs a sync failure. Call and check `sync` when durability matters. FAT32 refuses
  unlink or rename of an open node and rename over an open target with
  `Busy`. RamFs allows open-file unlink and rename.
- A failed FAT32 write or flush, or `Io` or `Corrupted` after the first
  change, degrades the volume. An unclean remount is read-only. Refuse
  mutations there before lookup. For deterministic write failures, use
  `block::fail_writes` in the test image. Actual device failures can also
  fail reads, so caches can change where an operation stops. Test truncate
  to zero and removal of long-name entries directly. Random structural
  checks missed those paths.
- Run `tools/test-serial.sh smp-files` for ordered file positions, disk
  handover to both user threads and the reaper, reserved slots in `open`,
  marks racing with file operations, and a reboot beside queued writes.
  The host checks the FAT32 volume after the guest resets.
- Each QEMU case gets an isolated data-disk attachment. Only a case's
  later boots reuse its writable image. `block` and `shell` use the
  writable block fixture. FAT cases with mutations use dedicated writable
  images. The common FAT fixture is built once per run and shared
  read-only. Its hash must match across hosts. Extra files require a
  separate disk kind such as `fat-tls`. They change listings and free
  cluster counts. In nearly full images, never truncate `filler.bin`.
- OVMF can write `NvVars` onto the first writable FAT volume. Give every
  boot a fresh variable-store copy with `prepare_firmware_vars`. The
  template lives beside the code image or comes from `OVMF_VARS`.
  Firmware maps can change when the QEMU CPU model changes. Assert
  kernel properties instead of fixed firmware region and frame counts.

### Guest tests and mutation checks

- Use the embedded `proxy` under `arch::testing::programs` to exercise real user
  pointers, syscalls, and handles. Hand-written user test code lives there.
  Proxy `post` starts a blocking call and `finish` collects it. Check
  `scheduler::state` with a deadline before acting through another proxy
  or the kernel. Use `ipc::kernel_pair` for paired endpoints and
  `process::close_in` to end a proxy's child. A lost wake hangs `finish`
  until the harness's 60-second timeout.
- `kernel/src/tests/deadlines.rs` has the checks for the deadline of a call.
  `TimedCall::check` gives a call that has to wait every kind of deadline and moves
  the clock on by hand. It leaves the call in a wait that never times out, and the
  case ends that one. Use it for every new call that takes a deadline.
- The feature `user-page-hooks` adds the hooks in `kernel/src/tests/hooks.rs` to
  the cases that need them. `memory::change_user_page` changes one user page. It
  can leave, arrive, or lose write access. `after_round` runs a queued change
  right after a round releases the lock, which is where a second CPU could act.
  `user-copy` also takes the user half of the page table away during each round,
  so a copy through a user address faults. With the hooks, the kernel also panics
  if this CPU frees the pages of a memory object while it holds the object lock. Only a debug
  build has this check, because only the lock checker knows who holds a lock. `hooks::arm` drops
  the old hook after it releases its own lock, because that frees heap memory.
- `smp-lock` boots 22 times and sends steps 1 through 9, then a through m. The first step
  does what is allowed, and enters every interrupt handler that returns, except those that only the start of the
  APIC uses. Steps 2 through b, d, and e ask the debug kernel to report a lock
  error with its name. The same mistakes do
  no harm in a release kernel, which has no checker, so there the case expects the boot to go on.
  Step c sends a message on a vector that no device has had, and every kernel has to panic.
  In step f two secondary CPUs queue for the same lock. The boot CPU
  reacquires it immediately after releasing it. Each of 1,000 rounds checks
  that the waiting CPUs take it in arrival order before the boot CPU.
  Steps g through m take process, space, pair and set locks in refused orders,
  with and without `OBJECTS`.
- `cpu-data` boots four times, also with the number of a step. Before the kernel sets up the CPU,
  a hook clears write protection, turns machine checks off, changes the memory types, turns global pages on, and loads the task
  register of another CPU. So the case shows what the kernel sets itself and not what the loader left.
- Every entry and both returns are in `arch/x86_64/entry.rs`. A new vector gets its code from `entry!`
  or `vectors!` there and a handler that takes the frame. The handler starts with interrupts off and has
  to return with interrupts off. A handler with a stack of the CPU must not wait or stop its thread, so
  a new one of these moves its frame first, as that of the debug trap does, or ends in
  `leave_emergency_stack`, which goes back only to the kernel. A test image for
  `exceptions` has two more things in each entry: a look at the frame and, in a system call, an NMI
  before the first instruction. Do not measure that image.
- `exceptions` boots ten times, also with the number of a step. Before the kernel sets up the CPU, a
  hook sets wrong values in `IA32_SYSENTER_CS`, `EFER.SCE`, `IA32_STAR`, `IA32_FMASK`, `IA32_LSTAR`,
  the local descriptor table, and `DR7`. The hooks in `arch/x86_64/testing/exceptions.rs` see every
  entry, inject `int 2` before the first instruction of `int 0x80` and CPU 0's `syscall` stub, and see
  each return to ring 3 directly before and after its look at the mark. They send the interrupts of
  devices while a program runs, end a process at that point, or damage the frame of one return. A
  program whose name starts with `axiom_user_flagged` sets AC, NT, DF, and TF before the instruction that faults.
  The later boots change a gate or a debug register, so that a program causes an NMI, a machine check, a
  double fault, or a debug trap at its return.
- QEMU 8.2.2, which Ubuntu 24.04 has, takes `int1` for an invalid instruction, delivers a ring-3
  single-step `#DB` after `mov ss` with `TF` set, and returns to an address that is not canonical and
  then finds no page there. Newer versions raise a debug trap for `int1`, suppress the step after
  `mov ss`, and raise `#GP` for a non-canonical return, as CPUs do. For `int1` and the non-canonical
  return, `exceptions` accepts the exact record of either, and `tickets-negative` does for `int1` and
  the preliminary `mov ss` step. QEMU 11.1.2 also clears `DF` on `syscall` even when bit 10 is absent
  from `IA32_FMASK`, so `exceptions` reads `IA32_FMASK` directly.
- `cpu-start` boots x86-64 with one, two, eight, and nine virtual CPUs. It checks the
  number that reports, return of startup frames, stack guards, nudges with secondary
  timers masked, per-CPU `IA32_LSTAR` and equal `IA32_STAR`/`IA32_FMASK`/`EFER.SCE`
  across all secondaries, and a controlled `syscall` probe with an unmapped stack pointer
  on CPU 1. It then enables a secondary timer and checks that it leaves the system clock alone.
  It also checks panic on the boot CPU and on a secondary while a third CPU waits to print,
  simultaneous panics, and reboot while a halted CPU owns `PCI`. The host checks the disk
  after reboot.
- `cpu-start-late` holds a CPU in the startup page until its report is abandoned, rejects a
  different MXCSR mask, then starts another CPU, and checks `Settings` comparisons including
  `IA32_STAR` and `IA32_FMASK`. A second boot panics while a CPU is still
  in the startup page. `cpu-start-no-frame` makes the allocator decline the low page.
- The x86-64 harness uses one TCG thread per virtual CPU and defaults to four virtual CPUs.
  `AXIOM_CPUS` overrides the count for cases without a fixed topology. A short
  one-CPU regression run is `AXIOM_CPUS=1 tools/test-serial.sh boot sched threads`.
  The interactive `tools/run-qemu.sh` also defaults to four x86-64 CPUs.
  With several CPUs, a test may not assume:
  - that a posted call waits for a hook armed afterward (arm before `post`, and use `arm_for` when another thread can hit a round);
  - that a started program has not read input or finished an unheld change before the test checks (`hold_changes` or `hold_creates` pauses it);
  - that `finish`, `returned`, or `kernel_yield` leaves ended processes unreaped before a concurrent hook runs;
  - that a stopped or exited thread can be reaped before its CPU releases its claim (`has_stopped` checks `is_reapable`);
  - that another thread has parked or moved CPUs after a peer event or `place_test_thread` without waiting for that state;
  - that two unplaced threads share one CPU or advance at the same rate across virtual CPUs.
- `smp` boots four CPUs. It checks per-CPU ring-3 execution and the return of the
  startup frames. It checks 100 local ticks without a switch on a lone CPU and
  forces a thread to migrate between two secondary CPUs across 32 sleeps.
  Ring 3 checks its vector state and thread pointer. Six threads without fixed
  placement finish their sleeps while the boot CPU stays in the test. An idle
  secondary wakes the executor every round while the test checks that a boot
  CPU user thread runs and the reaper collects a stopped thread. The last test masks a
  secondary timer and uses a nudge to stop its spinning program.
- The first `smp-ipc` boot has one CPU. `at` in `kernel/src/tests/smp_ipc.rs` is called at each point of a switch
  and of the idle steps, and a check plans what happens at one of them. A nudge of this CPU becomes a
  real interrupt. CPU 1 never runs. A check sets its bit in the idle mask and counts its nudges. Most
  checks stop the timer, so a lost wake hangs the case until the limit of the harness. The boot CPU never
  nudges itself for the kernel thread, so the case counts the calls of `work_for_kernel_thread`.
  The second boot runs messages and calls between secondary CPUs with the
  participating timers masked. It holds a receiver on its old stack while a
  message arrives and holds a stopped thread until the kernel thread goes idle.
  It also publishes two input bytes and delivers one interrupt. Both readers
  run on secondary CPUs before a timer interrupt can arrive.
- `smp-stress` runs four processes without fixed placement on four CPUs with
  QEMU's `-cpu max`. In each seeded round, a thread from each process records its
  CPU's task register and waits at a shared barrier until all four threads arrive.
  The case checks that more than one CPU ran them. It also checks each memory
  handle sent around the ring, every shared-file append, and the final resource
  counts. Its default QEMU timeout is 30 seconds.
- In `smp-holds`, `at` in `kernel/src/tests/smp_holds.rs` is called before a hold of a call
  that has no rounds, before a release, before a `write` prints, and before a reader takes a byte. A check
  plans one action for one thread at one of these points, after a number of times there. If a call gets one
  more hold before that point, the number in the check changes with it. Write a new hold on the caller's
  handle table with `with_own_handles`, which refuses a marked thread, and never use it to clean up.
- The first seven `smp-unmap` boots use the requested topology. Hooks do what another CPU
  would do: change a mapping between a fault and the first hold of its handler, set the accessed and the dirty
  bit between a load and a store of an entry, and write to a page after a chosen word of a copy. That write
  splits the copy in two. All other copies run as in a normal kernel. `watch_holds` notes the frames in use
  after each hold of a release. `change_in_fault` runs a program, and returns how many faults and drops of a
  translation there were. The later boots damage the page tables or free some that a CPU uses, and have to
  panic. Boot eight exercises confirmation with synthetic roots on secondary
  idle stacks. Boot nine parks a real unmap between groups of a 1,024-page
  range, moves it to a second CPU, and checks the reply from the sibling's CPU.
- Change a page-table entry only through `Slot` in `arch/x86_64/paging/entries.rs`, and user memory only
  through `UserBytes` beside it. A Rust reference to the bytes of a page that a program can write is a bug, also
  in a test hook. Use `memory::peek_user` and `memory::poke_user` there.
- To see how long the kernel holds a lock, read the time-stamp counter in `Lock::lock` and in the drop of its
  guard, in a copy of the tree. Start QEMU with `-icount shift=0,sleep=off` to count instructions instead of time,
  because a single hold can take 1 to 3 ms only since the emulator translates new code in it.
  [ADR 0062](adr/0062-several-cpus.md#the-longest-holds) has the longest holds.
- The host tests of `kernel/cpu-state/` run small models of the idle steps, the switch, and the
  request for a confirmation in every order. Each model also has wrong variants, and a test expects
  that every one of them fails. If you change a rule of the crate, change the model with it.
- Wait on the kernel thread with `scheduler::kernel_wait`. It looks at the condition with interrupts
  off, before each halt and after it. Never look at the wake flag of the executor there, and do not take
  the kernel lock. Look at an object between two waits, if only the kernel thread changes it.
- The feature `proxy-siblings` lets a proxy have more threads. `Proxy::sibling`
  creates one that takes calls through a mailbox of its own, so two calls of one
  process can wait beside each other. `turns_until` runs user threads until a state
  is reached. Use it instead of a count of turns.
- The feature `thread-hooks` adds to `user-page-hooks` what `stop`, `last-close`,
  `delegate-end`, `fault-wait`, `threads`, `threads-negative`, `futex`, `waitset`, and `timers` need. `exit_beside` ends a process in the exact
  round that a test names. A second thread cannot do that, because it runs only when
  the first one has given up the CPU. A hook after a round is the point between the
  check and the park. `turn` gives user threads one turn and the reaper none, which shows what
  a call has left when it returns. Compare `resources` before and after each
  group, and check that `registrations` is 0.
- `delegate-end` looks at the end of a process between two steps.
  `reaper::run_one_step` does one step, and only `turn` and `turns_until` may run
  beside it, because every other way to wait runs the reaper too. `skip_turns` makes
  the reaper skip one ended process. An end of a channel wakes its watchers also when
  the object goes, so a check of the signal keeps a reference to the end. Take handles
  to threads with `process::handle_behind` before a process ends, because its own
  table is empty when `wait` returns. Read the memory of a program, its slot, and its
  root before that too. A wait for one program gives the reaper turns, and those can
  also take what another ended program had. `fpu-preempt` waits with `yield_now`
  until its programs have stopped, and reads all their pages first. `delegate-end` runs
  `family-1.0`, a program from `tests/kernel/archived` that starts itself as its child.
  The case also gives a proxy a handle to another address space. It checks the refusal
  before the last thread stops, the empty object after teardown, and waits at the target.
  It holds map, protect, and unmap between groups until a replacement has the old root.
  A separate hook pauses an unmap after it takes an object out of the target table.
- The eighth `smp-unmap` boot starts eight CPUs. An idle-stack mailbox loads
  real roots and reads pages on the secondary CPUs. The test holds replies and
  root loads at named points. It can suppress nudges and advance the asking CPU's
  tick count to check retries and diagnostics without a wall-clock assertion.
  Steps d and e of `smp-lock` check that confirmation rejects a lock or
  disabled interrupts in debug builds.
- `spawn` starts `start-report` and the archived `start-1.0`. Their entry points are not that of the
  runtime. They store all registers first, and write them into a file. The case builds the bytes of the
  record itself, and not with `abi::start`, so a mistake there shows. For the damaged records it changes
  the stack of `hello` between its creation and its start. A refused start grants a file that has no
  other handle, because a lost reference to a long-lived object changes no count. Without a grant there
  is no file for a report. Then the exit status of `start-report` is the address of its record, or 2 if a
  register is wrong.
- `futex` drives `atomic_wait` and `atomic_wake`. `wake_as` wakes as a thread of a program would,
  from the kernel thread, so no program runs between two steps of a check. Use it where a check says
  what holds before the woken thread runs. `Waiter::result` waits until the call has begun, moves the
  clock past its deadline, and returns the result. So a lost wake is `TimedOut` and no hang.
  `Waiter::rest` has the number of times the thread ran, which shows a wake for nothing.
  The runtime jobs count atomic syscall entries and look at the program's current
  word waiters in the scheduler. The kernel opens the mutex, Once, and condition
  notification gates after the expected workers park. It also waits for the
  odd worker to park before starting the first turn. It freezes the test clock
  until the short condition deadline parks, then advances to that tick. The host
  fixture sends a notification from inside the mutex wake stub before unlock
  returns. The detached jobs use observation handles to check exact thread stops
  and compare resource counts while the program is still live. The second boot
  runs the word-wait and lock jobs on four CPUs with the real clock, including a
  shared wake through two mappings of one memory object.
- `mem-program`, `thread-program`, `tls`, and a group of `futex`, of `waitset`, and of `timers` drive ordinary programs through
  `kernel/src/tests/job_program.rs`. The program does one job for each message and
  replies `ok` or what went wrong. `tests/kernel/threadtest` builds six programs, and
  `tools/build-image.sh` packs each one only into the image of its case. If a
  program ends without a reply, its end of the channel closes in the teardown, and the
  harness gets `PeerClosed`, although it keeps the handle to the program. The variables of
  `tls-pages` have a size that is no multiple of their alignment. Keep it so, because
  the other two programs also pass with a block that starts at the wrong offset.
- `timers` stops the clock with `clock::with_ticks_paused` and moves it on with `pass`, so every check
  knows the exact tick. Timer interrupts still run, and so does the kernel thread. `turns_until` then
  counts turns, because its limit in ticks never comes. `Waiter::parked_until` reads the tick until
  which a thread is parked, which shows a wrong deadline before it passes. A new wait can get a
  timer that a program has just added, so add several timers that are due before a thread waits. The
  jobs of the program run while the clock does. They also run in a second boot
  with four CPUs.
- `waitset`, `timers`, and `udev-set` share the calls in `kernel/src/tests/set_client.rs`.
- `waitset` drives the calls through proxies in `kernel/src/tests/waitset/`. It counts the looks
  that a wait takes with a hook in `syscall/wait_set.rs`, so a scan of the whole set fails without
  a time limit. It runs the reaper one step at a time to see how many entries each hold takes out.
  Its hooks between two rounds must not allocate while they hold a lock of a test kernel, because
  the heap has a lower rank. Its last group fills the limit of all sets, so a set that an earlier
  group left behind fails it.
- `shm` sends one counted length and a read-only memory grant to the real
  `wcd` program. The test fills the object through the writer's mapping.
  It also parks two senders on one full queue and drains one slot, which
  must wake both before either claims the slot. A hook closes a peer
  between the readiness check and park to test that the scheduler keeps
  the wake. `shm-negative` tests a ring-3 store against the receiver's
  read-only mapping.
- `msg` and `msg-negative` use the proxy's sixth syscall argument for the
  receive header. They check transfers, sender labels, closure, failure
  order, queue limits, and allocation failures. Compare both resource
  counts and heap use after each group. A new endpoint can lose its reader
  and drain a full queue while a writer keeps it alive.
  They also check each condition of a channel in `object_wait`, when it holds
  already and when it comes true, and every refusal of the call. `threads` does the
  same for a thread and a process, and `udev-reset` for a device.
- `msg-call` drives requests, reply matching, reservations, deadlines,
  and teardown through ring 3. Its clock hook sets the arrival tick for
  the exact deadline cases. Its ID hook advances the next ID to 0xFFFF
  to test wraparound with an abandoned ID. The page and handle hooks use
  the same kernel paths that supply pages and withdraw handles.
- `limits` fills handle tables, the object table, and the kernel heap. It prints the
  heap in use at each load. Its `Crowded` leaves only holes of a chosen size in the heap,
  so that one allocation fails and the smaller ones succeed. Its `Full` leaves no hole of
  64 bytes, and a test then makes one hole larger in small steps, so that a call fails at each
  of its allocations. Values that a test keeps
  on the heap count in `resources`, so take the count before you make them.
- `kernel/src/tests/mem_client.rs` drives the memory calls through a proxy.
  `Proxy::for_version` takes the ABI version of the program it stands for.
- `tests::counts` tracks frames in use, user pages, address spaces, live
  objects by kind, kernel handles, ring-0 stack slots, and filesystem
  nodes, data, and pins. Compare after each cycle. To test an exhausted
  arena, `hooks::Fillers` takes every free place, or all but a given number, and
  gives them back when it goes. It disables growth while active. The shared
  arena starts with 1,024 slots and grows to 2,048. It can fill even when a
  program's handle table still has free slots.
  Update `Object`, `Object::kind`, finalization and its
  bounded release list, `tests::counts` as appropriate, `ObjectKind::ALL`,
  the frozen-number test, and the shell's `objects` counters for a new kind.
- Run actual binaries with `loader::start_program`. For console tests,
  inject chunks only into an empty ring (255 bytes usable). Poll
  `process::try_wait` around `scheduler::kernel_yield` with a tick deadline.
  Check that the program consumed all input. Print a newline after it
  exits if it may have left a partial line. Check saved files through the
  proxy and with host `mkfatdisk --list` and `--check` on a writable fixture.
- `services` and `netd` use ring-3 clients to check HELLO admission,
  reader moves, and request and reply ownership. The `services` fixture
  runs the real `wc` binary, inspects the kernel-assigned request ID,
  and checks that `wc` reports an unknown outcome and sends no second
  count. `netclient` supplies shared network test helpers.
- `HeldService` in `kernel/src/tests/held_service.rs` stops a service after each round of
  its system calls. So a case can make several sources ready before the service waits, and
  keep one always ready, on a host of any speed. It uses the hook after a round, which comes with
  `user-page-hooks`.
- Test images start no boot services by default. To test one, call
  `services::start` and give a proxy its connect endpoint. For programs
  using slot 3, start both services. Check idleness using the service's
  process, `process::thread_slot`, and `scheduler::switch_ins`, compared
  with a busy baseline. In interactive images the boot services count
  toward `objects` and `mem`.
- `case_boots` counts boots. Each session has its own log and
  `check_case` branch. Interactive sessions can use the `disk` image.
  Kernel tests use their case image. Between boots, `host_check` checks
  structural and clean state and `host_lists` checks names and sizes.
  `drive_session` sends CR-terminated lines. Use `r:TEXT>>KEYS` for raw
  keys followed by a new occurrence of TEXT, and `q:KEYS` to end a user
  program. Full-screen programs repeat status text. Use `expect_seen`
  and account for preceding escape sequences when matching a line.
- Tests pin the RTC to `2024-02-29T12:00:00,clock=vm`. `date` prints a
  leap-day timestamp, and the RTC and interrupt timer follow guest time even
  on a busy host. Interactive boots use the host clock. Keep test certificates
  valid at the pinned date and for interactive tests. `clock-2` boots the
  same image without RDRAND and checks the unavailable path. For later
  boots that must not keep a writable disk, select the disk kind before
  the fallback `keep` rule. Use injected RDRAND failures to test exhausted
  retries and report paths covered only through injection.
- Break each newly tested invariant once, check that the test fails,
  restore the tree, and log the result. A pair of redundant checks can
  mask a mutation. Check both directions of a count or lifetime rule.
  Verify the mutation actually matches and changes behavior. A surviving
  mutation can expose a fixture that never builds the relevant input.
  A panic can expose an unchecked boundary, as with an HTTP size limit
  raised past its buffer. Use checked slicing even when a limit applies.
- Run mutations alone and keep the source stable during side copies and
  full checks. Search for mutation text and compare the restored archive
  with a clean build. Assert each scripted replacement matched. Split
  long runs if the host tool has a timeout. Use a whole-process-group
  timeout for hangs so the test binary dies with the runner. QEMU once
  ignored the watchdog's SIGTERM on macOS. Set an outer timeout and
  investigate logs that stop growing.

### Network tests and clients

- The serial runner uses `prepare_network_args` and the session table to
  attach the NIC and start `netpeer` before QEMU. Case options include
  `--lease` and `--dns`. The runner sends a quit frame behind queued data so
  the peer handles those frames and logs totals. It kills the peer if that
  send fails. Check `target/test-netpeer-<session>.log` with
  `expect_peer_lines`. `expect_clean_peer` rejects `bad`, `unexpected`, and
  `other` lines. Interactive `--net` uses `target/netpeer.log`.
- OVMF sometimes sends IPv6 neighbor solicitations before the guest
  resets the NIC. This happens on both Linux and macOS. Neither `romfile=`
  nor PXE switches stopped it. The peer logs pre-guest foreign frames
  separately. Repeat new networking cases on Ubuntu.
- `netpeer` embeds test commands in the guest's own traffic. It handles
  `axiom:` echo data before returning the echo reply. The ordered dgram
  link and `netd`'s frame processing ensure earlier frames precede the
  reply. DNS query names similarly select test responses. When the peer
  plays multiple hosts, qualify the remote host's log lines and keep
  the original peer's patterns. Have the peer check destination MACs
  and ARP next hops since the guest cannot inspect what the peer saw.
- DHCP, DNS, and TCP use explicit time in host-tested state machines.
  Keep sending in the service. Malformed fixtures should differ from a
  valid packet by one defect, so an earlier validation cannot mask the
  check. Do not retry at or beyond a deadline. Assert counts only where
  timer order is deterministic. When adding a capability, review tests
  for the former refusal and preserve the reason for each assertion.
- Short cases do not exercise long timers. An ARP expiry (60 seconds)
  coinciding with a transfer exposed a lost TCP window update only in
  smoke testing. Reproduce with a shorter timer in scratch builds that
  still allows retransmission. Re-owe segments that could not be sent
  and have no retransmission timer. A peer that sends must probe a shut
  window. Accept legal races such as data in flight when a reset arrives.
- Use real programs against the controlled peer for smoke testing.
  Treat public Internet runs as interactive evidence. Remote sites
  fail independently. Drive the serial session with timed CR-terminated
  input, then Ctrl-A x to quit, under a process-group timeout.
- Measure actual server behavior with the guest's choices before changing
  bounds. A host `openssl s_client -showcerts` probe showed the chain length
  limit firing before issuer validation. A scratch host crate can run
  the guest library over a `std` socket with trace logging to diagnose
  record handling. Keep those features outside the workspace.
- Compile code-size probes with runtime input, including input lengths,
  and consume their results. Volatile reads and writes kept earlier
  probes from disappearing under optimization. Confirm this in
  disassembly. Test the verifier with inputs that exercise each validation
  step. OpenSSL rounded a requested 2,049-bit key down to 2,048 bits.
  The fixture uses an 8n+1-bit key made in a scratch crate that
  `tools/netpeer/certs/make.sh` preserves.
- Generate and commit the test PKI deliberately. Its random keys would
  otherwise change fixtures. A host test compares the anchors to `ca.der`.
  Current test windows run from 2024-01-01 to 2036-01-01. Verify captured
  public certificate fixtures at their capture time.
- `fetch` opens `file.part` exclusively, completes the response, renames
  it over the destination, and syncs. Its error path removes the temporary
  file when possible. Use the same pattern for downloaded files.
