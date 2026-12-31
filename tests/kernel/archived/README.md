# Archived programs

Programs of a release, or built once from its sources. Later kernels have to run them
unchanged ([ADR 0044](../../../docs/adr/0044-kernel-abi-version-and-entry-library.md)),
so never rebuild or replace one. `SHA256SUMS` has their hashes. `tools/build-image.sh`
checks these for the cases that need a program, and packs the file with
`mkinitramfs --archived`.

| File | Case | From |
| --- | --- | --- |
| `hello-1.0` | `abi-version` | `hello` in the boot archive of `axiom-v0.7.0-x86_64-uefi.img`. The image of 0.6.0 has the same bytes. |
| `family-1.0` | `delegate-end` | Built from the sources of the tag `v0.7.0`, with `family-1.0.rs` as the program |
| `start-1.0` | `spawn` | Built from the same sources, with `start-1.0.rs` as the program |

All are programs of ABI version 1.0. They have no version note and use no vector
register. The source of `hello-1.0` is `system/utilities/hello` at the tag `v0.7.0`.
That, `family-1.0.rs`, and `start-1.0.rs` are under MPL-2.0. The runtime and the ABI crate in the
programs are under MIT or Apache-2.0, as is Rust's `core`.

No release has a program that closes a running child or ends before it, so
`family-1.0` was made for that. In a checkout of the tag, `family-1.0.rs` took the
place of `system/utilities/hello/src/main.rs`, and this command built it with the
toolchain that the tag pins:

```sh
RUSTC_WRAPPER="$PWD/tools/rustc-stable-metadata.sh" \
    AXIOM_IMAGE_TARGET=x86_64-unknown-none \
    cargo build --release --target x86_64-unknown-none -p user-hello \
    --config "target.x86_64-unknown-none.rustflags=[\"--remap-path-prefix=$HOME/.cargo=/cargo\"]"
```

With the program of the tag itself, the same command gives the bytes of `hello-1.0`.

No released program tells how the kernel started it, so `start-1.0` was made for that. It
was built in the same way from `start-1.0.rs`. Its `rustflags` also have
`\"-Clink-arg=--entry=report_start\"`, because it stores the registers before the runtime
runs.
