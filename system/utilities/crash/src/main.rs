//! `crash`: announces itself, then writes to an unmapped address. The page
//! fault ends only this program (the `userland` case checks that the shell
//! and kernel carry on).

#![no_std]
#![no_main]

use user_runtime::Start;

user_runtime::main!(run);

/// Below the user window's first program page: never mapped.
const UNMAPPED: usize = 0x10;

fn run(start: &Start) -> u64 {
    if let Some(console) = start.console() {
        let _ = user_runtime::write_all(console, b"crash: writing to an unmapped address\n");
    }
    // SAFETY: none. This deliberately faults; the kernel contains the page
    // fault and ends the process, so the write never completes.
    unsafe { core::ptr::write_volatile(core::ptr::with_exposed_provenance_mut::<u8>(UNMAPPED), 1) };
    1
}
