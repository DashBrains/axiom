//! Links `user-hello` as a non-PIE `ET_EXEC` at the address fixed by
//! `link.ld` (inside the user window, ADR 0010). These link arguments apply
//! only to this crate's binary; the kernel stays a static PIE.

fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rustc-link-arg-bins=-T{manifest_dir}/link.ld");
    println!("cargo:rustc-link-arg-bins=--no-pie");
    println!("cargo:rustc-link-arg-bins=--strip-debug");
}
