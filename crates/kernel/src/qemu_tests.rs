//! QEMU test cases, selected at build time by at most one `test-*` feature
//! and run by `tools/test-serial.sh`. With no case selected, the image is the
//! plain boot test.

use crate::arch;
#[cfg(feature = "test-breakpoint")]
use crate::console::println;

const SELECTED_CASES: usize = cfg!(feature = "test-breakpoint") as usize
    + cfg!(feature = "test-panic") as usize
    + cfg!(feature = "test-page-fault") as usize
    + cfg!(feature = "test-double-fault") as usize;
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

    #[allow(unreachable_code)]
    arch::qemu::exit(arch::qemu::ExitCode::Success)
}
