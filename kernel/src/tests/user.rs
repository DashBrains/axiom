//! `test-user`: a ring-3 program writes through `int 0x80` and exits; timer
//! interrupts taken in ring 3 return to it; the kernel stays responsive.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use alloc::boxed::Box;

use crate::arch::testing::programs::Program;
use crate::arch::user::UserReturn;
use crate::console::println;
use crate::memory;
use crate::process::usermode::{self, UserContext};
use crate::scheduler::clock;

/// Loop iterations for the ring-3 spin; long enough to span timer ticks.
const SPIN_ITERATIONS: u64 = 50_000_000;

pub(super) fn run() {
    assert_eq!(usermode::run_hello(), Ok(UserReturn::Exited(7)));
    println!("test user: hello exited with 7");

    let before = clock::ticks();
    let context = UserContext::new().expect("user context");
    let exit = context
        .run(Program::Spin, [SPIN_ITERATIONS, 0, 0, 0])
        .expect("run spin");
    let ticks_in_ring3 = clock::ticks() - before;
    assert_eq!(exit, UserReturn::Exited(0));
    assert!(ticks_in_ring3 > 0, "no timer tick while spinning in ring 3");

    // Still responsive: the heap works, another program runs, time advances.
    let value = Box::new(0x5eed_u64);
    assert_eq!(*value, 0x5eed);
    assert_eq!(usermode::run_hello(), Ok(UserReturn::Exited(7)));

    let now = clock::ticks();
    while clock::ticks() == now {
        core::hint::spin_loop();
    }

    let stats = memory::stats().expect("memory stats");
    println!(
        "test user: ok, {ticks_in_ring3} timer ticks taken in ring 3, kernel responsive after 3 user programs ({} frames allocated)",
        stats.allocated_frames
    );
}
