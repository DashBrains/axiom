//! Link the program at its own entry point without a Linux dynamic loader.

fn main() {
    for arg in ["--no-pie", "--no-dynamic-linker", "--entry=_start"] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
