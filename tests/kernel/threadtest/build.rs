//! Links `user-threadtest` as a non-PIE `ET_EXEC` at the address fixed by
//! `link.ld` (inside the user window). These link arguments apply
//! only to this crate's binary; the kernel stays a static PIE.

fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rustc-link-arg-bins=-T{manifest_dir}/link.ld");
    println!("cargo:rustc-link-arg-bins=--no-pie");
    // No symbols either: their names hash the checkout path, which would
    // make the boot archive differ between machines.
    println!("cargo:rustc-link-arg-bins=--strip-all");
    // No RELRO: nothing is relocated at run time, and a RELRO segment would
    // share a page with `.bss` (elf-check refuses overlapping pages).
    println!("cargo:rustc-link-arg-bins=-znorelro");
    // This program stores its registers before the runtime runs.
    println!("cargo:rustc-link-arg-bin=user-start-report=--entry=report_start");
}
