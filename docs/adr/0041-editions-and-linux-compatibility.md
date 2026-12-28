# ADR 0041: Editions and Linux compatibility

- Status: accepted
- Date: 2026-12-28

## Decision

Axiom Base combines the kernel, core services, and selected components.
The minimal configuration boots without Linux compatibility. A second
Base configuration includes the Linux service and a minimal Alpine
userland. Its package set is a later decision. Axiom Server and Axiom
Desktop both include Linux compatibility. Server starts with Alpine
userland, including its SSH server. Native tools replace pieces over
time, and a native C library serves Axiom's own userland. Desktop uses
Axiom's own display service and compositor, with Linux applications
shown as windows. See [Axiom design](../DESIGN.md).

Run Linux compatibility as a user-space service. Start by forwarding
Linux syscalls to it. Write the handlers against one transport-independent
interface so a restricted execution mode can replace forwarding if chosen.
That routing decision remains open. This separates Linux compatibility
policy from the frozen native ABI.

Use one Linux-service instance per environment. Server environments
belong to native accounts and have separate roots and processes.
Communication goes through the network service under policy and through
explicitly shared folders. Desktop has one environment per user and a
separate Linux-only home from its first release. Access to native files
uses grants. Start with independent Alpine root copies. A shared
read-only base needs its own storage design.

## Why and alternatives

A Linux VM would add a second kernel and a virtualization layer.
Putting compatibility inside the Axiom kernel would expand privileged
policy and tie it to Linux behavior. Keeping the handlers independent
of syscall transport lets the project compare modes without rewriting
the service. Independent environments give each service group or desktop
user a separate authority boundary. A lighter mode in which environments
share a service process would be a weaker guarantee, and Axiom must label it
as one.

## Consequences

Keep native and Linux authority distinct. Installation, updates, and
rollback precede the full Linux service. Base can qualify without Linux.
Server and Desktop have separate workflow gates. A browser used to qualify
Desktop must keep its sandbox enabled. The SSH login mapping, the
Linux GUI bridge choice, and the Base-with-Linux package set remain open.
The bridge is chosen after the same workload has run over both X11 and
Wayland.

## Evidence

The prototype's [current architecture](../ARCHITECTURE.md) has no edition
or Linux compatibility implementation to qualify. Target evidence includes
the Base boot workflow, a Linux syscall canary on both reference
architectures, differential checks against Linux, environment isolation
checks, and the Server and Desktop workflows under
[ADR 0040](0040-qualification-and-release-evidence.md).
