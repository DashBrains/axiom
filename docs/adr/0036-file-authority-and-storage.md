# ADR 0036: File authority and storage

- Status: accepted
- Date: 2026-12-28

## Decision

Resolve paths within an explicitly held directory root. Opening through that
root cannot increase authority. Separate path walking from operations on
opened objects. An open description keeps a node pinned. Duplicating the
description shares its offset and append mode while rights belong to each
handle.

Use an Axiom implementation of an ext4-compatible filesystem as the first
Unix-capable filesystem. Keep FAT32 and add exFAT for removable media. Put
snapshots in the volume service so updates, environment upgrades, rollback,
and local restore can use them with ext4. Define the ext4 feature profile and
durability contract before claiming compatibility. The target puts synced
files and the metadata needed to reach them on stable storage and requires
crash-atomic rename. For 1.0, support local
snapshots and a manual full copy to a second local disk. The tool must warn
that the copy is unencrypted. See [Axiom design](../DESIGN.md).

## Why and alternatives

A directory grant limits traversal to the authority supplied by the caller.
A volume snapshot lets the system recover data without asking ext4 to provide
a feature it lacks. Copying a consistent snapshot to a second disk also
covers loss of the original disk.

The FAT32 backend uses ordered write-through and a device flush to establish
durability. Before changing data it marks the volume unclean and flushes that
change. It clears the unclean state only through a successful sync. Automatic
repair at mount would add unbounded boot work and require guessing which data
to keep. Write-back would add dirty state that process exit would need to
preserve.

## Consequences

FAT32 rejects malformed metadata, presents names under its FAT-specific case
and alias rules, and refuses to move or remove pinned nodes. It degrades on a
failed write or flush and mounts an unclean disk read-only. An interrupted
operation can leave a volume requiring repair. The FAT32 rules do not define
the ext4 durability contract.

`edit` writes an exclusive temporary file beside the target, then renames it
and checks sync. Completion of the rename and confirmation of durability
are distinct. A storage error can leave the replacement installed without a
successful durability confirmation.

## Until replaced

- Filesystem services keep the tested RAM and FAT32 libraries, move their hosts out of the kernel, and replace indexed enumeration with service cursors.
- The namespace service replaces the fixed in-kernel `/disk` mount and lexical path walker with a service that preserves confinement through mounts and links.
- The volume service replaces the whole-disk-only data path with partition-aware volumes and snapshots.

## Evidence and history

[V1–V15 and R6](../invariants.md) describe the current contracts. The
[`vfs`](../../system/filesystem/vfs/src/tests.rs),
[`fat32`](../../system/filesystem/fat32/src/tests.rs), and
[`edit-core`](../../system/utilities/edit/core/src/file.rs) host tests
cover confinement, format checks, and saves. The `fs`, `fs-negative`,
`fat`, `fat-write`, `persist`, `edit`, and `editor`
[QEMU cases](../../tools/test-serial.sh) cover the current filesystems and
persistence. The target needs separate ext4 conformance, crash recovery,
snapshot rollback, and second-disk restore checks.

Restates
[0013](../archive/adr/0013-vfs-and-ram-filesystem.md),
[0017](../archive/adr/0017-read-only-fat32-at-disk.md),
[0018](../archive/adr/0018-fat32-writes-and-durability.md), and the save
decision from [0019](../archive/adr/0019-user-space-text-editor.md).
