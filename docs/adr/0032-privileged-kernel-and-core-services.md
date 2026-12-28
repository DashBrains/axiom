# ADR 0032: Privileged kernel and core services

- Status: accepted
- Date: 2026-12-28

## Decision

Axiom keeps scheduling, address spaces and memory protection, kernel objects and
capabilities, IPC, and interrupt and fault delivery in the privileged kernel.
The kernel starts the supervisor through a bounded bootstrap. The supervisor,
process loader, device manager, namespace service, event log, and security
audit service are core services in user space. Audit has its own service
boundary. The supervisor owns the emergency console in user space. The kernel
keeps its panic path and serial output.

The device manager gives drivers their device authority. Filesystem services
own file contents and metadata. The namespace service resolves paths, and
clients use the resulting file endpoints with their owning services. The
network stack already runs in a service. Drivers, filesystems, networking, and
compatibility services are selected components. The counting service `wcd`
remains a test and demonstration fixture. See [Axiom design](../DESIGN.md).

## Why and alternatives

The kernel can enforce isolation without knowing file, device, or network
policy. A bad request or component failure can be handled within that
component's authority. Keeping drivers and the VFS in the kernel was useful
before the kernel could delegate device access and support service IPC.
Permanent placement there would leave their parsers and policy in the
privileged fault domain.

## Consequences

Boot must establish service authority explicitly. Clients reach services
through capabilities. Moving the namespace, a driver, or the loader does not
waive confinement, device ownership, or image validation. Separate decisions
cover the manifest, lifecycle and restart, and the event log and audit
contract.

## Until replaced

- The supervisor and service directory replace kernel-shell launch and fixed service grant slots.
- The process loader and emergency console move general ELF loading, the
  recovery shell, and the shell-driven test entry point to user space.
- The service cutover moves normal boot to user-space drivers and filesystems. The ABI break removes the old privileged code.

## Evidence and history

The current boot and component ownership are in
[Architecture](../ARCHITECTURE.md). Current console ownership and service
access are checked by C1–C3 and X7 in [Invariants](../invariants.md) and by
`input`, `shell`, `spawn`, `services`, and `netd` in
[the QEMU runner](../../tools/test-serial.sh). These cases exercise the
prototype. Qualification of the target needs a service-only boot, confined
authority, and end-to-end failure and restart checks for each component class.

Restates the placement and access decisions from
[0006](../archive/adr/0006-interactive-serial-shell.md),
[0013](../archive/adr/0013-vfs-and-ram-filesystem.md),
[0015](../archive/adr/0015-user-spawn-and-process-abi.md),
[0016](../archive/adr/0016-pci-dma-and-virtio-block.md),
[0021](../archive/adr/0021-multi-source-waits-endpoint-transfer-services.md),
[0022](../archive/adr/0022-virtio-net-and-the-frame-handle.md), and
[0024](../archive/adr/0024-the-network-service.md).
