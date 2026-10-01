//! `hello`: prints "hello from user mode" and exits with 42 (the M8
//! contract, kept by the `elf`, `shell`, and `userland` cases).

#![no_std]
#![no_main]

use user_runtime::Start;

user_runtime::main!(run);

/// Exit status on success.
const EXIT_OK: u64 = 42;
/// Exit status when writing fails: `EXIT_WRITE_FAILED + error code`.
const EXIT_WRITE_FAILED: u64 = 100;

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return EXIT_WRITE_FAILED;
    };
    match user_runtime::write_all(console, b"hello from user mode\n") {
        Ok(()) => EXIT_OK,
        Err(error) => EXIT_WRITE_FAILED + u64::from(error.code()),
    }
}
