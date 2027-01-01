# Axiom roadmap

Axiom 1.0 aims to be a usable everyday operating system on a capability microkernel. The goal is to install it, update it, recover it, browse the web in a sandboxed browser, develop software, and run servers such as nginx and Ruby on Rails with PostgreSQL.

This roadmap is a plan under review. It carries no dates, and release numbers can change.

## Current state

Today, [Axiom 0.8.0](status.md#080-today) is a prototype that boots in QEMU on x86-64 with a serial console, and shows its boot messages and panics on the screen. Programs can share memory, run several threads, and wait for many objects at once. Drivers and filesystems still run inside the kernel.

| Release | Completed work |
| --- | --- |
| [0.1](releases/v0.1.0.md) | UEFI boot, serial shell, memory management, timer, and typed handles. |
| [0.2](releases/v0.2.0.md) | Preemptible user programs loaded from validated ELF images. |
| [0.3](releases/v0.3.0.md) | User shell and utilities, writable FAT32 storage that survives reboot, and a text editor. |
| [0.4](releases/v0.4.0.md) | Channel IPC, a user-space network service, and HTTP and HTTPS downloads. |
| [0.5](releases/v0.5.0.md) | Routing, Internet access through QEMU, HTTPS to public sites, and [0.5.1](releases/v0.5.1.md), [0.5.2](releases/v0.5.2.md), and [0.5.3](releases/v0.5.3.md) fixes. |
| [0.6](releases/v0.6.0.md) | One message format for the network and counting services, and one interface for the machine-specific kernel code. |
| [0.7](releases/v0.7.0.md) | A first ARM64 boot in QEMU, and boot messages and panics on the screen on x86-64. |
| [0.8](releases/v0.8.0.md) | Shared memory and a program heap, threads, larger messages, wait sets, timers, and clocks. An ext4 library that the system does not use yet. |

ADRs [0044](adr/0044-kernel-abi-version-and-entry-library.md), [0045](adr/0045-memory-objects-and-user-copy.md), and [0046](adr/0046-handles-and-messages.md) define the shape of the new kernel interface. ADRs [0048](adr/0048-jobs-and-quotas.md), [0049](adr/0049-revocation-domains.md), and [0050](adr/0050-exceptions-and-foreign-execution.md) add jobs with limits, revocation, and fault handling. ADRs [0051](adr/0051-system-manifest-and-settings.md), [0052](adr/0052-service-lifecycle.md), and [0053](adr/0053-event-log-and-audit.md) define the system manifest, service lifecycle, and audit. ADR [0063](adr/0063-delegated-process-control.md) defines how a program builds and ends another one. ADRs [0059](adr/0059-threads-thread-local-storage-and-vector-state.md), [0060](adr/0060-device-access-from-user-space.md), [0061](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md), and [0062](adr/0062-several-cpus.md) define threads, device access, waiting, and several CPUs. Release 0.8.0 has the version check, memory objects, the new channels, threads, waiting, and clocks. It also has the first steps of device access and of the work on several CPUs.
ABI 1.21 supports creating and controlling stopped processes, mapping their address spaces,
and installing handles before the first start. ABI 1.22 adds fault ports and register answers
for native x86-64 processes. ABI 1.23 adds direct I/O ports and mediated serial input for test
images. ABI 1.24 adds foreign x86-64 processes with wide address spaces,
empty handle tables, start reports, `int 0x80` and `syscall` forwarding, action 3, and serving-process
settlement. ABI 1.25 adds ticketed memory copies. ABI 1.26 adds `fault_stop`.
A process-builder library (`system/process/process-builder`) loads static native and Linux
images into delegated address spaces, and a user-space Linux service runs pinned BusyBox
applets and owned probes on x86-64 QEMU ([ADR 0064](adr/0064-forwarding-linux-system-calls.md),
[ADR 0066](adr/0066-linux-service-stop-controls.md), [gap report](reports/linux-canary.md)).
The ring-3 process loader service, jobs, revocation, the manifest, the service lifecycle,
and audit remain planned.

Axiom also has its own ARM64 UEFI loader and a minimal ARM64 kernel, built
from source and run in QEMU. The ARM64 canary exercises entry, serial output, and exceptions.
The [architecture interface](adr/0047-kernel-architecture-interface.md)
defines what the ARM64 memory work needs before it can run common kernel code.

## Stages toward 1.0

See the [design](DESIGN.md) for the target architecture.

| Stage | Name | Scope |
| --- | --- | --- |
| 0 | Foundations | Define every service message once, record the design decisions for the new kernel interface, achieve a first ARM64 boot, and display panic messages on screen. |
| 1 | Mechanisms | Add shared memory, threads, several CPUs, device access from user space, and a first static Linux program to test the design. |
| 2 | Service boundary | Move drivers, filesystems, and process loading out of the kernel, limit device memory access with an IOMMU, add paging, then change the kernel interface once and freeze it. |
| 3 | Safe to keep | Add ext4-compatible storage with snapshots, NVMe and SATA disks, USB keyboards and storage, accounts, IPv6, an installer, updates with rollback, recovery, local backup, and export of the audit trail to another machine. |
| 4 | Linux and Server | Build a user-space Linux service with Alpine Linux packages to run nginx, SSH, a firewall, PostgreSQL, and Ruby on Rails. Add swap, handling of low memory, and basic debugging of Linux programs. |
| 5 | Desktop | Build Axiom's own display service and compositor with Linux apps in windows, a sandboxed browser, everyday applications, sound, and software-rendered games. |
| 6 | Hardware, ARM64 and trust | Add USB hubs and hotplug, more device drivers, power management, Server and Desktop on ARM64, verified boot, and disk encryption. |
| 7 | Qualify 1.0 | Test every 1.0 feature, execute long runs and fault tests, and complete a security review. |

## Reference hardware and scope limits

QEMU is the reference test machine for x86-64 and ARM64. Axiom 1.0 makes no claim about any physical machine that was not tested.

Axiom 1.0 will not include:

- macOS, Windows, iOS, or Android app compatibility
- 32-bit architectures
- Apple hardware
- RISC-V

Planned after 1.0:

- Printing
- VPN
- Containers and virtual machine hosting
- A translated interface

Stretch goals that may land if time allows:

- GPU acceleration
- Wi-Fi and Bluetooth
- Multiple displays
- A screen reader
- A physical ARM64 board
