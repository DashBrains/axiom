//! QEMU test cases, selected at build time by at most one `test-*` feature
//! and run by `tools/test-serial.sh`. With no case selected, the image is the
//! plain boot test.

#[cfg(feature = "test-elf")]
mod elf;
#[cfg(feature = "test-elf-malformed")]
mod elf_malformed;
#[cfg(feature = "test-handles")]
mod handles;
#[cfg(feature = "test-memory")]
mod memory;
#[cfg(feature = "test-process")]
mod process;
#[cfg(feature = "test-timer")]
mod timer;
#[cfg(feature = "test-user")]
mod user;
#[cfg(feature = "test-user-negative")]
mod user_negative;

use crate::arch;
#[cfg(feature = "test-breakpoint")]
use crate::console::println;

const SELECTED_CASES: usize = cfg!(feature = "test-breakpoint") as usize
    + cfg!(feature = "test-panic") as usize
    + cfg!(feature = "test-page-fault") as usize
    + cfg!(feature = "test-double-fault") as usize
    + cfg!(feature = "test-memory") as usize
    + cfg!(feature = "test-heap-oom") as usize
    + cfg!(feature = "test-timer") as usize
    + cfg!(feature = "test-shell") as usize
    + cfg!(feature = "test-user") as usize
    + cfg!(feature = "test-user-negative") as usize
    + cfg!(feature = "test-elf") as usize
    + cfg!(feature = "test-elf-malformed") as usize
    + cfg!(feature = "test-process") as usize
    + cfg!(feature = "test-handles") as usize;
const _: () = match SELECTED_CASES {
    0 | 1 => (),
    _ => panic!("enable at most one test-* feature"),
};

/// Runs the selected case, then exits QEMU with success. Fatal cases end in
/// the panic path, which exits with failure.
pub fn run() -> ! {
    #[cfg(feature = "test-breakpoint")]
    {
        arch::testing::breakpoint();
        println!("test breakpoint: returned");
    }
    #[cfg(feature = "test-panic")]
    panic!("intentional test panic");
    #[cfg(feature = "test-page-fault")]
    arch::testing::page_fault(0xdeadbeef000);
    #[cfg(feature = "test-double-fault")]
    arch::testing::overflow_stack();
    #[cfg(feature = "test-memory")]
    memory::run();
    #[cfg(feature = "test-timer")]
    timer::run();
    #[cfg(feature = "test-user")]
    user::run();
    #[cfg(feature = "test-user-negative")]
    user_negative::run();
    #[cfg(feature = "test-elf")]
    elf::run();
    #[cfg(feature = "test-elf-malformed")]
    elf_malformed::run();
    #[cfg(feature = "test-process")]
    process::run();
    #[cfg(feature = "test-handles")]
    handles::run_all();
    // Driven over serial by tools/test-serial.sh; ends when `reboot` resets.
    #[cfg(feature = "test-shell")]
    crate::shell::run();
    #[cfg(feature = "test-heap-oom")]
    {
        let too_big = alloc::vec![0u8; crate::memory::heap::HEAP_SIZE * 2];
        core::hint::black_box(&too_big);
    }

    #[allow(unreachable_code)]
    arch::qemu::exit(arch::qemu::ExitCode::Success)
}
