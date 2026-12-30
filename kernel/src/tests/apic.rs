//! Interrupt takeover and timer verification seen from the boot thread.

use crate::arch::testing;
use crate::console::println;

pub(super) fn run() {
    testing::verify_interrupt_timer();
    println!("test apic: timer rate verified");

    #[cfg(feature = "test-apic")]
    {
        read_serial_line();
        messages::edu();
        messages::e1000e();
        crate::arch::verify_remaining_vectors();
        println!("test apic: message vector ownership verified");
    }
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

#[cfg(feature = "test-apic")]
mod messages {
    #![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

    use crate::arch;
    use crate::console::println;
    use crate::devices::{self, message_interrupts as messages};
    use crate::memory::mmio::MmioRegion;
    use crate::scheduler::clock;

    const EDU_IRQ_STATUS: usize = 0x24;
    const EDU_IRQ_RAISE: usize = 0x60;
    const EDU_IRQ_ACK: usize = 0x64;

    const ICR: usize = 0xc0;
    const ICS: usize = 0xc8;
    const IMS: usize = 0xd0;
    const IMC: usize = 0xd8;
    const IVAR: usize = 0xe4;
    const OTHER_VECTOR_ZERO_VALID: u32 = 1 << 19;
    const OTHER_CAUSE: u32 = 1 << 24;

    fn fixture(vendor: u16, device: u16, bytes: usize) -> (pci::Function, MmioRegion) {
        let (functions, _) = devices::functions();
        let function = functions
            .iter()
            .flatten()
            .find(|function| function.vendor_id == vendor && function.device_id == device)
            .copied()
            .expect("PCI interrupt test device is present");
        let registers = messages::map_test_registers(function, bytes)
            .expect("PCI interrupt test register mapping");
        (function, registers)
    }

    fn wait_for(description: &str, mut done: impl FnMut() -> bool) {
        let deadline = clock::ticks() + u64::from(arch::TICK_HZ);
        loop {
            arch::disable_interrupts();
            if done() {
                arch::enable_interrupts();
                return;
            }
            assert!(
                clock::ticks() < deadline,
                "timed out waiting for {description}"
            );
            arch::enable_interrupts_and_wait();
        }
    }

    fn wait_ticks(ticks: u64) {
        let end = clock::ticks() + ticks;
        arch::disable_interrupts();
        while clock::ticks() < end {
            arch::enable_interrupts_and_wait();
            arch::disable_interrupts();
        }
        arch::enable_interrupts();
    }

    pub(super) fn edu() {
        let (function, registers) = fixture(0x1234, 0x11e8, EDU_IRQ_ACK + 4);
        registers.write32(EDU_IRQ_ACK, u32::MAX);
        messages::verify_missing_msix_leaves_endpoint_quiet(function);
        let interrupt = messages::enable(function, messages::Mode::Msi).expect("enable EDU MSI");
        assert_eq!(interrupt.deliveries(), 0);

        for expected in 1..=2 {
            registers.write32(EDU_IRQ_RAISE, 1);
            wait_for("EDU MSI", || interrupt.deliveries() >= expected);
            assert_eq!(registers.read32(EDU_IRQ_STATUS), 1);
            registers.write32(EDU_IRQ_ACK, 1);
            assert_eq!(registers.read32(EDU_IRQ_STATUS), 0);
            wait_ticks(2);
            assert_eq!(interrupt.deliveries(), expected);
        }

        // Queue a final MSI with CPU interrupts off. Its old binding must
        // still count it after device delivery is disabled.
        arch::disable_interrupts();
        registers.write32(EDU_IRQ_RAISE, 1);
        let binding = interrupt.disable().expect("turn off EDU MSI");
        assert_eq!(
            binding.message().data,
            49,
            "refused EDU MSI-X used a vector"
        );
        registers.write32(EDU_IRQ_ACK, 1);
        arch::enable_interrupts();
        wait_for("EDU MSI already in flight", || binding.deliveries() >= 3);
        assert_eq!(binding.deliveries(), 3);

        registers.write32(EDU_IRQ_RAISE, 1);
        wait_ticks(10);
        assert_eq!(binding.deliveries(), 3);
        registers.write32(EDU_IRQ_ACK, 1);
        println!("test apic: EDU MSI delivered and disabled");
    }

    pub(super) fn e1000e() {
        let (function, registers) = fixture(0x8086, 0x10d3, IVAR + 4);
        registers.write32(IMC, u32::MAX);
        assert_eq!(registers.read32(IMS), 0);
        assert!(registers.read32(ICR) != u32::MAX);

        let mut interrupt =
            messages::enable(function, messages::Mode::Msix).expect("enable e1000e MSI-X");
        assert_eq!(interrupt.deliveries(), 0);
        registers.write32(IVAR, OTHER_VECTOR_ZERO_VALID);
        registers.write32(IMS, OTHER_CAUSE);
        registers.write32(ICS, OTHER_CAUSE);
        wait_for("e1000e MSI-X after setup", || interrupt.deliveries() != 0);
        registers.write32(ICR, OTHER_CAUSE);

        interrupt
            .set_masked(pci::Mask::Masked)
            .expect("mask e1000e MSI-X entry 0");
        let before = interrupt.deliveries();
        registers.write32(ICS, OTHER_CAUSE);
        wait_for("e1000e pending bit", || interrupt.pending() == Ok(true));
        wait_ticks(10);
        assert_eq!(interrupt.pending(), Ok(true));
        assert_eq!(interrupt.deliveries(), before);

        interrupt
            .set_masked(pci::Mask::Unmasked)
            .expect("unmask e1000e MSI-X entry 0");
        wait_for("e1000e MSI-X after unmask", || {
            interrupt.deliveries() > before
        });
        assert_eq!(interrupt.pending(), Ok(false));

        registers.write32(IMC, u32::MAX);
        assert!(registers.read32(ICR) != u32::MAX);
        let binding = interrupt.disable().expect("turn off e1000e MSI-X");
        let delivered = binding.deliveries();
        registers.write32(IMS, OTHER_CAUSE);
        registers.write32(ICS, OTHER_CAUSE);
        wait_ticks(10);
        assert_eq!(binding.deliveries(), delivered);
        registers.write32(IMC, u32::MAX);
        println!("test apic: e1000e MSI-X pending and delivered");
    }
}
