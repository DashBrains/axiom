//! Devices: PCI discovery at boot, the block and network devices the kernel
//! drives, the wall clock, and the entropy source.
//!
//! The kernel links the PCI and VirtIO driver libraries. This module
//! supplies configuration-space access, MMIO, DMA memory, and a clock.
//! The registry says who owns each PCI function.
//! See "Components and trust boundaries" in docs/ARCHITECTURE.md.

use crate::arch;
use crate::console::boot_log;

pub(crate) mod block;
pub(crate) mod entropy;
#[cfg_attr(
    not(feature = "test-apic"),
    expect(dead_code, reason = "only the APIC case configures message interrupts")
)]
pub(crate) mod message_interrupts;
pub(crate) mod net;
pub(crate) mod registry;
#[cfg_attr(
    not(feature = "test-device-reset"),
    expect(dead_code, reason = "only a test case resets a device")
)]
pub(crate) mod reset;
pub(crate) mod virtio;
pub(crate) mod wall_clock;

pub(crate) use registry::functions;

/// Fills the device registry, binds the block and network devices, if any,
/// then reads the wall clock and looks for the entropy source. Runs once, at
/// boot, after the timer starts (requests are polled against ticks, and the
/// clock counts from its reading's tick).
pub(crate) fn init() {
    registry::init();
    bind_block();
    bind_net();
    read_wall_clock();
    find_entropy_source();
}

fn bind_block() {
    match block::probe() {
        Ok(info) => boot_log!("Axiom: block: {info}"),
        Err(error) => boot_log!("Axiom: block: none ({error:?})"),
    }
}

fn bind_net() {
    // Only images run with a network device mention one.
    match net::probe() {
        Ok(info) => boot_log!("Axiom: net: {info}"),
        Err(net::NetError::NoDevice) => {}
        Err(error) => boot_log!("Axiom: net: not bound ({error:?})"),
    }
}

fn read_wall_clock() {
    match wall_clock::init() {
        Ok(civil) => boot_log!("Axiom: clock: {civil} UTC ({})", wall_clock::SOURCE_NAME),
        Err(error) => boot_log!("Axiom: clock: unavailable ({error:?})"),
    }
}

fn find_entropy_source() {
    if entropy::init() {
        boot_log!("Axiom: entropy: {}", arch::entropy::SOURCE_NAME);
    } else {
        boot_log!(
            "Axiom: entropy: none ({})",
            arch::entropy::MISSING_SOURCE_NAME
        );
    }
}
