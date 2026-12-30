# Archived programs

Programs as a release shipped them. Later kernels have to run them unchanged
([ADR 0044](../../../docs/adr/0044-kernel-abi-version-and-entry-library.md)), so
never rebuild or replace one. `SHA256SUMS` has their hashes.
`tools/build-image.sh --test-case abi-version` checks these and packs the files with
`mkinitramfs --archived`.

| File | From |
| --- | --- |
| `hello-1.0` | `hello` in the boot archive of `axiom-v0.7.0-x86_64-uefi.img`. The image of 0.6.0 has the same bytes. |

`hello-1.0` is a program of ABI version 1.0. It has no version note and uses no
vector register. Its source is `system/utilities/hello` at the tag `v0.7.0`, under
MPL-2.0. The runtime and the ABI crate in it are under MIT or Apache-2.0, as is
Rust's `core`.
