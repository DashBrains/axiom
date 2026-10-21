//! Architecture boundary. Everything architecture-specific lives below here;
//! only x86_64 is supported.

mod x86_64;

#[cfg(not(feature = "qemu-test"))]
pub(crate) use self::x86_64::halt_forever;
pub(crate) use self::x86_64::pci_config::PciConfig;
#[cfg(feature = "qemu-test")]
pub(crate) use self::x86_64::qemu;
#[cfg(any(
    feature = "test-breakpoint",
    feature = "test-page-fault",
    feature = "test-double-fault",
    feature = "test-bad-root"
))]
pub(crate) use self::x86_64::testing;
pub(crate) use self::x86_64::{
    TICK_HZ, cmos, disable_interrupts, enable_interrupts, enable_interrupts_and_wait, init, paging,
    pointer_at, rdrand, reboot, ring3, serial, set_kernel_entry_stack, start_timer,
    switch_address_space,
};
