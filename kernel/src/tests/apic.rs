//! Interrupt takeover and timer verification seen from the boot thread.

use crate::arch::testing;
use crate::console::println;

pub(super) fn run() {
    testing::verify_interrupt_timer();
    println!("test apic: timer rate verified");

    #[cfg(feature = "test-apic")]
    read_serial_line();
}

#[cfg(feature = "test-apic")]
fn read_serial_line() {
    use crate::{arch, console, scheduler::clock};

    println!("test apic: waiting for COM1");
    let deadline = clock::ticks() + u64::from(arch::TICK_HZ) * 10;
    for expected in b"route\n" {
        let byte = loop {
            arch::disable_interrupts();
            if let Some(byte) = console::try_read_byte() {
                arch::enable_interrupts();
                break byte;
            }
            assert!(clock::ticks() < deadline, "timed out waiting for COM1");
            arch::enable_interrupts_and_wait();
        };
        assert_eq!(byte, *expected);
    }
    println!("test apic: COM1 line received");
}
